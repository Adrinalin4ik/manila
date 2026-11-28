//! `GET /addons/__index` and `GET /addons/{*path}` — the player's `Interface\AddOns\` folder,
//! served the way `/data` serves the patch chain.
//!
//! **Why it needs a route at all.** The desktop client finds addons with `std::fs::read_dir` over
//! `<install>/Interface/AddOns`. A browser tab has no filesystem, so `discover_folder` finds
//! nothing there and only the twelve `Blizzard_*` addons inside the archive ever load — every
//! addon the player actually installed is structurally invisible on the web, whatever the Options
//! window says. This is the other half of the same seam `data` already is: the host reads the
//! disk, the page reads the host.
//!
//! The index is what replaces `read_dir`. Discovery needs two things — the folder names, and each
//! folder's `<Name>.toc` matched case-insensitively — and both fall out of one flat list of
//! relative paths, so there is no second listing route. Measured on a real install: 61 folders,
//! 3078 files, ~126 KB of paths. One fetch, parsed once.
//!
//! **One path per line, not JSON.** `/data/__index` is JSON because `benilla-formats` already
//! carries a parser; `benilla-app` does not, and a list of names is not worth a dependency on one
//! at both ends. A name containing a newline would break the format, so the walk drops it — no
//! addon has ever had one, and silently omitting it beats corrupting the whole list.
//!
//! This host is a local development tool and this route inherits that: it hands the operator's
//! addon folder to anyone who can reach the socket, exactly as `/data` hands over the game files.
//! `wenilla-realm` does not mount it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use tokio::sync::OnceCell;

#[derive(Clone)]
struct AddonsState {
    root: Arc<PathBuf>,
    index: Arc<OnceCell<Bytes>>,
    /// Case-folded relative path -> real path, built from the same walk as the index.
    ///
    /// **Why this exists.** The client folds every asset path to lowercase
    /// (`world_assets::normalize_path`), so `Interface\AddOns\pfQuest\img\arrow.tga` is asked of
    /// this route as `pfquest/img/arrow.tga`. A Windows install answers that (NTFS is
    /// case-insensitive), and so does the iOS build (APFS default), but a Linux host is
    /// case-sensitive: the direct join 404s and, e.g., pfQuest's quest arrow loses its texture
    /// and simply never draws. One fold-to-real map turns the route into the case-insensitive
    /// filesystem the client already assumes.
    lower: Arc<OnceCell<HashMap<String, PathBuf>>>,
}

/// Build the `/addons/*` router over one `Interface/AddOns` directory.
///
/// A root that does not exist is not an error: the index answers empty and every file answers 404,
/// which is exactly what an install with no addons should look like.
pub fn router(root: PathBuf) -> Router {
    Router::new()
        .route("/addons/__index", get(index))
        .route("/addons/{*path}", get(file))
        .with_state(AddonsState {
            root: Arc::new(root),
            index: Arc::default(),
            lower: Arc::default(),
        })
}

/// Reject anything that is not a plain relative path inside the addons folder.
///
/// **This is the whole path-safety story**, and it is a function so it can be tested without a
/// server. A name that passes has no `..`, no empty or dot segment, no backslash (which is a
/// separator on the host filesystem and would smuggle one past a `/`-only check), and no `:`
/// (a Windows drive or alternate stream). What is left cannot leave `root` when joined to it.
fn safe_relative(path: &str) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    let mut segments = 0usize;
    for seg in path.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return None;
        }
        if seg.contains('\\') || seg.contains(':') || seg.contains('\0') {
            return None;
        }
        out.push(seg);
        segments += 1;
    }
    (segments > 0).then_some(out)
}

/// `GET /addons/{*path}` — one file out of the addon folder.
///
/// The direct join is tried first (the operator's own case, no map needed), then the case-folded
/// map: the client asks in lowercase whatever the folder is called on disk.
///
/// Cache policy is `no-cache` + an mtime/size `ETag`: an addon folder is *live* (the operator
/// edits files, a plugin manager installs and removes them), so a plain `max-age=3600` pinned a
/// changed `.lua` in the browser for an hour and made edits appear to do nothing. Revalidation is
/// one 304 on the LAN.
async fn file(
    AxumPath(path): AxumPath<String>,
    State(state): State<AddonsState>,
    headers: axum::http::HeaderMap,
) -> Response {
    let decoded = percent_encoding::percent_decode_str(&path).decode_utf8_lossy();
    let Some(rel) = safe_relative(&decoded) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let full = state.root.join(&rel);
    if let Some(resp) = serve_path(full, &headers).await {
        return resp;
    }

    let root = Arc::clone(&state.root);
    let built = state
        .lower
        .get_or_try_init(|| async move {
            tokio::task::spawn_blocking(move || {
                let mut out = HashMap::new();
                for (name, path) in collect(&root) {
                    out.insert(name.to_ascii_lowercase(), path);
                }
                out
            })
            .await
            .map_err(|e| anyhow::anyhow!("addon case map: {e}"))
        })
        .await;

    match built {
        Ok(map) => match map.get(&decoded.to_ascii_lowercase().replace('\\', "/")) {
            Some(path) => match serve_path(path.clone(), &headers).await {
                Some(resp) => resp,
                None => StatusCode::NOT_FOUND.into_response(),
            },
            None => StatusCode::NOT_FOUND.into_response(),
        },
        Err(e) => {
            tracing::error!(error = %e, "addon case map failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Serve one path with an mtime+size `ETag`, answering `304` when the client already has it.
/// `None` means the path is unreadable — the caller turns that into a 404.
async fn serve_path(full: PathBuf, headers: &axum::http::HeaderMap) -> Option<Response> {
    let meta = tokio::task::spawn_blocking({
        let full = full.clone();
        move || std::fs::metadata(full)
    })
    .await
    .ok()?
    .ok()?;
    if !meta.is_file() {
        return None;
    }
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let etag = format!("\"{mtime:x}-{:x}\"", meta.len());

    if headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.split(',').any(|c| c.trim() == etag))
        .unwrap_or(false)
    {
        return Some(
            (
                StatusCode::NOT_MODIFIED,
                [
                    (header::ETAG, etag),
                    (header::CACHE_CONTROL, "private, no-cache".to_string()),
                ],
            )
                .into_response(),
        );
    }

    let bytes = tokio::task::spawn_blocking(move || std::fs::read(full))
        .await
        .ok()?
        .ok()?;
    Some(file_response(Bytes::from(bytes), etag))
}

fn file_response(bytes: Bytes, etag: String) -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_string()),
            // Live files: revalidate every load (a 304 on the LAN), never serve a stale `.lua`
            // out of the browser cache for an hour after the operator edited it.
            (header::CACHE_CONTROL, "private, no-cache".to_string()),
            (header::ETAG, etag),
        ],
        bytes,
    )
        .into_response()
}

/// `GET /addons/__index` — every file under the addons root, as `/`-separated relative paths.
///
/// Built once per mounted root. Ordering is the walk's, not sorted: the client sorts folder names
/// itself under the reference's own directory-order law, and sorting here would only imply a
/// guarantee this route does not make.
async fn index(State(state): State<AddonsState>) -> Response {
    let root = Arc::clone(&state.root);
    let built = state
        .index
        .get_or_try_init(|| async move {
            let bytes = tokio::task::spawn_blocking(move || {
                let names: Vec<String> =
                    collect(&root).into_iter().map(|(name, _)| name).collect();
                Bytes::from(names.join("
"))
            })
            .await
            .map_err(|e| anyhow::anyhow!("addon index walk: {e}"))?;
            Ok::<Bytes, anyhow::Error>(bytes)
        })
        .await;
    match built {
        Ok(bytes) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
                // `no-store`: the index is how the client learns which addons exist. A cached copy
                // (the browser's heuristic freshness, since this route sent no cache header at
                // all) hides a freshly installed addon for the whole session — the exact symptom
                // of "the plugin manager installed it, the game never loads it".
                (header::CACHE_CONTROL, "no-store"),
            ],
            bytes.clone(),
        )
            .into_response(),
        Err(e) => {
            // Not cached: `get_or_try_init` leaves the cell empty on failure, so a transient
            // problem is retried rather than frozen into an empty listing for the session.
            tracing::error!(error = %e, "addon index failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Depth-first walk, collecting `/`-separated relative paths paired with their real path.
///
/// Symlinks are followed by `read_dir`'s own semantics and a cycle would not terminate — the same
/// exposure `/data`'s `Chain::list` has over the install, on a host that is already handing that
/// install out whole.
fn collect(base: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    walk(base, base, &mut out);
    out
}

fn walk(base: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return; // an unreadable folder is simply not listed
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            walk(base, &path, out);
        } else if let Ok(rel) = path.strip_prefix(base) {
            // See the module note: the format is one path per line.
            let mut s = String::new();
            for (i, part) in rel.components().enumerate() {
                if i > 0 {
                    s.push('/');
                }
                s.push_str(&part.as_os_str().to_string_lossy());
            }
            if !s.contains('\n') {
                out.push((s, path));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::safe_relative;

    /// The only thing between a request and the filesystem.
    #[test]
    fn only_a_plain_relative_path_reaches_the_disk() {
        assert!(safe_relative("AtlasLoot/AtlasLoot.toc").is_some());
        assert!(safe_relative("Bagnon/Core/Bagnon.lua").is_some());
        for bad in [
            "",
            "..",
            "../WTF/Account/config.wtf",
            "AtlasLoot/../../Data/patch.MPQ",
            "AtlasLoot//AtlasLoot.toc",
            "AtlasLoot/./AtlasLoot.toc",
            "C:/Windows/System32/drivers/etc/hosts",
            "AtlasLoot\\..\\..\\secret",
            "AtlasLoot/AtlasLoot.toc:Zone.Identifier",
        ] {
            assert!(safe_relative(bad).is_none(), "{bad:?} must not become a path");
        }
    }
}

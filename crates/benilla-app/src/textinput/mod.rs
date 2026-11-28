//! The host half of text input: [`keymap`] maps chords per OS and [`clipboard`] holds the OS
//! pasteboard, under the EditBoxes' own dispatcher (`ui_script::input`), which fires Lua handlers.

use bevy::prelude::*;

pub(crate) mod clipboard;
pub(crate) mod keymap;

pub(crate) use clipboard::{wayland_display, HostClipboard};

/// Adds the process-wide OS pasteboard.
pub(crate) struct TextInputPlugin;

impl Plugin for TextInputPlugin {
    fn build(&self, app: &mut App) {
        // Held for the whole run: on X11 dropping the handle clears the clipboard. `NonSend`: no
        // backend is `Sync`, and NSPasteboard is main-thread-only.
        app.init_non_send_resource::<HostClipboard>();
    }
}

/// Whether the OS puts its accelerators on Command (Cmd+C/V rather than Ctrl+C/V).
///
/// The desktop builds answer from their target; the browser runs the same `wasm32-unknown-unknown`
/// binary on every OS, where `cfg!(target_os = "macos")` is false even on a Mac — which left
/// Cmd+V with no chord at all. Ask the navigator there instead.
pub(crate) fn host_is_mac() -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        let Some(win) = web_sys::window() else {
            return false;
        };
        let nav = win.navigator();
        if nav
            .platform()
            .map(|p| p.contains("Mac"))
            .unwrap_or(false)
        {
            return true;
        }
        return nav
            .user_agent()
            .map(|u| u.contains("Macintosh"))
            .unwrap_or(false);
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        cfg!(target_os = "macos")
    }
}

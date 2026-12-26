//! OS-specific input hooking/injection. Each backend exports the same API:
//!
//! * `check_permissions() -> bool`
//! * `init()`, `screens() -> Vec<Rect>` (all displays), `set_cursor_pos(x, y)`
//! * `lock_cursor()` / `unlock_cursor()`: freeze the cursor while input is forwarded
//! * `freeze_cursor(x, y)` / `thaw_cursor()`: hold the visible cursor, which is there, against the local mouse
//! * `refreeze_cursor(x, y)`: before that held cursor is moved there, so that the local mouse is
//!   measured from there; `thaw_cursor` follows
//! * `run_hook(handler)`: install global hooks and block running the OS event loop (call it on
//!   the main thread)
//! * `Injector`: `new()`, `move_to(x, y, dx, dy)`, `button`, `key`, `keys` (in one go where the
//!   OS can), `scroll`
//!   (injected events must be distinguishable from local input in the hook)
//! * `permission_status() -> PermissionStatus`, `request_permission(Perm)`,
//!   `open_permission_settings(Perm)`: the OS permissions input sharing needs (for the GUI)

use serde::{Deserialize, Serialize};

/// Which input permissions this process has (always both on Windows).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct PermissionStatus {
    pub accessibility: bool,
    pub input_monitoring: bool,
}

/// A permission the GUI can ask for or open the settings page of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Perm {
    Accessibility,
    InputMonitoring,
}

#[cfg(any(windows, test))]
mod track;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use self::windows::*;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use self::macos::*;

#[cfg(not(any(windows, target_os = "macos")))]
compile_error!("local-kvm supports only Windows and macOS");

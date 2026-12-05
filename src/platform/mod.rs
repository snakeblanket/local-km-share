//! OS-specific input hooking/injection. Each backend exports the same API:
//!
//! * `check_permissions() -> bool`
//! * `init()`, `screens() -> Vec<Rect>` (all displays), `set_cursor_pos(x, y)`
//! * `lock_cursor()` / `unlock_cursor()`: freeze the cursor while input is forwarded
//! * `run_hook(handler)`: install global hooks and block running the OS event loop
//! * `Injector`: `new()`, `move_to(x, y, dx, dy)`, `button`, `key`, `scroll`
//!   (injected events must be distinguishable from local input in the hook)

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

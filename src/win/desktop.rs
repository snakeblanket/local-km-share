//! Following the input desktop. UAC prompts and the lock screen run on another desktop
//! (`Winlogon`) than the user's (`Default`); hooks and `SendInput` only reach the desktop of the
//! thread that uses them. Only the engine started by the service (running as SYSTEM) may open
//! those desktops, so following is off unless `follow(true)` is called.

use log::info;
use std::cell::Cell;
use std::mem::size_of_val;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, Once};
use std::thread;
use std::time::Duration;

use ::windows::Win32::Foundation::{HANDLE, LPARAM, WPARAM};
use ::windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, SetThreadDesktop, DESKTOP_ACCESS_FLAGS,
    DESKTOP_CONTROL_FLAGS, HDESK, UOI_NAME,
};
use ::windows::Win32::System::Threading::GetCurrentThreadId;
use ::windows::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_QUIT};

const POLL: Duration = Duration::from_millis(100);
const GENERIC_ALL: u32 = 0x1000_0000;

static FOLLOWING: AtomicBool = AtomicBool::new(false);
static GENERATION: AtomicU64 = AtomicU64::new(0);
static STATE: Mutex<State> = Mutex::new(State { name: String::new(), current: None, retired: Vec::new(), hook: None });

thread_local! {
    /// The generation whose desktop this thread is on (0: the one it started on).
    static ATTACHED: Cell<u64> = const { Cell::new(0) };
}

struct State {
    name: String,
    /// Handle of the input desktop, as an integer so it can live in a static.
    current: Option<usize>,
    /// Earlier handles. Windows refuses to close one while a thread is still on it, so closing
    /// is retried at every switch.
    retired: Vec<usize>,
    /// The hook thread and the generation it hooked.
    hook: Option<(u32, u64)>,
}

/// Starts following the input desktop. Call before `platform::run_hook`.
#[allow(dead_code)] // called by the `--engine` mode (Task 6)
pub fn follow(enable: bool) {
    FOLLOWING.store(enable, Ordering::SeqCst);
    if !enable {
        return;
    }
    static WATCHER: Once = Once::new();
    WATCHER.call_once(|| {
        resync();
        let spawned = thread::Builder::new().name("desktop-watch".into()).spawn(|| loop {
            thread::sleep(POLL);
            resync();
        });
        if let Err(e) = spawned {
            log::error!("cannot watch for desktop switches: {e}");
        }
    });
}

pub fn following() -> bool {
    FOLLOWING.load(Ordering::SeqCst)
}

/// Bumped at every switch of the input desktop; 0 until one has been opened.
pub fn generation() -> u64 {
    GENERATION.load(Ordering::SeqCst)
}

/// Looks at the input desktop now, and ends the hook thread's round if it is on another one.
/// A desktop that cannot be opened is tried again at the next call.
pub fn resync() {
    let mut switched = None;
    let mut state = STATE.lock().unwrap();
    let access = DESKTOP_ACCESS_FLAGS(GENERIC_ALL);
    if let Ok(desk) = unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, access) } {
        match name_of(desk) {
            Some(name) if state.current.is_none() || name != state.name => {
                state.name.clone_from(&name);
                switched = Some(name);
                if let Some(old) = state.current.replace(desk.0 as usize) {
                    state.retired.push(old);
                }
                GENERATION.fetch_add(1, Ordering::SeqCst);
                state.retired.retain(|&h| unsafe { CloseDesktop(HDESK(h as _)) }.is_err());
            }
            _ => unsafe {
                let _ = CloseDesktop(desk);
            },
        }
    }
    // Posted again at every look until the thread is gone, so a lost post does no harm.
    if let Some((thread, hooked)) = state.hook {
        if hooked != generation() {
            unsafe {
                let _ = PostThreadMessageW(thread, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
    }
    drop(state);
    // Not under the lock: logging can stall, and injection must not wait for it.
    if let Some(name) = switched {
        info!("input desktop: {name}");
    }
}

fn name_of(desk: HDESK) -> Option<String> {
    let mut buf = [0u16; 128];
    let len = size_of_val(&buf) as u32;
    unsafe { GetUserObjectInformationW(HANDLE(desk.0), UOI_NAME, Some(buf.as_mut_ptr().cast()), len, None) }.ok()?;
    Some(String::from_utf16_lossy(&buf).trim_end_matches('\0').to_owned())
}

/// Moves the calling thread to the input desktop if it is not there yet. False when it could not
/// (a thread with hooks or windows never can). Does nothing until following has started.
pub fn attach_current_thread() -> bool {
    if ATTACHED.get() == generation() {
        return true;
    }
    // Under the lock, so the handle cannot be closed before this thread is on it.
    let state = STATE.lock().unwrap();
    let Some(desk) = state.current else { return false };
    let moved = unsafe { SetThreadDesktop(HDESK(desk as _)) }.is_ok();
    if moved {
        ATTACHED.set(generation());
    }
    moved
}

/// Lets `resync` end the calling thread's message loop (which must already have a queue) once
/// the input desktop is no longer the one it is attached to. Lasts until the guard is dropped.
pub fn register_hook_thread() -> HookThread {
    let thread = unsafe { GetCurrentThreadId() };
    STATE.lock().unwrap().hook = Some((thread, ATTACHED.get()));
    HookThread
}

pub struct HookThread;

impl Drop for HookThread {
    fn drop(&mut self) {
        STATE.lock().unwrap().hook = None;
    }
}

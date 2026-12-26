//! Windows backend: low-level hooks (WH_MOUSE_LL / WH_KEYBOARD_LL) and SendInput.

use super::track::{Moved, Track};
use crate::input::{Button, HookHandler, RawEvent, Rect};
use crate::keymap::{hook_vk, win_key};
use crate::win::desktop;
use anyhow::{bail, Result};
use std::mem::size_of;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use ::windows::core::BOOL;
use ::windows::Win32::Foundation::{HINSTANCE, LPARAM, LRESULT, RECT, WPARAM};
use ::windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, HDC, HMONITOR};
use ::windows::Win32::System::LibraryLoader::GetModuleHandleW;
use ::windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL};
use ::windows::Win32::UI::Input::KeyboardAndMouse::{
    MapVirtualKeyW, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYBD_EVENT_FLAGS,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, MAPVK_VK_TO_VSC, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN,
    MOUSEEVENTF_XUP, MOUSEINPUT, MOUSE_EVENT_FLAGS, VIRTUAL_KEY,
};
use ::windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, GetSystemMetrics, PeekMessageW, SetCursorPos, SetProcessDPIAware,
    SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, HHOOK, KBDLLHOOKSTRUCT, MSG, MSLLHOOKSTRUCT, PM_NOREMOVE,
    SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    WH_KEYBOARD_LL, WH_MOUSE_LL,
};

const WM_KEYDOWN: u32 = 0x0100;
const WM_KEYUP: u32 = 0x0101;
const WM_SYSKEYDOWN: u32 = 0x0104;
const WM_SYSKEYUP: u32 = 0x0105;
const WM_MOUSEMOVE: u32 = 0x0200;
const WM_LBUTTONDOWN: u32 = 0x0201;
const WM_LBUTTONUP: u32 = 0x0202;
const WM_RBUTTONDOWN: u32 = 0x0204;
const WM_RBUTTONUP: u32 = 0x0205;
const WM_MBUTTONDOWN: u32 = 0x0207;
const WM_MBUTTONUP: u32 = 0x0208;
const WM_MOUSEWHEEL: u32 = 0x020A;
const WM_XBUTTONDOWN: u32 = 0x020B;
const WM_XBUTTONUP: u32 = 0x020C;
const WM_MOUSEHWHEEL: u32 = 0x020E;
const LLMHF_INJECTED: u32 = 0x01;
const LLKHF_INJECTED: u32 = 0x10;

static HANDLER: OnceLock<Arc<dyn HookHandler>> = OnceLock::new();
/// Never held during a call to Windows: the hook takes it.
static TRACK: Mutex<Track> = Mutex::new(Track::new());
/// Virtual screen (x, y, w, h) used to normalize injected moves. Refreshed by `screens()`,
/// which runs at startup and at every connection (the same moments the engine re-reads its
/// display layout), so `move_to` does not call GetSystemMetrics four times per packet.
static VSCREEN: [AtomicI32; 4] = [AtomicI32::new(0), AtomicI32::new(0), AtomicI32::new(0), AtomicI32::new(0)];

pub fn check_permissions() -> bool {
    // Injecting into elevated windows (UAC prompts, admin apps) needs this process to run as Administrator.
    true
}

/// Windows needs no permission prompt for hooks or injection.
pub fn permission_status() -> super::PermissionStatus {
    super::PermissionStatus { accessibility: true, input_monitoring: true }
}

pub fn request_permission(_p: super::Perm) {}

pub fn open_permission_settings(_p: super::Perm) {}

/// Process-wide setup, called once at startup by both roles.
pub fn init() {
    unsafe {
        let _ = SetProcessDPIAware(); // physical pixels, matches hook coordinates
    }
}

pub fn boost_thread_priority() {
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
    }
}

fn primary_size() -> (i32, i32) {
    unsafe {
        let _ = SetProcessDPIAware(); // physical pixels, matches hook coordinates
        (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN))
    }
}

/// Re-reads the virtual screen (bounding box of all monitors) into `VSCREEN`.
fn refresh_virtual_screen() -> (i32, i32, i32, i32) {
    let v = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    for (slot, val) in VSCREEN.iter().zip([v.0, v.1, v.2, v.3]) {
        slot.store(val, Ordering::Relaxed);
    }
    v
}

/// The cached virtual screen as (x, y, w, h); read from the OS if not cached yet.
fn virtual_screen() -> (i32, i32, i32, i32) {
    let [x, y, w, h] = [0, 1, 2, 3].map(|i| VSCREEN[i].load(Ordering::Relaxed));
    if w <= 0 || h <= 0 {
        return refresh_virtual_screen();
    }
    (x, y, w, h)
}

/// All monitors in virtual-screen coordinates (primary at the origin).
pub fn screens() -> Vec<Rect> {
    unsafe extern "system" fn add(_m: HMONITOR, _dc: HDC, r: *mut RECT, data: LPARAM) -> BOOL {
        let out = &mut *(data.0 as *mut Vec<Rect>);
        let r = &*r;
        out.push(Rect { x: r.left, y: r.top, w: r.right - r.left, h: r.bottom - r.top });
        BOOL(1)
    }
    let mut out: Vec<Rect> = Vec::new();
    unsafe {
        let _ = SetProcessDPIAware();
        let _ = EnumDisplayMonitors(None, None, Some(add), LPARAM(&mut out as *mut Vec<Rect> as isize));
    }
    refresh_virtual_screen();
    if out.is_empty() {
        let (w, h) = primary_size();
        out.push(Rect { x: 0, y: 0, w, h });
    }
    out
}

pub fn set_cursor_pos(x: i32, y: i32) {
    park(x, y);
    TRACK.lock().unwrap().placed((x, y));
}

fn park(x: i32, y: i32) {
    on_input_desktop(|| unsafe { SetCursorPos(x, y).is_ok() });
}

/// Parks the cursor at the screen center. Swallowed mouse moves leave it there, so
/// `pt - anchor` is the raw relative movement (no clamping at the screen edge). On any thread:
/// the hook parks it once more at the first move (`Track`).
pub fn lock_cursor() {
    let (w, h) = primary_size();
    let (ax, ay) = (w / 2, h / 2);
    TRACK.lock().unwrap().lock((ax, ay));
    park(ax, ay);
}

pub fn unlock_cursor() {
    TRACK.lock().unwrap().unlock();
}

/// The cursor stays by itself, as the hook swallows the moves; they are measured from here.
pub fn freeze_cursor(x: i32, y: i32) {
    TRACK.lock().unwrap().freeze((x, y));
}

/// To be called before the frozen cursor is moved to (x, y); it stays frozen.
pub fn refreeze_cursor(x: i32, y: i32) {
    TRACK.lock().unwrap().refreeze((x, y));
}

pub fn thaw_cursor() {
    TRACK.lock().unwrap().thaw();
}

// ---------------------------------------------------------------- hooks

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        if let Some(h) = HANDLER.get() {
            let ms = &*(lparam.0 as *const MSLLHOOKSTRUCT);
            if ms.flags & LLMHF_INJECTED == 0 {
                let hi = (ms.mouseData >> 16) as u16;
                let ev = match wparam.0 as u32 {
                    WM_MOUSEMOVE => {
                        let (x, y) = (ms.pt.x, ms.pt.y);
                        // Its own statement: the lock must be free again before `park`.
                        let moved = TRACK.lock().unwrap().moved(x, y);
                        match moved {
                            Moved::By(dx, dy) => Some(RawEvent::Move { x, y, dx, dy }),
                            Moved::Park(x, y) => {
                                park(x, y);
                                return LRESULT(1);
                            }
                        }
                    }
                    WM_LBUTTONDOWN => Some(RawEvent::Button { button: Button::Left, down: true }),
                    WM_LBUTTONUP => Some(RawEvent::Button { button: Button::Left, down: false }),
                    WM_RBUTTONDOWN => Some(RawEvent::Button { button: Button::Right, down: true }),
                    WM_RBUTTONUP => Some(RawEvent::Button { button: Button::Right, down: false }),
                    WM_MBUTTONDOWN => Some(RawEvent::Button { button: Button::Middle, down: true }),
                    WM_MBUTTONUP => Some(RawEvent::Button { button: Button::Middle, down: false }),
                    m @ (WM_XBUTTONDOWN | WM_XBUTTONUP) => {
                        let button = if hi == 1 { Button::X1 } else { Button::X2 };
                        Some(RawEvent::Button { button, down: m == WM_XBUTTONDOWN })
                    }
                    WM_MOUSEWHEEL => Some(RawEvent::Scroll { sx: 0, sy: hi as i16 as i32 }),
                    WM_MOUSEHWHEEL => Some(RawEvent::Scroll { sx: hi as i16 as i32, sy: 0 }),
                    _ => None,
                };
                if let Some(ev) = ev {
                    if h.on_event(&ev) {
                        return LRESULT(1); // swallow: skip CallNextHookEx
                    }
                }
            }
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        if let Some(h) = HANDLER.get() {
            let ks = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
            if ks.flags.0 & LLKHF_INJECTED == 0 {
                let down = match wparam.0 as u32 {
                    WM_KEYDOWN | WM_SYSKEYDOWN => Some(true),
                    WM_KEYUP | WM_SYSKEYUP => Some(false),
                    _ => None,
                };
                if let Some(down) = down {
                    if h.on_event(&RawEvent::Key { vk: hook_vk(ks.vkCode, ks.flags.0), down }) {
                        return LRESULT(1);
                    }
                }
            }
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

/// Both global hooks, removed on drop.
struct Hooks(Vec<HHOOK>);

impl Hooks {
    /// Installs them for the calling thread, which must then pump messages.
    fn install() -> Result<Hooks> {
        unsafe {
            let inst = HINSTANCE(GetModuleHandleW(None)?.0);
            let mut hooks = Hooks(vec![SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), Some(inst), 0)?]);
            hooks.0.push(SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), Some(inst), 0)?);
            Ok(hooks)
        }
    }
}

impl Drop for Hooks {
    fn drop(&mut self) {
        for hook in self.0.drain(..) {
            unsafe {
                let _ = UnhookWindowsHookEx(hook);
            }
        }
    }
}

/// Dispatches messages (which runs the hook callbacks) until `WM_QUIT`.
fn pump_messages() {
    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// Installs the global hooks and runs the message loop (blocks): on the calling thread, or, when
/// following the input desktop, on a new thread per desktop.
pub fn run_hook(handler: Arc<dyn HookHandler>) -> Result<()> {
    let _ = HANDLER.set(handler.clone());
    unsafe {
        let _ = SetProcessDPIAware();
    }
    if desktop::following() {
        return follow_desktops(handler.as_ref());
    }
    boost_thread_priority();
    let _hooks = Hooks::install()?;
    pump_messages();
    Ok(())
}

/// A thread with hooks cannot move to another desktop, so every desktop gets its own.
fn follow_desktops(handler: &dyn HookHandler) -> Result<()> {
    let mut seen = desktop::generation();
    let mut failing = false;
    loop {
        let round = thread::Builder::new().name("hook".into()).spawn(hooked_round)?;
        let error = match round.join() {
            Ok(Ok(())) => None,
            Ok(Err(e)) => Some(format!("{e:#}")),
            Err(_) => Some("the hook thread panicked".into()),
        };
        if let Some(e) = &error {
            if !failing {
                log::warn!("input hooks not installed, retrying: {e}");
            }
            thread::sleep(Duration::from_millis(200));
        }
        failing = error.is_some();
        let now = desktop::generation();
        if now != seen {
            seen = now;
            handler.on_desktop_changed();
        }
    }
}

/// Hooks the current input desktop until the watcher ends the round with `WM_QUIT`.
fn hooked_round() -> Result<()> {
    boost_thread_priority();
    if !desktop::attach_current_thread() {
        bail!("cannot attach to the input desktop");
    }
    // Creates the message queue, which must exist before the watcher can post to it.
    unsafe {
        let _ = PeekMessageW(&mut MSG::default(), None, 0, 0, PM_NOREMOVE);
    }
    let _registered = desktop::register_hook_thread();
    let _hooks = Hooks::install()?; // dropped first: unhooked before unregistering
    pump_messages();
    Ok(())
}

// ---------------------------------------------------------------- injection

pub struct Injector;

impl Injector {
    pub fn new() -> Self {
        Injector
    }

    /// Moves the cursor to an absolute pixel anywhere on the virtual screen (all monitors, no
    /// pointer acceleration).
    /// Goes through SendInput, so the move is flagged as injected and our own hook ignores
    /// it (SetCursorPos would look like local input and take control back); apps also see
    /// a real mouse move, which makes drags work.
    pub fn move_to(&self, x: i32, y: i32, _dx: i32, _dy: i32) {
        let norm =
            |v: i32, size: i32| (((v as i64) * 65536 + size as i64 / 2) / size.max(1) as i64).clamp(0, 65535) as i32;
        let (vx, vy, w, h) = virtual_screen();
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: norm(x - vx, w),
                    dy: norm(y - vy, h),
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        send(&[input]);
    }

    pub fn button(&self, button: Button, down: bool) {
        let (flags, data) = match (button, down) {
            (Button::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
            (Button::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
            (Button::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
            (Button::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
            (Button::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
            (Button::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
            (Button::X1, true) => (MOUSEEVENTF_XDOWN, 1),
            (Button::X1, false) => (MOUSEEVENTF_XUP, 1),
            (Button::X2, true) => (MOUSEEVENTF_XDOWN, 2),
            (Button::X2, false) => (MOUSEEVENTF_XUP, 2),
        };
        send(&[mouse_input(flags, data)]);
    }

    pub fn scroll(&self, sx: i32, sy: i32) {
        if sy != 0 {
            send(&[mouse_input(MOUSEEVENTF_WHEEL, sy as u32)]);
        }
        if sx != 0 {
            send(&[mouse_input(MOUSEEVENTF_HWHEEL, sx as u32)]);
        }
    }

    pub fn key(&self, vk: u16, down: bool) {
        self.keys(&[(vk, down)]);
    }

    /// In one `SendInput`: no other input comes in between.
    pub fn keys(&self, keys: &[(u16, bool)]) {
        let inputs: Vec<INPUT> = keys.iter().map(|&(vk, down)| key_input(vk, down)).collect();
        send(&inputs);
    }
}

fn key_input(vk: u16, down: bool) -> INPUT {
    // The keypad Enter key arrives as VK_RETURN | 0x100 (see `keymap::VK_NUMPAD_ENTER`).
    let (vk, extended) = win_key(vk);
    let mut flags = KEYBD_EVENT_FLAGS(0);
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if !down {
        flags |= KEYEVENTF_KEYUP;
    }
    let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) } as u16;
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT { wVk: VIRTUAL_KEY(vk), wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: 0 },
        },
    }
}

fn mouse_input(flags: MOUSE_EVENT_FLAGS, data: u32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT { dx: 0, dy: 0, mouseData: data, dwFlags: flags, time: 0, dwExtraInfo: 0 },
        },
    }
}

fn send(inputs: &[INPUT]) {
    on_input_desktop(|| unsafe { SendInput(inputs, size_of::<INPUT>() as i32) } != 0);
}

/// Runs `call` (false: it failed) with this thread on the input desktop.
fn on_input_desktop(call: impl Fn() -> bool) {
    desktop::attach_current_thread();
    if !call() && desktop::following() {
        // The desktop switched and the watcher has not seen it yet. A release lost here would
        // leave the key stuck, so look now and try once more.
        desktop::resync();
        desktop::attach_current_thread(); // the hook thread cannot move; its round is ending
        if !call() {
            log::debug!("input call still failing after looking for a desktop switch");
        }
    }
}

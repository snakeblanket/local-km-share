//! macOS backend: CGEventTap for hooking/blocking, CGEventPost for injection.
//!
//! The tap and event-creation calls are declared directly against the CoreGraphics C API
//! (stable ABI); `core-graphics` / `core-foundation` provide the geometry types and run loop.
//!
//! The tap has a thread of its own, so nothing the main thread does can hold up input. The main
//! thread runs the `NSApplication` that the drag window (`dragui::MacUi`) needs.

use crate::input::{Button, HookHandler, RawEvent, Rect};
use crate::keymap::{caps_is_new_press, mac_to_vk, vk_to_mac};
use anyhow::{bail, Context, Result};
use core_foundation::base::TCFType;
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
use core_foundation::runloop::{kCFRunLoopCommonModes, CFRunLoop};
use core_foundation::string::CFString;
use core_foundation::string::CFStringRef;
use core_graphics::geometry::{CGPoint, CGRect};
use objc2::rc::Retained;
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{define_class, msg_send, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy, NSApplicationDelegate, NSApplicationTerminateReply};
use objc2_foundation::{ns_string, NSActivityOptions, NSProcessInfo};
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

type CFRef = *mut c_void;

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> bool;
    fn AXIsProcessTrustedWithOptions(options: CFDictionaryRef) -> bool;
    static kAXTrustedCheckOptionPrompt: CFStringRef;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(cf: *const c_void);
    fn CFMachPortCreateRunLoopSource(allocator: *const c_void, port: CFRef, order: isize) -> CFRef;
    fn CFRunLoopAddSource(rl: *const c_void, source: CFRef, mode: *const c_void);
}

extern "C" {
    /// pthread/qos.h
    fn pthread_set_qos_class_self_np(class: u32, relative_priority: i32) -> i32;
}

const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGPreflightListenEventAccess() -> bool;
    fn CGRequestListenEventAccess() -> bool;
    fn CGMainDisplayID() -> u32;
    fn CGDisplayBounds(display: u32) -> CGRect;
    fn CGGetActiveDisplayList(max: u32, displays: *mut u32, count: *mut u32) -> i32;
    fn CGWarpMouseCursorPosition(p: CGPoint) -> i32;
    fn CGAssociateMouseAndMouseCursorPosition(connected: u32) -> i32;
    fn CGSetLocalEventsSuppressionInterval(seconds: f64) -> i32;
    fn CGSetLocalEventsFilterDuringSuppressionState(filter: u32, state: u32) -> i32;
    fn CGDisplayHideCursor(display: u32) -> i32;
    fn CGDisplayShowCursor(display: u32) -> i32;
    fn _CGSDefaultConnection() -> i32;
    fn CGSSetConnectionProperty(conn: i32, target: i32, key: CFRef, value: CFRef) -> i32;

    fn CGEventCreate(source: CFRef) -> CFRef;
    fn CGEventCreateMouseEvent(source: CFRef, kind: u32, pos: CGPoint, button: u32) -> CFRef;
    fn CGEventCreateKeyboardEvent(source: CFRef, keycode: u16, down: bool) -> CFRef;
    fn CGEventCreateScrollWheelEvent2(source: CFRef, units: u32, count: u32, w1: i32, w2: i32, w3: i32) -> CFRef;
    fn CGEventGetLocation(ev: CFRef) -> CGPoint;
    fn CGEventGetIntegerValueField(ev: CFRef, field: u32) -> i64;
    fn CGEventSetIntegerValueField(ev: CFRef, field: u32, value: i64);
    fn CGEventGetFlags(ev: CFRef) -> u64;
    fn CGEventSetFlags(ev: CFRef, flags: u64);
    fn CGEventSetType(ev: CFRef, kind: u32);
    fn CGEventPost(tap: u32, ev: CFRef);

    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events_of_interest: u64,
        callback: extern "C" fn(CFRef, u32, CFRef, *mut c_void) -> CFRef,
        user_info: *mut c_void,
    ) -> CFRef;
    fn CGEventTapEnable(tap: CFRef, enable: bool);
}

// CGEventType
const LEFT_DOWN: u32 = 1;
const LEFT_UP: u32 = 2;
const RIGHT_DOWN: u32 = 3;
const RIGHT_UP: u32 = 4;
const MOUSE_MOVED: u32 = 5;
const LEFT_DRAGGED: u32 = 6;
const RIGHT_DRAGGED: u32 = 7;
const KEY_DOWN: u32 = 10;
const KEY_UP: u32 = 11;
const FLAGS_CHANGED: u32 = 12;
const SCROLL_WHEEL: u32 = 22;
const OTHER_DOWN: u32 = 25;
const OTHER_UP: u32 = 26;
const OTHER_DRAGGED: u32 = 27;
const TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
const TAP_DISABLED_BY_USER: u32 = 0xFFFF_FFFF;

// CGEventField
const F_CLICK_STATE: u32 = 1;
const F_BUTTON_NUMBER: u32 = 3;
const F_DELTA_X: u32 = 4;
const F_DELTA_Y: u32 = 5;
const F_KEYCODE: u32 = 9;
const F_SCROLL_AXIS1: u32 = 11; // vertical, lines
const F_SCROLL_AXIS2: u32 = 12; // horizontal, lines
const F_SCROLL_PIXEL1: u32 = 96; // vertical, pixels
const F_SCROLL_PIXEL2: u32 = 97; // horizontal, pixels
const F_SCROLL_CONTINUOUS: u32 = 88; // kCGScrollWheelEventIsContinuous: trackpad / Magic Mouse
const F_SOURCE_USER_DATA: u32 = 42; // kCGEventSourceUserData

/// Stamped on every event we post, so our own tap can skip it.
const INJECTED_MARK: i64 = 0x4B56_4D21; // "KVM!"
const KEYCODE_CAPS_LOCK: u16 = 0x39;

// CGEventFlags
const FLAG_SHIFT: u64 = 0x0002_0000;
const FLAG_CONTROL: u64 = 0x0004_0000;
const FLAG_ALT: u64 = 0x0008_0000;
const FLAG_COMMAND: u64 = 0x0010_0000;

/// Local mouse, local keyboard and system-defined events (CGEventFilterMask).
const PERMIT_ALL: u32 = 7;
const REMOTE_MOUSE_DRAG: u32 = 1; // kCGEventSuppressionStateRemoteMouseDrag

const SESSION_TAP: u32 = 1; // kCGSessionEventTap
const HEAD_INSERT: u32 = 0; // kCGHeadInsertEventTap
const TAP_DEFAULT: u32 = 0; // active tap: may drop events
const HID_TAP: u32 = 0; // kCGHIDEventTap (posting)
const SCROLL_UNIT_PIXEL: u32 = 0;
/// Wire scroll units are 1/120 notch; one notch ~ 40 pixels.
const SCROLL_DIVISOR: i32 = 3;

pub fn permission_status() -> super::PermissionStatus {
    unsafe {
        super::PermissionStatus {
            accessibility: AXIsProcessTrusted(),
            input_monitoring: CGPreflightListenEventAccess(),
        }
    }
}

/// Shows the system prompt for `p` (macOS shows each prompt at most once per app).
pub fn request_permission(p: super::Perm) {
    match p {
        super::Perm::Accessibility => {
            let key = unsafe { CFString::wrap_under_get_rule(kAXTrustedCheckOptionPrompt) };
            let options = CFDictionary::from_CFType_pairs(&[(key, CFBoolean::true_value())]);
            unsafe { AXIsProcessTrustedWithOptions(options.as_concrete_TypeRef()) };
        }
        super::Perm::InputMonitoring => {
            unsafe { CGRequestListenEventAccess() };
        }
    }
}

/// Opens System Settings at the privacy pane for `p`.
pub fn open_permission_settings(p: super::Perm) {
    let pane = match p {
        super::Perm::Accessibility => "Privacy_Accessibility",
        super::Perm::InputMonitoring => "Privacy_ListenEvent",
    };
    let url = format!("x-apple.systempreferences:com.apple.preference.security?{pane}");
    if let Err(e) = std::process::Command::new("open").arg(&url).spawn() {
        log::warn!("cannot open System Settings: {e}");
    }
}

pub fn check_permissions() -> bool {
    let ok = unsafe { AXIsProcessTrusted() };
    if !ok {
        eprintln!(
            "\n[local-kvm] Accessibility permission is required.\n\
             Open: System Settings > Privacy & Security > Accessibility\n\
             and enable the terminal (or the local-kvm binary) you run this from.\n\
             Also enable it under \"Input Monitoring\". Then start local-kvm again.\n"
        );
    }
    ok
}

/// Process-wide setup, called once at startup by both roles.
pub fn init() {
    unsafe {
        // By default macOS ignores local mouse input for 0.25 s after a cursor warp, which
        // froze the cursor right after control came back to a Mac master.
        CGSetLocalEventsSuppressionInterval(0.0);
        // Files pulled back here are dragged with an injected press and this machine's own mouse,
        // which must not be held off while that button is down.
        CGSetLocalEventsFilterDuringSuppressionState(PERMIT_ALL, REMOTE_MOUSE_DRAG);
    }
}

/// No-op: the event tap's thread asks for user-interactive QoS itself (`run_hook`).
pub fn boost_thread_priority() {}

/// All active displays in global coordinates (main display at the origin).
pub fn screens() -> Vec<Rect> {
    let mut ids = [0u32; 16];
    let mut n = 0u32;
    let err = unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut n) };
    let ids: Vec<u32> = if err == 0 && n > 0 { ids[..n as usize].to_vec() } else { vec![unsafe { CGMainDisplayID() }] };
    ids.iter()
        .map(|&id| {
            let r = unsafe { CGDisplayBounds(id) };
            Rect {
                x: r.origin.x.round() as i32,
                y: r.origin.y.round() as i32,
                w: r.size.width.round() as i32,
                h: r.size.height.round() as i32,
            }
        })
        .collect()
}

pub fn cursor_pos() -> (i32, i32) {
    unsafe {
        let ev = CGEventCreate(null_mut());
        if ev.is_null() {
            return (0, 0);
        }
        let p = CGEventGetLocation(ev);
        CFRelease(ev);
        (p.x as i32, p.y as i32)
    }
}

pub fn set_cursor_pos(x: i32, y: i32) {
    unsafe {
        CGWarpMouseCursorPosition(CGPoint::new(x as f64, y as f64));
    }
}

#[derive(Clone, Copy)]
struct Anchor {
    x: f64,
    y: f64,
    /// By `lock_cursor`; `freeze_cursor` leaves the cursor visible.
    hidden: bool,
}

/// Where the cursor is pinned (None = it is not).
static ANCHOR: Mutex<Option<Anchor>> = Mutex::new(None);

/// Freezes and hides the cursor while input is forwarded. Detaching the mouse from the
/// cursor alone is not reliable (macOS re-attaches it at times), so the tap also warps
/// the cursor back to the anchor on every move (`repin`).
pub fn lock_cursor() {
    let (x, y) = cursor_pos();
    let mut a = ANCHOR.lock().unwrap();
    let was_hidden = a.is_some_and(|a| a.hidden);
    *a = Some(Anchor { x: x as f64, y: y as f64, hidden: true });
    unsafe {
        CGAssociateMouseAndMouseCursorPosition(0);
        if !was_hidden {
            // Hiding the cursor normally only works for the frontmost app; this connection
            // property (used by Synergy/Barrier too) lifts that restriction.
            let conn = _CGSDefaultConnection();
            let key = CFString::from_static_string("SetsCursorInBackground");
            CGSSetConnectionProperty(
                conn,
                conn,
                key.as_concrete_TypeRef() as CFRef,
                CFBoolean::true_value().as_concrete_TypeRef() as CFRef,
            );
            CGDisplayHideCursor(0);
        }
    }
}

pub fn unlock_cursor() {
    let was_hidden = ANCHOR.lock().unwrap().take().is_some_and(|a| a.hidden);
    unsafe {
        CGAssociateMouseAndMouseCursorPosition(1);
        if was_hidden {
            CGDisplayShowCursor(0);
        }
    }
}

/// Pins the cursor at (x, y), still visible, while a drop waits for its files. The caller says
/// where: a move just injected may not show in `cursor_pos` yet. Does nothing while it is locked.
pub fn freeze_cursor(x: i32, y: i32) {
    let mut a = ANCHOR.lock().unwrap();
    if a.is_none() {
        *a = Some(Anchor { x: x as f64, y: y as f64, hidden: false });
        unsafe { CGAssociateMouseAndMouseCursorPosition(0) };
    }
}

/// To be called before the frozen cursor is moved to (x, y). It has to be free for that, and how
/// far the mouse moves does not depend on where it is.
pub fn refreeze_cursor(_x: i32, _y: i32) {
    thaw_cursor();
}

/// Undoes `freeze_cursor`, and only that: a lock that came since stays.
pub fn thaw_cursor() {
    let mut a = ANCHOR.lock().unwrap();
    if a.is_some_and(|a| !a.hidden) {
        *a = None;
        unsafe { CGAssociateMouseAndMouseCursorPosition(1) };
    }
}

/// Called by the tap for local mouse moves: keeps a pinned cursor at its anchor.
fn repin(p: CGPoint) {
    if let Some(a) = *ANCHOR.lock().unwrap() {
        if (p.x - a.x).abs() >= 0.5 || (p.y - a.y).abs() >= 0.5 {
            unsafe {
                CGWarpMouseCursorPosition(CGPoint::new(a.x, a.y));
                CGAssociateMouseAndMouseCursorPosition(0);
            }
        }
    }
}

// ---------------------------------------------------------------- hook

static HANDLER: OnceLock<Arc<dyn HookHandler>> = OnceLock::new();
static TAP: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
/// Last accepted Caps Lock press: (alpha-shift flag, ms since `CAPS_EPOCH`).
static CAPS_LAST: Mutex<Option<(bool, u64)>> = Mutex::new(None);
static CAPS_EPOCH: OnceLock<Instant> = OnceLock::new();
const FLAG_ALPHA_SHIFT: u64 = 0x0001_0000;

fn mod_flag_for_keycode(code: u16) -> u64 {
    match code {
        0x38 | 0x3C => FLAG_SHIFT,
        0x3B | 0x3E => FLAG_CONTROL,
        0x3A | 0x3D => FLAG_ALT,
        0x37 | 0x36 => FLAG_COMMAND,
        _ => 0,
    }
}

fn button_from_number(n: i64) -> Button {
    match n {
        0 => Button::Left,
        1 => Button::Right,
        2 => Button::Middle,
        3 => Button::X1,
        _ => Button::X2,
    }
}

extern "C" fn tap_callback(_proxy: CFRef, kind: u32, ev: CFRef, _user: *mut c_void) -> CFRef {
    if kind == TAP_DISABLED_BY_TIMEOUT || kind == TAP_DISABLED_BY_USER {
        let tap = TAP.load(Ordering::SeqCst);
        if !tap.is_null() {
            unsafe { CGEventTapEnable(tap, true) };
        }
        return ev;
    }
    let Some(handler) = HANDLER.get() else { return ev };
    // Our own injected events (client side) must not be mistaken for local input.
    if unsafe { CGEventGetIntegerValueField(ev, F_SOURCE_USER_DATA) } == INJECTED_MARK {
        return ev;
    }
    let is_key = matches!(kind, KEY_DOWN | KEY_UP | FLAGS_CHANGED);

    // Caps Lock is forwarded as a full press: DOWN followed by UP. Depending on the macOS
    // setting it reports one FLAGS_CHANGED per press, or a press event and a release event
    // (when it switches the input source); the release must not become a second press.
    if kind == FLAGS_CHANGED && unsafe { CGEventGetIntegerValueField(ev, F_KEYCODE) } == KEYCODE_CAPS_LOCK as i64 {
        let alpha = unsafe { CGEventGetFlags(ev) } & FLAG_ALPHA_SHIFT != 0;
        let now = CAPS_EPOCH.get_or_init(Instant::now).elapsed().as_millis() as u64;
        let fresh = {
            let mut last = CAPS_LAST.lock().unwrap();
            let fresh = caps_is_new_press(*last, alpha, now);
            if fresh {
                *last = Some((alpha, now));
            }
            fresh
        };
        if !fresh {
            return if handler.capturing() { null_mut() } else { ev };
        }
        let vk = mac_to_vk(KEYCODE_CAPS_LOCK).unwrap_or(0x14);
        let a = handler.on_event(&RawEvent::Key { vk, down: true });
        let b = handler.on_event(&RawEvent::Key { vk, down: false });
        return if a || b || handler.capturing() { null_mut() } else { ev };
    }

    let raw = unsafe {
        match kind {
            MOUSE_MOVED | LEFT_DRAGGED | RIGHT_DRAGGED | OTHER_DRAGGED => {
                let p = CGEventGetLocation(ev);
                Some(RawEvent::Move {
                    x: p.x as i32,
                    y: p.y as i32,
                    dx: CGEventGetIntegerValueField(ev, F_DELTA_X) as i32,
                    dy: CGEventGetIntegerValueField(ev, F_DELTA_Y) as i32,
                })
            }
            LEFT_DOWN => Some(RawEvent::Button { button: Button::Left, down: true }),
            LEFT_UP => Some(RawEvent::Button { button: Button::Left, down: false }),
            RIGHT_DOWN => Some(RawEvent::Button { button: Button::Right, down: true }),
            RIGHT_UP => Some(RawEvent::Button { button: Button::Right, down: false }),
            OTHER_DOWN | OTHER_UP => {
                let n = CGEventGetIntegerValueField(ev, F_BUTTON_NUMBER);
                Some(RawEvent::Button { button: button_from_number(n), down: kind == OTHER_DOWN })
            }
            SCROLL_WHEEL => {
                // Wheel mice report whole lines; trackpads report smooth pixel deltas (their
                // coarse line field jumps between 0 and 1, so it must not be used for them).
                let continuous = CGEventGetIntegerValueField(ev, F_SCROLL_CONTINUOUS) != 0;
                let line = |f: u32, px: u32| {
                    let lines = CGEventGetIntegerValueField(ev, f) as i32;
                    if continuous || lines == 0 {
                        CGEventGetIntegerValueField(ev, px) as i32 * SCROLL_DIVISOR
                    } else {
                        lines * 120
                    }
                };
                let sy = line(F_SCROLL_AXIS1, F_SCROLL_PIXEL1);
                let sx = line(F_SCROLL_AXIS2, F_SCROLL_PIXEL2);
                Some(RawEvent::Scroll { sx, sy })
            }
            KEY_DOWN | KEY_UP => {
                let code = CGEventGetIntegerValueField(ev, F_KEYCODE) as u16;
                mac_to_vk(code).map(|vk| RawEvent::Key { vk, down: kind == KEY_DOWN })
            }
            FLAGS_CHANGED => {
                let code = CGEventGetIntegerValueField(ev, F_KEYCODE) as u16;
                let bit = mod_flag_for_keycode(code);
                match (bit, mac_to_vk(code)) {
                    (0, _) | (_, None) => None,
                    (bit, Some(vk)) => Some(RawEvent::Key { vk, down: CGEventGetFlags(ev) & bit != 0 }),
                }
            }
            _ => None,
        }
    };

    let swallow = match raw {
        Some(raw) => handler.on_event(&raw),
        None => false,
    };
    if matches!(raw, Some(RawEvent::Move { .. })) {
        repin(unsafe { CGEventGetLocation(ev) });
    }
    match raw {
        Some(_) if swallow => null_mut(), // returning NULL drops the event
        // A key we cannot translate (fn, keypad Enter, JIS/ISO keys...) must not leak locally
        // while input goes to the other machine.
        None if is_key && handler.capturing() => null_mut(),
        _ => ev,
    }
}

/// Installs the event tap on its own thread and runs the application on this one, which must be
/// the main thread (blocks).
pub fn run_hook(handler: Arc<dyn HookHandler>) -> Result<()> {
    let Some(mtm) = MainThreadMarker::new() else { bail!("the hook must be started on the main thread") };
    let _ = HANDLER.set(handler);
    let (tx, installed) = mpsc::channel();
    thread::Builder::new().name("event-tap".into()).spawn(move || {
        unsafe { pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0) };
        let result = install_tap();
        let ok = result.is_ok();
        let _ = tx.send(result);
        if ok {
            CFRunLoop::run_current();
            // Only when the system took the tap away: there is no input to share without it.
            log::error!("the event tap is gone");
            crate::status::shutdown(1);
        }
    })?;
    installed.recv().context("the event tap thread ended")??;
    run_app(mtm);
    Ok(())
}

/// Installs the event tap on the current thread's run loop.
fn install_tap() -> Result<()> {
    let mask = [
        LEFT_DOWN,
        LEFT_UP,
        RIGHT_DOWN,
        RIGHT_UP,
        MOUSE_MOVED,
        LEFT_DRAGGED,
        RIGHT_DRAGGED,
        KEY_DOWN,
        KEY_UP,
        FLAGS_CHANGED,
        SCROLL_WHEEL,
        OTHER_DOWN,
        OTHER_UP,
        OTHER_DRAGGED,
    ]
    .iter()
    .fold(0u64, |m, t| m | (1u64 << t));

    unsafe {
        // Active tap: listen-only taps did not receive events on recent macOS.
        let tap = CGEventTapCreate(SESSION_TAP, HEAD_INSERT, TAP_DEFAULT, mask, tap_callback, null_mut());
        if tap.is_null() {
            bail!("CGEventTapCreate failed: grant Accessibility and Input Monitoring permission to this program");
        }
        TAP.store(tap, Ordering::SeqCst);
        let source = CFMachPortCreateRunLoopSource(std::ptr::null(), tap, 0);
        if source.is_null() {
            bail!("CFMachPortCreateRunLoopSource failed");
        }
        let rl = CFRunLoop::get_current();
        CFRunLoopAddSource(rl.as_concrete_TypeRef() as *const c_void, source, kCFRunLoopCommonModes as *const c_void);
        CGEventTapEnable(tap, true);
    }
    Ok(())
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and this type has no `Drop`.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    struct AppDelegate;

    unsafe impl NSObjectProtocol for AppDelegate {}

    unsafe impl NSApplicationDelegate for AppDelegate {
        /// Logging out asks an application to quit instead of sending SIGTERM, and AppKit would
        /// then just exit: keys could stay held on the other machine.
        #[unsafe(method(applicationShouldTerminate:))]
        fn should_terminate(&self, _app: &NSApplication) -> NSApplicationTerminateReply {
            crate::status::shutdown(0)
        }
    }
);

/// Runs the main thread's event loop as an application without a Dock icon or menu bar.
fn run_app(mtm: MainThreadMarker) {
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    let delegate: Retained<AppDelegate> = unsafe { msg_send![AppDelegate::alloc(mtm), init] };
    app.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    // An application without a visible window is put to App Nap, which would delay input.
    let _awake = NSProcessInfo::processInfo().beginActivityWithOptions_reason(
        NSActivityOptions::UserInitiatedAllowingIdleSystemSleep | NSActivityOptions::LatencyCritical,
        ns_string!("sharing the mouse and keyboard"),
    );
    app.run();
}

// ---------------------------------------------------------------- injection

/// Stamps `ev` as ours (see `INJECTED_MARK`), posts it at the HID level and releases it.
unsafe fn post(ev: CFRef, flags: u64) {
    CGEventSetFlags(ev, flags);
    CGEventSetIntegerValueField(ev, F_SOURCE_USER_DATA, INJECTED_MARK);
    CGEventPost(HID_TAP, ev);
    CFRelease(ev);
}

struct InjState {
    flags: u64,
    held: u8, // bit0 left, bit1 right, bit2 other
    last_click: Option<(Instant, Button, i32, i32)>,
    click_count: i64,
    /// Scroll left over from integer division, so slow scrolling is not lost.
    scroll_rem: (i32, i32),
    /// Where our last injected move put the cursor. Clicks are posted there instead of
    /// asking the OS (CGEventCreate) on every button event.
    pos: Option<(i32, i32)>,
}

pub struct Injector {
    state: Mutex<InjState>,
}

// CGEvent references are only used inside a call; the state is guarded by a mutex.
unsafe impl Send for Injector {}
unsafe impl Sync for Injector {}

impl Injector {
    pub fn new() -> Self {
        init();
        Injector {
            state: Mutex::new(InjState {
                flags: 0,
                held: 0,
                last_click: None,
                click_count: 0,
                scroll_rem: (0, 0),
                pos: None,
            }),
        }
    }

    pub fn move_to(&self, x: i32, y: i32, dx: i32, dy: i32) {
        let mut st = self.state.lock().unwrap();
        st.pos = Some((x, y));
        let kind = if st.held & 1 != 0 {
            LEFT_DRAGGED
        } else if st.held & 2 != 0 {
            RIGHT_DRAGGED
        } else if st.held & 4 != 0 {
            OTHER_DRAGGED
        } else {
            MOUSE_MOVED
        };
        unsafe {
            let ev = CGEventCreateMouseEvent(null_mut(), kind, CGPoint::new(x as f64, y as f64), 0);
            if ev.is_null() {
                return;
            }
            CGEventSetIntegerValueField(ev, F_DELTA_X, dx as i64);
            CGEventSetIntegerValueField(ev, F_DELTA_Y, dy as i64);
            post(ev, st.flags);
        }
    }

    pub fn button(&self, button: Button, down: bool) {
        let mut st = self.state.lock().unwrap();
        let (px, py) = st.pos.unwrap_or_else(cursor_pos);

        let (down_t, up_t, number, bit) = match button {
            Button::Left => (LEFT_DOWN, LEFT_UP, 0u32, 1u8),
            Button::Right => (RIGHT_DOWN, RIGHT_UP, 1, 2),
            Button::Middle => (OTHER_DOWN, OTHER_UP, 2, 4),
            Button::X1 => (OTHER_DOWN, OTHER_UP, 3, 4),
            Button::X2 => (OTHER_DOWN, OTHER_UP, 4, 4),
        };

        if down {
            // Double/triple click detection: same button, close in time and space.
            let now = Instant::now();
            st.click_count = match st.last_click {
                Some((t, b, x, y))
                    if b == button
                        && now.duration_since(t) < Duration::from_millis(500)
                        && (x - px).abs() <= 4
                        && (y - py).abs() <= 4 =>
                {
                    st.click_count + 1
                }
                _ => 1,
            };
            st.last_click = Some((now, button, px, py));
            st.held |= bit;
        } else {
            st.held &= !bit;
        }

        unsafe {
            let kind = if down { down_t } else { up_t };
            let ev = CGEventCreateMouseEvent(null_mut(), kind, CGPoint::new(px as f64, py as f64), number);
            if ev.is_null() {
                return;
            }
            CGEventSetIntegerValueField(ev, F_CLICK_STATE, st.click_count);
            CGEventSetIntegerValueField(ev, F_BUTTON_NUMBER, number as i64);
            post(ev, st.flags);
        }
    }

    pub fn scroll(&self, sx: i32, sy: i32) {
        let mut st = self.state.lock().unwrap();
        let (tx, ty) = (sx + st.scroll_rem.0, sy + st.scroll_rem.1);
        let (px, py) = (tx / SCROLL_DIVISOR, ty / SCROLL_DIVISOR);
        st.scroll_rem = (tx - px * SCROLL_DIVISOR, ty - py * SCROLL_DIVISOR);
        if px == 0 && py == 0 {
            return;
        }
        unsafe {
            let ev = CGEventCreateScrollWheelEvent2(null_mut(), SCROLL_UNIT_PIXEL, 2, py, px, 0);
            if ev.is_null() {
                return;
            }
            post(ev, st.flags);
        }
    }

    pub fn keys(&self, keys: &[(u16, bool)]) {
        for &(vk, down) in keys {
            self.key(vk, down);
        }
    }

    pub fn key(&self, vk: u16, down: bool) {
        let Some(code) = vk_to_mac(vk) else {
            log::debug!("no macOS keycode for VK {vk:#x}");
            return;
        };
        let mut st = self.state.lock().unwrap();
        let modifier = mod_flag_for_keycode(code);
        if modifier != 0 {
            if down {
                st.flags |= modifier;
            } else {
                st.flags &= !modifier;
            }
        }
        unsafe {
            let ev = CGEventCreateKeyboardEvent(null_mut(), code, down);
            if ev.is_null() {
                return;
            }
            if modifier != 0 {
                CGEventSetType(ev, FLAGS_CHANGED);
            }
            post(ev, st.flags);
        }
    }
}

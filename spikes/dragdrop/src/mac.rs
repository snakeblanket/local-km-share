use core_foundation::base::TCFType;
use core_foundation::runloop::{kCFRunLoopCommonModes, CFRunLoop};
use core_graphics::event::{CGEvent, CGEventTapLocation, CGEventType, CGMouseButton, EventField};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use core_graphics::geometry::CGPoint;
use objc2::rc::Retained;
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2::{define_class, msg_send, AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSColor, NSDragOperation, NSDraggingContext,
    NSDraggingItem, NSDraggingSession, NSDraggingSource, NSEvent, NSPanel, NSPasteboard, NSPasteboardNameDrag,
    NSPasteboardTypeFileURL, NSPasteboardWriting, NSScreen, NSView, NSWindowStyleMask, NSWorkspace,
};
use objc2_foundation::{NSArray, NSPoint, NSRect, NSSize, NSString, NSURL};
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

type CFRef = *const c_void;

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> bool;
    fn CGEventSourceButtonState(state: i32, button: u32) -> bool;
    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events: u64,
        callback: extern "C" fn(CFRef, u32, CFRef, *mut c_void) -> CFRef,
        user: *mut c_void,
    ) -> CFRef;
    fn CGEventSetType(event: CFRef, kind: u32);
    fn CGEventGetIntegerValueField(event: CFRef, field: u32) -> i64;
    fn CGEventTapEnable(tap: CFRef, enable: bool);
    fn CGAssociateMouseAndMouseCursorPosition(connected: u32) -> i32;
    fn CGWarpMouseCursorPosition(at: CGPoint) -> i32;
}

/// Marks what this tool posts, so its own tap lets it through.
const MARK: i64 = 0x4452_4147;
const LEFT_DOWN: u32 = 1;
const LEFT_UP: u32 = 2;
const MOVED: u32 = 5;
const DRAGGED: u32 = 6;

static DELAY: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static RELEASING: AtomicBool = AtomicBool::new(false);
static TAP: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static PATHS: std::sync::OnceLock<(PathBuf, PathBuf)> = std::sync::OnceLock::new();

// ------------------------------------------------------------------ read

fn dragged_files(board: &NSPasteboard) -> Vec<String> {
    let Some(items) = board.pasteboardItems() else { return Vec::new() };
    items
        .iter()
        .filter_map(|item| item.stringForType(unsafe { NSPasteboardTypeFileURL }))
        .filter_map(|s| NSURL::URLWithString(&s))
        .filter_map(|url| url.path())
        .map(|p| p.to_string())
        .collect()
}

pub fn read() {
    let board = NSPasteboard::pasteboardWithName(unsafe { NSPasteboardNameDrag });
    let mut before = board.changeCount();
    let mut reported = false;
    println!("다른 앱(Finder 등)에서 파일이나 폴더를 끌어 보세요. 끝내려면 Ctrl+C.");
    loop {
        objc2::rc::autoreleasepool(|_| {
            if !unsafe { CGEventSourceButtonState(0, 0) } {
                before = board.changeCount();
                reported = false;
            } else if !reported && board.changeCount() != before {
                let started = Instant::now();
                let mut files = dragged_files(&board);
                while files.is_empty() && started.elapsed() < Duration::from_millis(500) {
                    thread::sleep(Duration::from_millis(20));
                    files = dragged_files(&board);
                }
                if files.is_empty() {
                    let types: Vec<String> =
                        board.types().map(|t| t.iter().map(|s| s.to_string()).collect()).unwrap_or_default();
                    println!("DRAG (파일 아님) types: {}", types.join(", "));
                } else {
                    println!("FILES: {}", files.join(", "));
                }
                reported = true;
            }
        });
        thread::sleep(Duration::from_millis(20));
    }
}

// ------------------------------------------------------------------ drag

fn cursor() -> CGPoint {
    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState).expect("event source");
    CGEvent::new(source).expect("event").location()
}

fn post_left(kind: CGEventType, at: CGPoint) {
    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState).expect("event source");
    let event = CGEvent::new_mouse_event(source, kind, at, CGMouseButton::Left).expect("mouse event");
    event.set_integer_value_field(EventField::EVENT_SOURCE_USER_DATA, MARK);
    event.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, 1);
    event.post(CGEventTapLocation::HID);
}

/// Lifts the injected button and gives the mouse back to the cursor.
pub fn lift() {
    let at = cursor();
    post_left(CGEventType::LeftMouseUp, at);
    unsafe { CGAssociateMouseAndMouseCursorPosition(1) };
}

/// The click that stands for the other computer's button release.
fn request_release() {
    if RELEASING.swap(true, Ordering::SeqCst) {
        return;
    }
    let at = cursor();
    let started = Instant::now();
    // Swallowing moves in the tap does not hold the cursor by itself.
    unsafe {
        CGAssociateMouseAndMouseCursorPosition(0);
        CGWarpMouseCursorPosition(at);
    }
    println!("RELEASE REQUESTED");
    thread::spawn(move || {
        thread::sleep(Duration::from_secs(DELAY.load(Ordering::SeqCst)));
        let (file, folder) = PATHS.get().expect("paths");
        match crate::create_files(file, folder) {
            Ok(()) => println!("FILES CREATED ({}ms)", started.elapsed().as_millis()),
            Err(e) => println!("cannot create the files: {e}"),
        }
        if std::env::args().any(|a| a == "--jiggle") {
            // Let the target look at the files again now that they exist.
            unsafe { CGAssociateMouseAndMouseCursorPosition(1) };
            for dx in [4.0, 0.0] {
                post_left(CGEventType::LeftMouseDragged, CGPoint::new(at.x + dx, at.y));
                thread::sleep(Duration::from_millis(300));
            }
        }
        unsafe { CGWarpMouseCursorPosition(at) };
        post_left(CGEventType::LeftMouseUp, at);
        unsafe { CGAssociateMouseAndMouseCursorPosition(1) };
        println!("UP");
    });
}

extern "C" fn tap(_proxy: CFRef, kind: u32, event: CFRef, _user: *mut c_void) -> CFRef {
    // Disabled by timeout or by user input: turn it on again.
    if kind == 0xFFFF_FFFE || kind == 0xFFFF_FFFF {
        unsafe { CGEventTapEnable(TAP.load(Ordering::SeqCst) as CFRef, true) };
        return event;
    }
    // Field 42: kCGEventSourceUserData.
    if event.is_null() || unsafe { CGEventGetIntegerValueField(event, 42) } == MARK {
        return event;
    }
    match kind {
        // Swallowing moves after the release request keeps the cursor where it was let go.
        MOVED | DRAGGED if RELEASING.load(Ordering::SeqCst) => std::ptr::null(),
        MOVED => {
            unsafe { CGEventSetType(event, DRAGGED) };
            event
        }
        LEFT_DOWN => {
            request_release();
            std::ptr::null()
        }
        LEFT_UP => std::ptr::null(),
        _ => event,
    }
}

/// The tap has its own thread, so a busy drag cannot stall it.
fn install_tap() {
    let (ready, wait) = std::sync::mpsc::channel();
    thread::spawn(move || {
        add_tap();
        ready.send(()).expect("ready");
        CFRunLoop::run_current();
    });
    wait.recv().expect("event tap");
}

fn add_tap() {
    let mask = (1u64 << LEFT_DOWN) | (1 << LEFT_UP) | (1 << MOVED) | (1 << DRAGGED);
    let port = unsafe { CGEventTapCreate(1, 0, 0, mask, tap, std::ptr::null_mut()) };
    assert!(!port.is_null(), "cannot create the event tap");
    TAP.store(port as usize, Ordering::SeqCst);
    let port = unsafe { core_foundation::mach_port::CFMachPort::wrap_under_create_rule(port as _) };
    let source = port.create_runloop_source(0).expect("run loop source");
    CFRunLoop::get_current().add_source(&source, unsafe { kCFRunLoopCommonModes });
    std::mem::forget((port, source));
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[ivars = ()]
    struct SourceView;

    unsafe impl NSObjectProtocol for SourceView {}

    unsafe impl NSDraggingSource for SourceView {
        #[unsafe(method(draggingSession:sourceOperationMaskForDraggingContext:))]
        fn operations(&self, _session: &NSDraggingSession, _context: NSDraggingContext) -> NSDragOperation {
            NSDragOperation::Copy
        }

        #[unsafe(method(draggingSession:endedAtPoint:operation:))]
        fn ended(&self, _session: &NSDraggingSession, at: NSPoint, operation: NSDragOperation) {
            println!("ENDED op={} (0=거절/취소, 1=복사) at=({:.0}, {:.0} 아래에서)", operation.0, at.x, at.y);
            // Esc ends the drag with the button still down, and the exit below beats
            // any release still waiting.
            lift();
            thread::spawn(|| {
                thread::sleep(Duration::from_secs(2));
                std::process::exit(0);
            });
        }
    }

    impl SourceView {
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            println!("DOWN");
            let (file, folder) = PATHS.get().expect("paths");
            let items: Vec<Retained<NSDraggingItem>> = [(file, false), (folder, true)]
                .iter()
                .enumerate()
                .map(|(i, (path, is_dir))| {
                    let path = NSString::from_str(&path.to_string_lossy());
                    let url = NSURL::fileURLWithPath_isDirectory(&path, *is_dir);
                    let writer: &ProtocolObject<dyn NSPasteboardWriting> = ProtocolObject::from_ref(&*url);
                    let item = NSDraggingItem::initWithPasteboardWriter(NSDraggingItem::alloc(), writer);
                    let icon = NSWorkspace::sharedWorkspace().iconForFile(&NSString::from_str(if *is_dir {
                        "/tmp"
                    } else {
                        "/etc/hosts"
                    }));
                    let frame = NSRect::new(NSPoint::new(i as f64 * 12.0, i as f64 * -12.0), NSSize::new(32.0, 32.0));
                    unsafe { item.setDraggingFrame_contents(frame, Some(&icon)) };
                    item
                })
                .collect();
            let items = NSArray::from_retained_slice(&items);
            let source: &ProtocolObject<dyn NSDraggingSource> = ProtocolObject::from_ref(self);
            self.beginDraggingSessionWithItems_event_source(&items, event, source);
            println!("DRAG STARTED");
        }
    }
);

pub fn drag(delay: u64) {
    if !unsafe { AXIsProcessTrusted() } {
        eprintln!("이 터미널에 손쉬운 사용 권한이 필요합니다 (시스템 설정 > 개인정보 보호 및 보안 > 손쉬운 사용).");
        return;
    }
    DELAY.store(delay, Ordering::SeqCst);
    let paths = crate::prepared_paths();
    println!("끌 항목: {} , {}", paths.0.display(), paths.1.display());
    PATHS.set(paths).expect("once");

    let mtm = MainThreadMarker::new().expect("main thread");
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

    println!("3초 안에 커서를 빈 곳에 두세요. 그다음에는 마우스를 움직여 대상 위에서 한 번 클릭하면 놓습니다. Esc는 취소.");
    thread::sleep(Duration::from_secs(3));

    // AppKit counts y from the bottom of the first screen, CGEvent from its top.
    let at = cursor();
    let top = NSScreen::screens(mtm).objectAtIndex(0).frame().size.height;
    let frame = NSRect::new(NSPoint::new(at.x - 20.0, top - at.y - 20.0), NSSize::new(40.0, 40.0));
    let style = NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel;
    let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
        NSPanel::alloc(mtm),
        frame,
        style,
        NSBackingStoreType::Buffered,
        false,
    );
    panel.setLevel(25);
    panel.setOpaque(false);
    panel.setBackgroundColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(0.2, 0.5, 1.0, 0.3)));
    let view: Retained<SourceView> = {
        let this = SourceView::alloc(mtm).set_ivars(());
        unsafe { msg_send![super(this), initWithFrame: NSRect::new(NSPoint::new(0.0, 0.0), frame.size)] }
    };
    panel.setContentView(Some(&view));
    panel.orderFrontRegardless();

    install_tap();
    // For a run driven by a screen control tool, which may not click on the drag image.
    let args: Vec<String> = std::env::args().collect();
    if let Some(secs) = args.iter().position(|a| a == "--auto").and_then(|i| args.get(i + 1)?.parse::<u64>().ok()) {
        thread::spawn(move || {
            thread::sleep(Duration::from_secs(secs));
            request_release();
        });
    }
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(300));
        post_left(CGEventType::LeftMouseDown, at);
    });
    // Whatever happens, the button does not stay down.
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(180));
        println!("180초 경과: 이번 실행은 무효입니다. 버튼을 놓고 끝냅니다.");
        lift();
        thread::sleep(Duration::from_millis(500));
        std::process::exit(1);
    });
    let _ = view.ivars();
    app.run();
}

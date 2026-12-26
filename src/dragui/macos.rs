//! The macOS side of dragging files, on AppKit.
//!
//! AppKit is used only on the main thread, which `platform::run_hook` gives to an
//! `NSApplication`: what `MacUi` is asked goes there through the main dispatch queue. The drag
//! pasteboard is read on a queue of its own, as `probe` must be answered while the main thread
//! is busy.

use super::{DragUi, UiEvent};
use crate::platform;
use dispatch2::{DispatchQoS, DispatchQueue, DispatchRetained, DispatchTime, GlobalQueueIdentifier};
use log::warn;
use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2::{define_class, msg_send, AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSBackingStoreType, NSColor, NSDragOperation, NSDraggingContext, NSDraggingItem, NSDraggingSession,
    NSDraggingSource, NSEvent, NSImage, NSPanel, NSPasteboard, NSPasteboardNameDrag, NSPasteboardTypeFileURL,
    NSPasteboardWriting, NSScreen, NSView, NSWindow, NSWindowAnimationBehavior, NSWindowCollectionBehavior,
    NSWindowStyleMask, NSWorkspace,
};
use objc2_foundation::{NSArray, NSPoint, NSRect, NSSize, NSString, NSURL};
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// `DragUi::probe` promises an answer within this.
const PROBE_WAIT: Duration = Duration::from_millis(150);
/// The window's width and height.
const SIZE: f64 = 40.0;
/// Above the Dock and the menu bar (`NSStatusWindowLevel`).
const LEVEL: isize = 25;
/// How often to look whether a new window is under the cursor, and for how long.
const READY_POLL: Duration = Duration::from_millis(10);
const READY_WAIT: Duration = Duration::from_millis(1500);
/// How many items get an icon: looking up thousands would delay the drag.
const ICONS: usize = 8;

type Reply = Box<dyn FnOnce(Option<Vec<PathBuf>>) + Send>;

/// Which windows may still do something. They are numbered from 1.
#[derive(Default)]
struct Turns {
    shown: AtomicU64,
    /// This window and all before it are cancelled.
    cancelled: AtomicU64,
}

impl Turns {
    fn show(&self) -> u64 {
        self.shown.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Returns the window cancelled.
    fn cancel(&self) -> u64 {
        let turn = self.shown.load(Ordering::SeqCst);
        self.cancelled.fetch_max(turn, Ordering::SeqCst);
        turn
    }

    /// A drag begun from this window may go on, also when a newer window has replaced it.
    fn may_drop(&self, turn: u64) -> bool {
        turn > self.cancelled.load(Ordering::SeqCst)
    }

    /// This window may be shown and start its drag.
    fn may_start(&self, turn: u64) -> bool {
        self.may_drop(turn) && turn == self.shown.load(Ordering::SeqCst)
    }
}

/// Needs `platform::run_hook` to run in this process: until then nothing is shown.
pub struct MacUi {
    turns: Arc<Turns>,
    /// Serial, so a probe sees the `arm` before it.
    board: DispatchRetained<DispatchQueue>,
    /// The drag pasteboard's change count when the button went down.
    armed: Arc<Mutex<Option<isize>>>,
}

impl MacUi {
    pub fn new() -> MacUi {
        MacUi { turns: Arc::default(), board: DispatchQueue::new("local-kvm.drag-board", None), armed: Arc::default() }
    }
}

impl DragUi for MacUi {
    fn arm(&self) {
        let armed = self.armed.clone();
        self.board.exec_async(move || {
            autoreleasepool(|_| {
                let count = drag_board().changeCount();
                *armed.lock().unwrap() = Some(count);
            })
        });
    }

    fn probe(&self, reply: Reply) {
        let armed = self.armed.clone();
        let find = move || {
            let armed = *armed.lock().unwrap();
            autoreleasepool(|_| dragged_since(&drag_board(), armed))
        };
        answer_within(&self.board, PROBE_WAIT, find, reply);
    }

    fn show(&self, items: Vec<(PathBuf, bool)>, events: Sender<UiEvent>) {
        let turn = self.turns.show();
        let turns = self.turns.clone();
        on_main(move |mtm| {
            if turns.may_start(turn) {
                open(mtm, Source { items, events, turn, turns, dragging: Cell::new(false) });
            }
        });
    }

    fn cancel(&self) {
        let turn = self.turns.cancel();
        on_main(move |_| {
            retire();
            // Nothing can end an OS drag from here; the engine injects Esc for that. Should the
            // drag have missed it, there is nothing left in it to drop.
            if WINDOWS.with_borrow(|windows| windows.iter().any(|w| w.turn() == turn)) {
                drag_board().clearContents();
            }
        });
    }
}

/// Runs `work` on the main thread, later.
fn on_main(work: impl FnOnce(MainThreadMarker) + Send + 'static) {
    DispatchQueue::main().exec_async(move || work(MainThreadMarker::new().expect("the main queue's thread")));
}

// ---------------------------------------------------------------- what is dragged here

fn drag_board() -> Retained<NSPasteboard> {
    NSPasteboard::pasteboardWithName(unsafe { NSPasteboardNameDrag })
}

/// The files on `board`, if it changed since its change count was `armed`: what is there
/// otherwise is left from an earlier drag.
fn dragged_since(board: &NSPasteboard, armed: Option<isize>) -> Option<Vec<PathBuf>> {
    if board.changeCount() == armed? {
        return None;
    }
    let paths: Vec<PathBuf> = board
        .pasteboardItems()?
        .iter()
        .filter_map(|item| item.stringForType(unsafe { NSPasteboardTypeFileURL }))
        .filter_map(|url| NSURL::URLWithString(&url))
        // Finder may name a file by its number (file:///.file/id=...).
        .filter_map(|url| url.filePathURL()?.path())
        .map(|path| PathBuf::from(path.to_string()))
        .collect();
    (!paths.is_empty()).then_some(paths)
}

/// Replies with what `find` returns on `queue`, or with `None` after `wait`: the application
/// dragged from provides the pasteboard's contents, and may hang.
fn answer_within(
    queue: &DispatchQueue,
    wait: Duration,
    find: impl FnOnce() -> Option<Vec<PathBuf>> + Send + 'static,
    reply: Reply,
) {
    let reply = Arc::new(Mutex::new(Some(reply)));
    let late = reply.clone();
    let answer = |reply: &Mutex<Option<Reply>>, found| {
        let reply = reply.lock().unwrap().take();
        if let Some(reply) = reply {
            reply(found);
        }
    };
    queue.exec_async(move || answer(&reply, find()));
    let timer = DispatchQueue::global_queue(GlobalQueueIdentifier::QualityOfService(DispatchQoS::UserInitiated));
    let _ = timer.after(from_now(wait), move || answer(&late, None));
}

fn from_now(wait: Duration) -> DispatchTime {
    DispatchTime::try_from(wait).unwrap_or(DispatchTime::NOW)
}

// ---------------------------------------------------------------- the window

thread_local! {
    /// The window shown, and those whose drag is not over (main thread only).
    static WINDOWS: RefCell<Vec<Window>> = const { RefCell::new(Vec::new()) };
}

struct Window {
    panel: Retained<NSPanel>,
    view: Retained<SourceView>,
}

impl Window {
    fn turn(&self) -> u64 {
        self.view.ivars().turn
    }
}

struct Source {
    items: Vec<(PathBuf, bool)>,
    events: Sender<UiEvent>,
    turn: u64,
    turns: Arc<Turns>,
    dragging: Cell<bool>,
}

/// Takes all windows off the screen. Those with a drag are kept for it until it ends.
fn retire() {
    let mut windows = WINDOWS.take();
    windows.retain(|w| {
        w.panel.orderOut(None);
        w.view.ivars().dragging.get()
    });
    WINDOWS.with_borrow_mut(|w| w.append(&mut windows));
}

fn open(mtm: MainThreadMarker, source: Source) {
    retire();
    let turn = source.turn;
    let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(SIZE, SIZE));
    let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
        NSPanel::alloc(mtm),
        frame,
        NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel,
        NSBackingStoreType::Buffered,
        false,
    );
    // SAFETY: we hold the panel, so it must not release itself.
    unsafe { panel.setReleasedWhenClosed(false) };
    panel.setLevel(LEVEL);
    panel.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::FullScreenAuxiliary
            | NSWindowCollectionBehavior::Stationary
            | NSWindowCollectionBehavior::IgnoresCycle,
    );
    panel.setAnimationBehavior(NSWindowAnimationBehavior::None);
    panel.setHidesOnDeactivate(false);
    panel.setHasShadow(false);
    panel.setOpaque(false);
    panel.setBackgroundColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(0.5, 0.5, 0.5, 0.05)));
    // Said explicitly, a press counts however transparent the window is.
    panel.setIgnoresMouseEvents(false);
    let view = SourceView::alloc(mtm).set_ivars(source);
    let view: Retained<SourceView> = unsafe { msg_send![super(view), initWithFrame: frame] };
    panel.setContentView(Some(&view));
    if !centre(mtm, &panel) {
        return warn!("no drag window: there is no display");
    }
    panel.orderFrontRegardless();
    WINDOWS.with_borrow_mut(|w| w.push(Window { panel, view }));
    wait_ready(mtm, turn, Instant::now() + READY_WAIT);
}

/// Says `Ready` once a press at the cursor would go to window `turn`: the window server takes
/// a moment, and until then the press would hit what is below.
fn wait_ready(mtm: MainThreadMarker, turn: u64, until: Instant) {
    let window = WINDOWS.with_borrow(|windows| {
        let w = windows.iter().find(|w| w.turn() == turn)?;
        Some((w.panel.clone(), w.view.clone()))
    });
    let Some((panel, view)) = window else { return };
    let source = view.ivars();
    if !source.turns.may_start(turn) {
        return; // about to be removed
    }
    // Again each time: a move injected just before the window came may show only now.
    centre(mtm, &panel);
    let at = middle(panel.frame());
    if NSWindow::windowNumberAtPoint_belowWindowWithWindowNumber(at, 0, mtm) == panel.windowNumber() {
        let _ = source.events.send(UiEvent::Ready);
    } else if Instant::now() < until {
        let again = move || wait_ready(MainThreadMarker::new().expect("the main queue's thread"), turn, until);
        let _ = DispatchQueue::main().after(from_now(READY_POLL), again);
    } else {
        warn!("no drag: another window covers the drag window"); // the engine gives up on it
    }
}

/// Moves `panel` under the cursor; false without a display.
fn centre(mtm: MainThreadMarker, panel: &NSPanel) -> bool {
    let Some(first) = NSScreen::screens(mtm).firstObject() else { return false };
    let origin = origin_at(platform::cursor_pos(), first.frame().size.height);
    if panel.frame().origin != origin {
        panel.setFrameOrigin(origin);
    }
    true
}

/// The origin of the window centred on the cursor. AppKit counts y from the bottom of the first
/// screen, and the cursor's is from its top.
fn origin_at((x, y): (i32, i32), first_screen_height: f64) -> NSPoint {
    NSPoint::new(x as f64 - SIZE / 2.0, first_screen_height - y as f64 - SIZE / 2.0)
}

fn middle(r: NSRect) -> NSPoint {
    NSPoint::new(r.origin.x + r.size.width / 2.0, r.origin.y + r.size.height / 2.0)
}

define_class!(
    // SAFETY: NSView may be subclassed, and this type has no `Drop`.
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[ivars = Source]
    struct SourceView;

    unsafe impl NSObjectProtocol for SourceView {}

    unsafe impl NSDraggingSource for SourceView {
        #[unsafe(method(draggingSession:sourceOperationMaskForDraggingContext:))]
        fn operations(&self, _session: &NSDraggingSession, _context: NSDraggingContext) -> NSDragOperation {
            let source = self.ivars();
            if source.turns.may_drop(source.turn) {
                NSDragOperation::Copy
            } else {
                NSDragOperation::None
            }
        }

        #[unsafe(method(draggingSession:willBeginAtPoint:))]
        fn will_begin(&self, _session: &NSDraggingSession, _at: NSPoint) {
            // The files may be dropped right here, on what is below.
            if let Some(window) = self.window() {
                window.setIgnoresMouseEvents(true);
            }
        }

        #[unsafe(method(draggingSession:endedAtPoint:operation:))]
        fn ended(&self, _session: &NSDraggingSession, _at: NSPoint, operation: NSDragOperation) {
            let source = self.ivars();
            source.dragging.set(false);
            let _ = source.events.send(UiEvent::Ended { dropped: operation != NSDragOperation::None });
            let turn = source.turn;
            // Later: AppKit is still using this view.
            on_main(move |_| {
                let mut windows = WINDOWS.take();
                windows.retain(|w| {
                    let over = w.turn() == turn;
                    if over {
                        w.panel.orderOut(None);
                    }
                    !over
                });
                WINDOWS.with_borrow_mut(|w| w.append(&mut windows));
            });
        }
    }

    impl SourceView {
        /// This application is never the active one.
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            let source = self.ivars();
            if !source.turns.may_start(source.turn) || source.dragging.replace(true) {
                return;
            }
            let items: Vec<_> =
                source.items.iter().enumerate().map(|(i, (path, dir))| dragging_item(i, path, *dir)).collect();
            let session = self.beginDraggingSessionWithItems_event_source(
                &NSArray::from_retained_slice(&items),
                event,
                ProtocolObject::from_ref(self),
            );
            // The files came from the other computer, not from here.
            session.setAnimatesToStartingPositionsOnCancelOrFail(false);
            let _ = source.events.send(UiEvent::Began);
        }
    }
);

/// The `i`th item of a drag; the icons lie in a small stack.
fn dragging_item(i: usize, path: &std::path::Path, dir: bool) -> Retained<NSDraggingItem> {
    let path = NSString::from_str(&path.to_string_lossy());
    let url = NSURL::fileURLWithPath_isDirectory(&path, dir);
    let writer: &ProtocolObject<dyn NSPasteboardWriting> = ProtocolObject::from_ref(&*url);
    let item = NSDraggingItem::initWithPasteboardWriter(NSDraggingItem::alloc(), writer);
    let icon: Option<Retained<NSImage>> = (i < ICONS).then(|| NSWorkspace::sharedWorkspace().iconForFile(&path));
    let shift = i.min(ICONS) as f64 * 4.0;
    let frame = NSRect::new(NSPoint::new(shift, -shift), NSSize::new(32.0, 32.0));
    // SAFETY: an NSImage is what the contents may be.
    unsafe { item.setDraggingFrame_contents(frame, icon.as_deref().map(|i| i.as_ref())) };
    item
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn a_cancelled_window_does_nothing_more() {
        let turns = Turns::default();
        let first = turns.show();
        assert!(turns.may_start(first) && turns.may_drop(first));
        assert_eq!(turns.cancel(), first);
        assert!(!turns.may_start(first) && !turns.may_drop(first));
        let second = turns.show();
        assert!(turns.may_start(second) && !turns.may_start(first) && !turns.may_drop(first));
    }

    #[test]
    fn a_replaced_window_starts_nothing_but_its_drop_completes() {
        let turns = Turns::default();
        let (first, second) = (turns.show(), turns.show());
        assert!(!turns.may_start(first) && turns.may_drop(first));
        assert!(turns.may_start(second));
        turns.cancel();
        assert!(!turns.may_drop(first) && !turns.may_drop(second));
    }

    #[test]
    fn the_window_is_centred_on_the_cursor() {
        assert_eq!(origin_at((100, 200), 900.0), NSPoint::new(80.0, 680.0));
        // On a screen above and to the left of the first one.
        assert_eq!(origin_at((-100, -200), 900.0), NSPoint::new(-120.0, 1080.0));
        let frame = NSRect::new(origin_at((100, 200), 900.0), NSSize::new(SIZE, SIZE));
        assert_eq!(middle(frame), NSPoint::new(100.0, 700.0));
    }

    #[test]
    fn files_are_found_only_if_the_board_changed() {
        // A private pasteboard: neither the user's clipboard nor a drag.
        let board = NSPasteboard::pasteboardWithUniqueName();
        let write = |url: &str| {
            let url = NSURL::URLWithString(&NSString::from_str(url)).unwrap();
            let writer: Retained<ProtocolObject<dyn NSPasteboardWriting>> = ProtocolObject::from_retained(url);
            board.clearContents();
            assert!(board.writeObjects(&NSArray::from_retained_slice(&[writer])));
        };
        let before = board.changeCount();
        write("file:///tmp/a%20b.txt");
        assert_eq!(dragged_since(&board, None), None, "the button never went down");
        assert_eq!(dragged_since(&board, Some(before)), Some(vec!["/tmp/a b.txt".into()]));
        assert_eq!(dragged_since(&board, Some(board.changeCount())), None, "left from before");
        write("https://example.com/");
        assert_eq!(dragged_since(&board, Some(before)), None, "not a file");
        let _: () = unsafe { msg_send![&board, releaseGlobally] };
    }

    #[test]
    fn a_probe_is_answered_once_and_in_time() {
        let queue = DispatchQueue::new("test", None);
        let (tx, rx) = mpsc::channel();
        let reply = |tx: &mpsc::Sender<_>| -> Reply {
            let tx = tx.clone();
            Box::new(move |found| tx.send(found).unwrap())
        };
        let found = Some(vec![PathBuf::from("/a")]);
        let find = found.clone();
        answer_within(&queue, Duration::from_millis(100), move || find, reply(&tx));
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(found.clone()));
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());

        let (go, wait) = mpsc::channel::<()>();
        let stuck = move || {
            let _ = wait.recv();
            found
        };
        answer_within(&queue, Duration::from_millis(100), stuck, reply(&tx));
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(None));
        drop(go);
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
    }
}

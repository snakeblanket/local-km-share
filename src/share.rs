//! Clipboard and file sharing, behind `Share`: the engine (`peer`) only says what happened
//! (`ShareCmd`) and relays what comes back (`ShareOut`), so the sharing may run elsewhere
//! than the engine. `LocalShare` runs it in this process.

use crate::clipboard::ClipSync;
use crate::clipbundle::Bundle;
use crate::dragstage::{self, Stage};
use crate::dragstate::FILES_WAIT;
use crate::dragui::{DragUi, Listing, Seen, UiEvent};
use crate::filexfer::{ClipHooks, FileSync};
use crate::ipc::{BatchResult, Event, FileDir};
use crate::protocol::{is_file_id, BlobKind, DragItem, Msg, MAX_BATCH_FILES, MAX_FRAME};
use crate::xscan;
use log::warn;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime};

/// Engine -> sharing.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum ShareCmd {
    /// Clipboard sharing switched on or off.
    Enabled(bool),
    /// A link to the other machine came up (with its number, which `ShareOut::ToPeer` hands
    /// back), or is gone (`None`).
    Link(Option<u64>),
    /// Which side of the session this machine is (`SessionInfo::wins_ties`).
    Side(bool),
    /// New connection: the peer's clipboard is unknown again.
    Reset,
    /// Control is leaving this machine: send our clipboard.
    Push,
    /// A clipboard, `Blob*` or `Files*` message from the peer.
    Peer(Msg),
    /// Drop every transfer in progress: "not_connected", "paused" or "cancelled".
    Abort(String),
    /// The user sends files by hand (see `FileSync::send_files`).
    SendFiles { paths: Vec<String>, folder: bool, paused: bool },
    /// The user cancels the file batches in progress.
    CancelFiles,
    /// The left button went down here, or Esc with it down (`DragUi::arm`).
    DragArm,
    /// Is something being dragged here? Answered with a `DragOut::Probed` of this number.
    DragProbe(u64),
    /// The files of the drag taken over to the other machine (see `FileSync::send_drag`).
    DragSend { paths: Vec<String>, paused: bool },
    /// The other machine drags these over: stage them and show the drag window.
    DragShow { items: Vec<DragItem> },
    /// Remove the drag window.
    DragHide,
    /// The dragged files are not wanted: stop receiving them and remove them.
    /// `reason` is "cancelled", or why the drag failed, which the user is told: "timeout".
    DragDiscard { reason: String },
}

/// Files being dragged on this machine.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Dragged {
    /// For `ShareCmd::DragSend`.
    pub paths: Vec<String>,
    /// For `Msg::DragStart`.
    pub items: Vec<DragItem>,
}

impl Dragged {
    /// The error is why they cannot be taken over (`Refused::reason`). Looks at the files, which
    /// may take long.
    fn find(paths: Vec<PathBuf>) -> Result<Dragged, &'static str> {
        if paths.len() > MAX_BATCH_FILES {
            return Err("too_many");
        }
        let items = xscan::drag_items(&paths).map_err(|e| match e {
            xscan::ScanError::Links => "links",
            _ => "unreadable",
        })?;
        let paths = paths.into_iter().map(|p| p.to_string_lossy().into_owned()).collect();
        let found = Dragged { paths, items };
        if found.size() > MAX_FRAME {
            return Err("too_many"); // or their names too long
        }
        Ok(found)
    }

    /// No message with the paths, the items or both is larger than this.
    fn size(&self) -> usize {
        // For the lengths (up to 5 bytes each) and the flag of one path and one item, and more.
        const EXTRA: usize = 16;
        let paths = self.paths.iter().map(|p| p.len() + EXTRA).sum::<usize>();
        paths + self.items.iter().map(|i| i.name.len() + EXTRA).sum::<usize>()
    }
}

/// Dragged files that cannot be taken over.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Refused {
    /// The first of them.
    pub name: String,
    /// As in `BatchResult::Failed`.
    pub reason: String,
}

/// What is dragged on this machine.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum Found {
    /// Nothing, or no files.
    Nothing,
    Files(Dragged),
    Refused(Refused),
    /// It could not be told: there may be files.
    Unknown,
}

/// How long listing the dragged files may take (enough for a full batch), and then looking at
/// them. The engine waits longer for either.
const LIST_WAIT: Duration = Duration::from_secs(5);
const LOOK_WAIT: Duration = Duration::from_secs(2);
const _: () = assert!(LIST_WAIT.as_millis() < FILES_WAIT.as_millis() && LOOK_WAIT.as_millis() < FILES_WAIT.as_millis());

/// What `work` returns, unless it takes longer than `wait`: an application or a network drive may
/// hang.
fn within<T: Send + 'static>(
    wait: Duration,
    work: impl FnOnce() -> Result<T, &'static str> + Send + 'static,
) -> Result<T, &'static str> {
    let (tx, rx) = mpsc::channel();
    let spawned = thread::Builder::new().name("drag-look".into()).spawn(move || {
        let _ = tx.send(work());
    });
    match spawned {
        Ok(_) => rx.recv_timeout(wait).unwrap_or(Err("timeout")),
        Err(_) => Err("unreadable"),
    }
}

fn refused(name: String, reason: &str) -> Found {
    warn!("dragged files are left behind: {reason}");
    Found::Refused(Refused { name, reason: reason.into() })
}

/// What the sharing says about a drag.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum DragOut {
    /// To the `DragProbe` of this number: files are dragged, the first of this name. Their
    /// list is still being read, so their drag must go on; `Listed` and `Probed` follow.
    Dragging(u64, String),
    /// The list is read, or given up: the drag must end now, before control goes over.
    Listed(u64),
    /// The answer to the `DragProbe` of this number.
    Probed(u64, Found),
    /// The drag window is under the cursor.
    Ready,
    Began,
    Ended {
        dropped: bool,
    },
    /// The dragged files are in their placeholders, or will not be.
    Files {
        ok: bool,
    },
}

/// Sharing -> engine. Across processes it travels as `helper::WireOut`.
#[derive(Clone, Debug, PartialEq)]
pub enum ShareOut {
    /// For the other machine, over the link of this number; dropped when that link is gone.
    ToPeer(u64, Msg),
    /// For the GUI.
    Event(Event),
    /// For the engine.
    Drag(DragOut),
}

pub trait Share: Send + Sync {
    /// Queues `cmd`. Never blocks (the input hook calls this).
    fn send(&self, cmd: ShareCmd);
}

/// The clipboard and file workers of this process.
pub struct LocalShare {
    clip: ClipSync,
    files: FileSync,
    out: Sender<ShareOut>,
    /// What the workers answer the current link on; `None` while there is none.
    link: Mutex<Option<Sender<Msg>>>,
    /// Bumped whenever the link changes, so that what is still queued for an old link is not
    /// sent over a new one.
    epoch: Arc<AtomicU64>,
    ui: Arc<dyn DragUi>,
    /// Where dragged files are staged.
    drag_dir: PathBuf,
    /// Bumped by whatever ends the drag window shown: what it says afterwards is dropped.
    window: Arc<Mutex<u64>>,
}

impl LocalShare {
    pub fn new(clipboard_on: bool, out: Sender<ShareOut>, ui: Arc<dyn DragUi>) -> LocalShare {
        // Here and not where the engine starts: this is always the user's own process, never
        // the SYSTEM engine of the Windows service. In the background, as it may take a while.
        let cleaned = thread::Builder::new().name("drag-clean".into()).spawn(|| {
            dragstage::clean_old(&dragstage::base_dir(), SystemTime::now(), dragstage::KEEP);
        });
        if let Err(e) = cleaned {
            warn!("old dragged files are kept: {e}");
        }
        LocalShare::build(clipboard_on, out, FileSync::new, ui, dragstage::base_dir())
    }

    /// Like `new`, with the download and clipboard staging folders somewhere else (tests).
    #[cfg(test)]
    pub(crate) fn new_with_dirs(
        clipboard_on: bool,
        out: Sender<ShareOut>,
        dir: PathBuf,
        clip_dir: PathBuf,
        ui: Arc<dyn DragUi>,
    ) -> LocalShare {
        let drag_dir = dir.join("drag-stage");
        LocalShare::build(clipboard_on, out, |events| FileSync::new_with_clip_dir(events, dir, clip_dir), ui, drag_dir)
    }

    fn build(
        clipboard_on: bool,
        out: Sender<ShareOut>,
        files: impl FnOnce(Sender<Event>) -> FileSync,
        ui: Arc<dyn DragUi>,
        drag_dir: PathBuf,
    ) -> LocalShare {
        let (events, event_rx) = mpsc::channel();
        let event_out = out.clone();
        let spawned = thread::Builder::new().name("share-events".into()).spawn(move || {
            for ev in event_rx {
                if event_out.send(ShareOut::Event(ev)).is_err() {
                    return;
                }
            }
        });
        if let Err(e) = spawned {
            warn!("file transfer notices disabled: {e}");
        }
        let files = files(events);
        let clip = ClipSync::with_files(clipboard_on, files.clone());
        // The file worker and the clipboard worker reach each other through these.
        let (got, retry) = (clip.clone(), clip.clone());
        files.set_clip_hooks(ClipHooks {
            received: Arc::new(move |paths| got.apply_files(paths)),
            send_failed: Arc::new(move || retry.forget_files()),
        });
        let drag_out = out.clone();
        files.set_drag_hook(Arc::new(move |ok| {
            let _ = drag_out.send(ShareOut::Drag(DragOut::Files { ok }));
        }));
        LocalShare {
            clip,
            files,
            out,
            link: Mutex::new(None),
            epoch: Arc::new(AtomicU64::new(0)),
            ui,
            drag_dir,
            window: Arc::default(),
        }
    }

    fn link(&self) -> Option<Sender<Msg>> {
        self.link.lock().unwrap().clone()
    }

    fn set_link(&self, up: Option<u64>) {
        let mut link = self.link.lock().unwrap();
        let mine = self.epoch.fetch_add(1, Ordering::SeqCst) + 1;
        *link = None;
        let Some(number) = up else { return };
        let (tx, rx) = mpsc::channel();
        let (out, epoch) = (self.out.clone(), self.epoch.clone());
        let spawned = thread::Builder::new().name("share-link".into()).spawn(move || {
            for m in rx {
                // Stopping drops `rx`: sending on this link then fails, as on a dead connection.
                if epoch.load(Ordering::SeqCst) != mine || out.send(ShareOut::ToPeer(number, m)).is_err() {
                    return;
                }
            }
        });
        match spawned {
            Ok(_) => *link = Some(tx),
            Err(e) => warn!("clipboard and file sharing disabled for this connection: {e}"),
        }
    }

    /// Ends the drag window shown, for what it still says; returns the next one's number.
    fn next_window(&self) -> u64 {
        let mut window = self.window.lock().unwrap();
        *window += 1;
        *window
    }

    fn probe(&self, number: u64) {
        let out = self.out.clone();
        let say = move |what| {
            let _ = out.send(ShareOut::Drag(what));
        };
        // The reply comes on the UI's thread; listing the files and looking at them may take long.
        self.ui.probe(Box::new(move |seen| {
            let Listing { first, count, paths } = match seen {
                Seen::Files(listing) => listing,
                Seen::Nothing => return say(DragOut::Probed(number, Found::Nothing)),
                Seen::Unknown => return say(DragOut::Probed(number, Found::Unknown)),
            };
            let name = first.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            // From here on the answer is neither `Nothing` nor `Unknown`.
            say(DragOut::Dragging(number, name.clone()));
            let refuse = {
                let (name, say) = (name.clone(), say.clone());
                move |reason| {
                    say(DragOut::Listed(number));
                    say(DragOut::Probed(number, refused(name, reason)));
                }
            };
            if count > MAX_BATCH_FILES {
                return refuse("too_many");
            }
            let spawned = thread::Builder::new().name("drag-probe".into()).spawn(move || {
                let listed = within(LIST_WAIT, move || paths().ok_or("unreadable"));
                // Not before the list is copied: the application may take it back when its drag
                // ends. Nor after the look, which needs no drag.
                say(DragOut::Listed(number));
                // Here and not in the engine, which may run as SYSTEM: that does not see the
                // user's network drives.
                let found = listed.and_then(|paths| within(LOOK_WAIT, move || Dragged::find(paths)));
                say(DragOut::Probed(number, found.map_or_else(|reason| refused(name, reason), Found::Files)));
            });
            if spawned.is_err() {
                refuse("unreadable");
            }
        }));
    }

    /// The stage is made and the window shown on the file worker: `send` may not touch the disk,
    /// and the stage must be expected before the drag's offer reaches that worker.
    fn drag_show(&self, items: Vec<DragItem>) {
        let mine = self.next_window();
        let Some(events) = self.window_events(mine) else {
            self.files.expect_drag(|| None);
            self.files.drop_drag("cancelled");
            return no_stage(&self.out, &items, "failed");
        };
        let (ui, window, out, base) = (self.ui.clone(), self.window.clone(), self.out.clone(), self.drag_dir.clone());
        // Also without a stage: a later `drop_drag` must not reach the drag before this one.
        self.files.expect_drag(move || {
            let stage = if items.len() > MAX_BATCH_FILES {
                warn!("{} dragged items are too many to stage", items.len());
                Err("too_many")
            } else {
                Stage::create(&base, &items).map_err(|e| {
                    warn!("dragged files cannot be staged: {e}");
                    "disk"
                })
            };
            // Held so that a window ended meanwhile is not shown, and one shown now is still
            // ended by a later `DragHide`.
            let current = window.lock().unwrap();
            if *current == mine {
                match &stage {
                    Ok(stage) => ui.show(stage.items(), events),
                    Err(reason) => no_stage(&out, &items, reason),
                }
            }
            stage.ok()
        });
    }

    /// What window number `mine` says goes to the engine, until the window is ended.
    fn window_events(&self, mine: u64) -> Option<Sender<UiEvent>> {
        let (tx, rx) = mpsc::channel();
        let (out, window) = (self.out.clone(), self.window.clone());
        let forward = move || {
            for event in rx {
                // Held while sending: after `next_window` returns nothing older goes out.
                let current = window.lock().unwrap();
                let event = match event {
                    UiEvent::Ready => DragOut::Ready,
                    UiEvent::Began => DragOut::Began,
                    UiEvent::Ended { dropped } => DragOut::Ended { dropped },
                };
                if *current != mine || out.send(ShareOut::Drag(event)).is_err() {
                    return;
                }
            }
        };
        match thread::Builder::new().name("drag-events".into()).spawn(forward) {
            Ok(_) => Some(tx),
            Err(e) => {
                warn!("no drag window: {e}");
                None
            }
        }
    }

    fn on_peer(&self, m: Msg) {
        match m {
            Msg::Clipboard { text } => self.clip.apply(text),
            Msg::ClipboardRich { items } => {
                if let Some(b) = Bundle::from_items(&items) {
                    self.clip.apply_rich(b);
                }
            }
            m => {
                let Some(link) = self.link() else { return };
                match route(&m) {
                    Route::File => self.files.blob_msg(m, link),
                    Route::Image => self.clip.blob_msg(m, link),
                }
            }
        }
    }
}

impl Share for LocalShare {
    fn send(&self, cmd: ShareCmd) {
        match cmd {
            ShareCmd::Enabled(on) => self.clip.set_enabled(on),
            ShareCmd::Link(up) => self.set_link(up),
            ShareCmd::Side(first) => self.files.set_side(first),
            ShareCmd::Reset => self.clip.reset(),
            ShareCmd::Push => {
                if let Some(link) = self.link() {
                    self.clip.push(&link);
                }
            }
            ShareCmd::Peer(m) => self.on_peer(m),
            ShareCmd::Abort(reason) => {
                self.clip.abort_transfers();
                self.files.abort(abort_reason(&reason));
            }
            ShareCmd::SendFiles { paths, folder, paused } => {
                let paths = paths.into_iter().map(PathBuf::from).collect();
                self.files.send_files(paths, folder, self.link(), paused);
            }
            ShareCmd::CancelFiles => self.files.cancel(),
            ShareCmd::DragArm => self.ui.arm(),
            ShareCmd::DragProbe(number) => self.probe(number),
            ShareCmd::DragSend { paths, paused } => {
                let Some(link) = self.link() else { return };
                if paused {
                    let _ = link.send(Msg::DragCancel);
                } else {
                    self.files.send_drag(paths.into_iter().map(PathBuf::from).collect(), link);
                }
            }
            ShareCmd::DragShow { items } => self.drag_show(items),
            ShareCmd::DragHide => {
                self.next_window();
                self.ui.cancel();
            }
            ShareCmd::DragDiscard { reason } => {
                self.next_window();
                self.files.drop_drag(abort_reason(&reason));
            }
        }
    }
}

/// The drag cannot go on here: ends it, and tells the user, as the other machine only hears that
/// it is over.
fn no_stage(out: &Sender<ShareOut>, items: &[DragItem], reason: &str) {
    let _ = out.send(ShareOut::Drag(DragOut::Files { ok: false }));
    let (name, folder) = items.first().map(|i| (i.name.clone(), i.dir)).unwrap_or_default();
    let result = BatchResult::Failed { reason: reason.into() };
    let dir = FileDir::Recv;
    let _ = out.send(ShareOut::Event(Event::Batch {
        dir,
        name,
        folder,
        count: 0,
        ok: 0,
        failed: 0,
        result,
        clip: false,
        drag: true,
    }));
}

/// The file worker's name for an `Abort` or `DragDiscard` reason.
fn abort_reason(reason: &str) -> &'static str {
    match reason {
        "paused" => "paused",
        "cancelled" => "cancelled",
        "timeout" => "timeout",
        _ => "not_connected",
    }
}

/// Which worker a `Blob*` message belongs to.
#[derive(Debug, PartialEq)]
enum Route {
    Image,
    File,
}

/// File transfers are told from clipboard images by their id (`protocol::FILE_ID_BIT`) and,
/// for the first message, by the kind they announce.
fn route(m: &Msg) -> Route {
    match m {
        Msg::BlobStart { kind: BlobKind::File { .. }, .. } => Route::File,
        Msg::FilesOffer { .. } | Msg::FilesReply { .. } | Msg::FilesDone { .. } | Msg::FilesCancel { .. } => {
            Route::File
        }
        Msg::BlobStart { .. } => Route::Image,
        Msg::BlobChunk { id, .. } | Msg::BlobAck { id, .. } | Msg::BlobEnd { id } | Msg::BlobCancel { id } => {
            if is_file_id(*id) {
                Route::File
            } else {
                Route::Image
            }
        }
        _ => Route::Image,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dragui::fake::{FakeUi, Shown};
    use crate::dragui::UiEvent;
    use crate::protocol::{BlobKind, Msg, MAX_BATCH_FILES};
    use crate::xfile::test_dir;
    use std::sync::mpsc::{self, Receiver};
    use std::time::Duration;

    /// A `LocalShare` whose download and clipboard staging folders are temporary ones.
    fn share(name: &str, clipboard_on: bool) -> (LocalShare, Receiver<ShareOut>) {
        share_with(name, clipboard_on, Arc::new(FakeUi::default()))
    }

    fn share_with(name: &str, clipboard_on: bool, ui: Arc<FakeUi>) -> (LocalShare, Receiver<ShareOut>) {
        let (tx, rx) = mpsc::channel();
        let dir = test_dir(&format!("{name}-download"));
        let clip_dir = test_dir(&format!("{name}-clip"));
        (LocalShare::new_with_dirs(clipboard_on, tx, dir, clip_dir, ui), rx)
    }

    #[test]
    fn send_without_link_reports_not_connected() {
        let (s, rx) = share("share-no-link", true);
        s.send(ShareCmd::SendFiles { paths: vec!["/nope".into()], folder: false, paused: false });
        let out = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(
            out,
            ShareOut::Event(Event::Batch { result: BatchResult::Failed { reason }, .. }) if reason == "not_connected"
        ));
    }

    #[test]
    fn disabled_clipboard_refuses_an_image() {
        let (s, rx) = share("share-disabled", false);
        s.send(ShareCmd::Link(Some(1)));
        s.send(ShareCmd::Peer(Msg::BlobStart { id: 1, kind: BlobKind::ClipboardImage, len: 10 }));
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            ShareOut::ToPeer(1, Msg::BlobCancel { id: 1 })
        ));
    }

    #[test]
    fn what_was_meant_for_an_old_link_does_not_reach_a_new_one() {
        let (s, rx) = share("share-old-link", true);
        s.send(ShareCmd::Link(Some(1)));
        let old = s.link().expect("linked");
        s.send(ShareCmd::Link(None));
        assert!(s.link().is_none());
        s.send(ShareCmd::Link(Some(2)));
        let _ = old.send(Msg::ReleaseAll);
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err(), "the old link is dead");
        s.link().expect("linked").send(Msg::BlobCancel { id: 2 }).unwrap();
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            ShareOut::ToPeer(2, Msg::BlobCancel { id: 2 })
        ));
    }

    fn next(rx: &Receiver<ShareOut>) -> ShareOut {
        rx.recv_timeout(Duration::from_secs(5)).unwrap()
    }

    fn quiet(rx: &Receiver<ShareOut>) -> bool {
        rx.recv_timeout(Duration::from_millis(300)).is_err()
    }

    fn drag_show() -> ShareCmd {
        let item = |name: &str, dir| DragItem { name: name.into(), dir };
        ShareCmd::DragShow { items: vec![item("a.txt", false), item("d", true)] }
    }

    /// The items and event sender of the `n`th window shown, once it is.
    fn shown(ui: &FakeUi, n: usize) -> Shown {
        let end = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(shown) = ui.shown.lock().unwrap().get(n) {
                return shown.clone();
            }
            assert!(std::time::Instant::now() < end, "window {n} was not shown");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn window(ui: &FakeUi, n: usize) -> Sender<UiEvent> {
        shown(ui, n).1
    }

    /// Keeps the file worker busy until the returned sender is used or dropped.
    fn stall(s: &LocalShare) -> Sender<()> {
        let (tx, rx) = mpsc::channel::<()>();
        s.files.expect_drag(move || {
            let _ = rx.recv();
            None
        });
        tx
    }

    #[test]
    fn staging_runs_on_the_file_worker() {
        let ui = Arc::new(FakeUi::default());
        let (s, _rx) = share_with("share-drag-worker", true, ui.clone());
        let release = stall(&s);
        s.send(drag_show());
        assert!(!s.drag_dir.exists(), "send does no file work");
        drop(release);
        shown(&ui, 0);
        assert_eq!(*ui.shown_on.lock().unwrap(), ["filexfer"]);
    }

    #[test]
    fn a_window_superseded_while_staging_is_not_shown() {
        for (i, items) in [vec![], vec![DragItem { name: "a".into(), dir: false }]].into_iter().enumerate() {
            let ui = Arc::new(FakeUi::default());
            let (s, rx) = share_with(&format!("share-drag-overtaken-{i}"), true, ui.clone());
            let release = stall(&s);
            s.send(ShareCmd::DragShow { items });
            s.send(ShareCmd::DragHide);
            drop(release);
            s.send(drag_show());
            shown(&ui, 0);
            assert_eq!(*ui.calls.lock().unwrap(), ["cancel", "show"]);
            assert!(quiet(&rx), "nor does the old one fail the new one");
        }
    }

    #[test]
    fn too_many_dragged_items_are_not_staged() {
        let ui = Arc::new(FakeUi::default());
        let (s, rx) = share_with("share-drag-too-many", true, ui.clone());
        let item = |n| DragItem { name: format!("{n}"), dir: false };
        s.send(ShareCmd::DragShow { items: (0..=MAX_BATCH_FILES).map(item).collect() });
        assert_eq!(next(&rx), ShareOut::Drag(DragOut::Files { ok: false }));
        assert_eq!(failure(next(&rx)), ("0".into(), "too_many".into()));
        assert!(!s.drag_dir.exists());
        assert!(ui.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn drag_show_stages_placeholders_and_shows_them() {
        let ui = Arc::new(FakeUi::default());
        let (s, rx) = share_with("share-drag-show", true, ui.clone());
        s.send(drag_show());
        let items = shown(&ui, 0).0;
        let [(file, false), (folder, true)] = &items[..] else { panic!("{items:?}") };
        assert_eq!(std::fs::metadata(file).unwrap().len(), 0);
        assert_eq!(std::fs::read_dir(folder).unwrap().count(), 0);
        for (event, out) in [
            (UiEvent::Ready, DragOut::Ready),
            (UiEvent::Began, DragOut::Began),
            (UiEvent::Ended { dropped: true }, DragOut::Ended { dropped: true }),
        ] {
            window(&ui, 0).send(event).unwrap();
            assert_eq!(next(&rx), ShareOut::Drag(out));
        }
        s.send(ShareCmd::DragHide);
        assert_eq!(*ui.calls.lock().unwrap(), ["show", "cancel"]);
    }

    /// Name and reason of a drag's failure on the receiving side.
    fn failure(out: ShareOut) -> (String, String) {
        match out {
            ShareOut::Event(Event::Batch {
                dir: FileDir::Recv,
                name,
                result: BatchResult::Failed { reason },
                drag: true,
                ..
            }) => (name, reason),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_drag_that_never_starts_is_reported() {
        let ui = Arc::new(FakeUi::default());
        let (s, rx) = share_with("share-drag-expired", true, ui.clone());
        s.send(drag_show());
        shown(&ui, 0);
        s.send(ShareCmd::DragDiscard { reason: "cancelled".into() });
        assert!(quiet(&rx), "the user's own doing");
        s.send(drag_show());
        shown(&ui, 1);
        s.send(ShareCmd::DragDiscard { reason: "timeout".into() });
        assert_eq!(failure(next(&rx)), ("a.txt".into(), "timeout".into()));
    }

    #[cfg(unix)]
    #[test]
    fn dragged_links_and_special_files_are_refused() {
        let dir = test_dir("share-lnk");
        let file = dir.join("a.txt");
        std::fs::write(&file, "a").unwrap();
        std::os::unix::fs::symlink(&file, dir.join("ln")).unwrap();
        let _socket = std::os::unix::net::UnixListener::bind(dir.join("s")).unwrap();
        for special in ["ln", "s"] {
            assert_eq!(Dragged::find(vec![file.clone(), dir.join(special)]), Err("links"), "{special}");
        }
    }

    #[test]
    fn a_drag_that_cannot_be_staged_fails() {
        let ui = Arc::new(FakeUi::default());
        let (s, rx) = share_with("share-drag-unstaged", true, ui.clone());
        std::fs::write(&s.drag_dir, "in the way").unwrap();
        s.send(drag_show());
        assert_eq!(next(&rx), ShareOut::Drag(DragOut::Files { ok: false }));
        assert_eq!(failure(next(&rx)), ("a.txt".into(), "disk".into()), "the user is told");
        assert!(ui.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn the_end_of_the_dragged_files_is_passed_on() {
        let (s, rx) = share("share-drag-hook", true);
        s.send(ShareCmd::Link(Some(1)));
        s.send(drag_show());
        // A drag offer that is refused: the files will not come.
        let offer =
            Msg::FilesOffer { batch: 1, root: None, count: 1, total: 1, empty_dirs: vec![], clip: true, drag: true };
        s.send(ShareCmd::Peer(offer));
        let got = [next(&rx), next(&rx)];
        assert!(got.contains(&ShareOut::Drag(DragOut::Files { ok: false })), "{got:?}");
    }

    #[test]
    fn events_of_a_superseded_window_are_dropped() {
        for (i, after) in [drag_show(), ShareCmd::DragHide, ShareCmd::DragDiscard { reason: "cancelled".into() }]
            .into_iter()
            .enumerate()
        {
            let ui = Arc::new(FakeUi::default());
            let (s, rx) = share_with(&format!("share-drag-superseded-{i}"), true, ui.clone());
            s.send(drag_show());
            let old = window(&ui, 0);
            s.send(after.clone());
            let _ = old.send(UiEvent::Ended { dropped: false });
            assert!(quiet(&rx), "{after:?}");
            if matches!(after, ShareCmd::DragShow { .. }) {
                window(&ui, 1).send(UiEvent::Ready).unwrap();
                assert_eq!(next(&rx), ShareOut::Drag(DragOut::Ready));
            }
        }
    }

    #[test]
    fn probe_is_answered_through_share_out() {
        let dir = test_dir("share-drag-probe-source");
        let file = dir.join("a.txt");
        std::fs::write(&file, "a").unwrap();
        let ui = Arc::new(FakeUi { dragged: Some(vec![file.clone(), dir.clone()]), ..FakeUi::default() });
        let (s, rx) = share_with("share-drag-probe", true, ui.clone());
        s.send(ShareCmd::DragArm);
        s.send(ShareCmd::DragProbe(1));
        let text = |s: &std::ffi::OsStr| s.to_str().unwrap().to_string();
        let item = |p: &std::path::Path, dir| DragItem { name: text(p.file_name().unwrap()), dir };
        let found = Dragged {
            paths: vec![text(file.as_os_str()), text(dir.as_os_str())],
            items: vec![item(&file, false), item(&dir, true)],
        };
        assert_eq!(next(&rx), ShareOut::Drag(DragOut::Dragging(1, "a.txt".into())));
        assert_eq!(next(&rx), ShareOut::Drag(DragOut::Listed(1)));
        assert_eq!(next(&rx), ShareOut::Drag(DragOut::Probed(1, Found::Files(found))));
        assert_eq!(*ui.calls.lock().unwrap(), ["arm", "probe"]);
        let (s, rx) = share("share-drag-probe-nothing", true);
        s.send(ShareCmd::DragProbe(2));
        assert_eq!(next(&rx), ShareOut::Drag(DragOut::Probed(2, Found::Nothing)));
        let (s, rx) = share_with("share-unsure", false, Arc::new(FakeUi { unsure: true, ..FakeUi::default() }));
        s.send(ShareCmd::DragProbe(3));
        assert_eq!(next(&rx), ShareOut::Drag(DragOut::Probed(3, Found::Unknown)));
    }

    #[test]
    fn files_that_cannot_go_are_refused_and_not_taken_for_nothing() {
        let gone = test_dir("share-drag-gone").join("gone.txt");
        for (dragged, reason) in [(vec![gone.clone()], "unreadable"), (vec![gone; MAX_BATCH_FILES + 1], "too_many")] {
            let ui = Arc::new(FakeUi { dragged: Some(dragged), ..FakeUi::default() });
            let (s, rx) = share_with("share-drag-refused", true, ui);
            s.send(ShareCmd::DragProbe(3));
            assert_eq!(next(&rx), ShareOut::Drag(DragOut::Dragging(3, "gone.txt".into())));
            assert_eq!(next(&rx), ShareOut::Drag(DragOut::Listed(3)));
            let refused = Refused { name: "gone.txt".into(), reason: reason.into() };
            assert_eq!(next(&rx), ShareOut::Drag(DragOut::Probed(3, Found::Refused(refused))));
        }
    }

    #[test]
    fn a_long_list_is_waited_for_once_files_are_reported() {
        let file = test_dir("share-drag-slow").join("a.txt");
        std::fs::write(&file, "a").unwrap();
        let slow = |takes: u64, fails| {
            let dragged = Some(vec![file.clone(); 300]);
            FakeUi { dragged, listing_takes: Duration::from_millis(takes), listing_fails: fails, ..FakeUi::default() }
        };
        let (s, rx) = share_with("share-drag-slow", true, Arc::new(slow(700, false)));
        s.send(ShareCmd::DragProbe(1));
        let word = rx.recv_timeout(Duration::from_millis(400)).expect("before the list is there");
        assert_eq!(word, ShareOut::Drag(DragOut::Dragging(1, "a.txt".into())));
        // Its drag may end only now: the list would be gone with it.
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err(), "still reading");
        assert_eq!(next(&rx), ShareOut::Drag(DragOut::Listed(1)));
        match next(&rx) {
            ShareOut::Drag(DragOut::Probed(1, Found::Files(f))) => {
                assert_eq!((f.paths.len(), f.items.len()), (300, 300))
            }
            other => panic!("{other:?}"),
        }

        let (s, rx) = share_with("share-drag-short", true, Arc::new(slow(0, true)));
        s.send(ShareCmd::DragProbe(2));
        assert!(matches!(next(&rx), ShareOut::Drag(DragOut::Dragging(2, _))));
        assert_eq!(next(&rx), ShareOut::Drag(DragOut::Listed(2)));
        let refused = Refused { name: "a.txt".into(), reason: "unreadable".into() };
        assert_eq!(next(&rx), ShareOut::Drag(DragOut::Probed(2, Found::Refused(refused))));
    }

    #[test]
    fn too_many_files_are_refused_without_waiting_for_their_list() {
        let dragged = Some(vec!["/a".into(); MAX_BATCH_FILES + 1]);
        let ui = FakeUi { dragged, listing_takes: Duration::from_secs(60), ..FakeUi::default() };
        let (s, rx) = share_with("share-drag-many", true, Arc::new(ui));
        s.send(ShareCmd::DragProbe(1));
        assert_eq!(next(&rx), ShareOut::Drag(DragOut::Dragging(1, "a".into())));
        assert_eq!(next(&rx), ShareOut::Drag(DragOut::Listed(1)));
        let refused = Refused { name: "a".into(), reason: "too_many".into() };
        assert_eq!(next(&rx), ShareOut::Drag(DragOut::Probed(1, Found::Refused(refused))));
    }

    #[test]
    fn looking_at_the_files_does_not_take_forever() {
        let wait = Duration::from_millis(20);
        let hung = || {
            thread::sleep(Duration::from_secs(2));
            Ok(())
        };
        assert_eq!(within(wait, hung), Err("timeout"));
        assert_eq!(within(Duration::from_secs(5), || Ok(1)), Ok(1));
        assert_eq!(within(Duration::from_secs(5), || Err::<(), _>("unreadable")), Err("unreadable"));
    }

    #[test]
    fn what_cannot_be_taken_over_is_not_found() {
        let file = test_dir("share-dragged").join("a.txt");
        std::fs::write(&file, "a").unwrap();
        assert!(Dragged::find(vec![file.clone()]).is_ok());
        assert_eq!(Dragged::find(vec![file.with_file_name("nope")]), Err("unreadable"));
        assert_eq!(Dragged::find(vec![file; MAX_BATCH_FILES + 1]), Err("too_many"));
    }

    #[test]
    fn the_size_of_dragged_files_covers_every_message_with_them() {
        for (count, len) in [(1, 0), (1, 1), (300, 5), (3, 20_000), (MAX_BATCH_FILES, 130)] {
            let item = DragItem { name: "n".repeat(len), dir: true };
            let found = Dragged { paths: vec!["p".repeat(len); count], items: vec![item; count] };
            let size = |n: Vec<u8>| assert!(n.len() <= found.size(), "{count} x {len}: {}", n.len());
            size(postcard::to_allocvec(&DragOut::Probed(u64::MAX, Found::Files(found.clone()))).unwrap());
            size(postcard::to_allocvec(&ShareCmd::DragSend { paths: found.paths.clone(), paused: true }).unwrap());
            size(postcard::to_allocvec(&Msg::DragStart { items: found.items.clone() }).unwrap());
        }
    }

    #[test]
    fn a_drag_is_sent_unless_paused() {
        let file = test_dir("share-drag-send-source").join("a.txt");
        std::fs::write(&file, "a").unwrap();
        let paths = vec![file.to_str().unwrap().to_string()];
        let (s, rx) = share("share-drag-send", true);
        s.send(ShareCmd::Link(Some(1)));
        s.send(ShareCmd::DragSend { paths: paths.clone(), paused: true });
        assert_eq!(next(&rx), ShareOut::ToPeer(1, Msg::DragCancel));
        assert!(quiet(&rx));
        s.send(ShareCmd::DragSend { paths, paused: false });
        let offered = std::iter::from_fn(|| Some(next(&rx))).find(|out| matches!(out, ShareOut::ToPeer(..))).unwrap();
        assert!(matches!(offered, ShareOut::ToPeer(1, Msg::FilesOffer { drag: true, .. })), "{offered:?}");
    }

    #[test]
    fn blob_messages_are_routed_by_kind_and_id() {
        use crate::protocol::FILE_ID_BIT;
        let file = BlobKind::File { batch: 0, path: "a".into() };
        assert_eq!(route(&Msg::BlobStart { id: FILE_ID_BIT | 1, kind: file, len: 1 }), Route::File);
        assert_eq!(route(&Msg::BlobStart { id: 1, kind: BlobKind::ClipboardImage, len: 1 }), Route::Image);
        for m in [
            Msg::FilesOffer { batch: 1, root: None, count: 1, total: 1, empty_dirs: vec![], clip: false, drag: false },
            Msg::FilesReply { batch: 1, accept: true, reason: None },
            Msg::FilesDone { batch: 1, sent: 1, failed: 0 },
            Msg::FilesCancel { batch: 1, reason: None },
        ] {
            assert_eq!(route(&m), Route::File, "{m:?}");
        }
        for id in [FILE_ID_BIT | 7, FILE_ID_BIT] {
            assert_eq!(route(&Msg::BlobChunk { id, data: vec![] }), Route::File);
            assert_eq!(route(&Msg::BlobAck { id, received: 0 }), Route::File);
            assert_eq!(route(&Msg::BlobEnd { id }), Route::File);
            assert_eq!(route(&Msg::BlobCancel { id }), Route::File);
        }
        for id in [1, 7, 0x7fff_ffff] {
            assert_eq!(route(&Msg::BlobChunk { id, data: vec![] }), Route::Image);
            assert_eq!(route(&Msg::BlobAck { id, received: 0 }), Route::Image);
            assert_eq!(route(&Msg::BlobEnd { id }), Route::Image);
            assert_eq!(route(&Msg::BlobCancel { id }), Route::Image);
        }
    }
}

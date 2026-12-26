//! Sending and receiving files over the chunked transfer layer (`blob`).
//!
//! Files travel in batches (`Msg::FilesOffer` ... `Msg::FilesDone`): a single file is a batch
//! of one, a folder a batch with a root folder. Files have a worker of their own, apart from
//! the clipboard's: its own receiver (which writes to disk) and sender, one batch in each
//! direction. File transfers are told from clipboard images by the top bit of their id
//! (`protocol::FILE_ID_BIT`). Progress and the outcome reach the GUI as `Event::File` and
//! `Event::Batch`.
//!
//! A drag's batch is received into the `Stage` given by `expect_drag`, not the download folder.

use crate::blob::{spawn_send_file, BlobReceiver, RecvOutcome, SendEvent, SendHandle};
use crate::dragstage::Stage;
use crate::ipc::{BatchResult, Event, FileDir, FileState};
use crate::protocol::{
    clip_within_limits, is_file_id, BlobKind, Msg, BATCH_IDLE, BLOB_ACK_TIMEOUT, FILE_ID_BIT, MAX_BATCH_BYTES,
    MAX_BATCH_DIRS, MAX_BATCH_DIRS_TOTAL, MAX_BATCH_FILES, MAX_FILE, MAX_OFFER_DIR_BYTES, OFFER_REPLY,
};
use crate::xfile;
use crate::xscan::{self, Item, ScanError};
use log::{info, warn};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

/// Second-highest id bit: set in the ids of one side of a session (see `FileSync::set_side`),
/// so the two sides never use the same id for the files and batches they send each other.
const SIDE_BIT: u32 = 0x4000_0000;

/// How often progress is reported.
const PROGRESS_EVERY: Duration = Duration::from_millis(250);

enum Cmd {
    Send {
        paths: Vec<PathBuf>,
        folder: bool,
        link: Option<Sender<Msg>>,
        paused: bool,
        /// A copied file list for the other computer's clipboard.
        clip: bool,
        /// The files of a drag.
        drag: bool,
    },
    /// Where the clipboard worker wants to hear about clipboard file lists.
    Hooks(ClipHooks),
    /// The next drag offer goes into the stage this makes.
    ExpectDrag(MakeStage),
    /// Cancel the drag being received and remove its stage, for this reason (as in `Abort`).
    DropDrag(&'static str),
    DragHook(DragHook),
    /// A `Blob*` or `Files*` message from the peer, and the link to answer on.
    Blob(Msg, Sender<Msg>),
    /// A folder scan finished (on its own thread, so a slow disk does not stall the worker).
    Scanned {
        gen: u32,
        /// As in `SendBatch`.
        folder: bool,
        result: Result<xscan::Scan, ScanError>,
        link: Sender<Msg>,
    },
    /// Which side of the session this machine is (`SessionInfo::wins_ties`).
    Side(bool),
    /// Drop everything in progress, for this reason (see `BatchResult`); "cancelled" is the
    /// user's own doing.
    Abort(&'static str),
}

/// How the file worker reaches the clipboard worker (they are separate threads).
#[derive(Clone)]
pub struct ClipHooks {
    /// A copied file list arrived whole: its top-level paths, to put on the clipboard.
    pub received: Arc<dyn Fn(Vec<PathBuf>) + Send + Sync>,
    /// Sending our copied file list failed in a way that deserves another try at the next
    /// handover (the other side was busy, paused or away).
    pub send_failed: Arc<dyn Fn() + Send + Sync>,
}

/// Told how the drag being received ended: `true` once its files are in the stage.
pub type DragHook = Arc<dyn Fn(bool) + Send + Sync>;

/// Makes the stage of a drag (`None`: it cannot), on the worker thread.
type MakeStage = Box<dyn FnOnce() -> Option<Stage> + Send>;

/// Failures of a clipboard send that the next handover should try again.
fn worth_retrying(reason: &str) -> bool {
    matches!(reason, "busy" | "paused" | "peer_paused" | "not_connected" | "timeout")
}

/// Handle to the file worker.
#[derive(Clone)]
pub struct FileSync {
    tx: Sender<Cmd>,
}

impl FileSync {
    /// Starts the worker; files are received into the download folder. (Unfinished files a
    /// crashed run left there are deleted when the first batch comes in, not before: reading
    /// the folder can make macOS ask for access to it.)
    pub fn new(events: Sender<Event>) -> FileSync {
        FileSync::new_with(events, xfile::receive_dir())
    }

    pub fn new_with(events: Sender<Event>, dir: PathBuf) -> FileSync {
        FileSync::new_with_timeouts(events, dir, BATCH_IDLE, OFFER_REPLY)
    }

    /// `batch_idle`: a received batch silent for this long is dropped; `offer_reply`: how long
    /// a sender waits for the answer to its offer.
    pub fn new_with_timeouts(
        events: Sender<Event>,
        dir: PathBuf,
        batch_idle: Duration,
        offer_reply: Duration,
    ) -> FileSync {
        FileSync::spawn(events, dir, xfile::clip_staging_dir(), batch_idle, offer_reply)
    }

    /// Like `new_with`, with the clipboard staging folder somewhere else (tests).
    #[cfg(test)]
    pub fn new_with_clip_dir(events: Sender<Event>, dir: PathBuf, clip_dir: PathBuf) -> FileSync {
        FileSync::spawn(events, dir, clip_dir, BATCH_IDLE, OFFER_REPLY)
    }

    fn spawn(
        events: Sender<Event>,
        dir: PathBuf,
        clip_dir: PathBuf,
        batch_idle: Duration,
        offer_reply: Duration,
    ) -> FileSync {
        let (tx, rx) = mpsc::channel();
        let wtx = tx.clone();
        let spawned = thread::Builder::new().name("filexfer".into()).spawn(move || {
            // What a run that ended badly left of the other computer's copied files.
            xfile::clean_clip_staging(&clip_dir);
            Worker::new(events, dir, clip_dir, batch_idle, offer_reply, wtx).run(rx)
        });
        if let Err(e) = spawned {
            warn!("file transfer disabled: {e}");
        }
        FileSync { tx }
    }

    /// Sends `paths` over `link` (`None`: not connected): each is a file, or with `folder` the
    /// first is a folder sent whole. `paused`: sharing is paused.
    pub fn send_files(&self, paths: Vec<PathBuf>, folder: bool, link: Option<Sender<Msg>>, paused: bool) {
        let _ = self.tx.send(Cmd::Send { paths, folder, link, paused, clip: false, drag: false });
    }

    /// Sends the copied file list `paths` (files and folders) over `link` to the other
    /// computer's clipboard.
    pub fn send_clip(&self, paths: Vec<PathBuf>, link: Sender<Msg>) {
        let cmd = Cmd::Send { paths, folder: false, link: Some(link), paused: false, clip: true, drag: false };
        let _ = self.tx.send(cmd);
    }

    /// Sends the dragged `paths` (files and folders) over `link`, after the `DragStart` with
    /// their `xscan::drag_items`. If not all of them arrive, `Msg::DragCancel` follows, once.
    pub fn send_drag(&self, paths: Vec<PathBuf>, link: Sender<Msg>) {
        let cmd = Cmd::Send { paths, folder: false, link: Some(link), paused: false, clip: false, drag: true };
        let _ = self.tx.send(cmd);
    }

    /// Tells the worker how to reach the clipboard worker.
    pub fn set_clip_hooks(&self, hooks: ClipHooks) {
        let _ = self.tx.send(Cmd::Hooks(hooks));
    }

    /// A new drag began: the next drag offer is received into the stage `make` returns (`None`:
    /// none could be made). `make` runs on the worker, so it may touch the disk, and before any
    /// offer passed in after this call. An older drag still waiting or being received is
    /// cancelled without a word to the drag hook, and a filled stage is no longer `drop_drag`'s
    /// to remove.
    pub fn expect_drag(&self, make: impl FnOnce() -> Option<Stage> + Send + 'static) {
        let _ = self.tx.send(Cmd::ExpectDrag(Box::new(make)));
    }

    /// Cancels the drag being received and removes its stage, also one already filled (the
    /// drop was not taken). The drag hook is not called. Unless `reason` is "cancelled", the
    /// drag failed for it, and the user is told.
    pub fn drop_drag(&self, reason: &'static str) {
        let _ = self.tx.send(Cmd::DropDrag(reason));
    }

    /// `done` is called once for each expected stage that reaches an end by itself.
    pub fn set_drag_hook(&self, done: DragHook) {
        let _ = self.tx.send(Cmd::DragHook(done));
    }

    /// A `Blob*` or `Files*` message of a file transfer; `reply` is the link to the peer.
    pub fn blob_msg(&self, m: Msg, reply: Sender<Msg>) {
        let _ = self.tx.send(Cmd::Blob(m, reply));
    }

    /// Tells the worker which side of the session this is; the two sides of a session must
    /// differ (`first` is `SessionInfo::wins_ties`). Call it when a session starts.
    pub fn set_side(&self, first: bool) {
        let _ = self.tx.send(Cmd::Side(first));
    }

    /// Connection lost or sharing paused: cancel what is in progress.
    pub fn abort(&self, reason: &'static str) {
        let _ = self.tx.send(Cmd::Abort(reason));
    }

    /// The user cancels the batches in progress, sending and receiving.
    pub fn cancel(&self) {
        self.abort("cancelled");
    }
}

/// The file being sent.
struct Outgoing {
    id: u32,
    total: u64,
    handle: SendHandle,
    /// The most the receiver has acknowledged; `None` before its first acknowledgement.
    acked: Option<u64>,
    /// When the sender thread was first seen to be done (waiting for the last acknowledgement).
    sent_all_at: Option<Instant>,
    name: String,
}

/// The batch being sent.
struct SendBatch {
    id: u32,
    link: Sender<Msg>,
    /// The folder's name or the first file's.
    name: String,
    /// A folder is sent, or for a drag, its first item is one.
    folder: bool,
    count: u32,
    clip: bool,
    drag: bool,
    /// Folders that could not be listed: each counts as one thing that did not go.
    unreadable: u32,
    queue: VecDeque<Item>,
    /// Since when the offer waits for an answer; `None` once it was accepted.
    offered_at: Option<Instant>,
    /// Files started so far.
    index: u32,
    ok: u32,
    failed: u32,
    cur: Option<Outgoing>,
}

/// A batch being listed, before it is offered.
struct Scanning {
    gen: u32,
    /// The name shown.
    name: String,
    folder: bool,
    /// A clipboard file list.
    clip: bool,
    /// The link of a drag, to tell that its files will not come.
    drag: Option<Sender<Msg>>,
}

/// A `Msg::FilesOffer` as the receiver takes it.
struct Offer {
    batch: u32,
    root: Option<String>,
    count: u32,
    total: u64,
    empty_dirs: Vec<String>,
    clip: bool,
    drag: bool,
}

/// The batch being received.
struct RecvBatch {
    id: u32,
    clip: bool,
    /// The stage of a drag's batch.
    drag: Option<Stage>,
    /// The first dragged item is a folder.
    folder_drag: bool,
    /// The drag hook is not told how this one ends: the caller dropped it.
    quiet: bool,
    /// The root folder made for it, if it has one.
    root: Option<PathBuf>,
    /// The root folder's name as offered (sanitized), or the first file's.
    name: String,
    count: u32,
    total: u64,
    /// Files started and bytes announced so far, against `count` and `total`.
    files: u32,
    bytes: u64,
    /// Folders made so far, against `MAX_BATCH_DIRS_TOTAL`.
    dirs: usize,
    ok: u32,
    failed: u32,
    saved: Option<PathBuf>,
    last_msg: Instant,
}

struct Worker {
    events: Sender<Event>,
    dir: PathBuf,
    side_bit: u32,
    /// Leftover temporary files were looked for (once, before the first batch is received).
    cleaned: bool,
    receiver: BlobReceiver,
    recv: Option<RecvBatch>,
    send: Option<SendBatch>,
    next_id: u32,
    next_batch: u32,
    /// Where to answer the peer (the link of the last message from it), for timeouts.
    reply: Option<Sender<Msg>>,
    last_report: Instant,
    batch_idle: Duration,
    offer_reply: Duration,
    /// Our own queue, for the results of scans.
    tx: Sender<Cmd>,
    hooks: Option<ClipHooks>,
    /// The last copied file list that arrived whole: what the clipboard points at. It goes
    /// when the next one has arrived whole, not before.
    prev_clip: Option<PathBuf>,
    /// Where clipboard files are received.
    clip_dir: PathBuf,
    /// The scan in progress.
    scanning: Option<Scanning>,
    scan_gen: u32,
    /// The stage waiting for its drag offer.
    expected: Option<Stage>,
    /// The last filled stage: the drop may still be reading it, so only `drop_drag` removes it.
    filled: Option<Stage>,
    drag_hook: Option<DragHook>,
}

fn file_event(dir: FileDir, name: &str, state: FileState, index: u32, count: u32) -> Event {
    Event::File { dir, name: name.to_string(), state, index, count }
}

/// A reason the other computer gave: its pause is not ours (ours makes no notification).
fn peer_reason(reason: String) -> String {
    if reason == "paused" {
        "peer_paused".into()
    } else {
        reason
    }
}

/// The outcome of a batch this side ends for `reason`; "cancelled" is the user's own doing.
fn ended_by(reason: &str) -> BatchResult {
    if reason == "cancelled" {
        BatchResult::Cancelled
    } else {
        BatchResult::Failed { reason: reason.to_string() }
    }
}

/// What a drag is shown as: the name of its first item, and whether that is a folder.
fn first_item(stage: &Stage) -> (String, bool) {
    let first = stage.items().into_iter().next();
    let name = |p: PathBuf| p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    first.map(|(path, dir)| (name(path), dir)).unwrap_or_default()
}

/// Tells the other computer that the dragged files will not come.
fn cancel_drag(link: &Sender<Msg>) {
    let _ = link.send(Msg::DragCancel);
}

fn last_component(rel: &str) -> String {
    rel.rsplit('/').next().unwrap_or(rel).to_string()
}

impl Worker {
    fn new(
        events: Sender<Event>,
        dir: PathBuf,
        clip_dir: PathBuf,
        batch_idle: Duration,
        offer_reply: Duration,
        tx: Sender<Cmd>,
    ) -> Worker {
        Worker {
            events,
            receiver: BlobReceiver::with_files(MAX_FILE, dir.clone()),
            dir,
            side_bit: 0,
            cleaned: false,
            recv: None,
            send: None,
            next_id: 1,
            next_batch: 1,
            reply: None,
            last_report: Instant::now(),
            batch_idle,
            offer_reply,
            tx,
            hooks: None,
            prev_clip: None,
            clip_dir,
            scanning: None,
            scan_gen: 0,
            expected: None,
            filled: None,
            drag_hook: None,
        }
    }

    fn run(mut self, rx: Receiver<Cmd>) {
        loop {
            match rx.recv_timeout(PROGRESS_EVERY) {
                Ok(cmd) => {
                    self.handle(cmd);
                    self.pump_send();
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    self.abort("cancelled");
                    return;
                }
            }
            if self.last_report.elapsed() >= PROGRESS_EVERY {
                self.tick();
            }
        }
    }

    fn batch_event(&self, dir: FileDir, name: &str, folder: bool, c: [u32; 3], result: BatchResult, kind: [bool; 2]) {
        let [count, ok, failed] = c;
        let [clip, drag] = kind;
        if let (true, FileDir::Send, BatchResult::Failed { reason }, Some(h)) = (clip, dir, &result, &self.hooks) {
            if worth_retrying(reason) {
                (h.send_failed)();
            }
        }
        let _ = self.events.send(Event::Batch {
            dir,
            name: name.to_string(),
            folder,
            count,
            ok,
            failed,
            result,
            clip,
            drag,
        });
    }

    fn handle(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Send { paths, folder, link, paused, clip, drag } => {
                self.start_send(paths, folder, link, paused, clip, drag)
            }
            Cmd::Hooks(h) => self.hooks = Some(h),
            Cmd::ExpectDrag(make) => {
                self.filled = None; // the drop it was for is over: left to the cleanup by age
                self.cancel_drag_recv("cancelled");
                if let Some(old) = std::mem::replace(&mut self.expected, make()) {
                    old.discard();
                }
            }
            Cmd::DropDrag(reason) => self.drop_drag(reason),
            Cmd::DragHook(hook) => self.drag_hook = Some(hook),
            Cmd::Blob(msg, reply) => {
                self.reply = Some(reply.clone());
                if let Some(b) = self.recv.as_mut() {
                    b.last_msg = Instant::now();
                }
                self.on_blob(msg, &reply);
            }
            Cmd::Scanned { gen, folder, result, link } => self.finish_send(gen, folder, result, link),
            Cmd::Side(first) => self.side_bit = if first { SIDE_BIT } else { 0 },
            Cmd::Abort(reason) => self.abort(reason),
        }
    }

    // ---- sending ----

    fn start_send(
        &mut self,
        paths: Vec<PathBuf>,
        folder: bool,
        link: Option<Sender<Msg>>,
        paused: bool,
        clip: bool,
        drag: bool,
    ) {
        let name =
            paths.first().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let dragged = link.clone().filter(|_| drag);
        let fail = |w: &Worker, reason: &str| {
            dragged.iter().for_each(cancel_drag);
            let result = BatchResult::Failed { reason: reason.into() };
            w.batch_event(FileDir::Send, &name, folder, [0, 0, 0], result, [clip, drag])
        };
        let Some(link) = link else { return fail(self, "not_connected") };
        if paused {
            return fail(self, "paused");
        }
        if self.send.is_some() || self.scanning.is_some() {
            return fail(self, "busy");
        }
        self.scan_gen = self.scan_gen.wrapping_add(1);
        let gen = self.scan_gen;
        let (tx, scan_link) = (self.tx.clone(), link);
        let spawned = thread::Builder::new().name("filexfer-scan".into()).spawn(move || {
            let result = match (clip, drag) {
                (_, true) => xscan::scan_drag(&paths),
                (true, _) => xscan::scan_clip(&paths),
                _ => xscan::scan(&paths, folder),
            };
            let folder = if drag { paths.first().is_some_and(|p| p.is_dir()) } else { folder };
            let _ = tx.send(Cmd::Scanned { gen, folder, result, link: scan_link });
        });
        match spawned {
            Ok(_) => self.scanning = Some(Scanning { gen, name, folder, clip, drag: dragged }),
            Err(_) => fail(self, "unreadable"),
        }
    }

    /// The scan is done: offers the batch, unless it was cancelled meanwhile.
    fn finish_send(&mut self, gen: u32, folder: bool, result: Result<xscan::Scan, ScanError>, link: Sender<Msg>) {
        let Some(Scanning { name, clip, drag, .. }) = self.scanning.take_if(|s| s.gen == gen) else { return };
        let drag = drag.is_some();
        let fail = |w: &Worker, reason: &str| {
            if drag {
                cancel_drag(&link);
            }
            let result = BatchResult::Failed { reason: reason.into() };
            w.batch_event(FileDir::Send, &name, folder, [0, 0, 0], result, [clip, drag])
        };
        let scan = match result {
            Ok(s) => s,
            Err(ScanError::Unreadable) => return fail(self, "unreadable"),
            Err(ScanError::Links) => return fail(self, "links"),
            Err(ScanError::TooMany | ScanError::TooLarge(_)) if clip => return fail(self, "clip_too_large"),
            Err(ScanError::TooMany) => return fail(self, "too_many"),
            Err(ScanError::TooLarge(_)) => return fail(self, "too_large"),
        };
        if clip && !clip_within_limits(scan.items.len(), scan.total) {
            return fail(self, "clip_too_large");
        }
        if (clip || drag) && scan.unreadable_dirs > 0 {
            // The other side would paste or drop a copy with a hole in it and think it was whole.
            return fail(self, "unreadable");
        }
        if drag && scan.unreadable_entries > 0 {
            return fail(self, "unreadable"); // one missing file means no drop
        }
        if scan.skipped_links > 0 {
            info!("file transfer: {} symbolic link(s) not sent", scan.skipped_links);
        }
        let id = self.side_bit | (self.next_batch & !(FILE_ID_BIT | SIDE_BIT));
        self.next_batch = self.next_batch.wrapping_add(1);
        let count = scan.items.len() as u32;
        let root = scan.root.clone().filter(|_| !drag); // "drag" is no name to show
        let shown = root.or_else(|| scan.items.first().filter(|_| !drag).map(|i| last_component(&i.rel)));
        let shown = shown.unwrap_or(name.clone());
        info!("file transfer: offering {count} file(s), {} bytes", scan.total);
        let _ = link.send(Msg::FilesOffer {
            batch: id,
            root: scan.root.clone(),
            count,
            total: scan.total,
            empty_dirs: scan.empty_dirs,
            clip,
            drag,
        });
        let first = scan.items.first().map(|i| last_component(&i.rel)).unwrap_or_default();
        let _ = self.events.send(file_event(
            FileDir::Send,
            &first,
            FileState::Progress { done: 0, total: 0 },
            1,
            count.max(1),
        ));
        self.send = Some(SendBatch {
            id,
            link,
            name: shown,
            folder: if drag { folder } else { scan.root.is_some() },
            count,
            clip,
            drag,
            unreadable: scan.unreadable_dirs,
            queue: scan.items.into(),
            offered_at: Some(Instant::now()),
            index: 0,
            ok: 0,
            failed: 0,
            cur: None,
        });
    }

    /// Moves the sending batch along: times out an unanswered offer, reaps the finished
    /// file, starts the next one, and ends the batch after the last.
    fn pump_send(&mut self) {
        loop {
            let Some(b) = self.send.as_mut() else { return };
            if let Some(at) = b.offered_at {
                if at.elapsed() > self.offer_reply {
                    let _ = b.link.send(Msg::FilesCancel { batch: b.id, reason: Some("timeout".into()) });
                    return self.end_send(BatchResult::Failed { reason: "timeout".into() });
                }
                return;
            }
            if let Some(o) = b.cur.as_mut() {
                if !o.handle.is_finished() {
                    return;
                }
                // A file counts as sent only when the receiver has acknowledged all of it;
                // its last acknowledgement may be late, but not later than `BLOB_ACK_TIMEOUT`.
                let sent = if !o.handle.completed() {
                    Some(false)
                } else if o.acked.is_some_and(|a| a >= o.total) {
                    Some(true)
                } else if o.sent_all_at.get_or_insert_with(Instant::now).elapsed() > BLOB_ACK_TIMEOUT {
                    Some(false)
                } else {
                    None
                };
                match sent {
                    None => return,
                    Some(true) => {
                        b.ok += 1;
                        b.cur = None;
                    }
                    Some(false) if o.handle.read_failed() => {
                        // The file shrank or vanished (the sender thread told the receiver):
                        // only this file is lost.
                        warn!("file transfer: {} could not be read to its end, skipped", o.name);
                        b.failed += 1;
                        b.cur = None;
                    }
                    Some(false) => {
                        // The link gave up on the file: nothing is getting through.
                        let o = b.cur.take().expect("checked above");
                        let _ = b.link.send(Msg::BlobCancel { id: o.id });
                        let _ = b.link.send(Msg::FilesCancel { batch: b.id, reason: Some("timeout".into()) });
                        return self.end_send(BatchResult::Failed { reason: "timeout".into() });
                    }
                }
                continue;
            }
            let Some(item) = b.queue.pop_front() else {
                let _ = b.link.send(Msg::FilesDone { batch: b.id, sent: b.ok, failed: b.failed });
                return self.end_send(BatchResult::Done { path: None });
            };
            let file = std::fs::File::open(&item.path).ok().filter(|f| f.metadata().is_ok_and(|m| m.len() == item.len));
            let Some(file) = file else {
                warn!("file transfer: cannot read {}, skipped", item.path.display());
                b.failed += 1;
                continue;
            };
            let id = FILE_ID_BIT | self.side_bit | (self.next_id & !(FILE_ID_BIT | SIDE_BIT));
            self.next_id = self.next_id.wrapping_add(1);
            let handle = spawn_send_file(id, b.id, item.rel.clone(), file, item.len, b.link.clone());
            b.index += 1;
            let name = last_component(&item.rel);
            let _ = self.events.send(file_event(
                FileDir::Send,
                &name,
                FileState::Progress { done: 0, total: item.len },
                b.index,
                b.count,
            ));
            b.cur = Some(Outgoing { id, total: item.len, handle, acked: None, sent_all_at: None, name });
            return;
        }
    }

    fn end_send(&mut self, result: BatchResult) {
        let Some(b) = self.send.take() else { return };
        if let Some(o) = &b.cur {
            o.handle.event(SendEvent::Cancel);
        }
        if let BatchResult::Done { .. } = result {
            info!("file transfer: sent {} ({} ok, {} failed)", b.name, b.ok, b.failed);
        }
        let counts = [b.count + b.unreadable, b.ok, b.failed + b.unreadable];
        if b.drag && !(matches!(result, BatchResult::Done { .. }) && counts[2] == 0) {
            cancel_drag(&b.link);
        }
        self.batch_event(FileDir::Send, &b.name, b.folder, counts, result, [b.clip, b.drag]);
    }

    // ---- messages ----

    fn on_blob(&mut self, msg: Msg, reply: &Sender<Msg>) {
        let now = Instant::now();
        match msg {
            Msg::BlobAck { id, received } => {
                if let Some(o) = self.send.as_mut().and_then(|b| b.cur.as_mut()).filter(|o| o.id == id) {
                    o.acked = Some(o.acked.map_or(received, |a| a.max(received)));
                    o.handle.event(SendEvent::Ack(received));
                }
            }
            Msg::BlobCancel { id } => {
                // The receiver dropped the file we are sending: skip it, the batch goes on.
                if let Some(b) = self.send.as_mut().filter(|b| b.cur.as_ref().is_some_and(|o| o.id == id)) {
                    let o = b.cur.take().expect("checked above");
                    o.handle.event(SendEvent::Cancel);
                    b.failed += 1;
                    warn!("file transfer: the receiver dropped {}", o.name);
                }
                if self.receiver.active_id() == Some(id) {
                    self.receiver.on_cancel(id);
                }
            }
            Msg::BlobStart { id, kind, len } => self.on_start(id, kind, len, reply, now),
            Msg::BlobChunk { id, data } => {
                let outcome = self.receiver.on_chunk(id, &data, now);
                self.answer(id, outcome, reply);
            }
            Msg::BlobEnd { id } => {
                let outcome = self.receiver.on_end(id);
                self.answer(id, outcome, reply);
            }
            Msg::FilesOffer { batch, root, count, total, empty_dirs, clip, drag } => {
                self.on_offer(Offer { batch, root, count, total, empty_dirs, clip, drag }, reply)
            }
            Msg::FilesReply { batch, accept, reason } => {
                let waiting = self.send.as_ref().is_some_and(|b| b.id == batch && b.offered_at.is_some());
                if waiting && accept {
                    if let Some(b) = self.send.as_mut() {
                        b.offered_at = None;
                    }
                } else if waiting {
                    let reason = peer_reason(reason.unwrap_or_else(|| "refused".into()));
                    self.end_send(BatchResult::Failed { reason });
                }
            }
            Msg::FilesDone { batch, failed, .. } => {
                if self.recv.as_ref().is_some_and(|b| b.id == batch) {
                    self.end_recv(BatchResult::Done { path: None }, failed);
                }
            }
            Msg::FilesCancel { batch, reason } => {
                // No reason or "cancelled": a user cancelled. Anything else is a failure.
                let result = match reason.filter(|r| r != "cancelled") {
                    None => BatchResult::Cancelled,
                    Some(reason) => BatchResult::Failed { reason: peer_reason(reason) },
                };
                if self.recv.as_ref().is_some_and(|b| b.id == batch) {
                    self.end_recv(result.clone(), 0);
                }
                if self.send.as_ref().is_some_and(|b| b.id == batch) {
                    self.end_send(result);
                }
            }
            _ => {}
        }
    }

    // ---- receiving ----

    /// A batch is offered: opens it and accepts, or refuses it with the reason.
    fn on_offer(&mut self, offer: Offer, reply: &Sender<Msg>) {
        let (batch, drag) = (offer.batch, offer.drag);
        let reason = self.open_recv(offer).err();
        let accept = reason.is_none();
        let _ = reply.send(Msg::FilesReply { batch, accept, reason: reason.map(String::from) });
        if drag && !accept {
            self.fail_expected();
        }
    }

    /// The expected stage gets no batch: removes it and says so.
    fn fail_expected(&mut self) {
        if let Some(stage) = self.expected.take() {
            stage.discard();
            self.drag_done(false);
        }
    }

    fn drag_done(&self, ok: bool) {
        if let Some(hook) = &self.drag_hook {
            hook(ok);
        }
    }

    /// Makes what the offered batch is received into.
    fn open_recv(&mut self, offer: Offer) -> Result<(), &'static str> {
        let Offer { batch, root, count, total, empty_dirs, clip, drag } = offer;
        if self.recv.is_some() || self.receiver.active_id().is_some() {
            return Err("busy");
        }
        if clip && (root.is_none() || drag) {
            return Err("invalid"); // a copied list always comes in its folder, and is no drag
        }
        // A drag's batch goes into the stage made for it, with no folder of its own.
        let staged = self.expected.as_ref().filter(|_| drag).map(Stage::incoming);
        if drag && staged.is_none() {
            return Err("cancelled"); // given up here while the other side was still listing it
        }
        let root = root.filter(|_| !drag);
        if clip && !clip_within_limits(count as usize, total) {
            return Err("too_many");
        }
        let dir_bytes: usize = empty_dirs.iter().map(|d| d.len() + 8).sum();
        if count as usize > MAX_BATCH_FILES || empty_dirs.len() > MAX_BATCH_DIRS || dir_bytes > MAX_OFFER_DIR_BYTES {
            return Err("too_many");
        }
        if total > MAX_BATCH_BYTES {
            return Err("too_many"); // "too many files or too big"
        }
        let dirs: Option<Vec<Vec<String>>> = empty_dirs.iter().map(|d| xfile::safe_components(d)).collect();
        let Some(dirs) = dirs else { return Err("invalid") };
        if !drag && root.is_none() && (count == 0 || !dirs.is_empty()) {
            return Err("invalid");
        }
        if !clip && !drag && !self.cleaned {
            self.cleaned = true;
            xfile::clean_stale(&self.dir);
        }
        if clip {
            // The copy that is here stays (the clipboard may point at it) until this one is whole.
            if let Err(e) = std::fs::create_dir_all(&self.clip_dir) {
                warn!("file transfer: cannot make the clipboard folder: {e}");
                return Err("disk");
            }
        }
        let parent = if clip { self.clip_dir.clone() } else { self.dir.clone() };
        let (root_path, name) = match &root {
            Some(r) => {
                let name = xfile::sanitize_name(r);
                match xfile::claim_dir(&parent, &name) {
                    Ok(p) => (Some(p), name),
                    Err(e) => {
                        warn!("file transfer: cannot create the folder for {name}: {e}");
                        return Err("disk");
                    }
                }
            }
            None => (None, String::new()),
        };
        let mut made = 0;
        if let Some(rp) = staged.as_ref().or(root_path.as_ref()) {
            for d in &dirs {
                let n = xfile::ensure_subdir_n(rp, d).map(|(_, n)| n);
                made += n.as_ref().copied().unwrap_or(0);
                if n.is_err() || made > MAX_BATCH_DIRS_TOTAL {
                    if let Some(made_here) = &root_path {
                        let _ = std::fs::remove_dir_all(made_here); // made a moment ago: only our folders in it
                    }
                    return Err(if n.is_err() { "disk" } else { "too_many" });
                }
            }
        }
        info!("file transfer: receiving {count} file(s), {total} bytes");
        // (end_recv puts it back.) Beside the target, so that the finished file can be renamed.
        if let Some(incoming) = staged {
            self.receiver.set_part_dir(incoming);
        } else if clip {
            self.receiver.set_part_dir(self.clip_dir.clone());
        }
        let drag = self.expected.take_if(|_| drag);
        // Named after what was dragged, as on the sending side.
        let (name, folder_drag) = drag.as_ref().map_or((name, false), first_item);
        self.recv = Some(RecvBatch {
            id: batch,
            clip,
            drag,
            folder_drag,
            quiet: false,
            root: root_path,
            name,
            count,
            total,
            files: 0,
            bytes: 0,
            dirs: made,
            ok: 0,
            failed: 0,
            saved: None,
            last_msg: Instant::now(),
        });
        Ok(())
    }

    /// A file of the open batch starts coming in: refuses it (that file only) or starts
    /// receiving it into its place below the batch's folder.
    fn on_start(&mut self, id: u32, kind: BlobKind, len: u64, reply: &Sender<Msg>, now: Instant) {
        let cancel = || {
            let _ = reply.send(Msg::BlobCancel { id });
        };
        let BlobKind::File { batch, path } = &kind else { return cancel() };
        let busy = self.receiver.active_id().is_some();
        let Some(b) = self.recv.as_mut().filter(|b| b.id == *batch) else { return cancel() };
        if !is_file_id(id) || busy {
            return cancel(); // not ours, or busy: the transfer running now carries on
        }
        if b.files >= b.count {
            // More files than were offered: the sender is broken, drop the whole batch.
            let _ = reply.send(Msg::FilesCancel { batch: b.id, reason: Some("invalid".into()) });
            cancel();
            return self.end_recv(BatchResult::Failed { reason: "invalid".into() }, 0);
        }
        b.files += 1;
        b.bytes = b.bytes.saturating_add(len);
        if len > MAX_FILE || b.bytes > b.total {
            b.failed += 1;
            return cancel();
        }
        let Some(mut comps) = xfile::safe_components(path) else {
            b.failed += 1;
            return cancel();
        };
        let name = comps.pop().expect("a safe path has a component");
        let base = match (b.drag.as_ref().map(Stage::incoming).or_else(|| b.root.clone()), comps.is_empty()) {
            (Some(root), _) => root,
            (None, true) => self.dir.clone(),
            (None, false) => {
                b.failed += 1;
                return cancel(); // folders need a root
            }
        };
        let target = match xfile::ensure_subdir_n(&base, &comps) {
            Ok((t, made)) => {
                b.dirs += made;
                if b.dirs > MAX_BATCH_DIRS_TOTAL {
                    // A sender making this many folders is not sending a folder: drop it all.
                    let _ = reply.send(Msg::FilesCancel { batch: b.id, reason: Some("too_many".into()) });
                    cancel();
                    return self.end_recv(BatchResult::Failed { reason: "too_many".into() }, 0);
                }
                t
            }
            Err(e) => {
                warn!("file transfer: cannot make the folder for {name}: {e}");
                b.failed += 1;
                return cancel();
            }
        };
        self.receiver.set_final_dir(target);
        match self.receiver.on_start(id, BlobKind::File { batch: *batch, path: name.clone() }, len, now) {
            RecvOutcome::None => {
                info!("file transfer: receiving {name} ({len} bytes)");
                if b.name.is_empty() {
                    b.name = name;
                }
            }
            _ => {
                b.failed += 1;
                cancel();
            }
        }
    }

    /// Does what the receiver asks for after a message of transfer `id`.
    fn answer(&mut self, id: u32, outcome: RecvOutcome, reply: &Sender<Msg>) {
        match outcome {
            RecvOutcome::None | RecvOutcome::Done(_) => {}
            RecvOutcome::Ack(received) => {
                let _ = reply.send(Msg::BlobAck { id, received });
            }
            RecvOutcome::Cancel | RecvOutcome::SaveFailed => {
                let _ = reply.send(Msg::BlobCancel { id });
                if let Some(b) = self.recv.as_mut() {
                    b.failed += 1;
                }
            }
            RecvOutcome::FileDone { name, path, len } => {
                info!("file transfer: received {name} ({len} bytes)");
                // The sender counts the file as sent only on this: all of it is saved.
                let _ = reply.send(Msg::BlobAck { id, received: len });
                if let Some(b) = self.recv.as_mut() {
                    b.ok += 1;
                    b.saved = Some(path);
                }
            }
        }
    }

    /// Ends the received batch. `peer_failed` is the number of failures the sender counted
    /// (it counts ours too, so the larger of the two is the truth).
    fn end_recv(&mut self, result: BatchResult, peer_failed: u32) {
        let Some(mut b) = self.recv.take() else { return };
        self.receiver.reset();
        self.receiver.set_part_dir(self.dir.clone());
        let stage = b.drag.take();
        let drag = stage.is_some();
        let mut result = match result {
            BatchResult::Done { .. } if drag => BatchResult::Done { path: None },
            BatchResult::Done { .. } => {
                let path = match (&b.root, b.ok) {
                    (Some(root), _) => root.clone(),
                    (None, 1) => b.saved.clone().unwrap_or_else(|| self.dir.clone()),
                    (None, _) => self.dir.clone(),
                };
                BatchResult::Done { path: Some(path.to_string_lossy().into_owned()) }
            }
            other => other,
        };
        let mut failed = b.failed.max(peer_failed);
        if drag && matches!(result, BatchResult::Done { .. }) {
            failed = failed.max(b.count.saturating_sub(b.ok)); // all or nothing: none may be missing
        }
        let mut filled = false;
        if let Some(stage) = stage {
            if matches!(result, BatchResult::Done { .. }) && failed == 0 && b.ok == b.count {
                match stage.fill() {
                    Ok(()) => {
                        filled = true;
                        self.filled = Some(stage);
                    }
                    Err(e) => {
                        warn!("file transfer: cannot fill the dragged files: {e}");
                        stage.discard();
                        result = BatchResult::Failed { reason: "disk".into() };
                    }
                }
            } else {
                stage.discard();
            }
        }
        let whole = b.clip && matches!(result, BatchResult::Done { .. }) && failed == 0 && b.ok == b.count;
        // Nothing arrived (its folder is empty or holds only empty folders of ours), or a copied
        // list that is not whole: not left behind.
        let drop_root = if b.clip { !whole } else { !matches!(result, BatchResult::Done { .. }) && b.ok == 0 };
        if let (true, Some(root)) = (drop_root, &b.root) {
            let _ = std::fs::remove_dir_all(root);
        }
        let folder = b.root.is_some() || b.folder_drag;
        self.batch_event(FileDir::Recv, &b.name, folder, [b.count, b.ok, failed], result, [b.clip, drag]);
        if drag && !b.quiet {
            self.drag_done(filled);
        }
        if let (true, Some(root), Some(h)) = (whole, &b.root, &self.hooks) {
            // Only a whole copy is put on the clipboard; half of one would paste as if it were all.
            let mut paths: Vec<PathBuf> =
                std::fs::read_dir(root).into_iter().flatten().flatten().map(|e| e.path()).collect();
            paths.sort();
            (h.received)(paths);
            // The copy before this one is no longer what the clipboard points at.
            if let Some(old) = self.prev_clip.replace(root.clone()).filter(|old| old != root) {
                let _ = std::fs::remove_dir_all(old);
            }
        }
    }

    fn tick(&mut self) {
        self.last_report = Instant::now();
        self.pump_send();
        if let Some(b) = &self.send {
            if let Some(o) = &b.cur {
                let state = FileState::Progress { done: o.handle.sent(), total: o.total };
                let _ = self.events.send(file_event(FileDir::Send, &o.name, state, b.index, b.count));
            }
        }
        if let Some((_, name, done, total)) = self.receiver.progress() {
            let (index, count) = self.recv.as_ref().map_or((1, 1), |b| (b.files.max(1), b.count.max(1)));
            let _ =
                self.events.send(file_event(FileDir::Recv, &name, FileState::Progress { done, total }, index, count));
        }
        if let Some(id) = self.receiver.check_stall(Instant::now()) {
            warn!("file transfer: nothing received for a while, file dropped");
            if let Some(reply) = &self.reply {
                let _ = reply.send(Msg::BlobCancel { id });
            }
            if let Some(b) = self.recv.as_mut() {
                b.failed += 1;
            }
        }
        if self.recv.as_ref().is_some_and(|b| b.last_msg.elapsed() > self.batch_idle) {
            warn!("file transfer: the sender went quiet, batch dropped");
            if let (Some(reply), Some(b)) = (&self.reply, &self.recv) {
                let _ = reply.send(Msg::FilesCancel { batch: b.id, reason: Some("timeout".into()) });
            }
            self.end_recv(BatchResult::Failed { reason: "timeout".into() }, 0);
        }
    }

    fn abort(&mut self, reason: &str) {
        if let Some(Scanning { name, folder, clip, drag, .. }) = self.scanning.take() {
            drag.iter().for_each(cancel_drag);
            self.batch_event(FileDir::Send, &name, folder, [0, 0, 0], ended_by(reason), [clip, drag.is_some()]);
        }
        if let Some(b) = self.send.as_mut() {
            if let Some(o) = b.cur.take() {
                o.handle.event(SendEvent::Cancel);
                // The sender thread says so itself while it runs; once it is done, we do.
                let _ = b.link.send(Msg::BlobCancel { id: o.id });
            }
            let _ = b.link.send(Msg::FilesCancel { batch: b.id, reason: Some(reason.to_string()) });
            self.end_send(ended_by(reason));
        }
        self.cancel_recv(reason);
        self.fail_expected();
    }

    /// Ends the received batch from this side and tells the sender.
    fn cancel_recv(&mut self, reason: &str) {
        let Some(b) = &self.recv else { return };
        if let Some(reply) = &self.reply {
            // The batch first: told of the file alone, the sender would carry on without it.
            let _ = reply.send(Msg::FilesCancel { batch: b.id, reason: Some(reason.to_string()) });
            if let Some(id) = self.receiver.active_id() {
                let _ = reply.send(Msg::BlobCancel { id });
            }
        }
        self.end_recv(ended_by(reason), 0);
    }

    fn drop_drag(&mut self, reason: &str) {
        let receiving = self.recv.as_ref().is_some_and(|b| b.drag.is_some());
        let stages: Vec<Stage> = [self.expected.take(), self.filled.take()].into_iter().flatten().collect();
        let first = stages.first().map(first_item);
        stages.into_iter().for_each(Stage::discard);
        self.cancel_drag_recv(reason);
        // Being received, the end of its batch has said so. A cancel is no news.
        if let (Some((name, folder)), false, true) = (first, receiving, reason != "cancelled") {
            self.batch_event(FileDir::Recv, &name, folder, [0, 0, 0], ended_by(reason), [false, true]);
        }
    }

    /// Cancels a drag being received, without telling the drag hook.
    fn cancel_drag_recv(&mut self, reason: &str) {
        if let Some(b) = self.recv.as_mut().filter(|b| b.drag.is_some()) {
            b.quiet = true;
            self.cancel_recv(reason);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{DragItem, BLOB_CHUNK, MAX_CLIP_FILES_BYTES, MAX_CLIP_FILES_COUNT};
    use std::path::Path;

    type Batch = (FileDir, String, bool, u32, u32, u32, BatchResult);

    /// The next `Event::Batch` within `secs`, skipping progress.
    fn final_batch(rx: &Receiver<Event>, secs: u64) -> Batch {
        let end = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < end {
            if let Ok(Event::Batch { dir, name, folder, count, ok, failed, result, .. }) =
                rx.recv_timeout(Duration::from_millis(50))
            {
                return (dir, name, folder, count, ok, failed, result);
            }
        }
        panic!("no batch event");
    }

    /// Every file event seen within `ms`.
    fn file_events(rx: &Receiver<Event>, ms: u64) -> Vec<(FileDir, String, FileState, u32, u32)> {
        let end = Instant::now() + Duration::from_millis(ms);
        let mut v = Vec::new();
        while Instant::now() < end {
            if let Ok(Event::File { dir, name, state, index, count }) = rx.recv_timeout(Duration::from_millis(30)) {
                v.push((dir, name, state, index, count));
            }
        }
        v
    }

    fn no_batch_within(rx: &Receiver<Event>, ms: u64) -> bool {
        let end = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < end {
            if let Ok(Event::Batch { .. }) = rx.recv_timeout(Duration::from_millis(30)) {
                return false;
            }
        }
        true
    }

    fn write_file(dir: &Path, rel: &str, len: usize) -> PathBuf {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, (0..len).map(|i| (i % 251) as u8).collect::<Vec<_>>()).unwrap();
        path
    }

    fn no_part_files(dir: &Path) -> bool {
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
                if e.file_name().to_string_lossy().ends_with(".lkvm-part") {
                    return false;
                }
                if e.path().is_dir() {
                    stack.push(e.path());
                }
            }
        }
        true
    }

    fn msg(rx: &Receiver<Msg>) -> Msg {
        // Generous: making 10,000 folders (the folder-cap tests) takes a while on a Windows runner.
        rx.recv_timeout(Duration::from_secs(30)).expect("no message")
    }

    /// Two workers joined by a pair of channels, like the two ends of a session; `a_to_b` and
    /// `b_to_a` are the links the sides send on.
    struct Pair {
        a: FileSync,
        ra: Receiver<Event>,
        b: FileSync,
        rb: Receiver<Event>,
        a_to_b: Sender<Msg>,
        b_to_a: Sender<Msg>,
    }

    fn connected(dir_a: &Path, dir_b: &Path) -> Pair {
        connected_slow(dir_a, dir_b, Duration::ZERO)
    }

    /// Like `connected`, but every chunk takes `delay` to cross the link.
    fn connected_slow(dir_a: &Path, dir_b: &Path, delay: Duration) -> Pair {
        let ((ea, ra), (eb, rb)) = (mpsc::channel(), mpsc::channel());
        let (a, b) = (FileSync::new_with(ea, dir_a.to_path_buf()), FileSync::new_with(eb, dir_b.to_path_buf()));
        a.set_side(true);
        b.set_side(false);
        let (a_to_b, a_out) = mpsc::channel::<Msg>();
        let (b_to_a, b_out) = mpsc::channel::<Msg>();
        let (b2, b_to_a2) = (b.clone(), b_to_a.clone());
        thread::spawn(move || {
            while let Ok(m) = a_out.recv() {
                if matches!(m, Msg::BlobChunk { .. }) {
                    thread::sleep(delay);
                }
                b2.blob_msg(m, b_to_a2.clone());
            }
        });
        let (a2, a_to_b2) = (a.clone(), a_to_b.clone());
        thread::spawn(move || {
            while let Ok(m) = b_out.recv() {
                a2.blob_msg(m, a_to_b2.clone());
            }
        });
        Pair { a, ra, b, rb, a_to_b, b_to_a }
    }

    fn rm(dirs: &[&Path]) {
        for d in dirs {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    // ---- receiving, driven by hand ----

    struct Recv {
        fs: FileSync,
        rx: Receiver<Event>,
        reply: Sender<Msg>,
        replies: Receiver<Msg>,
        dir: PathBuf,
    }

    fn receiver(name: &str) -> Recv {
        let dir = xfile::test_dir(name);
        let (ev, rx) = mpsc::channel();
        let (reply, replies) = mpsc::channel();
        Recv { fs: FileSync::new_with(ev, dir.clone()), rx, reply, replies, dir }
    }

    impl Recv {
        fn offer(
            &self,
            batch: u32,
            root: Option<&str>,
            count: u32,
            total: u64,
            empty: &[&str],
        ) -> (bool, Option<String>) {
            self.offer_with(batch, root, count, total, empty, false)
        }

        fn offer_with(
            &self,
            batch: u32,
            root: Option<&str>,
            count: u32,
            total: u64,
            empty: &[&str],
            clip: bool,
        ) -> (bool, Option<String>) {
            self.fs.blob_msg(
                Msg::FilesOffer {
                    batch,
                    root: root.map(String::from),
                    count,
                    total,
                    empty_dirs: empty.iter().map(|s| s.to_string()).collect(),
                    clip,
                    drag: false,
                },
                self.reply.clone(),
            );
            let Msg::FilesReply { batch: b, accept, reason } = msg(&self.replies) else { panic!("no reply") };
            assert_eq!(b, batch);
            (accept, reason)
        }

        fn start(&self, id: u32, batch: u32, path: &str, len: u64) {
            let kind = BlobKind::File { batch, path: path.into() };
            self.fs.blob_msg(Msg::BlobStart { id: FILE_ID_BIT | id, kind, len }, self.reply.clone());
        }

        /// Sends a whole small file and waits for its final acknowledgement.
        fn file(&self, id: u32, batch: u32, path: &str, data: &[u8]) {
            self.start(id, batch, path, data.len() as u64);
            self.fs.blob_msg(Msg::BlobChunk { id: FILE_ID_BIT | id, data: data.to_vec() }, self.reply.clone());
            self.fs.blob_msg(Msg::BlobEnd { id: FILE_ID_BIT | id }, self.reply.clone());
            loop {
                match msg(&self.replies) {
                    Msg::BlobAck { received, .. } if received == data.len() as u64 => return,
                    Msg::BlobAck { .. } => {}
                    other => panic!("unexpected {other:?}"),
                }
            }
        }

        fn done(&self, batch: u32, sent: u32, failed: u32) {
            self.fs.blob_msg(Msg::FilesDone { batch, sent, failed }, self.reply.clone());
        }

        fn expect_cancel(&self, id: u32) {
            loop {
                match msg(&self.replies) {
                    Msg::BlobCancel { id: i } if i == FILE_ID_BIT | id => return,
                    Msg::BlobAck { .. } => {}
                    other => panic!("unexpected {other:?}"),
                }
            }
        }
    }

    #[test]
    fn offer_accepted_creates_the_root_folder_and_replies() {
        let r = receiver("fx-offer");
        assert_eq!(r.offer(1, Some("사진"), 2, 10, &["빈/폴더"]), (true, None));
        assert!(r.dir.join("사진").is_dir());
        assert!(r.dir.join("사진/빈/폴더").is_dir(), "empty folders are made");
        rm(&[&r.dir]);
    }

    #[test]
    fn offer_over_the_limits_is_refused_with_the_reason() {
        let r = receiver("fx-limits");
        let reason = |x: (bool, Option<String>)| {
            assert!(!x.0);
            x.1.unwrap()
        };
        assert_eq!(reason(r.offer(1, Some("a"), MAX_BATCH_FILES as u32 + 1, 1, &[])), "too_many");
        let dirs: Vec<String> = (0..=MAX_BATCH_DIRS).map(|i| format!("d{i}")).collect();
        let refs: Vec<&str> = dirs.iter().map(String::as_str).collect();
        assert_eq!(reason(r.offer(2, Some("a"), 1, 1, &refs)), "too_many");
        assert_eq!(reason(r.offer(3, Some("a"), 1, MAX_BATCH_BYTES + 1, &[])), "too_many");
        assert_eq!(reason(r.offer(4, None, 0, 0, &[])), "invalid", "nothing to receive and no folder");
        assert!(std::fs::read_dir(&r.dir).unwrap().next().is_none(), "a refused offer leaves nothing");
        rm(&[&r.dir]);
    }

    #[test]
    fn offer_while_a_batch_is_open_is_busy() {
        let r = receiver("fx-busy-recv");
        assert!(r.offer(1, Some("a"), 1, 1, &[]).0);
        assert_eq!(r.offer(2, Some("b"), 1, 1, &[]), (false, Some("busy".into())));
        assert!(!r.dir.join("b").exists());
        rm(&[&r.dir]);
    }

    #[test]
    fn offer_with_a_bad_empty_folder_is_refused_and_leaves_nothing() {
        let r = receiver("fx-baddir");
        assert_eq!(r.offer(1, Some("a"), 1, 1, &["ok", "../evil"]), (false, Some("invalid".into())));
        assert_eq!(r.offer(2, Some("a"), 1, 1, &["/abs"]), (false, Some("invalid".into())));
        assert!(std::fs::read_dir(&r.dir).unwrap().next().is_none());
        rm(&[&r.dir]);
    }

    #[test]
    fn root_folder_name_taken_becomes_name_1() {
        let r = receiver("fx-rootclash");
        std::fs::create_dir(r.dir.join("사진")).unwrap();
        std::fs::write(r.dir.join("사진/mine.txt"), b"keep").unwrap();
        assert!(r.offer(1, Some("사진"), 1, 1, &[]).0);
        r.file(1, 1, "a.txt", b"x");
        r.done(1, 1, 0);
        let (_, _, folder, _, ok, _, result) = final_batch(&r.rx, 3);
        assert!(folder && ok == 1);
        assert_eq!(result, BatchResult::Done { path: Some(r.dir.join("사진 (1)").to_string_lossy().into_owned()) });
        assert_eq!(std::fs::read(r.dir.join("사진/mine.txt")).unwrap(), b"keep");
        assert!(r.dir.join("사진 (1)/a.txt").is_file());
        rm(&[&r.dir]);
    }

    #[test]
    fn files_are_saved_at_their_relative_paths_and_the_summary_counts_them() {
        let r = receiver("fx-relpath");
        assert!(r.offer(1, Some("f"), 2, 6, &[]).0);
        r.file(1, 1, "sub/deeper/a.txt", b"abc");
        r.file(2, 1, "b.txt", b"def");
        r.done(1, 2, 0);
        let (dir, name, folder, count, ok, failed, result) = final_batch(&r.rx, 3);
        assert_eq!((dir, name.as_str(), folder, count, ok, failed), (FileDir::Recv, "f", true, 2, 2, 0));
        assert_eq!(result, BatchResult::Done { path: Some(r.dir.join("f").to_string_lossy().into_owned()) });
        assert_eq!(std::fs::read(r.dir.join("f/sub/deeper/a.txt")).unwrap(), b"abc");
        assert_eq!(std::fs::read(r.dir.join("f/b.txt")).unwrap(), b"def");
        assert!(no_part_files(&r.dir));
        rm(&[&r.dir]);
    }

    #[test]
    fn a_bad_path_skips_only_that_file() {
        let r = receiver("fx-badpath");
        assert!(r.offer(1, Some("f"), 5, 100, &[]).0);
        for (i, bad) in ["../x", "a/../../x", "/abs/x", "a//b", "a/./b"].iter().enumerate() {
            r.start(i as u32 + 1, 1, bad, 1);
            r.expect_cancel(i as u32 + 1);
        }
        assert!(!r.dir.join("x").exists() && !r.dir.parent().unwrap().join("x").exists());
        assert_eq!(std::fs::read_dir(r.dir.join("f")).unwrap().count(), 0, "nothing was made in the root");
        r.done(1, 0, 5);
        let (.., ok, failed, _) = final_batch(&r.rx, 3);
        assert_eq!((ok, failed), (0, 5));
        rm(&[&r.dir]);
    }

    #[test]
    fn a_file_in_a_folder_without_a_root_is_refused_but_a_loose_one_goes_to_the_download_folder() {
        let r = receiver("fx-noroot");
        assert!(r.offer(1, None, 2, 10, &[]).0);
        r.start(1, 1, "sub/a.txt", 1);
        r.expect_cancel(1);
        r.file(2, 1, "b.txt", b"hi");
        r.done(1, 1, 1);
        let (_, name, folder, _, ok, failed, result) = final_batch(&r.rx, 3);
        assert_eq!((name.as_str(), folder, ok, failed), ("b.txt", false, 1, 1));
        assert_eq!(result, BatchResult::Done { path: Some(r.dir.join("b.txt").to_string_lossy().into_owned()) });
        rm(&[&r.dir]);
    }

    #[test]
    fn several_loose_files_report_the_download_folder() {
        let r = receiver("fx-loose");
        assert!(r.offer(1, None, 2, 10, &[]).0);
        r.file(1, 1, "a.txt", b"1");
        r.file(2, 1, "b.txt", b"2");
        r.done(1, 2, 0);
        let (_, name, _, count, ok, _, result) = final_batch(&r.rx, 3);
        assert_eq!((name.as_str(), count, ok), ("a.txt", 2, 2));
        assert_eq!(result, BatchResult::Done { path: Some(r.dir.to_string_lossy().into_owned()) });
        rm(&[&r.dir]);
    }

    #[test]
    fn a_file_over_the_announced_total_is_refused_and_the_batch_goes_on() {
        let r = receiver("fx-overtotal");
        assert!(r.offer(1, Some("f"), 2, 5, &[]).0);
        r.file(1, 1, "a.txt", b"abc");
        r.start(2, 1, "b.txt", 3); // 3 + 3 > 5
        r.expect_cancel(2);
        r.done(1, 1, 1);
        let (.., ok, failed, _) = final_batch(&r.rx, 3);
        assert_eq!((ok, failed), (1, 1));
        rm(&[&r.dir]);
    }

    #[test]
    fn a_file_over_the_file_limit_is_refused_and_the_batch_goes_on() {
        let r = receiver("fx-overfile");
        assert!(r.offer(1, Some("f"), 2, MAX_BATCH_BYTES, &[]).0);
        r.start(1, 1, "big.bin", MAX_FILE + 1);
        r.expect_cancel(1);
        r.file(2, 1, "a.txt", b"ok");
        r.done(1, 1, 1);
        let (.., ok, failed, _) = final_batch(&r.rx, 3);
        assert_eq!((ok, failed), (1, 1));
        rm(&[&r.dir]);
    }

    #[test]
    fn more_files_than_announced_cancel_the_whole_batch() {
        let r = receiver("fx-morethancount");
        assert!(r.offer(1, Some("f"), 1, 100, &[]).0);
        r.file(1, 1, "a.txt", b"a");
        r.start(2, 1, "b.txt", 1);
        let mut saw_files_cancel = false;
        for _ in 0..3 {
            match r.replies.recv_timeout(Duration::from_secs(1)) {
                Ok(Msg::FilesCancel { batch: 1, .. }) => saw_files_cancel = true,
                Ok(_) => {}
                Err(_) => break,
            }
        }
        assert!(saw_files_cancel);
        let (.., ok, _, result) = final_batch(&r.rx, 3);
        assert_eq!((ok, result), (1, BatchResult::Failed { reason: "invalid".into() }));
        assert!(r.dir.join("f/a.txt").is_file(), "what arrived stays");
        rm(&[&r.dir]);
    }

    #[test]
    fn the_senders_failure_count_wins_when_it_is_larger() {
        let r = receiver("fx-failcount");
        assert!(r.offer(1, Some("f"), 3, 100, &[]).0);
        r.file(1, 1, "a.txt", b"a");
        r.done(1, 1, 2); // two files the sender could not read
        let (.., ok, failed, _) = final_batch(&r.rx, 3);
        assert_eq!((ok, failed), (1, 2));
        rm(&[&r.dir]);
    }

    #[test]
    fn files_done_of_another_batch_is_ignored() {
        let r = receiver("fx-otherbatch");
        assert!(r.offer(1, Some("f"), 1, 1, &[]).0);
        r.done(99, 0, 0);
        assert!(no_batch_within(&r.rx, 400));
        r.done(1, 0, 0);
        final_batch(&r.rx, 3);
        rm(&[&r.dir]);
    }

    #[test]
    fn an_empty_folder_arrives_as_a_root_alone() {
        let r = receiver("fx-emptyroot");
        assert!(r.offer(1, Some("leer"), 0, 0, &["x"]).0);
        r.done(1, 0, 0);
        let (_, name, folder, count, ok, failed, _) = final_batch(&r.rx, 3);
        assert_eq!((name.as_str(), folder, count, ok, failed), ("leer", true, 0, 0, 0));
        assert!(r.dir.join("leer/x").is_dir());
        rm(&[&r.dir]);
    }

    #[test]
    fn cancel_ends_the_batch_keeps_finished_files_and_removes_the_temp_file() {
        let r = receiver("fx-cancelrecv");
        assert!(r.offer(1, Some("f"), 2, 100, &[]).0);
        r.file(1, 1, "a.txt", b"done");
        r.start(2, 1, "sub/b.bin", 50);
        r.fs.blob_msg(Msg::BlobChunk { id: FILE_ID_BIT | 2, data: vec![1; 10] }, r.reply.clone());
        r.fs.blob_msg(Msg::FilesCancel { batch: 1, reason: None }, r.reply.clone());
        let (.., ok, _, result) = final_batch(&r.rx, 3);
        assert_eq!((ok, result), (1, BatchResult::Cancelled));
        assert!(r.dir.join("f/a.txt").is_file());
        assert!(no_part_files(&r.dir));
        rm(&[&r.dir]);
    }

    #[test]
    fn a_silent_batch_times_out_and_the_sender_is_told() {
        let dir = xfile::test_dir("fx-idle");
        let (ev, rx) = mpsc::channel();
        let fs = FileSync::new_with_timeouts(ev, dir.clone(), Duration::from_millis(400), OFFER_REPLY);
        let (reply, replies) = mpsc::channel();
        fs.blob_msg(
            Msg::FilesOffer {
                batch: 1,
                root: Some("f".into()),
                count: 1,
                total: 1,
                empty_dirs: vec![],
                clip: false,
                drag: false,
            },
            reply.clone(),
        );
        assert!(matches!(msg(&replies), Msg::FilesReply { accept: true, .. }));
        let (.., result) = final_batch(&rx, 3);
        assert_eq!(result, BatchResult::Failed { reason: "timeout".into() });
        assert!(matches!(msg(&replies), Msg::FilesCancel { batch: 1, reason: Some(r) } if r == "timeout"));
        // The next batch can come in.
        fs.blob_msg(
            Msg::FilesOffer {
                batch: 2,
                root: Some("g".into()),
                count: 1,
                total: 1,
                empty_dirs: vec![],
                clip: false,
                drag: false,
            },
            reply,
        );
        assert!(matches!(msg(&replies), Msg::FilesReply { accept: true, .. }));
        rm(&[&dir]);
    }

    #[test]
    fn a_file_without_an_open_batch_or_of_another_one_is_refused() {
        let r = receiver("fx-nobatch");
        r.start(1, 1, "a.txt", 1);
        r.expect_cancel(1);
        assert!(r.offer(2, Some("f"), 1, 1, &[]).0);
        r.start(2, 7, "a.txt", 1);
        r.expect_cancel(2);
        rm(&[&r.dir]);
    }

    #[test]
    fn a_file_start_without_the_file_bit_and_image_transfers_are_refused() {
        let r = receiver("fx-nobit");
        assert!(r.offer(1, Some("f"), 1, 1, &[]).0);
        let kind = BlobKind::File { batch: 1, path: "a".into() };
        r.fs.blob_msg(Msg::BlobStart { id: 5, kind, len: 1 }, r.reply.clone());
        assert!(matches!(msg(&r.replies), Msg::BlobCancel { id: 5 }));
        r.fs.blob_msg(Msg::BlobStart { id: 1, kind: BlobKind::ClipboardImage, len: 10 }, r.reply.clone());
        assert!(matches!(msg(&r.replies), Msg::BlobCancel { id: 1 }));
        rm(&[&r.dir]);
    }

    #[test]
    fn the_receiver_confirms_the_whole_file() {
        let r = receiver("fx-final-ack");
        assert!(r.offer(1, None, 1, 5, &[]).0);
        r.start(3, 1, "a", 5);
        r.fs.blob_msg(Msg::BlobChunk { id: FILE_ID_BIT | 3, data: vec![1; 5] }, r.reply.clone());
        r.fs.blob_msg(Msg::BlobEnd { id: FILE_ID_BIT | 3 }, r.reply.clone());
        assert!(matches!(msg(&r.replies), Msg::BlobAck { received: 5, .. }));
        rm(&[&r.dir]);
    }

    #[test]
    fn progress_shows_the_sanitized_name_and_the_position() {
        let r = receiver("fx-progress-name");
        assert!(r.offer(1, Some("f"), 3, 1000, &[]).0);
        r.file(1, 1, "a", &[1; 3]);
        r.start(2, 1, "x/y/we?rd.txt", 100);
        r.fs.blob_msg(Msg::BlobChunk { id: FILE_ID_BIT | 2, data: vec![1; 10] }, r.reply.clone());
        let evs = file_events(&r.rx, 700);
        let last = evs.iter().rfind(|e| e.0 == FileDir::Recv).expect("progress");
        assert_eq!((last.1.as_str(), last.3, last.4), ("we_rd.txt", 2, 3), "{evs:?}");
        rm(&[&r.dir]);
    }

    #[test]
    fn stale_parts_go_with_the_first_batch_not_at_startup() {
        let dir = xfile::test_dir("fx-stale-lazy");
        let stale = xfile::temp_path(&dir, 99);
        std::fs::write(&stale, b"old").unwrap();
        let (ev, _rx) = mpsc::channel();
        let fs = FileSync::new_with(ev, dir.clone());
        thread::sleep(Duration::from_millis(300));
        assert!(stale.exists(), "the folder is not read before a batch comes");
        let (reply, replies) = mpsc::channel();
        fs.blob_msg(
            Msg::FilesOffer { batch: 1, root: None, count: 1, total: 1, empty_dirs: vec![], clip: false, drag: false },
            reply,
        );
        assert!(matches!(msg(&replies), Msg::FilesReply { accept: true, .. }));
        assert!(!stale.exists());
        rm(&[&dir]);
    }

    #[test]
    fn a_receiver_that_cannot_make_the_root_refuses_with_disk() {
        let r = receiver("fx-nodisk");
        std::fs::remove_dir_all(&r.dir).unwrap();
        assert_eq!(r.offer(1, Some("f"), 1, 1, &[]), (false, Some("disk".into())));
    }

    #[test]
    fn an_offer_too_big_for_a_message_is_refused() {
        let r = receiver("fx-offerbytes");
        let long = "x".repeat(250);
        let dirs: Vec<String> = (0..MAX_BATCH_DIRS).map(|i| format!("{i}{long}")).collect();
        let refs: Vec<&str> = dirs.iter().map(String::as_str).collect();
        assert_eq!(r.offer(1, Some("f"), 1, 1, &refs), (false, Some("too_many".into())));
        assert!(std::fs::read_dir(&r.dir).unwrap().next().is_none());
        rm(&[&r.dir]);
    }

    #[test]
    fn an_offer_whose_empty_folders_would_make_too_many_folders_is_refused_and_cleaned_up() {
        let r = receiver("fx-offerdirs");
        // Short names, 32 levels each, all different: about 32 folders per entry.
        let deep = |i: usize| format!("{i}{}", "/b".repeat(31));
        let dirs: Vec<String> = (0..MAX_BATCH_DIRS).map(deep).collect();
        let refs: Vec<&str> = dirs.iter().map(String::as_str).collect();
        assert_eq!(r.offer(1, Some("f"), 1, 1, &refs), (false, Some("too_many".into())));
        assert!(std::fs::read_dir(&r.dir).unwrap().next().is_none(), "what was made is removed again");
        rm(&[&r.dir]);
    }

    #[test]
    fn files_that_make_too_many_folders_end_the_batch() {
        let r = receiver("fx-filedirs");
        let n = MAX_BATCH_FILES as u32;
        assert!(r.offer(1, Some("f"), n, n as u64, &[]).0);
        let mut ended = false;
        'files: for i in 0..n {
            let id = FILE_ID_BIT | (i + 1);
            r.start(i + 1, 1, &format!("{i}/y/z/f"), 1);
            r.fs.blob_msg(Msg::BlobChunk { id, data: vec![1] }, r.reply.clone());
            r.fs.blob_msg(Msg::BlobEnd { id }, r.reply.clone());
            loop {
                match msg(&r.replies) {
                    Msg::BlobAck { received: 1, .. } => break,
                    Msg::FilesCancel { reason: Some(why), .. } => {
                        assert_eq!(why, "too_many");
                        ended = true;
                        break 'files;
                    }
                    Msg::BlobCancel { .. } => panic!("refused one file instead of the batch"),
                    _ => {}
                }
            }
        }
        assert!(ended, "the folder cap never applied");
        assert_eq!(final_batch(&r.rx, 5).6, BatchResult::Failed { reason: "too_many".into() });
        rm(&[&r.dir]);
    }

    #[test]
    fn the_other_computer_pausing_is_not_our_own_pause() {
        let (s, _) = sender("fx-peerpause", |d| (files(d, &[("a", 1)]), false));
        s.fs.blob_msg(
            Msg::FilesReply { batch: s.batch, accept: false, reason: Some("paused".into()) },
            s.reply.clone(),
        );
        assert_eq!(final_batch(&s.rx, 3).6, BatchResult::Failed { reason: "peer_paused".into() });
        rm(&[&s.dir]);
        let r = receiver("fx-peerpause-recv");
        assert!(r.offer(1, Some("f"), 1, 1, &[]).0);
        r.fs.blob_msg(Msg::FilesCancel { batch: 1, reason: Some("paused".into()) }, r.reply.clone());
        assert_eq!(final_batch(&r.rx, 3).6, BatchResult::Failed { reason: "peer_paused".into() });
        rm(&[&r.dir]);
    }

    #[test]
    fn a_batch_that_ends_with_nothing_received_leaves_no_folder_behind() {
        let r = receiver("fx-noroot-left");
        assert!(r.offer(1, Some("f"), 1, 1, &["leer/x"]).0);
        assert!(r.dir.join("f").is_dir());
        r.fs.blob_msg(Msg::FilesCancel { batch: 1, reason: None }, r.reply.clone());
        final_batch(&r.rx, 3);
        assert!(!r.dir.join("f").exists(), "an empty root and its empty folders go again");
        // With a file saved the folder stays.
        assert!(r.offer(2, Some("g"), 1, 1, &[]).0);
        r.file(1, 2, "a.txt", b"x");
        r.fs.blob_msg(Msg::FilesCancel { batch: 2, reason: None }, r.reply.clone());
        final_batch(&r.rx, 3);
        assert!(r.dir.join("g/a.txt").is_file());
        // And an empty folder that was sent on purpose stays.
        assert!(r.offer(3, Some("leer"), 0, 0, &[]).0);
        r.done(3, 0, 0);
        final_batch(&r.rx, 3);
        assert!(r.dir.join("leer").is_dir());
        rm(&[&r.dir]);
    }

    #[test]
    fn the_part_file_of_a_file_in_a_subfolder_lives_at_the_top() {
        let r = receiver("fx-parttop");
        assert!(r.offer(1, Some("f"), 1, 10, &[]).0);
        r.start(2, 1, "sub/deeper/b.bin", 10);
        r.fs.blob_msg(Msg::BlobChunk { id: FILE_ID_BIT | 2, data: vec![1; 4] }, r.reply.clone());
        thread::sleep(Duration::from_millis(200));
        assert!(xfile::temp_path(&r.dir, FILE_ID_BIT | 2).exists());
        assert!(no_part_files(&r.dir.join("f")), "nothing a restart would never look at");
        r.fs.blob_msg(Msg::BlobChunk { id: FILE_ID_BIT | 2, data: vec![1; 6] }, r.reply.clone());
        r.fs.blob_msg(Msg::BlobEnd { id: FILE_ID_BIT | 2 }, r.reply.clone());
        assert!(matches!(msg(&r.replies), Msg::BlobAck { received: 10, .. }));
        assert!(r.dir.join("f/sub/deeper/b.bin").is_file());
        rm(&[&r.dir]);
    }

    // ---- the clipboard's file lists ----

    fn sparse(path: &Path, len: u64) -> PathBuf {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::File::create(path).unwrap().set_len(len).unwrap();
        path.to_path_buf()
    }

    fn clip_batch(rx: &Receiver<Event>, secs: u64) -> (Batch, bool) {
        let end = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < end {
            if let Ok(Event::Batch { dir, name, folder, count, ok, failed, result, clip, .. }) =
                rx.recv_timeout(Duration::from_millis(50))
            {
                return ((dir, name, folder, count, ok, failed, result), clip);
            }
        }
        panic!("no batch event");
    }

    #[test]
    fn a_clipboard_send_offers_one_clip_folder_of_top_level_items() {
        let (s, offer) = sender_with(
            "fx-clip-offer",
            |d| (vec![write_file(d, "x/b.txt", 3), d.join("x"), write_file(d, "y/a.txt", 4)], false),
            true,
        );
        let Msg::FilesOffer { root, count, total, clip, .. } = offer else { unreachable!() };
        assert_eq!((root.as_deref(), clip), (Some("clip"), true));
        assert_eq!((count, total), (3, 3 + 3 + 4), "a repeated name travels as name (1)");
        rm(&[&s.dir]);
    }

    #[test]
    fn a_clipboard_send_is_limited_to_a_hundred_megabytes_and_a_thousand_files() {
        // Exactly the limit goes.
        let (s, _) = sender_with("fx-clip-edge", |d| (vec![sparse(&d.join("big"), MAX_CLIP_FILES_BYTES)], false), true);
        rm(&[&s.dir]);
        // One byte over, or one file over, does not, and is not tried again.
        for (name, over) in [("fx-clip-bytes", false), ("fx-clip-count", true)] {
            let (fs, rx, dir, clip_dir, _got, retry) = clip_worker(name);
            let paths = if over {
                (0..=MAX_CLIP_FILES_COUNT).map(|i| write_file(&dir, &format!("f{i}"), 1)).collect()
            } else {
                vec![sparse(&dir.join("big"), MAX_CLIP_FILES_BYTES + 1)]
            };
            let (link, sent) = mpsc::channel();
            fs.send_clip(paths, link);
            let (b, clip) = clip_batch(&rx, 10);
            assert_eq!(b.6, BatchResult::Failed { reason: "clip_too_large".into() }, "{name}");
            assert!(clip);
            assert!(sent.try_recv().is_err(), "no offer");
            assert!(retry.try_recv().is_err(), "a list that is too big is not tried again");
            rm(&[&dir, &clip_dir]);
        }
    }

    #[test]
    fn a_clipboard_list_that_cannot_be_read_is_reported_and_not_retried() {
        let (fs, rx, dir, clip_dir, _got, retry) = clip_worker("fx-clip-gone");
        let (link, _sent) = mpsc::channel();
        fs.send_clip(vec![dir.join("vanished")], link);
        let (b, clip) = clip_batch(&rx, 5);
        assert_eq!((b.6, clip), (BatchResult::Failed { reason: "unreadable".into() }, true));
        assert!(retry.try_recv().is_err());
        rm(&[&dir, &clip_dir]);
    }

    #[test]
    fn a_clipboard_offer_the_other_side_turns_down_for_now_is_retried() {
        let (s, _) = sender_with("fx-clip-busy", |d| (vec![write_file(d, "a", 1)], false), true);
        s.fs.blob_msg(Msg::FilesReply { batch: s.batch, accept: false, reason: Some("busy".into()) }, s.reply.clone());
        let (b, clip) = clip_batch(&s.rx, 3);
        assert_eq!((b.6, clip), (BatchResult::Failed { reason: "busy".into() }, true));
        assert!(s.retry.recv_timeout(Duration::from_secs(2)).is_ok(), "the next handover sends again");
        rm(&[&s.dir]);
    }

    #[test]
    fn clipboard_files_land_in_the_staging_folder_and_are_handed_to_the_clipboard() {
        let (fs, rx, dir, clip_dir, got, _retry) = clip_worker("fx-clip-recv");
        let (reply, replies) = mpsc::channel();
        let r = Recv { fs, rx, reply, replies, dir: dir.clone() };
        assert_eq!(r.offer_with(1, Some("clip"), 2, 7, &["leer"], true), (true, None));
        r.file(1, 1, "a.txt", b"abc");
        r.start(2, 1, "d/b.txt", 4);
        // While a file comes in, nothing shows in the download folder.
        assert!(std::fs::read_dir(&dir).unwrap().next().is_none(), "downloads stay untouched");
        r.fs.blob_msg(Msg::BlobChunk { id: FILE_ID_BIT | 2, data: b"defg".to_vec() }, r.reply.clone());
        r.fs.blob_msg(Msg::BlobEnd { id: FILE_ID_BIT | 2 }, r.reply.clone());
        assert!(matches!(msg(&r.replies), Msg::BlobAck { received: 4, .. }));
        r.done(1, 2, 0);
        let (b, clip) = clip_batch(&r.rx, 3);
        assert!(clip);
        assert!(matches!(b.6, BatchResult::Done { .. }));
        assert_eq!((b.4, b.5), (2, 0));
        let paths = got.recv_timeout(Duration::from_secs(2)).expect("the clipboard is told");
        let root = clip_dir.join("clip");
        assert_eq!(paths, [root.join("a.txt"), root.join("d"), root.join("leer")]);
        assert_eq!(std::fs::read(root.join("d/b.txt")).unwrap(), b"defg");
        assert!(std::fs::read_dir(&dir).unwrap().next().is_none(), "nothing in the download folder");
        rm(&[&dir, &clip_dir]);
    }

    #[test]
    fn a_clipboard_batch_with_a_failed_file_is_not_put_on_the_clipboard() {
        let (fs, rx, dir, clip_dir, got, _retry) = clip_worker("fx-clip-partial");
        let (reply, replies) = mpsc::channel();
        let r = Recv { fs, rx, reply, replies, dir: dir.clone() };
        assert!(r.offer_with(1, Some("clip"), 2, 3, &[], true).0);
        r.file(1, 1, "a.txt", b"abc");
        r.start(2, 1, "b.txt", 99); // more than was offered: this file is refused
        r.expect_cancel(2);
        r.done(1, 1, 1);
        let (b, clip) = clip_batch(&r.rx, 3);
        assert!(clip);
        assert_eq!((b.4, b.5), (1, 1));
        assert!(got.recv_timeout(Duration::from_millis(300)).is_err(), "half a copy is not pasted");
        rm(&[&dir, &clip_dir]);
    }

    #[test]
    fn a_cancelled_clipboard_batch_leaves_nothing_and_tells_no_one() {
        let (fs, rx, dir, clip_dir, got, _retry) = clip_worker("fx-clip-cancel");
        let (reply, replies) = mpsc::channel();
        let r = Recv { fs, rx, reply, replies, dir: dir.clone() };
        assert!(r.offer_with(1, Some("clip"), 1, 3, &[], true).0);
        r.file(1, 1, "a.txt", b"abc");
        r.fs.blob_msg(Msg::FilesCancel { batch: 1, reason: None }, r.reply.clone());
        let (b, clip) = clip_batch(&r.rx, 3);
        assert_eq!((b.6, clip), (BatchResult::Cancelled, true));
        assert!(got.recv_timeout(Duration::from_millis(300)).is_err());
        assert!(!clip_dir.join("clip").exists());
        rm(&[&dir, &clip_dir]);
    }

    #[test]
    fn a_new_whole_clipboard_batch_replaces_the_previous_one_in_the_staging_folder() {
        let (fs, rx, dir, clip_dir, got, _retry) = clip_worker("fx-clip-replace");
        let (reply, replies) = mpsc::channel();
        let r = Recv { fs, rx, reply, replies, dir: dir.clone() };
        assert!(r.offer_with(1, Some("clip"), 1, 3, &[], true).0);
        r.file(1, 1, "old.txt", b"abc");
        r.done(1, 1, 0);
        let first = got.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(first, [clip_dir.join("clip/old.txt")]);
        // While the second copy comes in, the first is still there to be pasted.
        assert!(r.offer_with(2, Some("clip"), 1, 3, &[], true).0);
        assert!(clip_dir.join("clip/old.txt").exists(), "the old copy stays until the new one is whole");
        r.file(2, 2, "new.txt", b"xyz");
        r.done(2, 1, 0);
        let second = got.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(second, [clip_dir.join("clip (1)/new.txt")]);
        let end = Instant::now() + Duration::from_secs(2);
        while clip_dir.join("clip").exists() && Instant::now() < end {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(!clip_dir.join("clip").exists(), "the old copy is gone once the new one is whole");
        rm(&[&dir, &clip_dir]);
    }

    #[test]
    fn a_failed_clipboard_batch_leaves_the_previous_copy_alone_and_removes_itself() {
        let (fs, rx, dir, clip_dir, got, _retry) = clip_worker("fx-clip-keep");
        let (reply, replies) = mpsc::channel();
        let r = Recv { fs, rx, reply, replies, dir: dir.clone() };
        assert!(r.offer_with(1, Some("clip"), 1, 3, &[], true).0);
        r.file(1, 1, "old.txt", b"abc");
        r.done(1, 1, 0);
        got.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(r.offer_with(2, Some("clip"), 2, 6, &[], true).0);
        r.file(2, 2, "new.txt", b"xyz");
        r.fs.blob_msg(Msg::FilesCancel { batch: 2, reason: Some("timeout".into()) }, r.reply.clone());
        clip_batch(&r.rx, 3); // the first batch's
        clip_batch(&r.rx, 3);
        assert!(clip_dir.join("clip/old.txt").exists(), "what the clipboard points at is still there");
        assert!(!clip_dir.join("clip (1)").exists(), "the half copy is gone");
        // A partly arrived copy is not kept either.
        assert!(r.offer_with(3, Some("clip"), 2, 6, &[], true).0);
        r.file(3, 3, "p.txt", b"xyz");
        r.done(3, 1, 1);
        clip_batch(&r.rx, 3);
        assert!(!clip_dir.join("clip (1)").exists());
        assert!(got.recv_timeout(Duration::from_millis(300)).is_err());
        rm(&[&dir, &clip_dir]);
    }

    #[cfg(unix)]
    #[test]
    fn a_clipboard_list_with_a_folder_that_cannot_be_read_is_not_sent_as_if_whole() {
        use std::os::unix::fs::PermissionsExt;
        let (fs, rx, dir, clip_dir, _got, retry) = clip_worker("fx-clip-locked");
        write_file(&dir, "f/a.txt", 1);
        std::fs::create_dir_all(dir.join("f/locked")).unwrap();
        std::fs::set_permissions(dir.join("f/locked"), std::fs::Permissions::from_mode(0o000)).unwrap();
        let (link, sent) = mpsc::channel();
        fs.send_clip(vec![dir.join("f")], link);
        let (b, clip) = clip_batch(&rx, 5);
        std::fs::set_permissions(dir.join("f/locked"), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!((b.6, clip), (BatchResult::Failed { reason: "unreadable".into() }, true));
        assert!(sent.try_recv().is_err(), "an incomplete copy is not offered");
        assert!(retry.try_recv().is_err());
        rm(&[&dir, &clip_dir]);
    }

    #[test]
    fn a_refused_clipboard_offer_does_not_move_ordinary_part_files_into_the_staging_folder() {
        let (fs, rx, dir, clip_dir, _got, _retry) = clip_worker("fx-clip-partdir");
        let (reply, replies) = mpsc::channel();
        let r = Recv { fs, rx, reply, replies, dir: dir.clone() };
        // Refused after the staging folder was got ready: too many folders.
        let deep = |i: usize| format!("{i}{}", "/b".repeat(31));
        let dirs: Vec<String> = (0..MAX_BATCH_DIRS).map(deep).collect();
        let refs: Vec<&str> = dirs.iter().map(String::as_str).collect();
        assert_eq!(r.offer_with(1, Some("clip"), 1, 1, &refs, true), (false, Some("too_many".into())));
        assert!(r.offer(2, Some("f"), 1, 10, &[]).0);
        r.start(2, 2, "x.bin", 10);
        r.fs.blob_msg(Msg::BlobChunk { id: FILE_ID_BIT | 2, data: vec![1; 4] }, r.reply.clone());
        thread::sleep(Duration::from_millis(200));
        assert!(xfile::temp_path(&dir, FILE_ID_BIT | 2).exists(), "its part file is in the download folder");
        assert!(!xfile::temp_path(&clip_dir, FILE_ID_BIT | 2).exists());
        rm(&[&dir, &clip_dir]);
    }

    #[test]
    fn what_a_crashed_run_left_in_the_staging_folder_is_removed_at_start() {
        let dir = xfile::test_dir("fx-clip-start");
        let clip_dir = xfile::test_dir("fx-clip-start-clip");
        std::fs::create_dir_all(clip_dir.join("clip")).unwrap();
        std::fs::write(clip_dir.join("clip/a"), b"x").unwrap();
        let (ev, _rx) = mpsc::channel();
        let _fs = FileSync::new_with_clip_dir(ev, dir.clone(), clip_dir.clone());
        let end = Instant::now() + Duration::from_secs(3);
        while clip_dir.exists() && Instant::now() < end {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(!clip_dir.exists());
        rm(&[&dir]);
    }

    #[test]
    fn a_clipboard_offer_over_the_limits_or_without_its_folder_is_refused() {
        let (fs, rx, dir, clip_dir, _got, _retry) = clip_worker("fx-clip-refuse");
        let (reply, replies) = mpsc::channel();
        let r = Recv { fs, rx, reply, replies, dir: dir.clone() };
        assert_eq!(
            r.offer_with(1, Some("clip"), 1, MAX_CLIP_FILES_BYTES + 1, &[], true),
            (false, Some("too_many".into()))
        );
        assert_eq!(
            r.offer_with(2, Some("clip"), MAX_CLIP_FILES_COUNT as u32 + 1, 1, &[], true),
            (false, Some("too_many".into()))
        );
        assert_eq!(r.offer_with(3, None, 1, 1, &[], true), (false, Some("invalid".into())));
        assert!(r.offer_with(4, Some("clip"), 1, MAX_CLIP_FILES_BYTES, &[], true).0, "exactly the limit is fine");
        rm(&[&dir, &clip_dir]);
    }

    // ---- sending, against a receiver played by hand ----

    struct Send {
        fs: FileSync,
        rx: Receiver<Event>,
        link: Receiver<Msg>,
        reply: Sender<Msg>,
        _keep: Receiver<Msg>,
        dir: PathBuf,
        batch: u32,
        /// Called when a clipboard send failed in a way that is worth trying again.
        retry: Receiver<()>,
    }

    /// Sends `paths` and takes the offer off the link.
    fn sender(name: &str, setup: impl FnOnce(&Path) -> (Vec<PathBuf>, bool)) -> (Send, Msg) {
        sender_with(name, setup, false)
    }

    /// A worker whose clipboard hooks are channels: what it received and "send failed".
    type ClipWorker = (FileSync, Receiver<Event>, PathBuf, PathBuf, Receiver<Vec<PathBuf>>, Receiver<()>);

    fn clip_worker(name: &str) -> ClipWorker {
        let dir = xfile::test_dir(name);
        let clip_dir = xfile::test_dir(&format!("{name}-clip"));
        let (ev, rx) = mpsc::channel();
        let fs = FileSync::new_with_clip_dir(ev, dir.clone(), clip_dir.clone());
        let (got_tx, got) = mpsc::channel();
        let (retry_tx, retry) = mpsc::channel();
        let (got_tx, retry_tx) = (std::sync::Mutex::new(got_tx), std::sync::Mutex::new(retry_tx));
        fs.set_clip_hooks(ClipHooks {
            received: Arc::new(move |p| {
                let _ = got_tx.lock().unwrap().send(p);
            }),
            send_failed: Arc::new(move || {
                let _ = retry_tx.lock().unwrap().send(());
            }),
        });
        (fs, rx, dir, clip_dir, got, retry)
    }

    fn sender_with(name: &str, setup: impl FnOnce(&Path) -> (Vec<PathBuf>, bool), clip: bool) -> (Send, Msg) {
        let (fs, rx, dir, _clip_dir, _got, retry) = clip_worker(name);
        fs.set_side(true);
        let (paths, folder) = setup(&dir);
        let (link_tx, link) = mpsc::channel();
        if clip {
            fs.send_clip(paths, link_tx);
        } else {
            fs.send_files(paths, folder, Some(link_tx), false);
        }
        let offer = msg(&link);
        let Msg::FilesOffer { batch, .. } = &offer else { panic!("{offer:?}") };
        let batch = *batch;
        let (reply, _keep) = mpsc::channel();
        (Send { fs, rx, link, reply, _keep, dir, batch, retry }, offer)
    }

    impl Send {
        fn accept(&self) {
            self.fs.blob_msg(Msg::FilesReply { batch: self.batch, accept: true, reason: None }, self.reply.clone());
        }

        /// Reads a file off the link, acknowledging it like a receiver; the last
        /// acknowledgement goes out only if `confirm`. Returns `(id, path, data)`.
        fn take_file(&self, confirm: bool) -> (u32, String, Vec<u8>) {
            let Msg::BlobStart { id, kind, len } = msg(&self.link) else { panic!("no start") };
            let BlobKind::File { batch, path } = kind else { panic!("not a file") };
            assert_eq!(batch, self.batch);
            let mut data = Vec::new();
            loop {
                match msg(&self.link) {
                    Msg::BlobChunk { data: d, .. } => {
                        data.extend_from_slice(&d);
                        // Like a receiver, the last chunk is not acknowledged until saved.
                        if (data.len() as u64) < len {
                            let ack = Msg::BlobAck { id, received: data.len() as u64 };
                            self.fs.blob_msg(ack, self.reply.clone());
                        }
                    }
                    Msg::BlobEnd { .. } => break,
                    other => panic!("unexpected {other:?}"),
                }
            }
            assert_eq!(data.len() as u64, len);
            if confirm {
                self.fs.blob_msg(Msg::BlobAck { id, received: len }, self.reply.clone());
            }
            (id, path, data)
        }
    }

    fn files(dir: &Path, rels: &[(&str, usize)]) -> Vec<PathBuf> {
        rels.iter().map(|(r, n)| write_file(dir, r, *n)).collect()
    }

    #[test]
    fn the_offer_describes_the_batch() {
        let (s, offer) =
            sender("fx-offer-send", |d| (vec![write_file(d, "f/b.txt", 3), write_file(d, "f/sub/a.txt", 4)], false));
        let Msg::FilesOffer { root, count, total, empty_dirs, .. } = offer else { unreachable!() };
        assert_eq!((root, count, total, empty_dirs.len()), (None, 2, 7, 0));
        rm(&[&s.dir]);
        let (s, offer) = sender("fx-offer-folder", |d| {
            write_file(d, "사진/a.jpg", 3);
            std::fs::create_dir_all(d.join("사진/빈")).unwrap();
            (vec![d.join("사진")], true)
        });
        let Msg::FilesOffer { root, count, total, empty_dirs, .. } = offer else { unreachable!() };
        assert_eq!((root.as_deref(), count, total, empty_dirs), (Some("사진"), 1, 3, vec!["빈".to_string()]));
        rm(&[&s.dir]);
    }

    #[test]
    fn files_go_one_after_another_and_the_batch_ends_with_files_done() {
        let (s, _) = sender("fx-queue", |d| (files(d, &[("a.bin", 40 * BLOB_CHUNK + 5), ("b.bin", 3)]), false));
        s.accept();
        let (_, p1, d1) = s.take_file(true);
        let (_, p2, d2) = s.take_file(true);
        assert_eq!((p1.as_str(), d1.len(), p2.as_str(), d2.len()), ("a.bin", 40 * BLOB_CHUNK + 5, "b.bin", 3));
        assert!(matches!(msg(&s.link), Msg::FilesDone { sent: 2, failed: 0, .. }));
        let (dir, name, folder, count, ok, failed, result) = final_batch(&s.rx, 3);
        assert_eq!((dir, name.as_str(), folder, count, ok, failed), (FileDir::Send, "a.bin", false, 2, 2, 0));
        assert_eq!(result, BatchResult::Done { path: None });
        rm(&[&s.dir]);
    }

    #[test]
    fn progress_carries_the_position_in_the_batch() {
        let (s, _) = sender("fx-sendprogress", |d| (files(d, &[("a", 10), ("b", 10)]), false));
        s.accept();
        s.take_file(true);
        s.take_file(true);
        let evs = file_events(&s.rx, 300);
        assert!(evs.iter().any(|e| e.1 == "a" && e.3 == 1 && e.4 == 2), "{evs:?}");
        assert!(evs.iter().any(|e| e.1 == "b" && e.3 == 2 && e.4 == 2), "{evs:?}");
        rm(&[&s.dir]);
    }

    #[test]
    fn a_refused_offer_reports_the_reason() {
        let (s, _) = sender("fx-refused", |d| (files(d, &[("a", 1)]), false));
        s.fs.blob_msg(Msg::FilesReply { batch: s.batch, accept: false, reason: Some("busy".into()) }, s.reply.clone());
        let (.., result) = final_batch(&s.rx, 3);
        assert_eq!(result, BatchResult::Failed { reason: "busy".into() });
        rm(&[&s.dir]);
    }

    #[test]
    fn no_answer_to_the_offer_times_out() {
        let dir = xfile::test_dir("fx-noreply");
        let (ev, rx) = mpsc::channel();
        let fs = FileSync::new_with_timeouts(ev, dir.clone(), BATCH_IDLE, Duration::from_millis(300));
        let (link_tx, link) = mpsc::channel();
        fs.send_files(vec![write_file(&dir, "a", 1)], false, Some(link_tx), false);
        assert!(matches!(msg(&link), Msg::FilesOffer { .. }));
        let (.., result) = final_batch(&rx, 3);
        assert_eq!(result, BatchResult::Failed { reason: "timeout".into() });
        assert!(
            matches!(msg(&link), Msg::FilesCancel { reason: Some(r), .. } if r == "timeout"),
            "the receiver is told why"
        );
        rm(&[&dir]);
    }

    #[test]
    fn scan_errors_are_reported_without_an_offer() {
        let dir = xfile::test_dir("fx-scanerr");
        let (ev, rx) = mpsc::channel();
        let fs = FileSync::new_with(ev, dir.clone());
        let (link_tx, link) = mpsc::channel();
        let big = dir.join("big.bin");
        std::fs::File::create(&big).unwrap().set_len(MAX_FILE + 1).unwrap(); // sparse
        let jobs = [(vec![big], false), (vec![dir.join("nope")], false), (vec![dir.join("big.bin")], true)];
        let reasons: Vec<_> = jobs
            .into_iter()
            .map(|(paths, folder)| {
                fs.send_files(paths, folder, Some(link_tx.clone()), false); // one at a time: a scan is a batch
                match final_batch(&rx, 3).6 {
                    BatchResult::Failed { reason } => reason,
                    other => panic!("{other:?}"),
                }
            })
            .collect();
        assert_eq!(reasons, ["too_large", "unreadable", "unreadable"]);
        assert!(link.try_recv().is_err(), "nothing was offered");
        rm(&[&dir]);
    }

    #[test]
    fn no_link_and_pause_are_reported() {
        let dir = xfile::test_dir("fx-reasons");
        let (ev, rx) = mpsc::channel();
        let fs = FileSync::new_with(ev, dir.clone());
        let (link, _keep) = mpsc::channel();
        let f = write_file(&dir, "a.txt", 10);
        fs.send_files(vec![f.clone()], false, None, false);
        fs.send_files(vec![f], false, Some(link), true);
        let reasons: Vec<_> = (0..2)
            .map(|_| match final_batch(&rx, 3).6 {
                BatchResult::Failed { reason } => reason,
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(reasons, ["not_connected", "paused"]);
        rm(&[&dir]);
    }

    #[test]
    fn a_second_send_while_a_batch_runs_is_busy() {
        let (s, _) = sender("fx-busy-send", |d| (files(d, &[("a", BLOB_CHUNK * 10)]), false));
        let (l2, _keep) = mpsc::channel();
        s.fs.send_files(files(&s.dir, &[("b", 1)]), false, Some(l2), false);
        let (.., result) = final_batch(&s.rx, 3);
        assert_eq!(result, BatchResult::Failed { reason: "busy".into() });
        rm(&[&s.dir]);
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_folder_counts_as_a_failure_of_the_batch() {
        use std::os::unix::fs::PermissionsExt;
        let (s, _) = sender("fx-unreadable-dir", |d| {
            write_file(d, "f/a.txt", 3);
            std::fs::create_dir_all(d.join("f/locked")).unwrap();
            std::fs::set_permissions(d.join("f/locked"), std::fs::Permissions::from_mode(0o000)).unwrap();
            (vec![d.join("f")], true)
        });
        s.accept();
        s.take_file(true);
        let done = msg(&s.link);
        assert!(matches!(done, Msg::FilesDone { sent: 1, .. }), "{done:?}");
        let (_, _, _, count, ok, failed, _) = final_batch(&s.rx, 3);
        assert_eq!((count, ok, failed), (2, 1, 1), "the folder is one thing that did not go");
        std::fs::set_permissions(s.dir.join("f/locked"), std::fs::Permissions::from_mode(0o755)).unwrap();
        rm(&[&s.dir]);
    }

    #[test]
    fn scanning_happens_off_the_worker_and_a_cancel_during_it_wins() {
        let dir = xfile::test_dir("fx-scan-cancel");
        let (ev, events) = mpsc::channel();
        let (tx, rx) = mpsc::channel();
        let mut w = Worker::new(ev, dir.clone(), dir.join("clip-staging"), BATCH_IDLE, OFFER_REPLY, tx);
        let (link, sent) = mpsc::channel();
        w.start_send(files(&dir, &[("a", 1)]), false, Some(link.clone()), false, false, false);
        w.start_send(files(&dir, &[("b", 1)]), false, Some(link.clone()), false, false, false);
        let (.., second) = final_batch(&events, 3);
        assert_eq!(second, BatchResult::Failed { reason: "busy".into() }, "a scan in progress is a batch");
        w.abort("cancelled");
        let (.., cancelled) = final_batch(&events, 3);
        assert_eq!(cancelled, BatchResult::Cancelled);
        let scanned = rx.recv_timeout(Duration::from_secs(3)).expect("the scan result");
        w.handle(scanned);
        assert!(sent.try_recv().is_err(), "nothing is offered for a cancelled batch");
        assert!(w.send.is_none());
        rm(&[&dir]);
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_file_is_skipped_and_counted() {
        use std::os::unix::fs::PermissionsExt;
        let (s, _) = sender("fx-unreadable", |d| {
            let v = files(d, &[("a", 3), ("b", 3), ("c", 3)]);
            std::fs::set_permissions(&v[1], std::fs::Permissions::from_mode(0o000)).unwrap();
            (v, false)
        });
        if std::fs::File::open(s.dir.join("b")).is_ok() {
            return; // running as root: permissions do not apply
        }
        s.accept();
        assert_eq!(s.take_file(true).1, "a");
        assert_eq!(s.take_file(true).1, "c");
        assert!(matches!(msg(&s.link), Msg::FilesDone { sent: 2, failed: 1, .. }));
        let (.., count, ok, failed, _) = final_batch(&s.rx, 3);
        assert_eq!((count, ok, failed), (3, 2, 1));
        rm(&[&s.dir]);
    }

    #[test]
    fn a_file_the_receiver_drops_is_skipped_and_the_rest_go_on() {
        let (s, _) = sender("fx-dropped", |d| (files(d, &[("a", 5 * BLOB_CHUNK), ("b", 3)]), false));
        s.accept();
        let Msg::BlobStart { id, .. } = msg(&s.link) else { panic!() };
        s.fs.blob_msg(Msg::BlobCancel { id }, s.reply.clone());
        // Drain what the first sender thread already put on the link, up to the next start.
        let next = loop {
            match msg(&s.link) {
                Msg::BlobStart { id: i, kind: BlobKind::File { path, .. }, .. } => break (i, path),
                Msg::BlobChunk { .. } | Msg::BlobCancel { .. } | Msg::BlobEnd { .. } => {}
                other => panic!("unexpected {other:?}"),
            }
        };
        assert_eq!(next.1, "b");
        loop {
            // (Leftovers of the first file's sender thread may still arrive: other ids.)
            match msg(&s.link) {
                Msg::BlobChunk { .. } | Msg::BlobCancel { .. } => {}
                Msg::BlobEnd { id } if id == next.0 => break,
                Msg::BlobEnd { .. } => {}
                other => panic!("unexpected {other:?}"),
            }
        }
        s.fs.blob_msg(Msg::BlobAck { id: next.0, received: 3 }, s.reply.clone());
        // (The first sender thread's own BlobCancel may still arrive.)
        let done = loop {
            match msg(&s.link) {
                Msg::BlobCancel { .. } | Msg::BlobChunk { .. } | Msg::BlobEnd { .. } => {}
                other => break other,
            }
        };
        assert!(matches!(done, Msg::FilesDone { sent: 1, failed: 1, .. }), "{done:?}");
        let (.., ok, failed, _) = final_batch(&s.rx, 3);
        assert_eq!((ok, failed), (1, 1));
        rm(&[&s.dir]);
    }

    #[test]
    fn a_file_is_sent_only_when_the_receiver_confirmed_all_of_it() {
        let (s, _) = sender("fx-confirm", |d| (files(d, &[("a", 3 * BLOB_CHUNK)]), false));
        s.accept();
        let (id, _, data) = s.take_file(false);
        assert!(no_batch_within(&s.rx, 700), "nothing is final before the receiver says so");
        s.fs.blob_msg(Msg::BlobAck { id, received: data.len() as u64 }, s.reply.clone());
        assert!(matches!(msg(&s.link), Msg::FilesDone { sent: 1, .. }));
        rm(&[&s.dir]);
    }

    #[test]
    fn a_cancel_after_the_end_is_not_counted_as_sent() {
        let (s, _) = sender("fx-late-cancel", |d| (files(d, &[("a", 3 * BLOB_CHUNK)]), false));
        s.accept();
        let (id, ..) = s.take_file(false);
        thread::sleep(Duration::from_millis(400)); // longer than a tick
        s.fs.blob_msg(Msg::BlobCancel { id }, s.reply.clone());
        assert!(matches!(msg(&s.link), Msg::FilesDone { sent: 0, failed: 1, .. }));
        let (.., ok, failed, _) = final_batch(&s.rx, 3);
        assert_eq!((ok, failed), (0, 1));
        rm(&[&s.dir]);
    }

    #[test]
    fn an_empty_file_waits_for_the_confirmation_too() {
        let (s, _) = sender("fx-empty-confirm", |d| (files(d, &[("e", 0)]), false));
        s.accept();
        let (id, _, data) = s.take_file(false);
        assert!(data.is_empty());
        assert!(no_batch_within(&s.rx, 600));
        s.fs.blob_msg(Msg::BlobAck { id, received: 0 }, s.reply.clone());
        assert!(matches!(msg(&s.link), Msg::FilesDone { sent: 1, .. }));
        rm(&[&s.dir]);
    }

    #[test]
    fn the_receiver_cancelling_the_batch_ends_our_send() {
        let (s, _) = sender("fx-peercancel", |d| (files(d, &[("a", 10 * BLOB_CHUNK)]), false));
        s.accept();
        msg(&s.link); // BlobStart
        s.fs.blob_msg(Msg::FilesCancel { batch: s.batch, reason: None }, s.reply.clone());
        let (.., result) = final_batch(&s.rx, 3);
        assert_eq!(result, BatchResult::Cancelled);
        rm(&[&s.dir]);
    }

    #[test]
    fn abort_cancels_both_directions_and_tells_the_peer() {
        let dir = xfile::test_dir("fx-abort");
        let (ev, rx) = mpsc::channel();
        let fs = FileSync::new_with(ev, dir.clone());
        fs.set_side(true);
        let (reply, replies) = mpsc::channel();
        fs.blob_msg(
            Msg::FilesOffer {
                batch: 5,
                root: Some("in".into()),
                count: 1,
                total: 100,
                empty_dirs: vec![],
                clip: false,
                drag: false,
            },
            reply.clone(),
        );
        assert!(matches!(msg(&replies), Msg::FilesReply { accept: true, .. }));
        let id = FILE_ID_BIT | 5;
        let kind = BlobKind::File { batch: 5, path: "in.bin".into() };
        fs.blob_msg(Msg::BlobStart { id, kind, len: 100 }, reply.clone());
        fs.blob_msg(Msg::BlobChunk { id, data: vec![1; 10] }, reply);
        let (link, link_rx) = mpsc::channel();
        fs.send_files(files(&dir, &[("out.bin", 10 * BLOB_CHUNK)]), false, Some(link), false);
        assert!(matches!(msg(&link_rx), Msg::FilesOffer { .. }));
        thread::sleep(Duration::from_millis(200));
        fs.abort("paused");
        let mut results = Vec::new();
        while results.len() < 2 {
            let (d, _, _, _, _, _, r) = final_batch(&rx, 3);
            results.push((d, r));
        }
        let paused = BatchResult::Failed { reason: "paused".into() };
        assert!(
            results.contains(&(FileDir::Send, paused.clone())) && results.contains(&(FileDir::Recv, paused)),
            "{results:?}"
        );
        let mut told_receiver = false;
        while let Ok(m) = replies.try_recv() {
            told_receiver |= matches!(m, Msg::BlobCancel { .. } | Msg::FilesCancel { batch: 5, .. });
        }
        assert!(told_receiver);
        let mut told_sender = false;
        while let Ok(m) = link_rx.try_recv() {
            told_sender |= matches!(m, Msg::FilesCancel { .. });
        }
        assert!(told_sender);
        assert!(no_part_files(&dir));
        rm(&[&dir]);
    }

    #[test]
    fn the_two_sides_use_different_ids_for_their_files_and_batches() {
        let (da, db) = (xfile::test_dir("fx-ids-a"), xfile::test_dir("fx-ids-b"));
        let ((ea, _ra), (eb, _rb)) = (mpsc::channel(), mpsc::channel());
        let (a, b) = (FileSync::new_with(ea, da.clone()), FileSync::new_with(eb, db.clone()));
        a.set_side(true);
        b.set_side(false);
        let ((la, lra), (lb, lrb)) = (mpsc::channel(), mpsc::channel());
        a.send_files(files(&da, &[("x", 10)]), false, Some(la), false);
        b.send_files(files(&db, &[("x", 10)]), false, Some(lb), false);
        let (Msg::FilesOffer { batch: ba, .. }, Msg::FilesOffer { batch: bb, .. }) = (msg(&lra), msg(&lrb)) else {
            panic!("no offer")
        };
        assert_ne!(ba, bb, "the first batch of each side must not share an id");
        let (r1, r2) = (mpsc::channel().0, mpsc::channel().0);
        a.blob_msg(Msg::FilesReply { batch: ba, accept: true, reason: None }, r1);
        b.blob_msg(Msg::FilesReply { batch: bb, accept: true, reason: None }, r2);
        let (Msg::BlobStart { id: ia, .. }, Msg::BlobStart { id: ib, .. }) = (msg(&lra), msg(&lrb)) else {
            panic!("no start")
        };
        assert!(is_file_id(ia) && is_file_id(ib));
        assert_ne!(ia, ib, "the first file of each side must not share an id");
        rm(&[&da, &db]);
    }

    #[test]
    fn a_failure_the_peer_ends_the_batch_with_is_not_shown_as_a_cancel() {
        let r = receiver("fx-cancel-reason");
        assert!(r.offer(1, Some("f"), 1, 1, &[]).0);
        r.fs.blob_msg(Msg::FilesCancel { batch: 1, reason: Some("timeout".into()) }, r.reply.clone());
        assert_eq!(final_batch(&r.rx, 3).6, BatchResult::Failed { reason: "timeout".into() });
        assert!(r.offer(2, Some("g"), 1, 1, &[]).0);
        r.fs.blob_msg(Msg::FilesCancel { batch: 2, reason: Some("cancelled".into()) }, r.reply.clone());
        assert_eq!(final_batch(&r.rx, 3).6, BatchResult::Cancelled, "the user's own cancel stays one");
        rm(&[&r.dir]);
    }

    #[test]
    fn an_abort_for_a_lost_connection_is_a_failure_and_tells_the_peer_why() {
        let (s, _) = sender("fx-lost", |d| (files(d, &[("a", 10 * BLOB_CHUNK)]), false));
        s.accept();
        msg(&s.link); // BlobStart
        s.fs.abort("not_connected");
        let (.., result) = final_batch(&s.rx, 3);
        assert_eq!(result, BatchResult::Failed { reason: "not_connected".into() });
        let mut why = None;
        while let Ok(m) = s.link.try_recv() {
            if let Msg::FilesCancel { reason, .. } = m {
                why = reason;
            }
        }
        assert_eq!(why.as_deref(), Some("not_connected"));
        rm(&[&s.dir]);
    }

    #[test]
    fn a_file_that_shrinks_while_it_is_sent_is_skipped_and_the_batch_goes_on() {
        let (s, _) = sender("fx-shrink", |d| (files(d, &[("a", 3000 * BLOB_CHUNK), ("b", 3)]), false));
        s.accept();
        let Msg::BlobStart { id, .. } = msg(&s.link) else { panic!("no start") };
        std::fs::OpenOptions::new().write(true).open(s.dir.join("a")).unwrap().set_len(2 * BLOB_CHUNK as u64).unwrap();
        // Acknowledge like a receiver until the sender gives up on the file.
        let mut got = 0u64;
        let next = loop {
            match msg(&s.link) {
                Msg::BlobChunk { id: i, data } if i == id => {
                    got += data.len() as u64;
                    s.fs.blob_msg(Msg::BlobAck { id, received: got }, s.reply.clone());
                }
                Msg::BlobCancel { .. } => {}
                Msg::BlobStart { id: i, kind: BlobKind::File { path, .. }, .. } => break (i, path),
                other => panic!("unexpected {other:?}"),
            }
        };
        assert_eq!(next.1, "b", "the next file follows, the batch is not over");
        loop {
            match msg(&s.link) {
                Msg::BlobChunk { .. } => {}
                Msg::BlobEnd { .. } => break,
                other => panic!("unexpected {other:?}"),
            }
        }
        s.fs.blob_msg(Msg::BlobAck { id: next.0, received: 3 }, s.reply.clone());
        assert!(matches!(msg(&s.link), Msg::FilesDone { sent: 1, failed: 1, .. }));
        rm(&[&s.dir]);
    }

    // ---- both ends together ----

    #[test]
    fn two_workers_transfer_one_file_end_to_end() {
        let (da, db) = (xfile::test_dir("fx-a"), xfile::test_dir("fx-b"));
        let p = connected(&da, &db);
        let src = write_file(&da, "문서.bin", 40 * BLOB_CHUNK + 123);
        p.a.send_files(vec![src.clone()], false, Some(p.a_to_b.clone()), false);
        let sent = final_batch(&p.ra, 10);
        assert_eq!((sent.0, sent.1.as_str(), sent.3, sent.4, sent.5), (FileDir::Send, "문서.bin", 1, 1, 0));
        let got = final_batch(&p.rb, 10);
        assert_eq!((got.0, got.1.as_str(), got.2, got.4), (FileDir::Recv, "문서.bin", false, 1));
        let BatchResult::Done { path: Some(path) } = got.6 else { panic!("{:?}", got.6) };
        assert_eq!(std::fs::read(path).unwrap(), std::fs::read(&src).unwrap());
        assert!(no_part_files(&db));
        rm(&[&da, &db]);
    }

    #[test]
    fn an_empty_file_is_sent() {
        let (da, db) = (xfile::test_dir("fx-empty-a"), xfile::test_dir("fx-empty-b"));
        let p = connected(&da, &db);
        p.a.send_files(vec![write_file(&da, "e.txt", 0)], false, Some(p.a_to_b.clone()), false);
        assert_eq!(final_batch(&p.ra, 5).4, 1);
        assert_eq!(final_batch(&p.rb, 5).4, 1);
        assert_eq!(std::fs::metadata(db.join("e.txt")).unwrap().len(), 0);
        rm(&[&da, &db]);
    }

    #[test]
    fn several_files_arrive_with_their_names_and_counts() {
        let (da, db) = (xfile::test_dir("fx-many-a"), xfile::test_dir("fx-many-b"));
        let p = connected(&da, &db);
        let v = files(&da, &[("one.txt", 10), ("two.bin", 5 * BLOB_CHUNK), ("three.dat", 0)]);
        p.a.send_files(v, false, Some(p.a_to_b.clone()), false);
        let got = final_batch(&p.rb, 10);
        assert_eq!((got.1.as_str(), got.3, got.4, got.5), ("one.txt", 3, 3, 0));
        assert_eq!(got.6, BatchResult::Done { path: Some(db.to_string_lossy().into_owned()) });
        for (n, len) in [("one.txt", 10), ("two.bin", 5 * BLOB_CHUNK), ("three.dat", 0)] {
            assert_eq!(std::fs::metadata(db.join(n)).unwrap().len(), len as u64);
        }
        assert_eq!(final_batch(&p.ra, 10).4, 3);
        rm(&[&da, &db]);
    }

    #[test]
    fn a_folder_arrives_with_its_structure_and_empty_folders() {
        let (da, db) = (xfile::test_dir("fx-folder-a"), xfile::test_dir("fx-folder-b"));
        let p = connected(&da, &db);
        write_file(&da, "사진/a.jpg", 3 * BLOB_CHUNK);
        write_file(&da, "사진/2024/b.jpg", 7);
        write_file(&da, "사진/.DS_Store", 7);
        std::fs::create_dir_all(da.join("사진/빈 폴더/안쪽")).unwrap();
        p.a.send_files(vec![da.join("사진")], true, Some(p.a_to_b.clone()), false);
        let got = final_batch(&p.rb, 10);
        assert_eq!((got.1.as_str(), got.2, got.3, got.4, got.5), ("사진", true, 2, 2, 0));
        assert_eq!(got.6, BatchResult::Done { path: Some(db.join("사진").to_string_lossy().into_owned()) });
        assert_eq!(std::fs::metadata(db.join("사진/a.jpg")).unwrap().len(), 3 * BLOB_CHUNK as u64);
        assert!(db.join("사진/2024/b.jpg").is_file());
        assert!(db.join("사진/빈 폴더/안쪽").is_dir());
        assert!(!db.join("사진/.DS_Store").exists());
        assert!(no_part_files(&db));
        let sent = final_batch(&p.ra, 10);
        assert_eq!((sent.2, sent.4), (true, 2));
        rm(&[&da, &db]);
    }

    #[test]
    fn a_folder_whose_name_is_taken_arrives_as_name_1() {
        let (da, db) = (xfile::test_dir("fx-clash-a"), xfile::test_dir("fx-clash-b"));
        let p = connected(&da, &db);
        std::fs::create_dir_all(db.join("f")).unwrap();
        write_file(&da, "f/a.txt", 3);
        p.a.send_files(vec![da.join("f")], true, Some(p.a_to_b.clone()), false);
        final_batch(&p.rb, 10);
        assert!(db.join("f (1)/a.txt").is_file());
        assert!(std::fs::read_dir(db.join("f")).unwrap().next().is_none(), "the existing folder is untouched");
        rm(&[&da, &db]);
    }

    #[test]
    fn files_sent_both_ways_at_once_both_arrive() {
        let (da, db) = (xfile::test_dir("fx-both-a"), xfile::test_dir("fx-both-b"));
        let p = connected(&da, &db);
        p.a.send_files(files(&da, &[("from-a.bin", 20 * BLOB_CHUNK)]), false, Some(p.a_to_b.clone()), false);
        p.b.send_files(files(&db, &[("from-b.bin", 20 * BLOB_CHUNK)]), false, Some(p.b_to_a.clone()), false);
        for rx in [&p.ra, &p.rb] {
            for _ in 0..2 {
                let (_, _, _, _, ok, _, result) = final_batch(rx, 10);
                assert_eq!(ok, 1);
                assert!(matches!(result, BatchResult::Done { .. }));
            }
        }
        assert!(db.join("from-a.bin").is_file() && da.join("from-b.bin").is_file());
        rm(&[&da, &db]);
    }

    #[test]
    fn cancel_stops_both_ends_and_leaves_no_part_files_and_the_next_batch_works() {
        let (da, db) = (xfile::test_dir("fx-cancel-a"), xfile::test_dir("fx-cancel-b"));
        let p = connected_slow(&da, &db, Duration::from_millis(3));
        p.a.send_files(files(&da, &[("big.bin", 300 * BLOB_CHUNK)]), false, Some(p.a_to_b.clone()), false);
        thread::sleep(Duration::from_millis(200));
        p.a.cancel();
        assert_eq!(final_batch(&p.ra, 5).6, BatchResult::Cancelled);
        assert_eq!(final_batch(&p.rb, 5).6, BatchResult::Cancelled);
        assert!(no_part_files(&db));
        p.a.send_files(files(&da, &[("small.txt", 5)]), false, Some(p.a_to_b.clone()), false);
        assert!(matches!(final_batch(&p.ra, 10).6, BatchResult::Done { .. }));
        assert!(db.join("small.txt").is_file());
        rm(&[&da, &db]);
    }

    #[test]
    fn the_receiver_can_cancel_too() {
        let (da, db) = (xfile::test_dir("fx-rcancel-a"), xfile::test_dir("fx-rcancel-b"));
        let p = connected_slow(&da, &db, Duration::from_millis(3));
        p.a.send_files(files(&da, &[("big.bin", 300 * BLOB_CHUNK)]), false, Some(p.a_to_b.clone()), false);
        thread::sleep(Duration::from_millis(200));
        p.b.cancel();
        assert_eq!(final_batch(&p.rb, 5).6, BatchResult::Cancelled);
        assert_eq!(final_batch(&p.ra, 5).6, BatchResult::Cancelled);
        assert!(no_part_files(&db));
        rm(&[&da, &db]);
    }

    #[test]
    fn pausing_the_sender_ends_the_batch_on_both_ends() {
        let (da, db) = (xfile::test_dir("fx-pause-a"), xfile::test_dir("fx-pause-b"));
        let p = connected_slow(&da, &db, Duration::from_millis(3));
        p.a.send_files(files(&da, &[("big.bin", 300 * BLOB_CHUNK)]), false, Some(p.a_to_b.clone()), false);
        thread::sleep(Duration::from_millis(200));
        p.a.abort("paused");
        assert_eq!(final_batch(&p.ra, 5).6, BatchResult::Failed { reason: "paused".into() });
        assert_eq!(final_batch(&p.rb, 5).6, BatchResult::Failed { reason: "peer_paused".into() }, "told why");
        assert!(no_part_files(&db));
        rm(&[&da, &db]);
    }

    // ---- a drag's files ----

    /// A worker that was asked to send `paths` as a drag, and the other end of its link.
    struct Drag {
        fs: FileSync,
        rx: Receiver<Event>,
        link: Receiver<Msg>,
        reply: Sender<Msg>,
        dir: PathBuf,
    }

    fn dragging(name: &str, offer_reply: Duration, setup: impl FnOnce(&Path) -> Vec<PathBuf>) -> Drag {
        let dir = xfile::test_dir(name);
        let (ev, rx) = mpsc::channel();
        let fs = FileSync::new_with_timeouts(ev, dir.clone(), BATCH_IDLE, offer_reply);
        let paths = setup(&dir);
        let (link_tx, link) = mpsc::channel();
        fs.send_drag(paths, link_tx);
        Drag { fs, rx, link, reply: mpsc::channel().0, dir }
    }

    impl Drag {
        fn answer(&self, accept: bool) {
            let Msg::FilesOffer { batch, .. } = msg(&self.link) else { panic!("no offer") };
            let reason = (!accept).then(|| "busy".to_string());
            self.fs.blob_msg(Msg::FilesReply { batch, accept, reason }, self.reply.clone());
        }
    }

    /// The `DragCancel`s among what is on the link now and in the next moment.
    fn drag_cancels(link: &Receiver<Msg>) -> usize {
        std::iter::from_fn(|| link.recv_timeout(Duration::from_millis(400)).ok())
            .filter(|m| *m == Msg::DragCancel)
            .count()
    }

    #[test]
    fn a_drag_offer_is_marked() {
        let d = dragging("fx-drag-offer", OFFER_REPLY, |d| {
            std::fs::create_dir_all(d.join("leer")).unwrap();
            vec![write_file(d, "a.txt", 3), d.join("leer")]
        });
        let Msg::FilesOffer { root, count, total, empty_dirs, clip, drag, .. } = msg(&d.link) else {
            panic!("the offer comes first")
        };
        assert_eq!((root.as_deref(), count, total, clip, drag), (Some("drag"), 1, 3, false, true));
        assert_eq!(empty_dirs, ["leer"]);
        rm(&[&d.dir]);
    }

    #[test]
    fn a_drag_has_the_file_limits_not_the_clipboard_ones() {
        let d = dragging("fx-drag-big", OFFER_REPLY, |d| vec![sparse(&d.join("big"), MAX_CLIP_FILES_BYTES + 1)]);
        assert!(matches!(msg(&d.link), Msg::FilesOffer { drag: true, .. }));
        rm(&[&d.dir]);
    }

    #[test]
    fn a_drag_that_arrives_is_not_cancelled() {
        let (da, db) = (xfile::test_dir("fx-drag-a"), xfile::test_dir("fx-drag-b"));
        let p = connected(&da, &db);
        let (tap_tx, tap) = mpsc::channel();
        let (link, out) = mpsc::channel::<Msg>();
        let to_b = p.a_to_b.clone();
        thread::spawn(move || {
            while let Ok(m) = out.recv() {
                let _ = tap_tx.send(m.clone());
                let _ = to_b.send(m);
            }
        });
        let (s, _, base) = stage("fx-drag-arrive-stage", &[drag_item("a.txt", false)]);
        p.b.expect_drag(move || Some(s));
        p.a.send_drag(vec![write_file(&da, "a.txt", 3)], link);
        let sent = final_batch(&p.ra, 10);
        assert!(matches!(sent.6, BatchResult::Done { .. }));
        assert_eq!((sent.1.as_str(), sent.4, sent.5), ("a.txt", 1, 0), "named after what was dragged");
        assert_eq!(drag_cancels(&tap), 0);
        rm(&[&da, &db, &base]);
    }

    #[test]
    fn a_drag_that_cannot_be_read_is_cancelled() {
        let d = dragging("fx-drag-gone", OFFER_REPLY, |d| vec![d.join("vanished")]);
        assert_eq!(msg(&d.link), Msg::DragCancel, "no offer");
        assert_eq!(final_batch(&d.rx, 3).6, BatchResult::Failed { reason: "unreadable".into() });
        assert_eq!(drag_cancels(&d.link), 0);
        rm(&[&d.dir]);
    }

    #[cfg(unix)]
    #[test]
    fn a_drag_with_a_folder_that_cannot_be_read_is_cancelled() {
        use std::os::unix::fs::PermissionsExt;
        let d = dragging("fx-drag-locked", OFFER_REPLY, |d| {
            write_file(d, "f/a.txt", 1);
            std::fs::create_dir_all(d.join("f/locked")).unwrap();
            std::fs::set_permissions(d.join("f/locked"), std::fs::Permissions::from_mode(0o000)).unwrap();
            vec![d.join("f")]
        });
        let first = msg(&d.link);
        std::fs::set_permissions(d.dir.join("f/locked"), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(first, Msg::DragCancel, "no offer");
        assert_eq!(drag_cancels(&d.link), 0);
        rm(&[&d.dir]);
    }

    #[cfg(unix)]
    #[test]
    fn a_drag_with_entries_that_cannot_be_examined_is_cancelled() {
        use std::os::unix::fs::PermissionsExt;
        // Names can be listed but not looked up: read without execute.
        let d = dragging("fx-drag-noexec", OFFER_REPLY, |d| {
            write_file(d, "f/a.txt", 1);
            std::fs::set_permissions(d.join("f"), std::fs::Permissions::from_mode(0o600)).unwrap();
            vec![d.join("f")]
        });
        let first = msg(&d.link);
        std::fs::set_permissions(d.dir.join("f"), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(first, Msg::DragCancel, "no offer");
        assert_eq!(final_batch(&d.rx, 3).6, BatchResult::Failed { reason: "unreadable".into() });
        assert_eq!(drag_cancels(&d.link), 0);
        rm(&[&d.dir]);
    }

    #[cfg(unix)]
    #[test]
    fn a_drag_with_a_link_or_special_file_is_refused() {
        use std::os::unix::{fs::symlink, net::UnixListener};
        type Put = fn(&Path);
        let puts: [Put; 4] = [
            |d| symlink("a.txt", d.join("f/link")).unwrap(),
            |d| symlink("f", d.join("link")).unwrap(),
            |d| drop(UnixListener::bind(d.join("f/s")).unwrap()),
            |d| drop(UnixListener::bind(d.join("link")).unwrap()),
        ];
        for (i, put) in puts.into_iter().enumerate() {
            let d = dragging("fxl", OFFER_REPLY, |d| {
                write_file(d, "f/a.txt", 1);
                put(d);
                let top = d.join("link");
                [d.join("f")].into_iter().chain(top.symlink_metadata().is_ok().then_some(top)).collect()
            });
            assert_eq!(msg(&d.link), Msg::DragCancel, "no offer ({i})");
            let failed = final_batch(&d.rx, 3);
            assert_eq!((failed.2, failed.6), (true, BatchResult::Failed { reason: "links".into() }), "{i}");
            assert_eq!(drag_cancels(&d.link), 0);
            rm(&[&d.dir]);
        }
    }

    #[test]
    fn a_failed_drag_is_a_folder_only_if_the_first_item_is() {
        for (first, folder) in [("a.txt", false), ("f", true)] {
            let d = dragging("fx-drag-kind", OFFER_REPLY, |d| {
                write_file(d, "a.txt", 1);
                write_file(d, "f/b", 1);
                vec![d.join(first)]
            });
            d.answer(false);
            let failed = final_batch(&d.rx, 3);
            assert_eq!((failed.1.as_str(), failed.2), (first, folder));
            rm(&[&d.dir]);
        }
    }

    #[test]
    fn a_refused_drag_is_cancelled() {
        let d = dragging("fx-drag-refused", OFFER_REPLY, |d| vec![write_file(d, "a", 1)]);
        d.answer(false);
        assert_eq!(final_batch(&d.rx, 3).6, BatchResult::Failed { reason: "busy".into() });
        assert_eq!(drag_cancels(&d.link), 1);
        rm(&[&d.dir]);
    }

    #[test]
    fn an_unanswered_drag_is_cancelled() {
        let d = dragging("fx-drag-timeout", Duration::from_millis(300), |d| vec![write_file(d, "a", 1)]);
        assert_eq!(final_batch(&d.rx, 3).6, BatchResult::Failed { reason: "timeout".into() });
        assert_eq!(drag_cancels(&d.link), 1);
        rm(&[&d.dir]);
    }

    #[test]
    fn a_drag_cancelled_or_aborted_tells_the_peer_once() {
        for reason in ["cancelled", "paused"] {
            let d = dragging("fx-drag-abort", OFFER_REPLY, |d| vec![write_file(d, "a", 10 * BLOB_CHUNK)]);
            d.answer(true);
            assert!(matches!(msg(&d.link), Msg::BlobStart { .. }));
            d.fs.abort(reason);
            final_batch(&d.rx, 3);
            assert_eq!(drag_cancels(&d.link), 1, "{reason}");
            rm(&[&d.dir]);
        }
        // While the files are still being listed, too.
        let d = dragging("fx-drag-abort-scan", OFFER_REPLY, |d| vec![write_file(d, "a", 1)]);
        d.fs.cancel(); // queued right behind the send: the scan's result has not been taken yet
        assert_eq!(final_batch(&d.rx, 3).6, BatchResult::Cancelled);
        assert_eq!(drag_cancels(&d.link), 1);
        rm(&[&d.dir]);
    }

    #[test]
    fn a_drag_with_a_skipped_file_is_cancelled() {
        let d = dragging("fx-drag-skip", OFFER_REPLY, |d| vec![write_file(d, "a", 3)]);
        let Msg::FilesOffer { batch, .. } = msg(&d.link) else { panic!("no offer") };
        std::fs::remove_file(d.dir.join("a")).unwrap();
        d.fs.blob_msg(Msg::FilesReply { batch, accept: true, reason: None }, d.reply.clone());
        assert_eq!(final_batch(&d.rx, 3).5, 1);
        assert_eq!(drag_cancels(&d.link), 1);
        rm(&[&d.dir]);
    }

    #[test]
    fn a_busy_sender_cancels_the_drag() {
        let d = dragging("fx-drag-busy", OFFER_REPLY, |d| vec![write_file(d, "a", 1)]);
        let (link, second) = mpsc::channel();
        d.fs.send_drag(vec![d.dir.join("a")], link);
        assert_eq!(final_batch(&d.rx, 3).6, BatchResult::Failed { reason: "busy".into() });
        assert_eq!(msg(&second), Msg::DragCancel);
        assert_eq!(drag_cancels(&second), 0);
        d.answer(true); // the first send goes on
        assert!(matches!(msg(&d.link), Msg::BlobStart { .. }));
        rm(&[&d.dir]);
    }

    // ---- receiving a drag ----

    fn drag_item(name: &str, dir: bool) -> DragItem {
        DragItem { name: name.into(), dir }
    }

    /// A stage below a fresh folder `name`, its placeholders, and that folder.
    fn stage(name: &str, items: &[DragItem]) -> (Stage, Vec<PathBuf>, PathBuf) {
        let base = xfile::test_dir(name);
        let stage = Stage::create(&base, items).unwrap();
        let paths = stage.items().into_iter().map(|(p, _)| p).collect();
        (stage, paths, base)
    }

    fn drag_hook(fs: &FileSync) -> Receiver<bool> {
        let (tx, rx) = mpsc::channel();
        fs.set_drag_hook(Arc::new(move |ok| {
            let _ = tx.send(ok);
        }));
        rx
    }

    fn reported(done: &Receiver<bool>) -> bool {
        done.recv_timeout(Duration::from_secs(10)).expect("the drag hook was not called")
    }

    fn not_reported(done: &Receiver<bool>) -> bool {
        done.recv_timeout(Duration::from_millis(300)).is_err()
    }

    fn empty(dir: &Path) -> bool {
        std::fs::read_dir(dir).unwrap().next().is_none()
    }

    /// The next batch's result and whether it says it was a drag.
    fn drag_batch(rx: &Receiver<Event>) -> (BatchResult, bool, u32, u32) {
        let end = Instant::now() + Duration::from_secs(10);
        while Instant::now() < end {
            if let Ok(Event::Batch { result, drag, ok, failed, .. }) = rx.recv_timeout(Duration::from_millis(50)) {
                return (result, drag, ok, failed);
            }
        }
        panic!("no batch event");
    }

    impl Recv {
        fn offer_drag(&self, batch: u32, count: u32, total: u64, empty: &[&str]) -> (bool, Option<String>) {
            self.fs.blob_msg(
                Msg::FilesOffer {
                    batch,
                    root: Some("drag".into()),
                    count,
                    total,
                    empty_dirs: empty.iter().map(|s| s.to_string()).collect(),
                    clip: false,
                    drag: true,
                },
                self.reply.clone(),
            );
            let Msg::FilesReply { accept, reason, .. } = msg(&self.replies) else { panic!("no reply") };
            (accept, reason)
        }
    }

    #[test]
    fn a_drag_batch_fills_the_stage_then_reports() {
        let (da, db) = (xfile::test_dir("fx-dr-pair-a"), xfile::test_dir("fx-dr-pair-b"));
        let p = connected(&da, &db);
        let (s, paths, base) = stage("fx-dr-pair-stage", &[drag_item("a.txt", false)]);
        let done = drag_hook(&p.b);
        p.b.expect_drag(move || Some(s));
        p.a.send_drag(vec![write_file(&da, "a.txt", 3)], p.a_to_b.clone());
        assert!(reported(&done));
        assert_eq!(std::fs::read(&paths[0]).unwrap(), [0, 1, 2]);
        assert!(empty(&db), "nothing goes to the download folder");
        assert_eq!(drag_batch(&p.rb), (BatchResult::Done { path: None }, true, 1, 0));
        assert_eq!(drag_batch(&p.ra), (BatchResult::Done { path: None }, true, 1, 0), "the sender's says so too");
        assert!(not_reported(&done), "once");
        rm(&[&da, &db, &base]);
    }

    #[test]
    fn an_empty_file_and_folder_report_only_when_the_batch_is_done() {
        let r = receiver("fx-dr-empty");
        let (s, paths, base) = stage("fx-dr-empty-stage", &[drag_item("e", false), drag_item("d", true)]);
        let done = drag_hook(&r.fs);
        r.fs.expect_drag(move || Some(s));
        assert_eq!(r.offer_drag(1, 1, 0, &["d/sub"]), (true, None));
        r.file(1, 1, "e", b"");
        assert!(not_reported(&done), "not before FilesDone");
        r.done(1, 1, 0);
        assert!(reported(&done));
        assert!(paths[0].is_file() && paths[1].join("sub").is_dir());
        assert!(empty(&r.dir));
        rm(&[&r.dir, &base]);
    }

    #[test]
    fn a_lost_file_reports_failure() {
        for (sent, failed) in [(0, 1), (0, 0)] {
            let r = receiver("fx-dr-lost");
            let (s, _, base) = stage("fx-dr-lost-stage", &[drag_item("a", false)]);
            let done = drag_hook(&r.fs);
            r.fs.expect_drag(move || Some(s));
            assert!(r.offer_drag(1, 1, 3, &[]).0);
            r.done(1, sent, failed);
            assert!(!reported(&done));
            let (_, drag, ok, failed) = drag_batch(&r.rx);
            assert_eq!((drag, ok, failed), (true, 0, 1), "one that never came is lost too");
            assert!(empty(&base) && empty(&r.dir));
            assert!(not_reported(&done));
            rm(&[&r.dir, &base]);
        }
    }

    #[test]
    fn a_drag_that_does_not_fill_the_stage_is_a_failure() {
        let r = receiver("fx-dr-nofill");
        let (s, _, base) = stage("fx-dr-nofill-stage", &[drag_item("a", false)]);
        let done = drag_hook(&r.fs);
        r.fs.expect_drag(move || Some(s));
        assert!(r.offer_drag(1, 1, 1, &[]).0);
        r.file(1, 1, "other", b"x");
        r.done(1, 1, 0);
        assert!(!reported(&done));
        assert_eq!(drag_batch(&r.rx).0, BatchResult::Failed { reason: "disk".into() });
        assert!(empty(&base));
        rm(&[&r.dir, &base]);
    }

    #[test]
    fn a_drag_offer_without_a_stage_is_refused() {
        let r = receiver("fx-dr-nostage");
        let done = drag_hook(&r.fs);
        assert_eq!(r.offer_drag(1, 1, 3, &[]), (false, Some("cancelled".into())), "it was cancelled here meanwhile");
        assert!(empty(&r.dir));
        assert!(not_reported(&done), "no stage came to an end");
        rm(&[&r.dir]);
    }

    #[test]
    fn a_refused_drag_offer_discards_the_stage_and_reports() {
        for (count, dirs, reason) in [(MAX_BATCH_FILES as u32 + 1, "a", "too_many"), (1, "../a", "invalid")] {
            let r = receiver("fx-dr-refused");
            let (s, _, base) = stage("fx-dr-refused-stage", &[drag_item("a", false)]);
            let done = drag_hook(&r.fs);
            r.fs.expect_drag(move || Some(s));
            assert_eq!(r.offer_drag(1, count, 1, &[dirs]), (false, Some(reason.into())));
            assert!(!reported(&done));
            assert!(empty(&base));
            assert!(not_reported(&done));
            rm(&[&r.dir, &base]);
        }
    }

    #[test]
    fn a_stage_waits_through_other_batches_and_a_newer_one_replaces_it() {
        let r = receiver("fx-dr-newer");
        let (old, _, old_base) = stage("fx-dr-newer-old", &[drag_item("a", false)]);
        let (new, paths, new_base) = stage("fx-dr-newer-new", &[drag_item("b", false)]);
        let done = drag_hook(&r.fs);
        r.fs.expect_drag(move || Some(old));
        r.fs.expect_drag(move || Some(new));
        assert!(r.offer(1, Some("f"), 0, 0, &[]).0, "an ordinary batch does not use the stage");
        r.done(1, 0, 0);
        assert!(empty(&old_base));
        assert!(r.offer_drag(2, 1, 1, &[]).0);
        r.file(1, 2, "b", b"x");
        r.done(2, 1, 0);
        assert!(reported(&done));
        assert_eq!(std::fs::read(&paths[0]).unwrap(), b"x");
        assert!(not_reported(&done), "the replaced stage does not report");
        rm(&[&r.dir, &old_base, &new_base]);
    }

    #[test]
    fn drop_drag_cancels_the_batch_and_discards_the_stage() {
        let r = receiver("fx-dr-drop");
        let (s, _, base) = stage("fx-dr-drop-stage", &[drag_item("a", false)]);
        let done = drag_hook(&r.fs);
        r.fs.expect_drag(move || Some(s));
        assert!(r.offer_drag(1, 1, 50, &[]).0);
        r.start(1, 1, "a", 50);
        r.fs.blob_msg(Msg::BlobChunk { id: FILE_ID_BIT | 1, data: vec![1; 10] }, r.reply.clone());
        r.fs.drop_drag("cancelled");
        loop {
            match msg(&r.replies) {
                Msg::FilesCancel { batch: 1, reason } => {
                    assert_eq!(reason.as_deref(), Some("cancelled"));
                    break;
                }
                Msg::BlobAck { .. } => {}
                other => panic!("unexpected {other:?}"),
            }
        }
        assert_eq!(msg(&r.replies), Msg::BlobCancel { id: FILE_ID_BIT | 1 });
        assert_eq!(drag_batch(&r.rx).0, BatchResult::Cancelled);
        assert!(empty(&base) && empty(&r.dir));
        assert!(not_reported(&done), "the caller knows");

        // A stage no offer has come for yet.
        let (s, _, waiting) = stage("fx-dr-drop-waiting", &[drag_item("a", false)]);
        r.fs.expect_drag(move || Some(s));
        r.fs.drop_drag("cancelled");
        assert_eq!(r.offer_drag(2, 1, 1, &[]), (false, Some("cancelled".into())));
        assert!(empty(&waiting));
        assert!(not_reported(&done));
        rm(&[&r.dir, &base, &waiting]);
    }

    #[test]
    fn a_drag_that_fails_here_is_reported_however_far_its_files_are() {
        let timeout = || BatchResult::Failed { reason: "timeout".into() };
        for far in ["waiting", "receiving", "filled"] {
            let r = receiver("fx-dr-fails");
            let (s, _, base) = stage("fx-dr-fails-stage", &[drag_item("d", true)]);
            let done = drag_hook(&r.fs);
            r.fs.expect_drag(move || Some(s));
            if far != "waiting" {
                assert!(r.offer_drag(1, 1, 1, &[]).0);
            }
            if far == "filled" {
                r.file(1, 1, "d/a", b"x");
                r.done(1, 1, 0);
                assert!(reported(&done));
                assert_eq!(drag_batch(&r.rx).0, BatchResult::Done { path: None });
            }
            r.fs.drop_drag("timeout");
            let got = final_batch(&r.rx, 5);
            assert_eq!((got.0, got.1.as_str(), got.2, got.6), (FileDir::Recv, "d", true, timeout()), "{far}");
            if far == "receiving" {
                let cancel = Msg::FilesCancel { batch: 1, reason: Some("timeout".into()) };
                assert_eq!(msg(&r.replies), cancel, "the other side is told why");
            }
            assert!(empty(&base) && not_reported(&done));
            assert!(r.rx.try_recv().is_err(), "once");
            // The offer of a big folder comes only now: no second notice for it.
            assert_eq!(r.offer_drag(2, 1, 1, &[]), (false, Some("cancelled".into())));
            rm(&[&r.dir, &base]);
        }
    }

    #[test]
    fn dragged_names_that_must_be_cleaned_arrive() {
        let (da, db) = (xfile::test_dir("fx-dr-clean-a"), xfile::test_dir("fx-dr-clean-b"));
        let p = connected(&da, &db);
        let long = "n".repeat(200);
        let names =
            if cfg!(windows) { ["x/a_b", "y/a_b", "x/CONx", "y/z"] } else { ["x/a\\b", "y/a_b", "x/a:b", "y/CON"] };
        let mut paths: Vec<PathBuf> = names.iter().map(|n| write_file(&da, n, 1)).collect();
        paths.push(write_file(&da, &format!("{long}1"), 1));
        paths.push(write_file(&da, &format!("{long}2"), 1));
        let items = xscan::drag_items(&paths).unwrap();
        let (s, staged, base) = stage("fx-dr-clean-stage", &items);
        let done = drag_hook(&p.b);
        p.b.expect_drag(move || Some(s));
        p.a.send_drag(paths, p.a_to_b.clone());
        assert!(reported(&done));
        assert!(staged.iter().all(|p| std::fs::metadata(p).unwrap().len() == 1));
        rm(&[&da, &db, &base]);
    }

    #[test]
    fn a_filled_stage_stays_until_it_is_dropped() {
        for end in ["abort", "next", "drop"] {
            let r = receiver("fx-dr-filled");
            let (s, paths, base) = stage("fx-dr-filled-stage", &[drag_item("a", false)]);
            let done = drag_hook(&r.fs);
            r.fs.expect_drag(move || Some(s));
            assert!(r.offer_drag(1, 1, 1, &[]).0);
            r.file(1, 1, "a", b"x");
            r.done(1, 1, 0);
            assert!(reported(&done));
            let (next, _, next_base) = stage("fx-dr-filled-next", &[drag_item("b", false)]);
            match end {
                "abort" => r.fs.abort("paused"),
                "next" => {
                    r.fs.expect_drag(move || Some(next));
                    r.fs.drop_drag("cancelled");
                }
                _ => r.fs.drop_drag("cancelled"),
            }
            r.offer_drag(2, 1, 1, &[]); // the worker has taken what came before it
            assert_eq!(paths[0].exists(), end != "drop", "{end}");
            assert!(not_reported(&done));
            rm(&[&r.dir, &base, &next_base]);
        }
    }

    #[test]
    fn an_abort_discards_waiting_and_unfinished_stages() {
        for (reason, offered) in [("paused", false), ("paused", true), ("not_connected", true)] {
            let r = receiver("fx-dr-abort");
            let (s, _, base) = stage("fx-dr-abort-stage", &[drag_item("a", false)]);
            let done = drag_hook(&r.fs);
            r.fs.expect_drag(move || Some(s));
            if offered {
                assert!(r.offer_drag(1, 1, 50, &[]).0);
                r.start(1, 1, "a", 50);
            }
            r.fs.abort(reason);
            assert!(!reported(&done));
            assert!(empty(&base) && empty(&r.dir));
            assert!(not_reported(&done));
            rm(&[&r.dir, &base]);
        }
    }

    #[test]
    fn a_new_drag_without_a_stage_leaves_the_filled_one_alone() {
        let r = receiver("fx-dr-nocreate");
        let (s, paths, base) = stage("fx-dr-nocreate-stage", &[drag_item("a", false)]);
        let (waiting, _, waiting_base) = stage("fx-dr-nocreate-waiting", &[drag_item("b", false)]);
        let done = drag_hook(&r.fs);
        r.fs.expect_drag(move || Some(s));
        assert!(r.offer_drag(1, 1, 1, &[]).0);
        r.file(1, 1, "a", b"x");
        r.done(1, 1, 0);
        assert!(reported(&done));
        r.fs.expect_drag(move || Some(waiting));
        r.fs.expect_drag(move || None);
        r.fs.drop_drag("cancelled");
        assert_eq!(r.offer_drag(2, 1, 1, &[]), (false, Some("cancelled".into())));
        assert_eq!(std::fs::read(&paths[0]).unwrap(), b"x");
        assert!(empty(&waiting_base), "the one still waiting is gone");
        assert!(not_reported(&done));
        rm(&[&r.dir, &base, &waiting_base]);
    }

    #[test]
    fn a_new_drag_cancels_the_one_still_being_received() {
        for with_stage in [true, false] {
            let r = receiver("fx-dr-overtake");
            let (old, _, old_base) = stage("fx-dr-overtake-old", &[drag_item("a", false)]);
            let (new, paths, new_base) = stage("fx-dr-overtake-new", &[drag_item("b", false)]);
            let done = drag_hook(&r.fs);
            r.fs.expect_drag(move || Some(old));
            assert!(r.offer_drag(1, 1, 1, &[]).0);
            r.file(1, 1, "a", b"x");
            r.fs.expect_drag(move || with_stage.then_some(new));
            r.done(1, 1, 0); // too late: the old batch is gone
            let cancel = Msg::FilesCancel { batch: 1, reason: Some("cancelled".into()) };
            assert_eq!(msg(&r.replies), cancel);
            assert_eq!(drag_batch(&r.rx).0, BatchResult::Cancelled);
            assert!(empty(&old_base));
            assert!(not_reported(&done), "the old drag does not speak for the new one");
            if with_stage {
                assert!(r.offer_drag(2, 1, 1, &[]).0);
                r.file(2, 2, "b", b"y");
                r.done(2, 1, 0);
                assert!(reported(&done));
                assert_eq!(std::fs::read(&paths[0]).unwrap(), b"y");
            }
            rm(&[&r.dir, &old_base, &new_base]);
        }
    }
}

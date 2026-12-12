//! Sending and receiving files over the chunked transfer layer (`blob`).
//!
//! Files have a worker of their own, apart from the clipboard's: its own receiver (which
//! writes to disk) and sender, one transfer in each direction. File transfers are told from
//! clipboard images by the top bit of their id (`protocol::FILE_ID_BIT`). Progress and the
//! outcome reach the GUI as `Event::File`.

use crate::blob::{spawn_send_file, BlobReceiver, RecvOutcome, SendEvent, SendHandle};
use crate::ipc::{Event, FileDir, FileState};
use crate::protocol::{is_file_id, BlobKind, Msg, BLOB_ACK_TIMEOUT, FILE_ID_BIT, MAX_FILE};
use crate::xfile;
use log::{info, warn};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

/// Second-highest id bit: set in the ids of one side of a session (see `FileSync::set_side`),
/// so the two sides never use the same id for the files they send each other.
const SIDE_BIT: u32 = 0x4000_0000;

/// How often progress is reported.
const PROGRESS_EVERY: Duration = Duration::from_millis(250);

enum Cmd {
    Send {
        path: PathBuf,
        link: Option<Sender<Msg>>,
        paused: bool,
    },
    /// A `Blob*` message from the peer, and the link to answer on.
    Blob(Msg, Sender<Msg>),
    /// Which side of the session this machine is (`SessionInfo::wins_ties`).
    Side(bool),
    /// Drop everything in progress, for this reason (see `FileState::Failed`).
    Abort(&'static str),
}

/// Handle to the file worker.
#[derive(Clone)]
pub struct FileSync {
    tx: Sender<Cmd>,
}

impl FileSync {
    /// Starts the worker; files are received into the download folder. (Unfinished files a
    /// crashed run left there are deleted when the first file comes in, not before: reading
    /// the folder can make macOS ask for access to it.)
    pub fn new(events: Sender<Event>) -> FileSync {
        FileSync::new_with(events, xfile::receive_dir())
    }

    pub fn new_with(events: Sender<Event>, dir: PathBuf) -> FileSync {
        let (tx, rx) = mpsc::channel();
        let spawned = thread::Builder::new().name("filexfer".into()).spawn(move || Worker::new(events, dir).run(rx));
        if let Err(e) = spawned {
            warn!("file transfer disabled: {e}");
        }
        FileSync { tx }
    }

    /// Sends the file at `path` over `link` (`None`: not connected). `paused`: sharing is paused.
    pub fn send(&self, path: PathBuf, link: Option<Sender<Msg>>, paused: bool) {
        let _ = self.tx.send(Cmd::Send { path, link, paused });
    }

    /// A `BlobStart/Chunk/Ack/End/Cancel` of a file transfer; `reply` is the link to the peer.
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
}

struct Outgoing {
    id: u32,
    name: String,
    total: u64,
    handle: SendHandle,
    link: Sender<Msg>,
    /// The most the receiver has acknowledged; `None` before its first acknowledgement.
    acked: Option<u64>,
    /// When the sender thread was first seen to be done (waiting for the last acknowledgement).
    sent_all_at: Option<Instant>,
}

struct Worker {
    events: Sender<Event>,
    dir: PathBuf,
    side_bit: u32,
    /// Leftover temporary files were looked for (once, before the first file is received).
    cleaned: bool,
    receiver: BlobReceiver,
    /// Name of the file being received (the receiver forgets it when it drops the transfer).
    recv_name: Option<String>,
    sending: Option<Outgoing>,
    next_id: u32,
    /// Where to answer the peer (the link of the last `Blob*` message), for stall timeouts.
    reply: Option<Sender<Msg>>,
    last_report: Instant,
}

impl Worker {
    fn new(events: Sender<Event>, dir: PathBuf) -> Worker {
        Worker {
            events,
            receiver: BlobReceiver::with_files(MAX_FILE, dir.clone()),
            dir,
            side_bit: 0,
            cleaned: false,
            recv_name: None,
            sending: None,
            next_id: 1,
            reply: None,
            last_report: Instant::now(),
        }
    }

    fn run(mut self, rx: Receiver<Cmd>) {
        loop {
            match rx.recv_timeout(PROGRESS_EVERY) {
                Ok(cmd) => self.handle(cmd),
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

    fn emit(&self, dir: FileDir, name: &str, state: FileState) {
        let _ = self.events.send(Event::File { dir, name: name.to_string(), state });
    }

    fn fail(&self, dir: FileDir, name: &str, reason: &str) {
        self.emit(dir, name, FileState::Failed { reason: reason.to_string() });
    }

    fn handle(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Send { path, link, paused } => self.start_send(path, link, paused),
            Cmd::Blob(msg, reply) => {
                self.reply = Some(reply.clone());
                self.on_blob(msg, &reply);
            }
            Cmd::Side(first) => self.side_bit = if first { SIDE_BIT } else { 0 },
            Cmd::Abort(reason) => self.abort(reason),
        }
    }

    fn start_send(&mut self, path: PathBuf, link: Option<Sender<Msg>>, paused: bool) {
        self.reap();
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let fail = |w: &Worker, reason: &str| w.fail(FileDir::Send, &name, reason);
        let Some(link) = link else { return fail(self, "not_connected") };
        if paused {
            return fail(self, "paused");
        }
        if self.sending.is_some() {
            return fail(self, "busy");
        }
        let Ok(meta) = std::fs::metadata(&path) else { return fail(self, "unreadable") };
        if !meta.is_file() {
            return fail(self, "unreadable");
        }
        if meta.len() > MAX_FILE {
            return fail(self, "too_large");
        }
        let Ok(file) = std::fs::File::open(&path) else { return fail(self, "unreadable") };
        let id = FILE_ID_BIT | self.side_bit | (self.next_id & !(FILE_ID_BIT | SIDE_BIT));
        self.next_id = self.next_id.wrapping_add(1);
        info!("file transfer: sending {name} ({} bytes)", meta.len());
        let handle = spawn_send_file(id, 0, name.clone(), file, meta.len(), link.clone());
        self.emit(FileDir::Send, &name, FileState::Progress { done: 0, total: meta.len() });
        self.sending = Some(Outgoing { id, name, total: meta.len(), handle, link, acked: None, sent_all_at: None });
    }

    fn on_blob(&mut self, msg: Msg, reply: &Sender<Msg>) {
        let now = Instant::now();
        match msg {
            Msg::BlobAck { id, received } => {
                if let Some(o) = self.sending.as_mut().filter(|o| o.id == id) {
                    o.acked = Some(o.acked.map_or(received, |a| a.max(received)));
                    o.handle.event(SendEvent::Ack(received));
                }
            }
            Msg::BlobCancel { id } => {
                if self.sending.as_ref().is_some_and(|o| o.id == id) {
                    let o = self.sending.take().expect("checked above");
                    o.handle.event(SendEvent::Cancel);
                    self.fail(FileDir::Send, &o.name, "cancelled");
                }
                if self.receiver.active_id() == Some(id) {
                    self.receiver.on_cancel(id);
                    self.fail_recv("cancelled");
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
            _ => {}
        }
    }

    /// A file starts coming in: refuses it (and tells the user why, where it matters) or
    /// starts receiving it.
    fn on_start(&mut self, id: u32, kind: BlobKind, len: u64, reply: &Sender<Msg>, now: Instant) {
        let cancel = |reply: &Sender<Msg>| {
            let _ = reply.send(Msg::BlobCancel { id });
        };
        let BlobKind::File { path: name, .. } = &kind else { return cancel(reply) };
        let name = xfile::sanitize_name(name);
        if !is_file_id(id) || self.receiver.active_id().is_some() {
            return cancel(reply); // not ours, or busy: the transfer running now carries on
        }
        if len > MAX_FILE {
            cancel(reply);
            return self.fail(FileDir::Recv, &name, "too_large");
        }
        if !self.cleaned {
            self.cleaned = true;
            xfile::clean_stale(&self.dir);
        }
        match self.receiver.on_start(id, kind, len, now) {
            RecvOutcome::None => {
                info!("file transfer: receiving {name} ({len} bytes)");
                self.recv_name = Some(name);
            }
            RecvOutcome::SaveFailed => {
                cancel(reply);
                self.fail(FileDir::Recv, &name, "disk");
            }
            _ => cancel(reply),
        }
    }

    /// Does what the receiver asks for after a message of transfer `id`.
    fn answer(&mut self, id: u32, outcome: RecvOutcome, reply: &Sender<Msg>) {
        match outcome {
            RecvOutcome::None | RecvOutcome::Done(_) => {}
            RecvOutcome::Ack(received) => {
                let _ = reply.send(Msg::BlobAck { id, received });
            }
            RecvOutcome::Cancel => {
                let _ = reply.send(Msg::BlobCancel { id });
                self.fail_recv("cancelled");
            }
            RecvOutcome::SaveFailed => {
                let _ = reply.send(Msg::BlobCancel { id });
                self.fail_recv("disk");
            }
            RecvOutcome::FileDone { name, path, len } => {
                info!("file transfer: received {name} ({len} bytes)");
                self.recv_name = None;
                // The sender reports "sent" only on this: the whole file is saved.
                let _ = reply.send(Msg::BlobAck { id, received: len });
                self.emit(FileDir::Recv, &name, FileState::Done { path: Some(path.to_string_lossy().into_owned()) });
            }
        }
    }

    fn fail_recv(&mut self, reason: &str) {
        if let Some(name) = self.recv_name.take() {
            self.fail(FileDir::Recv, &name, reason);
        }
    }

    /// Reports a sender that has ended and forgets it. A send counts as done only when the
    /// receiver has acknowledged the whole file; its last acknowledgement may be late, but
    /// not later than `BLOB_ACK_TIMEOUT`.
    fn reap(&mut self) {
        let Some(o) = self.sending.as_mut().filter(|o| o.handle.is_finished()) else { return };
        let outcome = if !o.handle.completed() {
            Some(Err("timeout"))
        } else if o.acked.is_some_and(|a| a >= o.total) {
            Some(Ok(()))
        } else if o.sent_all_at.get_or_insert_with(Instant::now).elapsed() > BLOB_ACK_TIMEOUT {
            Some(Err("timeout"))
        } else {
            None
        };
        let Some(outcome) = outcome else { return };
        let o = self.sending.take().expect("checked above");
        match outcome {
            Ok(()) => {
                info!("file transfer: sent {}", o.name);
                self.emit(FileDir::Send, &o.name, FileState::Done { path: None });
            }
            Err(reason) => {
                let _ = o.link.send(Msg::BlobCancel { id: o.id });
                self.fail(FileDir::Send, &o.name, reason);
            }
        }
    }

    fn tick(&mut self) {
        self.last_report = Instant::now();
        self.reap();
        if let Some(o) = &self.sending {
            self.emit(FileDir::Send, &o.name, FileState::Progress { done: o.handle.sent(), total: o.total });
        }
        if let Some((_, name, done, total)) = self.receiver.progress() {
            self.emit(FileDir::Recv, &name, FileState::Progress { done, total });
        }
        if let Some(id) = self.receiver.check_stall(Instant::now()) {
            warn!("file transfer: nothing received for a while, dropped");
            if let Some(reply) = &self.reply {
                let _ = reply.send(Msg::BlobCancel { id });
            }
            self.fail_recv("timeout");
        }
    }

    fn abort(&mut self, reason: &str) {
        if let Some(o) = self.sending.take() {
            o.handle.event(SendEvent::Cancel);
            // The sender thread says so itself while it runs; once it is done, we do.
            let _ = o.link.send(Msg::BlobCancel { id: o.id });
            self.fail(FileDir::Send, &o.name, reason);
        }
        if let Some(id) = self.receiver.active_id() {
            self.receiver.reset();
            if let Some(reply) = &self.reply {
                let _ = reply.send(Msg::BlobCancel { id });
            }
            self.fail_recv(reason);
        }
        self.recv_name = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{BlobKind, BLOB_CHUNK};
    use std::path::Path;

    fn file_events(rx: &Receiver<Event>) -> Vec<(FileDir, String, FileState)> {
        let mut v = Vec::new();
        while let Ok(ev) = rx.recv_timeout(Duration::from_millis(100)) {
            if let Event::File { dir, name, state } = ev {
                v.push((dir, name, state));
            }
        }
        v
    }

    /// The next final state (Done or Failed) of a file event, skipping progress.
    fn outcome(rx: &Receiver<Event>, secs: u64) -> (FileDir, String, FileState) {
        let end = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < end {
            if let Ok(Event::File { dir, name, state }) = rx.recv_timeout(Duration::from_millis(100)) {
                if !matches!(state, FileState::Progress { .. }) {
                    return (dir, name, state);
                }
            }
        }
        panic!("no final file event");
    }

    fn write_file(dir: &Path, name: &str, len: usize) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, (0..len).map(|i| (i % 251) as u8).collect::<Vec<_>>()).unwrap();
        path
    }

    /// Two workers joined by a pair of channels, like the two ends of a session.
    fn connected(dir_a: &Path, dir_b: &Path) -> (FileSync, Receiver<Event>, FileSync, Receiver<Event>, Sender<Msg>) {
        let ((ea, ra), (eb, rb)) = (mpsc::channel(), mpsc::channel());
        let (a, b) = (FileSync::new_with(ea, dir_a.to_path_buf()), FileSync::new_with(eb, dir_b.to_path_buf()));
        a.set_side(true);
        b.set_side(false);
        let (a_to_b, a_out) = mpsc::channel::<Msg>();
        let (b_to_a, b_out) = mpsc::channel::<Msg>();
        let (b2, b_to_a2) = (b.clone(), b_to_a.clone());
        thread::spawn(move || {
            while let Ok(m) = a_out.recv() {
                b2.blob_msg(m, b_to_a2.clone());
            }
        });
        let (a2, a_to_b2) = (a.clone(), a_to_b.clone());
        thread::spawn(move || {
            while let Ok(m) = b_out.recv() {
                a2.blob_msg(m, a_to_b2.clone());
            }
        });
        (a, ra, b, rb, a_to_b)
    }

    #[test]
    fn missing_file_is_unreadable() {
        let dir = xfile::test_dir("fx-missing");
        let (ev, rx) = mpsc::channel();
        let fs = FileSync::new_with(ev, dir.clone());
        let (link, _keep) = mpsc::channel();
        fs.send(dir.join("nope.txt"), Some(link), false);
        assert_eq!(
            outcome(&rx, 2),
            (FileDir::Send, "nope.txt".into(), FileState::Failed { reason: "unreadable".into() })
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn directory_is_unreadable_and_no_link_or_pause_are_reported() {
        let dir = xfile::test_dir("fx-reasons");
        let (ev, rx) = mpsc::channel();
        let fs = FileSync::new_with(ev, dir.clone());
        let (link, _keep) = mpsc::channel();
        let f = write_file(&dir, "a.txt", 10);
        fs.send(dir.clone(), Some(link.clone()), false);
        fs.send(f.clone(), None, false);
        fs.send(f, Some(link), true);
        let reasons: Vec<_> = (0..3)
            .map(|_| match outcome(&rx, 2).2 {
                FileState::Failed { reason } => reason,
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(reasons, ["unreadable", "not_connected", "paused"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn file_over_the_limit_is_too_large() {
        let dir = xfile::test_dir("fx-large");
        let (ev, rx) = mpsc::channel();
        let fs = FileSync::new_with(ev, dir.clone());
        let (link, _keep) = mpsc::channel();
        let path = dir.join("big.bin");
        std::fs::File::create(&path).unwrap().set_len(MAX_FILE + 1).unwrap(); // sparse
        fs.send(path, Some(link), false);
        assert_eq!(outcome(&rx, 2).2, FileState::Failed { reason: "too_large".into() });
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn second_send_while_sending_is_busy() {
        let dir = xfile::test_dir("fx-busy");
        let (ev, rx) = mpsc::channel();
        let fs = FileSync::new_with(ev, dir.clone());
        let (link, _keep) = mpsc::channel(); // nobody acknowledges: the first send stays busy
        let f = write_file(&dir, "a.bin", 10 * BLOB_CHUNK);
        fs.send(f.clone(), Some(link.clone()), false);
        fs.send(f, Some(link), false);
        assert_eq!(outcome(&rx, 2).2, FileState::Failed { reason: "busy".into() });
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn two_workers_transfer_a_file_end_to_end() {
        let (da, db) = (xfile::test_dir("fx-a"), xfile::test_dir("fx-b"));
        let (a, ra, _b, rb, a_to_b) = connected(&da, &db);
        let src = write_file(&da, "문서.bin", 40 * BLOB_CHUNK + 123);
        a.send(src.clone(), Some(a_to_b), false);
        let (dir, name, state) = outcome(&ra, 10);
        assert_eq!((dir, name.as_str(), state), (FileDir::Send, "문서.bin", FileState::Done { path: None }));
        let (dir, name, state) = outcome(&rb, 10);
        assert_eq!((dir, name.as_str()), (FileDir::Recv, "문서.bin"));
        let FileState::Done { path: Some(path) } = state else { panic!("{state:?}") };
        assert_eq!(std::fs::read(path).unwrap(), std::fs::read(&src).unwrap());
        assert!(std::fs::read_dir(&db)
            .unwrap()
            .flatten()
            .all(|e| !e.file_name().to_string_lossy().ends_with(".lkvm-part")));
        let _ = std::fs::remove_dir_all(da);
        let _ = std::fs::remove_dir_all(db);
    }

    #[test]
    fn empty_file_is_sent() {
        let (da, db) = (xfile::test_dir("fx-empty-a"), xfile::test_dir("fx-empty-b"));
        let (a, ra, _b, rb, a_to_b) = connected(&da, &db);
        a.send(write_file(&da, "e.txt", 0), Some(a_to_b), false);
        assert_eq!(outcome(&ra, 5).2, FileState::Done { path: None });
        assert!(matches!(outcome(&rb, 5).2, FileState::Done { path: Some(_) }));
        assert_eq!(std::fs::metadata(db.join("e.txt")).unwrap().len(), 0);
        let _ = std::fs::remove_dir_all(da);
        let _ = std::fs::remove_dir_all(db);
    }

    #[test]
    fn receiver_that_cannot_write_cancels_the_sender() {
        let (da, db) = (xfile::test_dir("fx-nodir-a"), xfile::test_dir("fx-nodir-b"));
        let (a, ra, _b, _rb, a_to_b) = connected(&da, &db);
        std::fs::remove_dir_all(&db).unwrap();
        a.send(write_file(&da, "a.bin", 5 * BLOB_CHUNK), Some(a_to_b), false);
        assert_eq!(outcome(&ra, 5).2, FileState::Failed { reason: "cancelled".into() });
        let _ = std::fs::remove_dir_all(da);
    }

    #[test]
    fn abort_cancels_both_directions_and_removes_the_temp_file() {
        let dir = xfile::test_dir("fx-abort");
        let (ev, rx) = mpsc::channel();
        let fs = FileSync::new_with(ev, dir.clone());
        let (reply, _keep) = mpsc::channel();
        fs.blob_msg(
            Msg::BlobStart { id: FILE_ID_BIT | 5, kind: BlobKind::File { batch: 0, path: "in.bin".into() }, len: 100 },
            reply.clone(),
        );
        fs.blob_msg(Msg::BlobChunk { id: FILE_ID_BIT | 5, data: vec![1; 10] }, reply);
        let (link, _keep2) = mpsc::channel();
        fs.send(write_file(&dir, "out.bin", 10 * BLOB_CHUNK), Some(link), false);
        thread::sleep(Duration::from_millis(200));
        fs.abort("paused");
        let evs = file_events(&rx);
        let paused = |d| evs.iter().any(|(dir, _, s)| *dir == d && *s == FileState::Failed { reason: "paused".into() });
        assert!(paused(FileDir::Send) && paused(FileDir::Recv), "{evs:?}");
        assert!(std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .all(|e| !e.file_name().to_string_lossy().ends_with(".lkvm-part")));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn peer_cancel_ends_our_send() {
        let dir = xfile::test_dir("fx-peercancel");
        let (ev, rx) = mpsc::channel();
        let fs = FileSync::new_with(ev, dir.clone());
        let (link, link_rx) = mpsc::channel();
        fs.send(write_file(&dir, "a.bin", 10 * BLOB_CHUNK), Some(link), false);
        let Ok(Msg::BlobStart { id, .. }) = link_rx.recv_timeout(Duration::from_secs(2)) else { panic!("no start") };
        assert!(crate::protocol::is_file_id(id), "a file transfer id has the file bit");
        let (reply, _keep) = mpsc::channel();
        fs.blob_msg(Msg::BlobCancel { id }, reply);
        assert_eq!(outcome(&rx, 5).2, FileState::Failed { reason: "cancelled".into() });
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn image_transfers_are_refused() {
        let dir = xfile::test_dir("fx-image");
        let (ev, _rx) = mpsc::channel();
        let fs = FileSync::new_with(ev, dir.clone());
        let (reply, replies) = mpsc::channel();
        fs.blob_msg(Msg::BlobStart { id: 1, kind: BlobKind::ClipboardImage, len: 10 }, reply);
        assert!(matches!(replies.recv_timeout(Duration::from_secs(1)), Ok(Msg::BlobCancel { id: 1 })));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// What a sender puts on its link up to and including `BlobEnd`, acknowledging like a
    /// receiver would, except for the last acknowledgement.
    fn drain_to_end(fs: &FileSync, link_rx: &Receiver<Msg>, reply: &Sender<Msg>) -> (u32, u64) {
        let (mut id, mut got) = (0, 0u64);
        let mut chunks = 0;
        loop {
            match link_rx.recv_timeout(Duration::from_secs(2)).expect("sender stalled") {
                Msg::BlobStart { id: i, .. } => id = i,
                Msg::BlobChunk { data, .. } => {
                    got += data.len() as u64;
                    chunks += 1;
                    if chunks % 2 == 0 {
                        fs.blob_msg(Msg::BlobAck { id, received: got }, reply.clone());
                    }
                }
                Msg::BlobEnd { .. } => return (id, got),
                other => panic!("unexpected {other:?}"),
            }
        }
    }

    fn quiet_for(rx: &Receiver<Event>, ms: u64) -> Vec<(FileDir, String, FileState)> {
        let end = Instant::now() + Duration::from_millis(ms);
        let mut v = Vec::new();
        while Instant::now() < end {
            if let Ok(Event::File { dir, name, state }) = rx.recv_timeout(Duration::from_millis(50)) {
                v.push((dir, name, state));
            }
        }
        v
    }

    fn is_final(e: &(FileDir, String, FileState)) -> bool {
        !matches!(e.2, FileState::Progress { .. })
    }

    #[test]
    fn the_two_sides_use_different_ids_for_their_files() {
        let (da, db) = (xfile::test_dir("fx-ids-a"), xfile::test_dir("fx-ids-b"));
        let ((ea, _ra), (eb, _rb)) = (mpsc::channel(), mpsc::channel());
        let (a, b) = (FileSync::new_with(ea, da.clone()), FileSync::new_with(eb, db.clone()));
        a.set_side(true);
        b.set_side(false);
        let ((la, lra), (lb, lrb)) = (mpsc::channel(), mpsc::channel());
        a.send(write_file(&da, "x", 10), Some(la), false);
        b.send(write_file(&db, "x", 10), Some(lb), false);
        let (Ok(Msg::BlobStart { id: ia, .. }), Ok(Msg::BlobStart { id: ib, .. })) =
            (lra.recv_timeout(Duration::from_secs(2)), lrb.recv_timeout(Duration::from_secs(2)))
        else {
            panic!("no start")
        };
        assert!(crate::protocol::is_file_id(ia) && crate::protocol::is_file_id(ib));
        assert_ne!(ia, ib, "the first file of each side must not share an id");
        let _ = std::fs::remove_dir_all(da);
        let _ = std::fs::remove_dir_all(db);
    }

    #[test]
    fn files_sent_both_ways_at_once_both_arrive() {
        let (da, db) = (xfile::test_dir("fx-both-a"), xfile::test_dir("fx-both-b"));
        let (a, ra, b, rb, a_to_b) = connected(&da, &db);
        // B's link to A: the helper joined it already; give B its own sender link too.
        let (b_link, b_out) = mpsc::channel::<Msg>();
        let a2 = a.clone();
        let (a_reply, _keep) = mpsc::channel();
        thread::spawn(move || {
            while let Ok(m) = b_out.recv() {
                a2.blob_msg(m, a_reply.clone());
            }
        });
        let _ = b_link; // (replies from A to B travel through the helper's pump)
        a.send(write_file(&da, "from-a.bin", 20 * BLOB_CHUNK), Some(a_to_b), false);
        let (a_link, b_in) = mpsc::channel::<Msg>();
        let b2 = b.clone();
        let (b_reply, _keep2) = mpsc::channel();
        thread::spawn(move || {
            while let Ok(m) = b_in.recv() {
                b2.blob_msg(m, b_reply.clone());
            }
        });
        let _ = a_link;
        let (fa, fb) = (outcome(&ra, 10), outcome(&rb, 10));
        assert!(matches!(fa.2, FileState::Done { .. }), "{fa:?}");
        assert!(matches!(fb.2, FileState::Done { .. }), "{fb:?}");
        let _ = std::fs::remove_dir_all(da);
        let _ = std::fs::remove_dir_all(db);
    }

    #[test]
    fn a_cancel_for_the_incoming_id_leaves_our_send_alone() {
        let dir = xfile::test_dir("fx-idsplit");
        let (ev, rx) = mpsc::channel();
        let fs = FileSync::new_with(ev, dir.clone());
        fs.set_side(false);
        let (link, link_rx) = mpsc::channel();
        fs.send(write_file(&dir, "out.bin", 10 * BLOB_CHUNK), Some(link), false);
        let Ok(Msg::BlobStart { id: out_id, .. }) = link_rx.recv_timeout(Duration::from_secs(2)) else { panic!() };
        let in_id = out_id | 0x4000_0000; // what the other side would use for its first file
        let (reply, _keep) = mpsc::channel();
        fs.blob_msg(Msg::BlobStart { id: in_id, kind: BlobKind::File { batch: 0, path: "in".into() }, len: 100 }, reply.clone());
        fs.blob_msg(Msg::BlobCancel { id: in_id }, reply);
        let evs = quiet_for(&rx, 600);
        assert!(evs.iter().any(|e| e.0 == FileDir::Recv && is_final(e)), "{evs:?}");
        assert!(!evs.iter().any(|e| e.0 == FileDir::Send && is_final(e)), "our send must go on: {evs:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn sent_is_reported_only_after_the_receiver_confirmed() {
        let dir = xfile::test_dir("fx-confirm");
        let (ev, rx) = mpsc::channel();
        let fs = FileSync::new_with(ev, dir.clone());
        let (link, link_rx) = mpsc::channel();
        let (reply, _keep) = mpsc::channel();
        fs.send(write_file(&dir, "a.bin", 3 * BLOB_CHUNK), Some(link), false);
        let (id, total) = drain_to_end(&fs, &link_rx, &reply);
        let evs = quiet_for(&rx, 700);
        assert!(!evs.iter().any(is_final), "nothing is final before the receiver says so: {evs:?}");
        fs.blob_msg(Msg::BlobAck { id, received: total }, reply);
        assert_eq!(outcome(&rx, 3).2, FileState::Done { path: None });
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_cancel_after_the_end_is_not_reported_as_sent() {
        let dir = xfile::test_dir("fx-late-cancel");
        let (ev, rx) = mpsc::channel();
        let fs = FileSync::new_with(ev, dir.clone());
        let (link, link_rx) = mpsc::channel();
        let (reply, _keep) = mpsc::channel();
        fs.send(write_file(&dir, "a.bin", 3 * BLOB_CHUNK), Some(link), false);
        let (id, _) = drain_to_end(&fs, &link_rx, &reply);
        thread::sleep(Duration::from_millis(400)); // longer than a tick: the old code reported Sent here
        fs.blob_msg(Msg::BlobCancel { id }, reply);
        assert_eq!(outcome(&rx, 3).2, FileState::Failed { reason: "cancelled".into() });
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_empty_file_waits_for_the_confirmation_too() {
        let dir = xfile::test_dir("fx-empty-confirm");
        let (ev, rx) = mpsc::channel();
        let fs = FileSync::new_with(ev, dir.clone());
        let (link, link_rx) = mpsc::channel();
        let (reply, _keep) = mpsc::channel();
        fs.send(write_file(&dir, "e", 0), Some(link), false);
        let (id, total) = drain_to_end(&fs, &link_rx, &reply);
        assert_eq!(total, 0);
        assert!(!quiet_for(&rx, 600).iter().any(is_final));
        fs.blob_msg(Msg::BlobAck { id, received: 0 }, reply);
        assert_eq!(outcome(&rx, 3).2, FileState::Done { path: None });
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_receiver_confirms_the_whole_file() {
        let dir = xfile::test_dir("fx-final-ack");
        let (ev, _rx) = mpsc::channel();
        let fs = FileSync::new_with(ev, dir.clone());
        let (reply, replies) = mpsc::channel();
        let id = FILE_ID_BIT | 3;
        fs.blob_msg(Msg::BlobStart { id, kind: BlobKind::File { batch: 0, path: "a".into() }, len: 5 }, reply.clone());
        fs.blob_msg(Msg::BlobChunk { id, data: vec![1; 5] }, reply.clone());
        fs.blob_msg(Msg::BlobEnd { id }, reply);
        assert!(
            matches!(replies.recv_timeout(Duration::from_secs(2)), Ok(Msg::BlobAck { id: i, received: 5 }) if i == id)
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn pausing_tells_the_peer_to_stop() {
        let dir = xfile::test_dir("fx-pause-tell");
        let (ev, _rx) = mpsc::channel();
        let fs = FileSync::new_with(ev, dir.clone());
        // Receiving: the sender must hear about it.
        let (reply, replies) = mpsc::channel();
        let id = FILE_ID_BIT | 3;
        fs.blob_msg(Msg::BlobStart { id, kind: BlobKind::File { batch: 0, path: "a".into() }, len: 100 }, reply.clone());
        fs.blob_msg(Msg::BlobChunk { id, data: vec![1; 5] }, reply);
        fs.abort("paused");
        assert!(matches!(replies.recv_timeout(Duration::from_secs(2)), Ok(Msg::BlobCancel { id: i }) if i == id));
        // Sent in full but not yet confirmed: the receiver hears about it as well.
        let (link, link_rx) = mpsc::channel();
        let (reply2, _keep) = mpsc::channel();
        fs.send(write_file(&dir, "b.bin", 2 * BLOB_CHUNK), Some(link), false);
        let (sid, _) = drain_to_end(&fs, &link_rx, &reply2);
        fs.abort("paused");
        assert!(matches!(link_rx.recv_timeout(Duration::from_secs(2)), Ok(Msg::BlobCancel { id: i }) if i == sid));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_receiver_that_cannot_save_tells_its_user() {
        let dir = xfile::test_dir("fx-nosave");
        let (ev, rx) = mpsc::channel();
        let fs = FileSync::new_with(ev, dir.clone());
        std::fs::remove_dir_all(&dir).unwrap();
        let (reply, replies) = mpsc::channel();
        let id = FILE_ID_BIT | 1;
        fs.blob_msg(Msg::BlobStart { id, kind: BlobKind::File { batch: 0, path: "../x.pdf".into() }, len: 10 }, reply);
        assert_eq!(outcome(&rx, 3), (FileDir::Recv, "x.pdf".into(), FileState::Failed { reason: "disk".into() }));
        assert!(matches!(replies.recv_timeout(Duration::from_secs(1)), Ok(Msg::BlobCancel { .. })));
    }

    #[test]
    fn a_too_large_file_is_reported_to_its_user() {
        let dir = xfile::test_dir("fx-toolarge-recv");
        let (ev, rx) = mpsc::channel();
        let fs = FileSync::new_with(ev, dir.clone());
        let (reply, replies) = mpsc::channel();
        let id = FILE_ID_BIT | 1;
        fs.blob_msg(Msg::BlobStart { id, kind: BlobKind::File { batch: 0, path: "big".into() }, len: MAX_FILE + 1 }, reply);
        assert_eq!(outcome(&rx, 3).2, FileState::Failed { reason: "too_large".into() });
        assert!(matches!(replies.recv_timeout(Duration::from_secs(1)), Ok(Msg::BlobCancel { .. })));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_file_start_without_the_file_bit_is_refused() {
        let dir = xfile::test_dir("fx-nobit");
        let (ev, _rx) = mpsc::channel();
        let fs = FileSync::new_with(ev, dir.clone());
        let (reply, replies) = mpsc::channel();
        fs.blob_msg(Msg::BlobStart { id: 5, kind: BlobKind::File { batch: 0, path: "a".into() }, len: 10 }, reply);
        assert!(matches!(replies.recv_timeout(Duration::from_secs(1)), Ok(Msg::BlobCancel { id: 5 })));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn progress_shows_the_sanitized_name() {
        let dir = xfile::test_dir("fx-progress-name");
        let (ev, rx) = mpsc::channel();
        let fs = FileSync::new_with(ev, dir.clone());
        let (reply, _keep) = mpsc::channel();
        let id = FILE_ID_BIT | 1;
        fs.blob_msg(
            Msg::BlobStart { id, kind: BlobKind::File { batch: 0, path: "../../etc/x".into() }, len: 100 },
            reply.clone(),
        );
        fs.blob_msg(Msg::BlobChunk { id, data: vec![1; 10] }, reply);
        let evs = quiet_for(&rx, 700);
        assert!(evs.iter().any(|e| e.0 == FileDir::Recv), "{evs:?}");
        assert!(evs.iter().all(|e| e.1 == "x"), "{evs:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn stale_parts_go_with_the_first_file_not_at_startup() {
        let dir = xfile::test_dir("fx-stale-lazy");
        let stale = xfile::temp_path(&dir, 99);
        std::fs::write(&stale, b"old").unwrap();
        let (ev, _rx) = mpsc::channel();
        let fs = FileSync::new_with(ev, dir.clone());
        thread::sleep(Duration::from_millis(300));
        assert!(stale.exists(), "the folder is not read before a file comes");
        let (reply, _keep) = mpsc::channel();
        fs.blob_msg(Msg::BlobStart { id: FILE_ID_BIT | 1, kind: BlobKind::File { batch: 0, path: "a".into() }, len: 10 }, reply);
        thread::sleep(Duration::from_millis(300));
        assert!(!stale.exists());
        let _ = std::fs::remove_dir_all(dir);
    }
}

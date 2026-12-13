//! Chunked transfers over the encrypted TCP channel (`Msg::Blob*`).
//!
//! A sender (`spawn_send`) cuts a byte string into `BLOB_CHUNK` pieces and keeps at most
//! `BLOB_WINDOW_CHUNKS` unacknowledged, so keys and heartbeats queued behind them are not
//! held up for long. A receiver (`BlobReceiver`) is a plain state machine: the caller feeds
//! it messages and sends whatever it answers.

use crate::protocol::{BlobKind, Msg, BLOB_ACK_EVERY, BLOB_ACK_TIMEOUT, BLOB_CHUNK, BLOB_STALL, BLOB_WINDOW_CHUNKS};
use crate::xfile;
use log::warn;
use std::fs;
use std::io::{Read as _, Write as _};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// A finished transfer.
#[derive(Debug, PartialEq)]
pub struct Completed {
    pub kind: BlobKind,
    pub data: Vec<u8>,
}

/// What the caller must do after feeding the receiver a message.
#[derive(Debug, PartialEq)]
pub enum RecvOutcome {
    /// Nothing.
    None,
    /// Send `Msg::BlobAck` with this many bytes received in total.
    Ack(u64),
    /// The transfer is complete.
    Done(Completed),
    /// A file is complete: it was saved as `path` (`name` is the file name it ended up with).
    FileDone { name: String, path: PathBuf, len: u64 },
    /// Send `Msg::BlobCancel` for the transfer in question; the receiver already dropped it.
    Cancel,
    /// Like `Cancel`, because the file could not be written or saved (disk full, folder
    /// missing, name taken by something else).
    SaveFailed,
}

/// Where the bytes of a transfer go.
enum Sink {
    Memory(Vec<u8>),
    /// A file being received into the temporary `tmp`, which is deleted when this is dropped
    /// unless `finish` took it.
    File {
        file: fs::File,
        tmp: Option<PathBuf>,
        name: String,
    },
}

impl Drop for Sink {
    fn drop(&mut self) {
        if let Sink::File { tmp: Some(tmp), .. } = self {
            let _ = fs::remove_file(tmp);
        }
    }
}

struct Incoming {
    id: u32,
    kind: BlobKind,
    len: u64,
    sink: Sink,
    received: u64,
    chunks: usize,
    last: Instant,
}

/// Receives one transfer at a time.
pub struct BlobReceiver {
    max_len: u64,
    /// Where files are received to; without it a `BlobKind::File` is refused.
    file_dir: Option<PathBuf>,
    /// Where the next finished file is moved to, if not `file_dir`: the part file stays in
    /// `file_dir`, the one place a restart looks for leftovers.
    final_dir: Option<PathBuf>,
    cur: Option<Incoming>,
}

impl BlobReceiver {
    /// A receiver of in-memory transfers (images); files are refused. `max_len`: the largest
    /// transfer accepted (bytes).
    pub fn new(max_len: u64) -> BlobReceiver {
        BlobReceiver { max_len, file_dir: None, final_dir: None, cur: None }
    }

    /// A receiver that also takes files, saved in `dir`.
    pub fn with_files(max_len: u64, dir: PathBuf) -> BlobReceiver {
        BlobReceiver { max_len, file_dir: Some(dir), final_dir: None, cur: None }
    }

    /// Where unfinished files are kept while they come in (their final place is
    /// `set_final_dir`, or this folder).
    pub fn set_part_dir(&mut self, dir: PathBuf) {
        self.file_dir = Some(dir);
    }

    /// Where the next files are saved (a folder inside the batch's root, say); they are
    /// received into the receiver's own folder first.
    pub fn set_final_dir(&mut self, dir: PathBuf) {
        self.final_dir = Some(dir);
    }

    pub fn active_id(&self) -> Option<u32> {
        self.cur.as_ref().map(|c| c.id)
    }

    /// The file being received: `(id, name, bytes received, total bytes)`.
    pub fn progress(&self) -> Option<(u32, String, u64, u64)> {
        let c = self.cur.as_ref()?;
        match &c.sink {
            Sink::File { name, .. } => Some((c.id, name.clone(), c.received, c.len)),
            Sink::Memory(_) => None,
        }
    }

    pub fn on_start(&mut self, id: u32, kind: BlobKind, len: u64, now: Instant) -> RecvOutcome {
        // A second transfer must not disturb the running one.
        if len > self.max_len || self.cur.is_some() {
            return RecvOutcome::Cancel;
        }
        let sink = match &kind {
            BlobKind::ClipboardImage => Sink::Memory(Vec::new()),
            BlobKind::File { path: name, .. } => {
                let Some(dir) = &self.file_dir else { return RecvOutcome::Cancel };
                let tmp = xfile::temp_path(dir, id);
                // `create_new`: never write through an existing file or a symlink.
                match fs::OpenOptions::new().write(true).create_new(true).open(&tmp) {
                    Ok(file) => Sink::File { file, tmp: Some(tmp), name: xfile::sanitize_name(name) },
                    Err(e) => {
                        warn!("file transfer: cannot create {}: {e}", tmp.display());
                        return RecvOutcome::SaveFailed;
                    }
                }
            }
        };
        self.cur = Some(Incoming { id, kind, len, sink, received: 0, chunks: 0, last: now });
        RecvOutcome::None
    }

    pub fn on_chunk(&mut self, id: u32, data: &[u8], now: Instant) -> RecvOutcome {
        let Some(cur) = self.cur.as_mut().filter(|c| c.id == id) else { return RecvOutcome::None };
        if cur.received + data.len() as u64 > cur.len {
            self.cur = None;
            return RecvOutcome::Cancel;
        }
        let written = match &mut cur.sink {
            Sink::Memory(buf) => {
                buf.extend_from_slice(data);
                Ok(())
            }
            Sink::File { file, .. } => file.write_all(data),
        };
        if let Err(e) = written {
            warn!("file transfer: write failed: {e}");
            self.cur = None;
            return RecvOutcome::SaveFailed;
        }
        cur.received += data.len() as u64;
        cur.chunks += 1;
        cur.last = now;
        // A file is acknowledged in full only once saved (the sender counts that as sent).
        let all_of_a_file = cur.received == cur.len && matches!(cur.sink, Sink::File { .. });
        if cur.chunks % BLOB_ACK_EVERY == 0 && !all_of_a_file {
            RecvOutcome::Ack(cur.received)
        } else {
            RecvOutcome::None
        }
    }

    pub fn on_end(&mut self, id: u32) -> RecvOutcome {
        if self.cur.as_ref().map(|c| c.id) != Some(id) {
            return RecvOutcome::None;
        }
        let mut cur = self.cur.take().expect("checked above");
        if cur.received != cur.len {
            return RecvOutcome::Cancel;
        }
        if let Sink::Memory(data) = &mut cur.sink {
            return RecvOutcome::Done(Completed { kind: cur.kind.clone(), data: std::mem::take(data) });
        }
        match self.finish_file(cur.sink, cur.len) {
            Ok(done) => done,
            Err(e) => {
                warn!("file transfer: cannot save the file: {e}");
                RecvOutcome::SaveFailed
            }
        }
    }

    /// Gives the finished temporary file its final, free name.
    fn finish_file(&self, mut sink: Sink, len: u64) -> std::io::Result<RecvOutcome> {
        let dir = self.file_dir.as_ref().expect("a file sink exists only with a directory");
        let Sink::File { file, tmp, name } = &mut sink else { unreachable!("checked by the caller") };
        file.flush()?;
        let tmp_path = tmp.clone().expect("not finished yet");
        let dir = self.final_dir.as_ref().unwrap_or(dir);
        let path = xfile::claim_final(dir, &xfile::sanitize_name(name))?;
        if let Err(e) = fs::rename(&tmp_path, &path) {
            let _ = fs::remove_file(&path);
            return Err(e);
        }
        *tmp = None; // moved: nothing for `Drop` to delete
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        Ok(RecvOutcome::FileDone { name, path, len })
    }

    pub fn on_cancel(&mut self, id: u32) {
        if self.active_id() == Some(id) {
            self.cur = None;
        }
    }

    /// Drops a transfer that got no chunk for `BLOB_STALL`; returns its id (the caller sends
    /// `Msg::BlobCancel`).
    pub fn check_stall(&mut self, now: Instant) -> Option<u32> {
        let stalled = self.cur.as_ref().is_some_and(|c| now.saturating_duration_since(c.last) > BLOB_STALL);
        if stalled {
            return self.cur.take().map(|c| c.id);
        }
        None
    }

    /// New connection or sharing switched off: forget any partial transfer.
    pub fn reset(&mut self) {
        self.cur = None;
    }
}

/// What the other side (or our own switch-off) tells a running sender.
pub enum SendEvent {
    /// The receiver has `n` bytes in total (`Msg::BlobAck`).
    Ack(u64),
    /// Abandon the transfer (the receiver cancelled, or sharing was switched off).
    Cancel,
}

/// A running sender thread.
pub struct SendHandle {
    events: Sender<SendEvent>,
    thread: JoinHandle<()>,
    completed: Arc<AtomicBool>,
    /// The file could not be read to its end (it shrank or vanished).
    read_failed: Arc<AtomicBool>,
    sent: Arc<AtomicU64>,
}

impl SendHandle {
    pub fn event(&self, e: SendEvent) {
        let _ = self.events.send(e);
    }

    pub fn is_finished(&self) -> bool {
        self.thread.is_finished()
    }

    /// True once every chunk and `BlobEnd` went out. A finished sender that is not completed
    /// gave up (cancelled, timed out or the link closed): the data did not arrive.
    pub fn completed(&self) -> bool {
        self.completed.load(Ordering::SeqCst)
    }

    /// True if the sender gave up because the file could not be read to its end, as opposed
    /// to a link that stopped answering: only that one file is lost.
    pub fn read_failed(&self) -> bool {
        self.read_failed.load(Ordering::SeqCst)
    }

    /// Bytes handed to the link so far.
    pub fn sent(&self) -> u64 {
        self.sent.load(Ordering::SeqCst)
    }
}

/// What a sender reads its chunks from.
enum Source {
    Bytes(Vec<u8>),
    /// A file read from its start, and the length it had when the transfer began.
    File(fs::File, u64),
}

impl Source {
    fn len(&self) -> u64 {
        match self {
            Source::Bytes(b) => b.len() as u64,
            Source::File(_, len) => *len,
        }
    }

    /// The next `n` bytes after the `sent` already read; an error if a file ended early.
    fn next(&mut self, sent: u64, n: usize) -> std::io::Result<Vec<u8>> {
        match self {
            Source::Bytes(b) => Ok(b[sent as usize..sent as usize + n].to_vec()),
            Source::File(f, _) => {
                let mut buf = vec![0; n];
                f.read_exact(&mut buf)?;
                Ok(buf)
            }
        }
    }
}

/// Sends `data` as transfer `id` over `link`: `BlobStart`, chunks, `BlobEnd`, with at most
/// `BLOB_WINDOW_CHUNKS` chunks unacknowledged. Ends on completion, `SendEvent::Cancel`, no
/// acknowledgement for `BLOB_ACK_TIMEOUT` (it then sends `BlobCancel`) or a closed `link`.
pub fn spawn_send(id: u32, kind: BlobKind, data: Vec<u8>, link: Sender<Msg>) -> SendHandle {
    spawn_send_with(id, kind, Source::Bytes(data), link, BLOB_ACK_TIMEOUT)
}

/// Like `spawn_send`, for the file `file` of `len` bytes called `name`; it is read chunk by
/// chunk. If the file turns out shorter than `len` the transfer is cancelled.
pub fn spawn_send_file(id: u32, batch: u32, path: String, file: fs::File, len: u64, link: Sender<Msg>) -> SendHandle {
    spawn_send_with(id, BlobKind::File { batch, path }, Source::File(file, len), link, BLOB_ACK_TIMEOUT)
}

fn spawn_send_with(id: u32, kind: BlobKind, src: Source, link: Sender<Msg>, ack_timeout: Duration) -> SendHandle {
    let (events, rx) = mpsc::channel();
    let completed = Arc::new(AtomicBool::new(false));
    let sent = Arc::new(AtomicU64::new(0));
    let read_failed = Arc::new(AtomicBool::new(false));
    let (done, progress, unreadable) = (completed.clone(), sent.clone(), read_failed.clone());
    let thread = thread::Builder::new()
        .name("blob-send".into())
        .spawn(move || {
            if run_send(id, kind, src, link, rx, ack_timeout, &progress, &unreadable) {
                done.store(true, Ordering::SeqCst);
            }
        })
        .expect("spawning the blob sender thread");
    SendHandle { events, thread, completed, read_failed, sent }
}

#[allow(clippy::too_many_arguments)]
fn run_send(
    id: u32,
    kind: BlobKind,
    mut src: Source,
    link: Sender<Msg>,
    events: Receiver<SendEvent>,
    ack_timeout: Duration,
    progress: &AtomicU64,
    unreadable: &AtomicBool,
) -> bool {
    let len = src.len();
    if link.send(Msg::BlobStart { id, kind, len }).is_err() {
        return false;
    }
    let window = (BLOB_WINDOW_CHUNKS * BLOB_CHUNK) as u64;
    let (mut sent, mut acked) = (0u64, 0u64);
    while sent < len {
        let event = if sent.saturating_sub(acked) >= window {
            match events.recv_timeout(ack_timeout) {
                Ok(e) => Some(e),
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => Some(SendEvent::Cancel),
            }
        } else {
            events.try_recv().ok()
        };
        match event {
            Some(SendEvent::Ack(n)) => acked = acked.max(n),
            Some(SendEvent::Cancel) => {
                let _ = link.send(Msg::BlobCancel { id });
                return false;
            }
            None => {
                let n = (len - sent).min(BLOB_CHUNK as u64) as usize;
                let data = match src.next(sent, n) {
                    Ok(d) => d,
                    Err(e) => {
                        warn!("file transfer: cannot read the file: {e}");
                        unreadable.store(true, Ordering::SeqCst);
                        let _ = link.send(Msg::BlobCancel { id });
                        return false;
                    }
                };
                if link.send(Msg::BlobChunk { id, data }).is_err() {
                    return false;
                }
                sent += n as u64;
                progress.store(sent, Ordering::SeqCst);
            }
        }
    }
    link.send(Msg::BlobEnd { id }).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{BlobKind, Msg, BLOB_ACK_EVERY, BLOB_CHUNK, BLOB_STALL, BLOB_WINDOW_CHUNKS};
    use std::sync::mpsc::{self, Receiver};
    use std::time::{Duration, Instant};

    const IMG: BlobKind = BlobKind::ClipboardImage;

    fn chunk(n: usize) -> Vec<u8> {
        vec![n as u8; BLOB_CHUNK]
    }

    fn data(chunks: usize) -> Vec<u8> {
        (0..chunks * BLOB_CHUNK).map(|i| (i % 251) as u8).collect()
    }

    fn wait_finished(h: &SendHandle) -> bool {
        for _ in 0..100 {
            if h.is_finished() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }

    /// Receives `BlobStart` and then the chunks the window lets through (without answering).
    fn first_window(rx: &Receiver<Msg>) -> usize {
        assert!(
            matches!(rx.recv_timeout(Duration::from_secs(1)), Ok(Msg::BlobStart { id: 1, len, .. }) if len == (10 * BLOB_CHUNK) as u64)
        );
        let mut n = 0;
        while let Ok(m) = rx.recv_timeout(Duration::from_millis(150)) {
            assert!(matches!(m, Msg::BlobChunk { id: 1, .. }), "unexpected {m:?}");
            n += 1;
        }
        n
    }

    #[test]
    fn sender_respects_window() {
        let (tx, rx) = mpsc::channel();
        let h = spawn_send(1, IMG, data(10), tx);
        assert_eq!(first_window(&rx), BLOB_WINDOW_CHUNKS);
        h.event(SendEvent::Cancel);
        assert!(wait_finished(&h));
    }

    #[test]
    fn sender_completes_with_acks() {
        let (tx, rx) = mpsc::channel();
        let h = spawn_send(1, IMG, data(10), tx);
        let (mut got, mut chunks) = (Vec::new(), 0);
        loop {
            match rx.recv_timeout(Duration::from_secs(2)).expect("sender stalled") {
                Msg::BlobStart { .. } => {}
                Msg::BlobChunk { data, .. } => {
                    got.extend_from_slice(&data);
                    chunks += 1;
                    if chunks % BLOB_ACK_EVERY == 0 {
                        h.event(SendEvent::Ack(got.len() as u64));
                    }
                }
                Msg::BlobEnd { id } => {
                    assert_eq!(id, 1);
                    break;
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        assert_eq!(got, data(10));
        assert!(wait_finished(&h));
        assert!(h.completed(), "a send that reached BlobEnd is completed");
    }

    #[test]
    fn sender_cancel_event_sends_blobcancel() {
        let (tx, rx) = mpsc::channel();
        let h = spawn_send(1, IMG, data(10), tx);
        assert_eq!(first_window(&rx), BLOB_WINDOW_CHUNKS);
        h.event(SendEvent::Cancel);
        assert!(matches!(rx.recv_timeout(Duration::from_secs(1)), Ok(Msg::BlobCancel { id: 1 })));
        assert!(wait_finished(&h));
        assert!(!h.completed());
    }

    #[test]
    fn sender_ack_timeout_cancels() {
        let (tx, rx) = mpsc::channel();
        let h = spawn_send_with(1, IMG, Source::Bytes(data(10)), tx, Duration::from_millis(50));
        assert!(matches!(rx.recv_timeout(Duration::from_secs(1)), Ok(Msg::BlobStart { .. })));
        for _ in 0..BLOB_WINDOW_CHUNKS {
            assert!(matches!(rx.recv_timeout(Duration::from_secs(1)), Ok(Msg::BlobChunk { .. })));
        }
        // The window is full and no Ack comes: the sender gives up after the timeout.
        assert!(matches!(rx.recv_timeout(Duration::from_secs(1)), Ok(Msg::BlobCancel { id: 1 })));
        assert!(wait_finished(&h));
    }

    #[test]
    fn sender_stops_when_link_closed() {
        let (tx, rx) = mpsc::channel();
        drop(rx);
        let h = spawn_send(1, IMG, data(10), tx);
        assert!(wait_finished(&h));
    }

    #[test]
    fn receiver_assembles_and_acks() {
        let now = Instant::now();
        let mut r = BlobReceiver::new(10 * BLOB_CHUNK as u64);
        assert_eq!(r.on_start(1, IMG, 5 * BLOB_CHUNK as u64, now), RecvOutcome::None);
        let mut acks = Vec::new();
        for i in 0..5 {
            if let RecvOutcome::Ack(n) = r.on_chunk(1, &chunk(i), now) {
                acks.push(n);
            }
        }
        assert_eq!(BLOB_ACK_EVERY, 2);
        assert_eq!(acks, vec![2 * BLOB_CHUNK as u64, 4 * BLOB_CHUNK as u64]);
        match r.on_end(1) {
            RecvOutcome::Done(c) => {
                assert_eq!(c.kind, IMG);
                assert_eq!(c.data.len(), 5 * BLOB_CHUNK);
                assert_eq!(c.data[BLOB_CHUNK], 1); // chunks are kept in order
            }
            other => panic!("expected Done, got {other:?}"),
        }
        assert_eq!(r.active_id(), None);
    }

    #[test]
    fn receiver_rejects_file_oversize_and_overlap() {
        let now = Instant::now();
        let mut r = BlobReceiver::new(100);
        assert_eq!(r.on_start(1, BlobKind::File { batch: 0, path: "a.txt".into() }, 10, now), RecvOutcome::Cancel);
        assert_eq!(r.on_start(2, IMG, 101, now), RecvOutcome::Cancel);
        assert_eq!(r.active_id(), None);
        assert_eq!(r.on_start(3, IMG, 50, now), RecvOutcome::None);
        assert_eq!(r.on_start(4, IMG, 10, now), RecvOutcome::Cancel);
        assert_eq!(r.active_id(), Some(3), "the running transfer must survive a second start");
    }

    #[test]
    fn receiver_cancels_on_overrun() {
        let now = Instant::now();
        let mut r = BlobReceiver::new(100);
        r.on_start(1, IMG, 10, now);
        assert_eq!(r.on_chunk(1, &[0; 6], now), RecvOutcome::None);
        assert_eq!(r.on_chunk(1, &[0; 6], now), RecvOutcome::Cancel);
        assert_eq!(r.active_id(), None);
    }

    #[test]
    fn receiver_ignores_unknown_ids() {
        let now = Instant::now();
        let mut r = BlobReceiver::new(100);
        assert_eq!(r.on_chunk(9, &[1], now), RecvOutcome::None);
        assert_eq!(r.on_end(9), RecvOutcome::None);
        r.on_cancel(9);
        r.on_start(1, IMG, 10, now);
        assert_eq!(r.on_chunk(9, &[1], now), RecvOutcome::None);
        assert_eq!(r.on_end(9), RecvOutcome::None);
        r.on_cancel(9);
        assert_eq!(r.active_id(), Some(1));
        r.on_cancel(1);
        assert_eq!(r.active_id(), None);
    }

    #[test]
    fn receiver_short_end_cancels() {
        let now = Instant::now();
        let mut r = BlobReceiver::new(100);
        r.on_start(1, IMG, 10, now);
        r.on_chunk(1, &[0; 4], now);
        assert_eq!(r.on_end(1), RecvOutcome::Cancel);
        assert_eq!(r.active_id(), None);
    }

    #[test]
    fn receiver_stalls_and_resets() {
        let t0 = Instant::now();
        let mut r = BlobReceiver::new(100);
        r.on_start(1, IMG, 10, t0);
        assert_eq!(r.check_stall(t0 + BLOB_STALL - Duration::from_secs(1)), None);
        assert_eq!(r.check_stall(t0 + BLOB_STALL + Duration::from_secs(1)), Some(1));
        assert_eq!(r.active_id(), None);
        r.on_start(2, IMG, 10, t0);
        r.reset();
        assert_eq!(r.active_id(), None);
    }

    fn file(name: &str) -> BlobKind {
        BlobKind::File { batch: 0, path: name.into() }
    }

    fn file_receiver(dir: &std::path::Path, max: u64) -> BlobReceiver {
        BlobReceiver::with_files(max, dir.to_path_buf())
    }

    fn left_in(dir: &std::path::Path) -> Vec<String> {
        let mut v: Vec<_> =
            std::fs::read_dir(dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        v.sort();
        v
    }

    #[test]
    fn file_receive_writes_to_disk_and_renames_on_end() {
        let dir = crate::xfile::test_dir("recv-ok");
        let (now, mut r) = (Instant::now(), file_receiver(&dir, 10 * BLOB_CHUNK as u64));
        assert_eq!(r.on_start(1, file("문서.pdf"), 3 * BLOB_CHUNK as u64, now), RecvOutcome::None);
        assert_eq!(left_in(&dir).len(), 1, "a temporary file while receiving");
        for i in 0..3 {
            r.on_chunk(1, &chunk(i), now);
        }
        assert_eq!(r.progress(), Some((1, "문서.pdf".to_string(), 3 * BLOB_CHUNK as u64, 3 * BLOB_CHUNK as u64)));
        match r.on_end(1) {
            RecvOutcome::FileDone { name, path, len } => {
                assert_eq!(name, "문서.pdf");
                assert_eq!(len, 3 * BLOB_CHUNK as u64);
                let got = std::fs::read(&path).unwrap();
                assert_eq!(got.len(), 3 * BLOB_CHUNK);
                assert_eq!(got[BLOB_CHUNK], 1);
            }
            other => panic!("expected FileDone, got {other:?}"),
        }
        assert_eq!(left_in(&dir), ["문서.pdf"], "no temporary file is left");
        assert_eq!(r.progress(), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn file_receive_unsafe_name_stays_in_dir() {
        let dir = crate::xfile::test_dir("recv-name");
        let (now, mut r) = (Instant::now(), file_receiver(&dir, 100));
        r.on_start(1, file("../evil"), 3, now);
        r.on_chunk(1, &[1, 2, 3], now);
        match r.on_end(1) {
            RecvOutcome::FileDone { path, .. } => assert_eq!(path.parent().unwrap(), dir),
            other => panic!("expected FileDone, got {other:?}"),
        }
        assert_eq!(left_in(&dir), ["evil"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn file_receive_same_name_gets_a_number() {
        let dir = crate::xfile::test_dir("recv-twice");
        let (now, mut r) = (Instant::now(), file_receiver(&dir, 100));
        for id in 1..=2 {
            r.on_start(id, file("a.txt"), 1, now);
            r.on_chunk(id, &[9], now);
            assert!(matches!(r.on_end(id), RecvOutcome::FileDone { .. }));
        }
        assert_eq!(left_in(&dir), ["a (1).txt", "a.txt"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn file_receive_over_len_cancels_and_removes_temp() {
        let dir = crate::xfile::test_dir("recv-over");
        let (now, mut r) = (Instant::now(), file_receiver(&dir, 100));
        r.on_start(1, file("a"), 10, now);
        assert_eq!(r.on_chunk(1, &[0; 6], now), RecvOutcome::None);
        assert_eq!(r.on_chunk(1, &[0; 6], now), RecvOutcome::Cancel);
        assert!(left_in(&dir).is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn file_receive_short_end_cancels_and_removes_temp() {
        let dir = crate::xfile::test_dir("recv-short");
        let (now, mut r) = (Instant::now(), file_receiver(&dir, 100));
        r.on_start(1, file("a"), 10, now);
        r.on_chunk(1, &[0; 4], now);
        assert_eq!(r.on_end(1), RecvOutcome::Cancel);
        assert!(left_in(&dir).is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn file_receive_cancel_stall_and_reset_remove_temp() {
        let dir = crate::xfile::test_dir("recv-drop");
        let (t0, mut r) = (Instant::now(), file_receiver(&dir, 100));
        r.on_start(1, file("a"), 10, t0);
        r.on_cancel(1);
        assert!(left_in(&dir).is_empty(), "cancel");
        r.on_start(2, file("a"), 10, t0);
        assert_eq!(r.check_stall(t0 + BLOB_STALL + Duration::from_secs(1)), Some(2));
        assert!(left_in(&dir).is_empty(), "stall");
        r.on_start(3, file("a"), 10, t0);
        r.reset();
        assert!(left_in(&dir).is_empty(), "reset");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn file_receive_rejects_over_max_and_second_start() {
        let dir = crate::xfile::test_dir("recv-limits");
        let (now, mut r) = (Instant::now(), file_receiver(&dir, 100));
        assert_eq!(r.on_start(1, file("a"), 101, now), RecvOutcome::Cancel);
        assert!(left_in(&dir).is_empty());
        assert_eq!(r.on_start(2, file("a"), 50, now), RecvOutcome::None);
        assert_eq!(r.on_start(3, file("b"), 10, now), RecvOutcome::Cancel);
        assert_eq!(r.active_id(), Some(2));
        assert_eq!(left_in(&dir).len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn file_receive_into_a_missing_dir_cancels() {
        let dir = crate::xfile::test_dir("recv-gone");
        let _ = std::fs::remove_dir_all(&dir);
        let mut r = file_receiver(&dir, 100);
        assert_eq!(r.on_start(1, file("a"), 10, Instant::now()), RecvOutcome::SaveFailed);
        assert_eq!(r.active_id(), None);
    }

    /// A temporary file holding `data(chunks)` plus `extra` bytes.
    fn temp_file(chunks: usize, extra: usize) -> (std::path::PathBuf, std::fs::File, u64) {
        let dir = crate::xfile::test_dir("send-src");
        let mut bytes = data(chunks);
        bytes.extend((0..extra).map(|i| i as u8));
        let path = dir.join("src.bin");
        std::fs::write(&path, &bytes).unwrap();
        (dir, std::fs::File::open(&path).unwrap(), bytes.len() as u64)
    }

    #[test]
    fn file_source_sends_the_same_bytes_as_memory() {
        let (dir, f, len) = temp_file(5, 100);
        let (tx, rx) = mpsc::channel();
        let h = spawn_send_file(1, 0, "a.bin".into(), f, len, tx);
        let (mut got, mut chunks) = (Vec::new(), 0);
        loop {
            match rx.recv_timeout(Duration::from_secs(2)).expect("sender stalled") {
                Msg::BlobStart { kind, len: l, .. } => {
                    assert_eq!(kind, BlobKind::File { batch: 0, path: "a.bin".into() });
                    assert_eq!(l, len);
                }
                Msg::BlobChunk { data, .. } => {
                    got.extend_from_slice(&data);
                    chunks += 1;
                    if chunks % BLOB_ACK_EVERY == 0 {
                        h.event(SendEvent::Ack(got.len() as u64));
                    }
                }
                Msg::BlobEnd { .. } => break,
                other => panic!("unexpected {other:?}"),
            }
        }
        let mut want = data(5);
        want.extend((0..100).map(|i| i as u8));
        assert_eq!(got, want);
        assert!(wait_finished(&h) && h.completed());
        assert_eq!(h.sent(), len);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn file_source_respects_window() {
        let (dir, f, len) = temp_file(10, 0);
        let (tx, rx) = mpsc::channel();
        let h = spawn_send_file(1, 0, "a".into(), f, len, tx);
        assert_eq!(first_window(&rx), BLOB_WINDOW_CHUNKS);
        assert_eq!(h.sent(), (BLOB_WINDOW_CHUNKS * BLOB_CHUNK) as u64);
        h.event(SendEvent::Cancel);
        assert!(wait_finished(&h));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn file_source_that_shrinks_cancels() {
        let (dir, f, len) = temp_file(1, 10);
        let (tx, rx) = mpsc::channel();
        // Claims 4 chunks more than the file has.
        let h = spawn_send_file(1, 0, "a".into(), f, len + 4 * BLOB_CHUNK as u64, tx);
        let mut chunks = 0;
        loop {
            match rx.recv_timeout(Duration::from_secs(2)).expect("no BlobCancel") {
                Msg::BlobStart { .. } => {}
                Msg::BlobChunk { .. } => {
                    chunks += 1;
                    if chunks % BLOB_ACK_EVERY == 0 {
                        h.event(SendEvent::Ack(u64::MAX));
                    }
                }
                Msg::BlobCancel { id } => {
                    assert_eq!(id, 1);
                    break;
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        assert!(wait_finished(&h));
        assert!(!h.completed());
        assert!(h.read_failed(), "a file that ended early is told from a link that gave up");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_cancelled_or_unacknowledged_send_is_not_a_read_failure() {
        let (tx, rx) = mpsc::channel();
        let h = spawn_send_with(1, IMG, Source::Bytes(vec![0; 10 * BLOB_CHUNK]), tx, Duration::from_millis(100));
        while rx.recv_timeout(Duration::from_secs(2)).is_ok() {}
        assert!(wait_finished(&h));
        assert!(!h.completed() && !h.read_failed(), "no acknowledgement: it gave up, the file is fine");
    }

    #[test]
    fn a_file_is_not_acknowledged_in_full_before_it_is_saved() {
        let dir = crate::xfile::test_dir("blob-noearly");
        let mut r = BlobReceiver::with_files(u64::MAX, dir.clone());
        let (id, now) = (crate::protocol::FILE_ID_BIT | 1, Instant::now());
        let len = (BLOB_ACK_EVERY * BLOB_CHUNK) as u64;
        assert_eq!(r.on_start(id, BlobKind::File { batch: 0, path: "a".into() }, len, now), RecvOutcome::None);
        let mut last = RecvOutcome::None;
        for _ in 0..BLOB_ACK_EVERY {
            last = r.on_chunk(id, &vec![1; BLOB_CHUNK], now);
        }
        assert_eq!(last, RecvOutcome::None, "the sender counts the file as sent on an ack of all of it");
        assert!(matches!(r.on_end(id), RecvOutcome::FileDone { len: l, .. } if l == len));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_file_is_received_beside_the_temp_name_at_the_top_and_saved_in_its_own_folder() {
        let (dir, sub) = (crate::xfile::test_dir("blob-final"), crate::xfile::test_dir("blob-final-sub"));
        let mut r = BlobReceiver::with_files(u64::MAX, dir.clone());
        let (id, now) = (crate::protocol::FILE_ID_BIT | 7, Instant::now());
        r.set_final_dir(sub.clone());
        r.on_start(id, BlobKind::File { batch: 0, path: "a.txt".into() }, 2, now);
        assert!(crate::xfile::temp_path(&dir, id).exists(), "the part file is at the top, where a restart cleans");
        assert_eq!(std::fs::read_dir(&sub).unwrap().count(), 0);
        r.on_chunk(id, b"hi", now);
        assert!(matches!(r.on_end(id), RecvOutcome::FileDone { .. }));
        assert_eq!(std::fs::read(sub.join("a.txt")).unwrap(), b"hi");
        assert!(!crate::xfile::temp_path(&dir, id).exists());
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(sub);
    }

    #[test]
    fn sent_counts_bytes_of_memory_sends() {
        let (tx, rx) = mpsc::channel();
        let h = spawn_send(1, IMG, data(10), tx);
        assert_eq!(first_window(&rx), BLOB_WINDOW_CHUNKS);
        assert_eq!(h.sent(), (BLOB_WINDOW_CHUNKS * BLOB_CHUNK) as u64);
        h.event(SendEvent::Cancel);
    }

    #[test]
    fn file_receive_progress_shows_the_sanitized_name() {
        let dir = crate::xfile::test_dir("recv-progress-name");
        let (now, mut r) = (Instant::now(), file_receiver(&dir, 100));
        r.on_start(1, file("../../etc/x\n"), 10, now);
        assert_eq!(r.progress().map(|p| p.1), Some("x_".to_string()));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn file_receive_never_writes_through_an_existing_temp_file() {
        let dir = crate::xfile::test_dir("recv-existing-temp");
        let tmp = crate::xfile::temp_path(&dir, 1);
        std::fs::write(&tmp, b"keep").unwrap();
        let (now, mut r) = (Instant::now(), file_receiver(&dir, 100));
        assert_eq!(r.on_start(1, file("a"), 10, now), RecvOutcome::SaveFailed);
        assert_eq!(std::fs::read(&tmp).unwrap(), b"keep", "the existing file is untouched");
        assert_eq!(r.active_id(), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn ack_beyond_what_was_sent_does_not_panic() {
        let (tx, rx) = mpsc::channel();
        let h = spawn_send(1, IMG, data(10), tx);
        h.event(SendEvent::Ack(u64::MAX));
        let mut ended = false;
        while let Ok(m) = rx.recv_timeout(Duration::from_secs(2)) {
            if matches!(m, Msg::BlobEnd { .. }) {
                ended = true;
                break;
            }
        }
        assert!(ended && wait_finished(&h) && h.completed(), "the sender must keep going");
    }
}

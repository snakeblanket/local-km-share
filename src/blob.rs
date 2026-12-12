//! Chunked transfers over the encrypted TCP channel (`Msg::Blob*`).
//!
//! A sender (`spawn_send`) cuts a byte string into `BLOB_CHUNK` pieces and keeps at most
//! `BLOB_WINDOW_CHUNKS` unacknowledged, so keys and heartbeats queued behind them are not
//! held up for long. A receiver (`BlobReceiver`) is a plain state machine: the caller feeds
//! it messages and sends whatever it answers.

use crate::protocol::{BlobKind, Msg, BLOB_ACK_EVERY, BLOB_ACK_TIMEOUT, BLOB_CHUNK, BLOB_STALL, BLOB_WINDOW_CHUNKS};
use std::sync::atomic::{AtomicBool, Ordering};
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
    /// Send `Msg::BlobCancel` for the transfer in question; the receiver already dropped it.
    Cancel,
}

struct Incoming {
    id: u32,
    kind: BlobKind,
    len: u64,
    data: Vec<u8>,
    chunks: usize,
    last: Instant,
}

/// Receives one transfer at a time.
pub struct BlobReceiver {
    max_len: u64,
    cur: Option<Incoming>,
}

impl BlobReceiver {
    /// `max_len`: the largest transfer accepted (bytes).
    pub fn new(max_len: u64) -> BlobReceiver {
        BlobReceiver { max_len, cur: None }
    }

    pub fn active_id(&self) -> Option<u32> {
        self.cur.as_ref().map(|c| c.id)
    }

    pub fn on_start(&mut self, id: u32, kind: BlobKind, len: u64, now: Instant) -> RecvOutcome {
        // Files are not accepted yet; a second transfer must not disturb the running one.
        if matches!(kind, BlobKind::File { .. }) || len > self.max_len || self.cur.is_some() {
            return RecvOutcome::Cancel;
        }
        self.cur = Some(Incoming { id, kind, len, data: Vec::new(), chunks: 0, last: now });
        RecvOutcome::None
    }

    pub fn on_chunk(&mut self, id: u32, data: &[u8], now: Instant) -> RecvOutcome {
        let Some(cur) = self.cur.as_mut().filter(|c| c.id == id) else { return RecvOutcome::None };
        if cur.data.len() as u64 + data.len() as u64 > cur.len {
            self.cur = None;
            return RecvOutcome::Cancel;
        }
        cur.data.extend_from_slice(data);
        cur.chunks += 1;
        cur.last = now;
        if cur.chunks % BLOB_ACK_EVERY == 0 {
            RecvOutcome::Ack(cur.data.len() as u64)
        } else {
            RecvOutcome::None
        }
    }

    pub fn on_end(&mut self, id: u32) -> RecvOutcome {
        if self.cur.as_ref().map(|c| c.id) != Some(id) {
            return RecvOutcome::None;
        }
        let cur = self.cur.take().expect("checked above");
        if cur.data.len() as u64 == cur.len {
            RecvOutcome::Done(Completed { kind: cur.kind, data: cur.data })
        } else {
            RecvOutcome::Cancel
        }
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
}

/// Sends `data` as transfer `id` over `link`: `BlobStart`, chunks, `BlobEnd`, with at most
/// `BLOB_WINDOW_CHUNKS` chunks unacknowledged. Ends on completion, `SendEvent::Cancel`, no
/// acknowledgement for `BLOB_ACK_TIMEOUT` (it then sends `BlobCancel`) or a closed `link`.
pub fn spawn_send(id: u32, kind: BlobKind, data: Vec<u8>, link: Sender<Msg>) -> SendHandle {
    spawn_send_with(id, kind, data, link, BLOB_ACK_TIMEOUT)
}

fn spawn_send_with(id: u32, kind: BlobKind, data: Vec<u8>, link: Sender<Msg>, ack_timeout: Duration) -> SendHandle {
    let (events, rx) = mpsc::channel();
    let completed = Arc::new(AtomicBool::new(false));
    let done = completed.clone();
    let thread = thread::Builder::new()
        .name("blob-send".into())
        .spawn(move || {
            if run_send(id, kind, data, link, rx, ack_timeout) {
                done.store(true, Ordering::SeqCst);
            }
        })
        .expect("spawning the blob sender thread");
    SendHandle { events, thread, completed }
}

fn run_send(
    id: u32,
    kind: BlobKind,
    data: Vec<u8>,
    link: Sender<Msg>,
    events: Receiver<SendEvent>,
    ack_timeout: Duration,
) -> bool {
    if link.send(Msg::BlobStart { id, kind, len: data.len() as u64 }).is_err() {
        return false;
    }
    let window = BLOB_WINDOW_CHUNKS * BLOB_CHUNK;
    let (mut sent, mut acked) = (0usize, 0usize);
    while sent < data.len() {
        let event = if sent - acked >= window {
            match events.recv_timeout(ack_timeout) {
                Ok(e) => Some(e),
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => Some(SendEvent::Cancel),
            }
        } else {
            events.try_recv().ok()
        };
        match event {
            Some(SendEvent::Ack(n)) => acked = acked.max(n as usize),
            Some(SendEvent::Cancel) => {
                let _ = link.send(Msg::BlobCancel { id });
                return false;
            }
            None => {
                let end = (sent + BLOB_CHUNK).min(data.len());
                if link.send(Msg::BlobChunk { id, data: data[sent..end].to_vec() }).is_err() {
                    return false;
                }
                sent = end;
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
        let h = spawn_send_with(1, IMG, data(10), tx, Duration::from_millis(50));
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
        assert_eq!(r.on_start(1, BlobKind::File { name: "a.txt".into() }, 10, now), RecvOutcome::Cancel);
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
}

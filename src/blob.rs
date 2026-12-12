#![allow(dead_code)] // TEMP(image-clipboard): wired up in later tasks

//! Chunked transfers over the encrypted TCP channel (`Msg::Blob*`).
//!
//! A sender (`spawn_send`) cuts a byte string into `BLOB_CHUNK` pieces and keeps at most
//! `BLOB_WINDOW_CHUNKS` unacknowledged, so keys and heartbeats queued behind them are not
//! held up for long. A receiver (`BlobReceiver`) is a plain state machine: the caller feeds
//! it messages and sends whatever it answers.

use crate::protocol::{BlobKind, BLOB_ACK_EVERY, BLOB_STALL};
use std::time::Instant;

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{BlobKind, BLOB_ACK_EVERY, BLOB_CHUNK, BLOB_STALL};
    use std::time::{Duration, Instant};

    const IMG: BlobKind = BlobKind::ClipboardImage;

    fn chunk(n: usize) -> Vec<u8> {
        vec![n as u8; BLOB_CHUNK]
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

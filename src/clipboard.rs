//! Clipboard sharing (text and images).
//!
//! The clipboard travels with control: when control leaves a machine, that machine sends
//! its clipboard to the other one, which puts it on its own clipboard. Copy on one side,
//! move the cursor across, paste on the other. Text goes in one message (`Msg::Clipboard`);
//! an image (only when there is no text) goes as PNG in a chunked transfer (`blob`).
//!
//! Clipboard access can be slow, so it runs on a worker thread; callers (including the
//! input hook) only queue commands.

use crate::blob::{spawn_send, BlobReceiver, RecvOutcome, SendEvent, SendHandle};
use crate::clipbundle::Bundle;
use crate::clipimg::{self, Rgba};
use crate::protocol::{BlobKind, Msg, Os, FILE_ID_BIT, MAX_CLIPBOARD, MAX_CLIPBOARD_RICH, MAX_IMAGE_PNG};
use log::{debug, info, warn};
use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

enum Cmd {
    /// Send our clipboard text over this link, unless the peer already has it.
    Push(Sender<Msg>),
    /// Text received from the peer: put it on our clipboard.
    Apply(String),
    /// New connection: the peer's clipboard is unknown again.
    Reset,
    /// A `Blob*` message from the peer, and the link to answer on.
    Blob(Msg, Sender<Msg>),
    /// Abandon any chunked transfer in either direction (connection lost, sharing off).
    Abort,
}

/// Handle to the clipboard worker. While disabled every call is ignored.
#[derive(Clone)]
pub struct ClipSync {
    tx: Option<Sender<Cmd>>,
    enabled: Arc<AtomicBool>,
}

impl ClipSync {
    /// Always starts the worker, so sharing can be turned on later with `set_enabled`.
    pub fn new(enabled: bool) -> ClipSync {
        let enabled = Arc::new(AtomicBool::new(enabled));
        let (tx, rx) = mpsc::channel();
        match thread::Builder::new().name("clipboard".into()).spawn(move || worker(rx)) {
            Ok(_) => ClipSync { tx: Some(tx), enabled },
            Err(e) => {
                warn!("clipboard sharing disabled: {e}");
                ClipSync { tx: None, enabled }
            }
        }
    }

    pub fn set_enabled(&self, on: bool) {
        // Turning it back on: what the peer has may have changed meanwhile.
        if on && !self.enabled.swap(true, Ordering::SeqCst) {
            self.send(Cmd::Reset);
        }
        self.enabled.store(on, Ordering::SeqCst);
        if !on {
            self.send(Cmd::Abort);
        }
    }

    /// Control is leaving this machine: send our clipboard to the peer behind `link`.
    pub fn push(&self, link: &Sender<Msg>) {
        if !self.enabled() {
            return;
        }
        self.send(Cmd::Push(link.clone()));
    }

    pub fn apply(&self, text: String) {
        if !self.enabled() {
            return;
        }
        self.send(Cmd::Apply(text));
    }

    /// A `BlobStart/Chunk/Ack/End/Cancel` from the peer; `reply` is the link to it. While
    /// sharing is off a `BlobStart` is refused and the rest ignored.
    pub fn blob_msg(&self, m: Msg, reply: Sender<Msg>) {
        if !self.enabled() {
            if let Msg::BlobStart { id, .. } = m {
                let _ = reply.send(Msg::BlobCancel { id });
            }
            return;
        }
        self.send(Cmd::Blob(m, reply));
    }

    /// The connection ended or sharing was switched off: drop transfers in progress.
    pub fn abort_transfers(&self) {
        self.send(Cmd::Abort);
    }

    pub fn reset(&self) {
        if !self.enabled() {
            return;
        }
        self.send(Cmd::Reset);
    }

    fn enabled(&self) -> bool {
        self.enabled.load(Ordering::SeqCst)
    }

    fn send(&self, cmd: Cmd) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(cmd);
        }
    }
}

/// Chunked transfers the worker has going, besides the clipboard itself.
struct Transfers {
    receiver: BlobReceiver,
    /// The transfer being sent: its id, the hash of the image, and its thread.
    sending: Option<(u32, [u8; 32], SendHandle)>,
    next_id: u32,
    /// Where to answer the peer (the link of the last `Blob*` message), for stall timeouts.
    reply: Option<Sender<Msg>>,
}

impl Transfers {
    fn abort(&mut self) {
        self.receiver.reset();
        if let Some((_, _, h)) = self.sending.take() {
            h.event(SendEvent::Cancel);
        }
    }

    /// Drops a send that has ended. One that gave up did not deliver its image, so the image
    /// is forgotten and the next handover sends it again.
    fn reap(&mut self, sync: &mut SyncState) {
        if self.sending.as_ref().is_some_and(|(_, _, h)| h.is_finished()) {
            if let Some((_, hash, h)) = self.sending.take() {
                if !h.completed() {
                    sync.forget_image(hash);
                }
            }
        }
    }

    /// The peer cancelled transfer `id`. If it is ours, the image did not arrive, even when
    /// every chunk was already sent.
    fn peer_cancelled(&mut self, id: u32, sync: &mut SyncState) {
        if let Some((sid, hash, h)) = &self.sending {
            if *sid == id {
                sync.forget_image(*hash);
                h.event(SendEvent::Cancel);
            }
        }
    }
}

fn worker(rx: Receiver<Cmd>) {
    let mut cb = match arboard::Clipboard::new() {
        Ok(cb) => cb,
        Err(e) => {
            warn!("clipboard unavailable, sharing disabled: {e}");
            return;
        }
    };
    let mut state = SyncState::default();
    let mut tr =
        Transfers { receiver: BlobReceiver::new(MAX_IMAGE_PNG as u64), sending: None, next_id: 1, reply: None };
    loop {
        let cmd = match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(cmd) => cmd,
            Err(RecvTimeoutError::Timeout) => {
                if let (Some(id), Some(reply)) = (tr.receiver.check_stall(Instant::now()), &tr.reply) {
                    warn!("clipboard: image transfer stalled, dropped");
                    let _ = reply.send(Msg::BlobCancel { id });
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => return,
        };
        match cmd {
            Cmd::Reset => {
                state = SyncState::default();
                tr.abort();
            }
            Cmd::Abort => tr.abort(),
            Cmd::Push(link) => {
                let text = cb.get_text().unwrap_or_default();
                if !text.is_empty() {
                    if let Some(b) = state.outgoing(Bundle { text, ..Default::default() }) {
                        debug!("clipboard: sending {} bytes", b.text.len());
                        let _ = link.send(b.to_msg());
                    }
                    continue;
                }
                // No text: an image, if there is one.
                tr.reap(&mut state);
                let Ok(img) = cb.get_image() else { continue };
                if tr.sending.is_some() {
                    debug!("clipboard: an image is still being sent, not sending another");
                    continue;
                }
                let img = Rgba { width: img.width, height: img.height, bytes: img.bytes.into_owned() };
                let hash = clipimg::hash(&img);
                if !state.outgoing_image(hash) {
                    continue;
                }
                match clipimg::encode_png(&img) {
                    Ok(png) => {
                        let id = tr.next_id & !FILE_ID_BIT; // the file bit belongs to file transfers
                        tr.next_id = tr.next_id.wrapping_add(1);
                        debug!("clipboard: sending a {}x{} image ({} bytes as PNG)", img.width, img.height, png.len());
                        tr.sending = Some((id, hash, spawn_send(id, BlobKind::ClipboardImage, png, link)));
                    }
                    Err(e) => warn!("clipboard: image not shared: {e}"),
                }
            }
            Cmd::Apply(text) => {
                let text = normalize_newlines(&text, Os::current());
                match cb.set_text(text.clone()) {
                    Ok(()) => {
                        info!("clipboard: received {} bytes", text.len());
                        state.received(Bundle { text, ..Default::default() });
                    }
                    Err(e) => warn!("clipboard: cannot set text: {e}"),
                }
            }
            Cmd::Blob(msg, reply) => {
                tr.reply = Some(reply.clone());
                match msg {
                    // Answers to what we are sending.
                    Msg::BlobAck { id, received } => {
                        if let Some((sid, _, h)) = &tr.sending {
                            if *sid == id {
                                h.event(SendEvent::Ack(received));
                            }
                        }
                    }
                    other => {
                        if let Msg::BlobCancel { id } = other {
                            tr.peer_cancelled(id, &mut state);
                        }
                        let mut apply = |png: &[u8]| {
                            let img = clipimg::decode_png(png)?;
                            let h = clipimg::hash(&img);
                            let data = arboard::ImageData {
                                width: img.width,
                                height: img.height,
                                bytes: Cow::Owned(img.bytes),
                            };
                            cb.set_image(data).map_err(|e| e.to_string())?;
                            Ok(h)
                        };
                        handle_blob(&mut tr.receiver, &mut state, other, Instant::now(), &reply, &mut apply);
                    }
                }
            }
        }
    }
}

/// Decodes a PNG and puts it on the clipboard; returns the image's hash.
type ApplyImage<'a> = dyn FnMut(&[u8]) -> Result<[u8; 32], String> + 'a;

/// Feeds a receiving-side `Blob*` message to `recv` and does what it answers: replies on
/// `reply`, and for a finished image calls `apply` (decode + put on the clipboard), which
/// returns the image's hash. A failing `apply` leaves the clipboard and `sync` alone.
fn handle_blob(
    recv: &mut BlobReceiver,
    sync: &mut SyncState,
    msg: Msg,
    now: Instant,
    reply: &Sender<Msg>,
    apply: &mut ApplyImage,
) {
    let (id, outcome) = match msg {
        Msg::BlobStart { id, kind, len } => (id, recv.on_start(id, kind, len, now)),
        Msg::BlobChunk { id, data } => (id, recv.on_chunk(id, &data, now)),
        Msg::BlobEnd { id } => (id, recv.on_end(id)),
        Msg::BlobCancel { id } => {
            recv.on_cancel(id);
            return;
        }
        _ => return,
    };
    match outcome {
        RecvOutcome::None => {}
        RecvOutcome::Ack(received) => {
            let _ = reply.send(Msg::BlobAck { id, received });
        }
        RecvOutcome::Cancel => {
            let _ = reply.send(Msg::BlobCancel { id });
        }
        // This receiver takes no files (see `BlobReceiver::new`).
        RecvOutcome::FileDone { .. } | RecvOutcome::SaveFailed => {}
        RecvOutcome::Done(done) => match apply(&done.data) {
            Ok(hash) => {
                info!("clipboard: received an image ({} bytes as PNG)", done.data.len());
                sync.received_image(hash);
            }
            Err(e) => warn!("clipboard: received image not applied: {e}"),
        },
    }
}

/// Remembers the text both sides are known to share, so an unchanged clipboard is not
/// sent back and forth on every switch.
#[derive(Default)]
struct SyncState {
    shared: Option<Bundle>,
    /// Hash of the image both sides are known to share (see `clipimg::hash`). At most one of
    /// `shared` and `shared_image` is set: the last thing shared wins.
    shared_image: Option<[u8; 32]>,
}

impl SyncState {
    /// Returns what to send (limits applied), or `None` if it is empty, too large for the
    /// text limit or already shared. Formatting counts: the same text with other HTML is new.
    fn outgoing(&mut self, b: Bundle) -> Option<Bundle> {
        if b.text.len() > MAX_CLIPBOARD {
            warn!("clipboard: {} bytes is over the {} byte limit, not shared", b.text.len(), MAX_CLIPBOARD);
        }
        let b = b.fit()?;
        if self.shared.as_ref() == Some(&b) {
            return None;
        }
        self.shared = Some(b.clone());
        self.shared_image = None;
        Some(b)
    }

    /// The peer's bundle is on our clipboard now; pass what was read back from it, since the
    /// system may have rewritten it and that form must not travel back.
    fn received(&mut self, b: Bundle) {
        self.shared = Some(b);
        self.shared_image = None;
    }

    /// True if the image with hash `h` should be sent (it is not what the peer already has);
    /// it is then remembered as shared.
    fn outgoing_image(&mut self, h: [u8; 32]) -> bool {
        if self.shared_image == Some(h) {
            return false;
        }
        self.shared_image = Some(h);
        self.shared = None;
        true
    }

    /// The image with hash `h` did not reach the peer: it may be sent again.
    fn forget_image(&mut self, h: [u8; 32]) {
        if self.shared_image == Some(h) {
            self.shared_image = None;
        }
    }

    fn received_image(&mut self, h: [u8; 32]) {
        self.shared_image = Some(h);
        self.shared = None;
    }
}

/// Windows text uses CRLF line endings, macOS uses LF.
fn normalize_newlines(text: &str, os: Os) -> String {
    let lf = text.replace("\r\n", "\n");
    match os {
        Os::Windows => lf.replace('\n', "\r\n"),
        Os::MacOS => lf,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::BlobKind;

    #[test]
    fn newlines() {
        assert_eq!(normalize_newlines("a\r\nb\nc", Os::MacOS), "a\nb\nc");
        assert_eq!(normalize_newlines("a\r\nb\nc", Os::Windows), "a\r\nb\r\nc");
    }

    fn start(id: u32, len: u64) -> Msg {
        Msg::BlobStart { id, kind: BlobKind::ClipboardImage, len }
    }

    #[test]
    fn image_dedup() {
        let mut s = SyncState::default();
        assert!(s.outgoing_image([1; 32]));
        assert!(!s.outgoing_image([1; 32]));
        assert!(s.outgoing_image([2; 32]));
        s.received_image([3; 32]);
        assert!(!s.outgoing_image([3; 32])); // the peer already has it
    }

    #[test]
    fn text_and_image_dedup_do_not_interfere() {
        let mut s = SyncState::default();
        assert_eq!(s.outgoing(tb("a")), Some(tb("a")));
        assert!(s.outgoing_image([1; 32]));
        assert_eq!(s.outgoing(tb("a")), Some(tb("a")), "the image replaced the shared text");
        assert!(s.outgoing_image([1; 32]), "and the text replaced the shared image");
        s.received_image([4; 32]);
        assert_eq!(s.outgoing(tb("a")), Some(tb("a")));
    }

    fn transfers() -> Transfers {
        Transfers { receiver: BlobReceiver::new(100), sending: None, next_id: 1, reply: None }
    }

    fn wait_finished(h: &SendHandle) {
        for _ in 0..200 {
            if h.is_finished() {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("sender did not finish");
    }

    #[test]
    fn forgotten_image_is_sent_again() {
        let mut s = SyncState::default();
        assert!(s.outgoing_image([1; 32]));
        s.forget_image([2; 32]); // another image: the mark stays
        assert!(!s.outgoing_image([1; 32]));
        s.forget_image([1; 32]);
        assert!(s.outgoing_image([1; 32]));
    }

    #[test]
    fn a_failed_send_is_retried_at_the_next_handover() {
        let (link, rx) = mpsc::channel();
        let mut sync = SyncState::default();
        assert!(sync.outgoing_image([7; 32]));
        let mut tr = transfers();
        let h = spawn_send(5, BlobKind::ClipboardImage, vec![0; 10 * 32 * 1024], link);
        h.event(SendEvent::Cancel); // e.g. the peer refused it
        tr.sending = Some((5, [7; 32], h));
        wait_finished(&tr.sending.as_ref().unwrap().2);
        tr.reap(&mut sync);
        assert!(tr.sending.is_none());
        assert!(sync.outgoing_image([7; 32]), "the image was not delivered, so it must be sent again");
        drop(rx);
    }

    #[test]
    fn a_completed_send_is_not_repeated() {
        let (link, rx) = mpsc::channel();
        let mut sync = SyncState::default();
        assert!(sync.outgoing_image([7; 32]));
        let mut tr = transfers();
        tr.sending = Some((5, [7; 32], spawn_send(5, BlobKind::ClipboardImage, vec![1, 2, 3], link)));
        wait_finished(&tr.sending.as_ref().unwrap().2);
        tr.reap(&mut sync);
        assert!(!sync.outgoing_image([7; 32]));
        assert!(matches!(rx.try_recv(), Ok(Msg::BlobStart { .. })));
    }

    #[test]
    fn peer_cancel_forgets_the_image_even_if_all_chunks_were_already_sent() {
        let (link, _rx) = mpsc::channel();
        let mut sync = SyncState::default();
        assert!(sync.outgoing_image([7; 32]));
        let mut tr = transfers();
        tr.sending = Some((5, [7; 32], spawn_send(5, BlobKind::ClipboardImage, vec![1, 2, 3], link))); // fits in the window
        wait_finished(&tr.sending.as_ref().unwrap().2);
        tr.peer_cancelled(6, &mut sync); // another transfer: no effect
        assert!(!sync.outgoing_image([7; 32]));
        tr.peer_cancelled(5, &mut sync);
        assert!(sync.outgoing_image([7; 32]), "the peer refused it after we had sent everything");
    }

    #[test]
    fn abort_cancels_both_directions() {
        let (link, rx) = mpsc::channel();
        let mut tr = transfers();
        tr.receiver.on_start(1, BlobKind::ClipboardImage, 10, Instant::now());
        tr.sending = Some((5, [7; 32], spawn_send(5, BlobKind::ClipboardImage, vec![0; 10 * 32 * 1024], link)));
        tr.abort();
        assert_eq!(tr.receiver.active_id(), None);
        assert!(tr.sending.is_none());
        // the sender thread tells the peer it gave up
        let mut cancelled = false;
        while let Ok(m) = rx.recv_timeout(Duration::from_secs(2)) {
            if matches!(m, Msg::BlobCancel { id: 5 }) {
                cancelled = true;
                break;
            }
        }
        assert!(cancelled);
    }

    #[test]
    fn disabled_sharing_rejects_blob_start() {
        let clip = ClipSync::new(false);
        let (reply, rx) = mpsc::channel();
        clip.blob_msg(start(3, 10), reply.clone());
        assert!(matches!(rx.try_recv(), Ok(Msg::BlobCancel { id: 3 })));
        clip.blob_msg(Msg::BlobEnd { id: 3 }, reply); // anything else is ignored silently
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn handle_blob_applies_a_finished_image() {
        let (reply, rx) = mpsc::channel();
        let (mut recv, mut sync) = (BlobReceiver::new(1000), SyncState::default());
        let mut applied: Vec<Vec<u8>> = Vec::new();
        let now = Instant::now();
        let mut apply = |png: &[u8]| {
            applied.push(png.to_vec());
            Ok([9u8; 32])
        };
        handle_blob(&mut recv, &mut sync, start(1, 4), now, &reply, &mut apply);
        handle_blob(&mut recv, &mut sync, Msg::BlobChunk { id: 1, data: vec![1, 2] }, now, &reply, &mut apply);
        handle_blob(&mut recv, &mut sync, Msg::BlobChunk { id: 1, data: vec![3, 4] }, now, &reply, &mut apply);
        assert!(matches!(rx.try_recv(), Ok(Msg::BlobAck { id: 1, received: 4 })));
        handle_blob(&mut recv, &mut sync, Msg::BlobEnd { id: 1 }, now, &reply, &mut apply);
        assert_eq!(applied, vec![vec![1, 2, 3, 4]]);
        assert!(!sync.outgoing_image([9; 32]), "the received image is remembered");
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn handle_blob_survives_a_failing_apply() {
        let (reply, rx) = mpsc::channel();
        let (mut recv, mut sync) = (BlobReceiver::new(1000), SyncState::default());
        let now = Instant::now();
        let mut apply = |_: &[u8]| Err("not an image".to_string());
        handle_blob(&mut recv, &mut sync, start(1, 2), now, &reply, &mut apply);
        handle_blob(&mut recv, &mut sync, Msg::BlobChunk { id: 1, data: vec![1, 2] }, now, &reply, &mut apply);
        handle_blob(&mut recv, &mut sync, Msg::BlobEnd { id: 1 }, now, &reply, &mut apply);
        assert!(sync.outgoing_image([9; 32]), "nothing was recorded for the failed image");
        assert_eq!(recv.active_id(), None);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn handle_blob_refuses_oversize_and_overrun() {
        let (reply, rx) = mpsc::channel();
        let (mut recv, mut sync) = (BlobReceiver::new(10), SyncState::default());
        let now = Instant::now();
        let mut apply = |_: &[u8]| Ok([0u8; 32]);
        handle_blob(&mut recv, &mut sync, start(1, 11), now, &reply, &mut apply);
        assert!(matches!(rx.try_recv(), Ok(Msg::BlobCancel { id: 1 })));
        handle_blob(&mut recv, &mut sync, start(2, 4), now, &reply, &mut apply);
        handle_blob(&mut recv, &mut sync, Msg::BlobChunk { id: 2, data: vec![0; 5] }, now, &reply, &mut apply);
        assert!(matches!(rx.try_recv(), Ok(Msg::BlobCancel { id: 2 })));
        assert_eq!(recv.active_id(), None);
    }

    #[test]
    fn sends_only_changes() {
        let mut s = SyncState::default();
        assert_eq!(s.outgoing(tb("hi")), Some(tb("hi")));
        assert_eq!(s.outgoing(tb("hi")), None); // unchanged
        s.received(tb("from peer"));
        assert_eq!(s.outgoing(tb("from peer")), None); // peer already has it
        assert_eq!(s.outgoing(tb("")), None);
        assert_eq!(s.outgoing(tb(&"x".repeat(MAX_CLIPBOARD + 1))), None);
        assert_eq!(s.outgoing(tb("new")), Some(tb("new")));
    }

    fn tb(t: &str) -> Bundle {
        Bundle { text: t.into(), ..Default::default() }
    }

    fn with_html(t: &str, h: &str) -> Bundle {
        Bundle { text: t.into(), html: Some(h.into()), rtf: None }
    }

    #[test]
    fn same_text_with_different_html_is_new() {
        let mut s = SyncState::default();
        assert!(s.outgoing(tb("a")).is_some());
        assert!(s.outgoing(with_html("a", "<b>a</b>")).is_some(), "bold copy of the same words");
        assert!(s.outgoing(with_html("a", "<i>a</i>")).is_some());
    }

    #[test]
    fn identical_rich_bundle_is_not_resent() {
        let mut s = SyncState::default();
        assert!(s.outgoing(with_html("a", "<b>a</b>")).is_some());
        assert_eq!(s.outgoing(with_html("a", "<b>a</b>")), None);
    }

    #[test]
    fn oversize_formats_are_stripped_before_comparing() {
        let mut s = SyncState::default();
        let big = Bundle { text: "a".into(), html: Some("h".repeat(MAX_CLIPBOARD_RICH)), rtf: None };
        assert_eq!(s.outgoing(big.clone()), Some(tb("a")), "only the text goes");
        assert_eq!(s.outgoing(big), None, "and it is not sent again");
    }

    #[test]
    fn received_readback_suppresses_the_echo() {
        let mut s = SyncState::default();
        let readback = with_html("a", "<html><body>a</body></html>"); // what the OS made of it
        s.received(readback.clone());
        assert_eq!(s.outgoing(readback), None, "the rewritten form is the shared one");
        assert!(s.outgoing(with_html("a", "<b>a</b>")).is_some(), "the original form now counts as new");
    }
}

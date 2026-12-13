//! Clipboard sharing (text, formatted text as HTML/RTF, and images).
//!
//! The clipboard travels with control: when control leaves a machine, that machine sends
//! its clipboard to the other one, which puts it on its own clipboard. Copy on one side,
//! move the cursor across, paste on the other. Text goes in one message (`Msg::Clipboard`, or `Msg::ClipboardRich` with its HTML and RTF);
//! an image (only when there is no text) goes as PNG in a chunked transfer (`blob`).
//!
//! Clipboard access can be slow, so it runs on a worker thread; callers (including the
//! input hook) only queue commands.

use crate::blob::{spawn_send, BlobReceiver, RecvOutcome, SendEvent, SendHandle};
use crate::clipbundle::{html_fragment, Bundle};
use crate::clipimg::{self, Rgba};
use crate::cliprtf;
use crate::filexfer::FileSync;
use crate::protocol::{BlobKind, Msg, Os, FILE_ID_BIT, MAX_CLIPBOARD, MAX_IMAGE_PNG};
use crate::xfile;
use log::{debug, info, warn};
use std::borrow::Cow;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

enum Cmd {
    /// Send our clipboard text over this link, unless the peer already has it.
    Push(Sender<Msg>),
    /// A clipboard item received from the peer (text, perhaps with HTML and RTF): put it on
    /// our clipboard.
    ApplyRich(Bundle),
    /// A copied file list received from the peer (kept in the staging folder): put it on our
    /// clipboard.
    ApplyFiles(Vec<PathBuf>),
    /// Our last file list did not reach the peer: send it again at the next handover.
    ForgetFiles,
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
        ClipSync::start(enabled, None)
    }

    /// Like `new`, and copied files are shared too, through `files`.
    pub fn with_files(enabled: bool, files: FileSync) -> ClipSync {
        ClipSync::start(enabled, Some(files))
    }

    fn start(enabled: bool, files: Option<FileSync>) -> ClipSync {
        let enabled = Arc::new(AtomicBool::new(enabled));
        let (tx, rx) = mpsc::channel();
        match thread::Builder::new().name("clipboard".into()).spawn(move || worker(rx, files)) {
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
        self.apply_rich(Bundle { text, ..Default::default() });
    }

    /// A copied file list arrived (see `filexfer::ClipHooks`): put it on our clipboard.
    pub fn apply_files(&self, paths: Vec<PathBuf>) {
        if !self.enabled() {
            return;
        }
        self.send(Cmd::ApplyFiles(paths));
    }

    /// Our copied file list did not get through: the next handover sends it again.
    pub fn forget_files(&self) {
        self.send(Cmd::ForgetFiles);
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled()
    }

    pub fn apply_rich(&self, b: Bundle) {
        if !self.enabled() {
            return;
        }
        self.send(Cmd::ApplyRich(b));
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

/// The system clipboard, as far as sharing needs it (a fake in the tests).
trait ClipIo {
    /// The current item: text (empty if none), HTML fragment and RTF if present.
    fn read(&mut self) -> Bundle;
    /// Replaces the clipboard with the text and, if present, the HTML.
    fn write_base(&mut self, b: &Bundle) -> Result<(), String>;
    /// Adds RTF to the item just written, keeping its other formats.
    fn append_rtf(&mut self, rtf: &[u8]) -> Result<(), String>;
    /// The files and folders copied in the file manager, empty if there are none.
    fn read_files(&mut self) -> Vec<PathBuf>;
    /// Replaces the clipboard with a list of files to paste.
    fn write_files(&mut self, paths: &[PathBuf]) -> Result<(), String>;
}

struct ArboardIo {
    cb: arboard::Clipboard,
}

impl ClipIo for ArboardIo {
    fn read(&mut self) -> Bundle {
        let text = self.cb.get_text().unwrap_or_default();
        let html = self.cb.get().html().ok().map(|h| html_fragment(&h));
        Bundle { text, html, rtf: cliprtf::read_rtf() }
    }

    fn write_base(&mut self, b: &Bundle) -> Result<(), String> {
        let text = normalize_newlines(&b.text, Os::current());
        let done = match &b.html {
            Some(h) => self.cb.set().html(h.as_str(), Some(text.as_str())),
            None => self.cb.set_text(text),
        };
        done.map_err(|e| e.to_string())
    }

    fn append_rtf(&mut self, rtf: &[u8]) -> Result<(), String> {
        cliprtf::append_rtf(rtf)
    }

    fn read_files(&mut self) -> Vec<PathBuf> {
        self.cb.get().file_list().unwrap_or_default()
    }

    fn write_files(&mut self, paths: &[PathBuf]) -> Result<(), String> {
        self.cb.set().file_list(paths).map_err(|e| e.to_string())
    }
}

/// What identifies a copied file list: the paths, their sizes and modification times (a
/// folder only by its own time).
fn files_fingerprint(paths: &[PathBuf]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for p in paths {
        p.hash(&mut h);
        if let Ok(m) = std::fs::metadata(p) {
            m.len().hash(&mut h);
            m.modified().ok().hash(&mut h);
        }
    }
    h.finish()
}

/// Sends a copied file list (through `send`) unless the peer already has it. Returns true
/// when the clipboard holds a file list: then it is the file list that counts, not the file
/// names the file manager also puts there as text, and the caller does nothing else.
fn push_files(io: &mut dyn ClipIo, state: &mut SyncState, send: &mut dyn FnMut(Vec<PathBuf>)) -> bool {
    let paths = io.read_files();
    if paths.is_empty() {
        return false;
    }
    if paths.iter().any(|p| xfile::in_clip_staging(p)) {
        return true; // what the other computer sent us: it does not go back
    }
    if state.outgoing_files(files_fingerprint(&paths)) {
        debug!("clipboard: sending {} copied file(s)", paths.len());
        send(paths);
    }
    true
}

/// Puts the other computer's copied files on our clipboard.
fn apply_files(io: &mut dyn ClipIo, state: &mut SyncState, paths: &[PathBuf]) {
    match io.write_files(paths) {
        Ok(()) => {
            info!("clipboard: received {} copied file(s)", paths.len());
            state.received_files();
        }
        Err(e) => warn!("clipboard: cannot put the files on the clipboard: {e}"),
    }
}

/// Sends our clipboard over `link` unless the peer already has it. Returns false when the
/// clipboard has no text (the caller then tries an image).
fn push_bundle(io: &mut dyn ClipIo, state: &mut SyncState, link: &Sender<Msg>) -> bool {
    let b = io.read();
    if b.text.is_empty() {
        return false;
    }
    if let Some(b) = state.outgoing(b) {
        debug!(
            "clipboard: sending {} bytes of text{}",
            b.text.len(),
            if b.is_rich() { " with formatting" } else { "" }
        );
        let _ = link.send(b.to_msg());
    }
    true
}

/// Puts the peer's clipboard item on ours. A failing RTF step keeps what was written; what is
/// recorded as shared is what the clipboard reads back, which the system may have rewritten.
fn apply_bundle(io: &mut dyn ClipIo, state: &mut SyncState, b: Bundle) {
    if let Err(e) = io.write_base(&b) {
        warn!("clipboard: cannot set the clipboard: {e}");
        return;
    }
    if let Some(rtf) = &b.rtf {
        if let Err(e) = io.append_rtf(rtf) {
            warn!("clipboard: RTF not applied: {e}");
        }
    }
    info!("clipboard: received {} bytes of text{}", b.text.len(), if b.is_rich() { " with formatting" } else { "" });
    let back = io.read();
    state.received(if back.text.is_empty() { b } else { back });
}

fn worker(rx: Receiver<Cmd>, files: Option<FileSync>) {
    let mut io = match arboard::Clipboard::new() {
        Ok(cb) => ArboardIo { cb },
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
            Cmd::ForgetFiles => state.forget_files(),
            Cmd::ApplyFiles(paths) => apply_files(&mut io, &mut state, &paths),
            Cmd::Push(link) => {
                if let Some(files) = &files {
                    if push_files(&mut io, &mut state, &mut |p| files.send_clip(p, link.clone())) {
                        continue;
                    }
                }
                if push_bundle(&mut io, &mut state, &link) {
                    continue;
                }
                // No text: an image, if there is one.
                tr.reap(&mut state);
                let Ok(img) = io.cb.get_image() else { continue };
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
            Cmd::ApplyRich(b) => apply_bundle(&mut io, &mut state, b),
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
                            io.cb.set_image(data).map_err(|e| e.to_string())?;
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
    /// Fingerprint of the copied file list sent last (see `files_fingerprint`).
    shared_files: Option<u64>,
}

impl SyncState {
    /// True if the file list with this fingerprint should be sent; it is then remembered.
    fn outgoing_files(&mut self, fp: u64) -> bool {
        if self.shared_files == Some(fp) {
            return false;
        }
        self.shared_files = Some(fp);
        self.shared = None;
        self.shared_image = None;
        true
    }

    fn forget_files(&mut self) {
        self.shared_files = None;
    }

    /// The other computer's files are on our clipboard now.
    fn received_files(&mut self) {
        self.shared_files = None;
        self.shared = None;
        self.shared_image = None;
    }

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
        self.shared_files = None;
        Some(b)
    }

    /// The peer's bundle is on our clipboard now; pass what was read back from it, since the
    /// system may have rewritten it and that form must not travel back.
    fn received(&mut self, b: Bundle) {
        self.shared = b.fit();
        self.shared_image = None;
        self.shared_files = None;
    }

    /// True if the image with hash `h` should be sent (it is not what the peer already has);
    /// it is then remembered as shared.
    fn outgoing_image(&mut self, h: [u8; 32]) -> bool {
        if self.shared_image == Some(h) {
            return false;
        }
        self.shared_image = Some(h);
        self.shared = None;
        self.shared_files = None;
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
        self.shared_files = None;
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
    use crate::protocol::{BlobKind, MAX_CLIPBOARD_RICH};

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

    /// A clipboard that records what is written; `rewrite` makes a read-back differ from the
    /// write, the way a system may rewrite what it is given.
    #[derive(Default)]
    struct FakeIo {
        files: Vec<std::path::PathBuf>,
        files_fail: bool,
        written_files: Vec<Vec<std::path::PathBuf>>,
        content: Bundle,
        base_fails: bool,
        rtf_fails: bool,
        rewrite: Option<Bundle>,
        writes: Vec<Bundle>,
    }

    impl ClipIo for FakeIo {
        fn read(&mut self) -> Bundle {
            self.content.clone()
        }
        fn write_base(&mut self, b: &Bundle) -> Result<(), String> {
            if self.base_fails {
                return Err("busy".into());
            }
            self.writes.push(b.clone());
            self.content = Bundle { text: b.text.clone(), html: b.html.clone(), rtf: None };
            Ok(())
        }
        fn read_files(&mut self) -> Vec<std::path::PathBuf> {
            self.files.clone()
        }
        fn write_files(&mut self, paths: &[std::path::PathBuf]) -> Result<(), String> {
            if self.files_fail {
                return Err("busy".into());
            }
            self.written_files.push(paths.to_vec());
            self.files = paths.to_vec();
            Ok(())
        }
        fn append_rtf(&mut self, rtf: &[u8]) -> Result<(), String> {
            if self.rtf_fails {
                return Err("busy".into());
            }
            self.content.rtf = Some(rtf.to_vec());
            if let Some(r) = self.rewrite.take() {
                self.content = r;
            }
            Ok(())
        }
    }

    fn rich(t: &str, h: Option<&str>, r: Option<&[u8]>) -> Bundle {
        Bundle { text: t.into(), html: h.map(Into::into), rtf: r.map(<[u8]>::to_vec) }
    }

    fn push_list(io: &mut FakeIo, state: &mut SyncState) -> (bool, Vec<Vec<std::path::PathBuf>>) {
        let mut sent = Vec::new();
        let handled = push_files(io, state, &mut |p| sent.push(p));
        (handled, sent)
    }

    #[test]
    fn a_copied_file_list_is_sent_instead_of_the_file_names_as_text() {
        let d = crate::xfile::test_dir("clip-list");
        let f = d.join("a.txt");
        std::fs::write(&f, b"x").unwrap();
        // Finder also puts the names on the clipboard as text; they are not what is wanted.
        let mut io = FakeIo { files: vec![f.clone()], content: tb("a.txt"), ..Default::default() };
        let (handled, sent) = push_list(&mut io, &mut SyncState::default());
        assert!(handled);
        assert_eq!(sent, [vec![f]]);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn the_same_list_is_not_sent_twice_but_a_changed_one_is() {
        let d = crate::xfile::test_dir("clip-list-twice");
        let f = d.join("a.txt");
        std::fs::write(&f, b"x").unwrap();
        let mut io = FakeIo { files: vec![f.clone()], ..Default::default() };
        let mut st = SyncState::default();
        assert_eq!(push_list(&mut io, &mut st).1.len(), 1);
        let (handled, again) = push_list(&mut io, &mut st);
        assert!(handled && again.is_empty(), "handled, but nothing to send; the text path is not tried");
        std::fs::write(&f, b"longer now").unwrap();
        assert_eq!(push_list(&mut io, &mut st).1.len(), 1, "a changed file is new");
        st.forget_files();
        assert_eq!(push_list(&mut io, &mut st).1.len(), 1, "after a failed send it is tried again");
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn files_that_came_from_the_other_side_do_not_go_back() {
        let staged = crate::xfile::clip_staging_dir().join("clip/a.txt");
        let mut io = FakeIo { files: vec![staged], ..Default::default() };
        let (handled, sent) = push_list(&mut io, &mut SyncState::default());
        assert!(handled && sent.is_empty());
    }

    #[test]
    fn no_file_list_leaves_it_to_text_and_images() {
        let mut io = FakeIo { content: tb("hi"), ..Default::default() };
        assert!(!push_list(&mut io, &mut SyncState::default()).0);
    }

    #[test]
    fn sharing_text_or_an_image_after_files_sends_it_even_if_unchanged() {
        let d = crate::xfile::test_dir("clip-list-then-text");
        let f = d.join("a.txt");
        std::fs::write(&f, b"x").unwrap();
        let mut st = SyncState::default();
        let mut io = FakeIo { files: vec![f], ..Default::default() };
        assert_eq!(push_list(&mut io, &mut st).1.len(), 1);
        assert!(st.outgoing(tb("hi")).is_some());
        io.files.clear();
        assert!(st.outgoing(tb("hi")).is_none());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn apply_files_writes_the_list_and_a_failure_only_warns() {
        let mut io = FakeIo::default();
        let list = vec![std::path::PathBuf::from("/x/clip/a")];
        apply_files(&mut io, &mut SyncState::default(), &list);
        assert_eq!(io.written_files, [list.clone()]);
        let mut bad = FakeIo { files_fail: true, ..Default::default() };
        apply_files(&mut bad, &mut SyncState::default(), &list);
        assert!(bad.written_files.is_empty());
    }

    #[test]
    fn push_sends_plain_text_with_the_old_message() {
        let (tx, rx) = mpsc::channel();
        let mut io = FakeIo { content: tb("hi"), ..Default::default() };
        assert!(push_bundle(&mut io, &mut SyncState::default(), &tx));
        assert_eq!(rx.try_recv().unwrap(), Msg::Clipboard { text: "hi".into() });
    }

    #[test]
    fn push_sends_rich_bundle_when_html_or_rtf_present() {
        let (tx, rx) = mpsc::channel();
        let b = rich("hi", Some("<b>hi</b>"), Some(b"{\\rtf1 hi}"));
        let mut io = FakeIo { content: b.clone(), ..Default::default() };
        assert!(push_bundle(&mut io, &mut SyncState::default(), &tx));
        assert_eq!(rx.try_recv().unwrap(), b.to_msg());
        assert!(matches!(b.to_msg(), Msg::ClipboardRich { .. }));
    }

    #[test]
    fn push_skips_unchanged_bundle() {
        let (tx, rx) = mpsc::channel();
        let mut state = SyncState::default();
        let mut io = FakeIo { content: rich("a", Some("<i>a</i>"), None), ..Default::default() };
        assert!(push_bundle(&mut io, &mut state, &tx));
        assert!(push_bundle(&mut io, &mut state, &tx), "still text: the image path is not taken");
        assert!(rx.try_recv().is_ok());
        assert!(rx.try_recv().is_err(), "the second push sent nothing");
    }

    #[test]
    fn push_returns_false_without_text() {
        let (tx, rx) = mpsc::channel();
        let mut io = FakeIo::default();
        assert!(!push_bundle(&mut io, &mut SyncState::default(), &tx));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn apply_writes_all_formats_and_records_the_readback() {
        let mut io = FakeIo::default();
        let mut state = SyncState::default();
        let b = rich("a", Some("<b>a</b>"), Some(b"{rtf}"));
        apply_bundle(&mut io, &mut state, b.clone());
        assert_eq!(io.content, b, "text, HTML and RTF are all there");
        assert_eq!(state.outgoing(b), None, "what was read back is what is shared");
    }

    #[test]
    fn apply_does_not_echo_back_what_the_os_rewrote() {
        let mut io = FakeIo {
            rewrite: Some(rich("a", Some("<html><body>a</body></html>"), Some(b"{rtf}"))),
            ..Default::default()
        };
        let mut state = SyncState::default();
        apply_bundle(&mut io, &mut state, rich("a", Some("a"), Some(b"{rtf}")));
        let (tx, rx) = mpsc::channel();
        assert!(push_bundle(&mut io, &mut state, &tx));
        assert!(rx.try_recv().is_err(), "the rewritten clipboard is not sent back");
    }

    #[test]
    fn apply_keeps_text_and_html_when_rtf_append_fails() {
        let mut io = FakeIo { rtf_fails: true, ..Default::default() };
        let mut state = SyncState::default();
        apply_bundle(&mut io, &mut state, rich("a", Some("<b>a</b>"), Some(b"{rtf}")));
        assert_eq!(io.content, rich("a", Some("<b>a</b>"), None), "nothing was undone");
        assert_eq!(state.outgoing(rich("a", Some("<b>a</b>"), None)), None, "the read-back is recorded");
    }

    #[test]
    fn apply_leaves_state_alone_when_the_base_write_fails() {
        let mut io = FakeIo { base_fails: true, ..Default::default() };
        let mut state = SyncState::default();
        apply_bundle(&mut io, &mut state, rich("a", None, Some(b"{rtf}")));
        assert!(io.content.text.is_empty());
        assert_eq!(state.outgoing(tb("a")), Some(tb("a")), "nothing was recorded as shared");
    }

    #[test]
    fn disabled_sharing_ignores_a_rich_bundle() {
        let (tx, rx) = mpsc::channel();
        let off = ClipSync { tx: Some(tx.clone()), enabled: Arc::new(AtomicBool::new(false)) };
        off.apply_rich(tb("a"));
        assert!(rx.try_recv().is_err());
        let on = ClipSync { tx: Some(tx), enabled: Arc::new(AtomicBool::new(true)) };
        on.apply_rich(tb("a"));
        assert!(matches!(rx.try_recv(), Ok(Cmd::ApplyRich(_))));
    }
}

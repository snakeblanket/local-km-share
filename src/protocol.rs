//! Wire protocol. Serialized with `postcard`.
//!
//! * UDP: one `MotionPacket` per datagram (relative move + scroll, sequence numbered).
//! * TCP: length-prefixed (u32, big endian) `Msg` frames, at most `MAX_FRAME` bytes.

use crate::input::{Button, Edge};
use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};
use std::time::Duration;

pub const VERSION: u8 = 12;

/// Largest TCP frame accepted; bounds the allocation a peer can cause.
pub const MAX_FRAME: usize = 4 * 1024 * 1024;
/// Largest clipboard text that is shared (bytes of UTF-8).
pub const MAX_CLIPBOARD: usize = 1024 * 1024;
/// Largest total of a shared clipboard bundle (text, HTML and RTF); over this only the text
/// is shared. Stays below `MAX_FRAME` with room for the message overhead.
pub const MAX_CLIPBOARD_RICH: usize = 3 * 1024 * 1024;

/// Most files, empty folders, bytes and folder depth of one batch of files (`Msg::FilesOffer`).
pub const MAX_BATCH_FILES: usize = 5_000;
pub const MAX_BATCH_DIRS: usize = 5_000;
pub const MAX_BATCH_BYTES: u64 = 2 * 1024 * 1024 * 1024;
pub const MAX_PATH_DEPTH: usize = 32;
/// Most folders (empty or not) a batch may make, and most bytes the empty-folder paths of
/// an offer may add up to (so the offer always fits a message).
pub const MAX_BATCH_DIRS_TOTAL: usize = MAX_BATCH_DIRS + MAX_BATCH_FILES;
pub const MAX_OFFER_DIR_BYTES: usize = 1 << 20;
/// Most bytes and files of a copied file list that is shared through the clipboard.
pub const MAX_CLIP_FILES_BYTES: u64 = 100 * 1024 * 1024;
pub const MAX_CLIP_FILES_COUNT: usize = 1_000;

/// Whether a copied file list is small enough to travel with the clipboard.
pub fn clip_within_limits(count: usize, total: u64) -> bool {
    count <= MAX_CLIP_FILES_COUNT && total <= MAX_CLIP_FILES_BYTES
}
/// A receiver drops an open batch after this long without any message of it.
pub const BATCH_IDLE: Duration = Duration::from_secs(30);
/// A sender waits this long for the answer to its `FilesOffer`.
pub const OFFER_REPLY: Duration = Duration::from_secs(10);

/// Format names of a `Msg::ClipboardRich` item.
pub const FMT_TEXT: &str = "text";
pub const FMT_HTML: &str = "html";
pub const FMT_RTF: &str = "rtf";

/// One format of a clipboard item: `FMT_TEXT` and `FMT_HTML` are UTF-8, `FMT_RTF` raw bytes.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ClipItem {
    pub format: String,
    pub data: Vec<u8>,
}

/// One top-level file or folder of a drag (`Msg::DragStart`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct DragItem {
    pub name: String,
    pub dir: bool,
}

/// Chunked transfers (`Msg::Blob*`): bytes per `BlobChunk`.
pub const BLOB_CHUNK: usize = 32 * 1024;
/// A sender keeps at most this many unacknowledged chunks in flight, so input messages
/// queued behind them wait for one window at most.
pub const BLOB_WINDOW_CHUNKS: usize = 4;
/// The receiver acknowledges every this many chunks.
pub const BLOB_ACK_EVERY: usize = 2;
/// Largest PNG of a shared clipboard image.
pub const MAX_IMAGE_PNG: usize = 16 * 1024 * 1024;
/// Largest decoded clipboard image (width x height).
pub const MAX_IMAGE_PIXELS: u64 = 64_000_000;
/// Largest file that is sent (bytes).
pub const MAX_FILE: u64 = 256 * 1024 * 1024;
/// Transfer ids of files have this bit set, those of clipboard images do not. `Blob*`
/// messages after the first one carry only an id, and this tells the two workers apart.
pub const FILE_ID_BIT: u32 = 0x8000_0000;

/// Whether transfer `id` belongs to a file (see `FILE_ID_BIT`).
pub fn is_file_id(id: u32) -> bool {
    id & FILE_ID_BIT != 0
}
/// A receiver drops a transfer that gets no chunk for this long.
pub const BLOB_STALL: Duration = Duration::from_secs(15);
/// A sender drops a transfer whose window stays full without an acknowledgement this long.
pub const BLOB_ACK_TIMEOUT: Duration = Duration::from_secs(10);

/// What a chunked transfer carries.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum BlobKind {
    /// The sender's clipboard image, as PNG.
    ClipboardImage,
    /// A file of batch `batch`; `path` is its path inside the batch, `/` separated (just the
    /// file name when the batch has no root folder).
    File { batch: u32, path: String },
}

/// Operating system of a peer; modifier keys are swapped only when the two sides differ.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Os {
    Windows,
    MacOS,
}

impl Os {
    pub fn current() -> Os {
        if cfg!(windows) {
            Os::Windows
        } else {
            Os::MacOS
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct MotionPacket {
    /// Session id derived from the Noise handshake hash; packets of other sessions are dropped.
    pub session: u32,
    /// Increases by one per packet (wrapping). Older/duplicate packets are discarded.
    pub seq: u32,
    pub dx: i32,
    pub dy: i32,
    pub scroll_x: i32,
    pub scroll_y: i32,
}

/// Why the dialer opened the connection.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Intent {
    /// "I want to pair" (the pairing request): answered by `Accepted` (then SPAKE2), or
    /// `PairRejected` when the listener is not in pairing mode.
    Pair,
    /// Reconnect to the stored peer: answered by `Accepted` (then Noise KK) or `PairRejected`.
    Resume,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum Msg {
    /// Plaintext, first message from both sides. Must stay variant 0 with `version` first:
    /// the version byte is checked before the rest is decoded (an older peer fails cleanly).
    /// `udp_port` is also the sender's TCP listening port. Only the dialer's `intent` counts.
    Hello {
        version: u8,
        device_id: String,
        name: String,
        os: Os,
        udp_port: u16,
        intent: Intent,
    },
    /// Listener -> dialer: the `Hello` was accepted; pairing or the Noise handshake follows.
    Accepted,
    Heartbeat,
    /// The sender's cursor crossed its edge: the receiver is controlled from now on.
    /// `ratio` is the position along the edge.
    EnterScreen {
        ratio: f32,
    },
    /// From the controlled machine: control goes back to the sender of `EnterScreen`
    /// (cursor pushed out through the edge, or local input took over).
    LeaveScreen {
        ratio: f32,
    },
    MouseButton {
        button: Button,
        down: bool,
    },
    /// `vk` is a Windows virtual-key code.
    Key {
        vk: u16,
        down: bool,
    },
    /// From the controlling machine: release everything and stop injecting (failsafe).
    ReleaseAll,
    /// Either way: the sender's clipboard text, sent when control leaves the sender.
    Clipboard {
        text: String,
    },
    /// "Your UDP packets do (not) reach me." While `ok` is false the other side sends
    /// mouse movement as `Motion` over TCP instead (a firewall is dropping the UDP).
    UdpStatus {
        ok: bool,
    },
    /// Mouse movement/scroll over TCP: the fallback when UDP is blocked.
    Motion {
        dx: i32,
        dy: i32,
        scroll_x: i32,
        scroll_y: i32,
    },
    /// Listener -> dialer: the request is refused (not in pairing mode, or a `Resume` from a
    /// device it does not trust). The connection is closed after it.
    PairRejected,
    /// A SPAKE2 key-exchange message (both sides send one, then both read one).
    PairSpake {
        msg: Vec<u8>,
    },
    /// The sender's `Introduce`, sealed under the SPAKE2-derived key.
    PairSealed {
        nonce: [u8; 12],
        ct: Vec<u8>,
    },
    /// The sealed message did not decrypt: the codes differ.
    PairFailed,
    /// Encrypted session: the sender's layout edge changed; the receiver stores `edge.opposite()`.
    SetLayout {
        edge: Edge,
    },
    /// Encrypted session: the `SetLayout { edge }` was applied (the sender of `SetLayout`
    /// stops resending it).
    LayoutAck {
        edge: Edge,
    },
    /// Encrypted session: the sender forgot this device; the receiver forgets the sender too.
    Unpair,
    /// Chunked transfer `id` of `len` bytes starts. Only one runs per direction.
    BlobStart {
        id: u32,
        kind: BlobKind,
        len: u64,
    },
    /// Up to `BLOB_CHUNK` bytes of transfer `id`, in order.
    BlobChunk {
        id: u32,
        data: Vec<u8>,
    },
    /// Receiver -> sender: `received` bytes of `id` have arrived in total.
    BlobAck {
        id: u32,
        received: u64,
    },
    /// Sender -> receiver: all bytes of `id` were sent.
    BlobEnd {
        id: u32,
    },
    /// Either way: transfer `id` is abandoned (refused, failed, timed out or switched off).
    BlobCancel {
        id: u32,
    },
    /// Clipboard with formatting: the text plus HTML and/or RTF, as one item (v8).
    ClipboardRich {
        items: Vec<ClipItem>,
    },
    /// Sender -> receiver: a batch of files (v9). `root` is the folder's name when a folder
    /// is sent; `count` files of `total` bytes in all follow as `BlobStart{File{batch, path}}`,
    /// and `empty_dirs` are the empty sub-folders (paths inside the root).
    FilesOffer {
        batch: u32,
        root: Option<String>,
        count: u32,
        total: u64,
        empty_dirs: Vec<String>,
        /// A copied file list for the other computer's clipboard (see `filexfer`): `root` is
        /// then the one folder its top-level items are in.
        clip: bool,
        /// The files of a drag (v12): they follow the `DragStart` sent before.
        drag: bool,
    },
    /// Receiver -> sender: the answer to `FilesOffer`; `reason` when refused.
    FilesReply {
        batch: u32,
        accept: bool,
        reason: Option<String>,
    },
    /// Sender -> receiver: the batch is complete (`sent` files, `failed` skipped).
    FilesDone {
        batch: u32,
        sent: u32,
        failed: u32,
    },
    /// Either way: the whole batch is abandoned. `reason` is why when it was not the user's
    /// own cancel ("cancelled" or none): "paused", "timeout", "not_connected", "invalid"...
    FilesCancel {
        batch: u32,
        reason: Option<String>,
    },
    /// The sender's user asked for the receiver's Ctrl+Alt+Del screen (v11; Windows only).
    SecureAttention,
    /// Sender -> receiver: files are being dragged across (v12), right after `EnterScreen`.
    DragStart {
        items: Vec<DragItem>,
    },
    /// Sender -> receiver: the dragged files will not come (v12).
    DragCancel,
}

/// True if `seq` is newer than `last` (wrapping comparison).
pub fn seq_newer(seq: u32, last: u32) -> bool {
    (seq.wrapping_sub(last) as i32) > 0
}

pub(crate) fn invalid<E: ToString>(e: E) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e.to_string())
}

/// Capacity a reused frame buffer is cut back to after a large message (clipboard), so one
/// big paste does not pin megabytes for the rest of the session.
const KEEP_CAPACITY: usize = 64 * 1024;

fn trim(buf: &mut Vec<u8>) {
    if buf.capacity() > KEEP_CAPACITY {
        buf.clear();
        buf.shrink_to(KEEP_CAPACITY);
    }
}

/// Serializes `msg` (no framing) into `out`, replacing its contents.
pub fn encode_msg(msg: &Msg, out: &mut Vec<u8>) -> io::Result<()> {
    let buf = std::mem::take(out);
    let mut buf = postcard::to_extend(msg, {
        let mut b = buf;
        b.clear();
        b
    })
    .map_err(invalid)?;
    if buf.len() > MAX_FRAME {
        return Err(invalid(format!("message too large ({} bytes)", buf.len())));
    }
    std::mem::swap(out, &mut buf);
    Ok(())
}

/// Decodes one unframed message.
pub fn decode_msg(buf: &[u8]) -> io::Result<Msg> {
    postcard::from_bytes(buf).map_err(invalid)
}

/// One-off write (handshake, tests). Long-lived writers use `write_msg_buf`.
pub fn write_msg<W: Write>(w: &mut W, msg: &Msg) -> io::Result<()> {
    write_msg_buf(w, msg, &mut Vec::new())
}

/// Writes one frame, serializing straight into `buf` (reused across calls: no allocation
/// per message once it has grown).
pub fn write_msg_buf<W: Write>(w: &mut W, msg: &Msg, buf: &mut Vec<u8>) -> io::Result<()> {
    let mut frame = std::mem::take(buf);
    frame.clear();
    frame.extend_from_slice(&[0; 4]); // length, filled in below
    let mut frame = postcard::to_extend(msg, frame).map_err(invalid)?;
    let len = frame.len() - 4;
    if len > MAX_FRAME {
        return Err(invalid(format!("message too large ({len} bytes)")));
    }
    frame[..4].copy_from_slice(&(len as u32).to_be_bytes());
    let r = w.write_all(&frame);
    trim(&mut frame);
    *buf = frame;
    r
}

/// One-off read (handshake, tests). Long-lived readers use `read_msg_buf`.
pub fn read_msg<R: Read>(r: &mut R) -> io::Result<Msg> {
    read_msg_buf(r, &mut Vec::new())
}

/// Reads one frame into `buf` (reused across calls) and decodes it.
pub fn read_msg_buf<R: Read>(r: &mut R, buf: &mut Vec<u8>) -> io::Result<Msg> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_FRAME {
        return Err(invalid(format!("frame too large ({len} bytes)")));
    }
    buf.clear();
    buf.resize(len, 0);
    r.read_exact(buf)?;
    let msg = postcard::from_bytes(buf).map_err(invalid);
    trim(buf);
    msg
}

/// Allocation-free encode for the hot path. Returns the encoded length.
pub fn encode_motion_into(p: &MotionPacket, buf: &mut [u8]) -> Option<usize> {
    postcard::to_slice(p, buf).ok().map(|s| s.len())
}

#[cfg(test)]
pub fn encode_motion(p: &MotionPacket) -> Vec<u8> {
    postcard::to_stdvec(p).expect("motion packet encodes")
}

pub fn decode_motion(buf: &[u8]) -> Option<MotionPacket> {
    postcard::from_bytes(buf).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_ids_are_told_apart_from_image_ids() {
        assert!(is_file_id(FILE_ID_BIT | 1));
        assert!(is_file_id(u32::MAX));
        assert!(!is_file_id(1));
        assert!(!is_file_id(0x7fff_ffff));
    }

    #[test]
    fn msg_roundtrip() {
        let msgs = [
            Msg::Hello {
                version: VERSION,
                device_id: "0123456789abcdef".into(),
                name: "맥".into(),
                os: Os::MacOS,
                udp_port: 24800,
                intent: Intent::Pair,
            },
            Msg::Accepted,
            Msg::SetLayout { edge: Edge::Top },
            Msg::LayoutAck { edge: Edge::Left },
            Msg::Unpair,
            Msg::Heartbeat,
            Msg::EnterScreen { ratio: 0.25 },
            Msg::LeaveScreen { ratio: 1.0 },
            Msg::Key { vk: 0x41, down: true },
            Msg::MouseButton { button: Button::X2, down: false },
            Msg::ReleaseAll,
            Msg::UdpStatus { ok: false },
            Msg::Motion { dx: -3, dy: 4, scroll_x: 0, scroll_y: -120 },
            Msg::PairRejected,
            Msg::PairSpake { msg: vec![1, 2, 3] },
            Msg::PairSealed { nonce: [9; 12], ct: vec![4, 5] },
            Msg::PairFailed,
            Msg::Clipboard { text: "한글 ✓\n".repeat(20_000) }, // > 64 KiB: needs the u32 length
            Msg::BlobStart { id: 7, kind: BlobKind::ClipboardImage, len: 123_456 },
            Msg::BlobStart { id: 8, kind: BlobKind::File { batch: 0, path: "문서.pdf".into() }, len: 1 },
            Msg::BlobChunk { id: 7, data: vec![1; BLOB_CHUNK] },
            Msg::BlobAck { id: 7, received: 65_536 },
            Msg::BlobEnd { id: 7 },
            Msg::BlobCancel { id: 7 },
            Msg::FilesOffer {
                batch: 3,
                root: Some("사진 폴더".into()),
                count: 12,
                total: 1 << 33,
                empty_dirs: vec!["빈/폴더".into(), String::new()],
                clip: false,
                drag: false,
            },
            Msg::FilesOffer { batch: 4, root: None, count: 1, total: 5, empty_dirs: vec![], clip: false, drag: false },
            Msg::FilesOffer {
                batch: 5,
                root: Some("clip".into()),
                count: 2,
                total: 9,
                empty_dirs: vec![],
                clip: true,
                drag: false,
            },
            Msg::FilesReply { batch: 3, accept: false, reason: Some("too_many".into()) },
            Msg::FilesReply { batch: 3, accept: true, reason: None },
            Msg::FilesDone { batch: 3, sent: 11, failed: 1 },
            Msg::FilesCancel { batch: 3, reason: Some("timeout".into()) },
            Msg::FilesCancel { batch: 3, reason: None },
            Msg::ClipboardRich {
                items: vec![
                    ClipItem { format: FMT_TEXT.into(), data: "한글 text".as_bytes().to_vec() },
                    ClipItem { format: FMT_HTML.into(), data: b"<b>x</b>".to_vec() },
                    ClipItem { format: FMT_RTF.into(), data: vec![0x7b, 0xff, 0x00, 0x7d] },
                ],
            },
        ];
        let mut buf = Vec::new();
        for m in &msgs {
            write_msg(&mut buf, m).unwrap();
        }
        let mut cur = io::Cursor::new(buf);
        for m in &msgs {
            assert_eq!(&read_msg(&mut cur).unwrap(), m);
        }
    }

    #[test]
    fn reused_buffers_roundtrip() {
        let msgs = [
            Msg::Clipboard { text: "x".repeat(200_000) }, // grows the buffers past KEEP_CAPACITY
            Msg::Key { vk: 0x41, down: true },
            Msg::Motion { dx: 1, dy: -2, scroll_x: 0, scroll_y: 0 },
        ];
        let (mut out, mut wbuf) = (Vec::new(), Vec::new());
        for m in &msgs {
            write_msg_buf(&mut out, m, &mut wbuf).unwrap();
            assert!(wbuf.capacity() <= KEEP_CAPACITY);
        }
        let (mut cur, mut rbuf) = (io::Cursor::new(out), Vec::new());
        for m in &msgs {
            assert_eq!(&read_msg_buf(&mut cur, &mut rbuf).unwrap(), m);
            assert!(rbuf.capacity() <= KEEP_CAPACITY);
        }
    }

    #[test]
    fn blob_chunk_fits_in_a_frame() {
        let mut out = Vec::new();
        encode_msg(&Msg::BlobChunk { id: 1, data: vec![0xAB; BLOB_CHUNK] }, &mut out).unwrap();
        assert!(out.len() < 64 * 1024, "a chunk frame is {} bytes", out.len());
        assert!(out.len() > BLOB_CHUNK);
    }

    #[test]
    fn clip_limits_are_inclusive() {
        assert!(clip_within_limits(1000, MAX_CLIP_FILES_BYTES));
        assert!(!clip_within_limits(1001, 0));
        assert!(!clip_within_limits(1, MAX_CLIP_FILES_BYTES + 1));
        assert_eq!(VERSION, 12);
    }

    #[test]
    fn drag_messages_round_trip() {
        let msgs = [
            Msg::DragStart { items: vec![DragItem { name: "사진".into(), dir: true }] },
            Msg::DragCancel,
            Msg::FilesOffer { batch: 6, root: None, count: 1, total: 5, empty_dirs: vec![], clip: false, drag: true },
        ];
        let mut buf = Vec::new();
        for m in &msgs {
            encode_msg(m, &mut buf).unwrap();
            assert_eq!(&decode_msg(&buf).unwrap(), m);
        }
    }

    #[test]
    fn blob_variants_are_appended() {
        // postcard numbers enum variants in declaration order: the new ones must come last.
        assert_eq!(postcard::to_stdvec(&Msg::Clipboard { text: String::new() }).unwrap()[0], 8);
        assert_eq!(postcard::to_stdvec(&Msg::Unpair).unwrap()[0], 17);
        assert_eq!(
            postcard::to_stdvec(&Msg::BlobStart { id: 0, kind: BlobKind::ClipboardImage, len: 0 }).unwrap()[0],
            18
        );
        let cancel = postcard::to_stdvec(&Msg::BlobCancel { id: 0 }).unwrap()[0];
        let first = |m: Msg| postcard::to_stdvec(&m).unwrap()[0];
        assert_eq!(first(Msg::ClipboardRich { items: vec![] }), cancel + 1);
        let offer =
            Msg::FilesOffer { batch: 0, root: None, count: 0, total: 0, empty_dirs: vec![], clip: false, drag: false };
        assert_eq!(first(offer), cancel + 2);
        assert_eq!(first(Msg::FilesReply { batch: 0, accept: true, reason: None }), cancel + 3);
        assert_eq!(first(Msg::FilesDone { batch: 0, sent: 0, failed: 0 }), cancel + 4);
        assert_eq!(first(Msg::FilesCancel { batch: 0, reason: None }), cancel + 5);
        assert_eq!(first(Msg::SecureAttention), cancel + 6);
        assert_eq!(first(Msg::DragStart { items: vec![] }), cancel + 7);
        assert_eq!(first(Msg::DragCancel), cancel + 8);
    }

    #[test]
    fn oversized_frame_rejected() {
        let mut cur = io::Cursor::new(((MAX_FRAME + 1) as u32).to_be_bytes().to_vec());
        assert!(read_msg(&mut cur).is_err());
    }

    #[test]
    fn secure_attention_roundtrips() {
        let mut buf = Vec::new();
        encode_msg(&Msg::SecureAttention, &mut buf).unwrap();
        assert_eq!(postcard::from_bytes::<Msg>(&buf).unwrap(), Msg::SecureAttention);
    }

    #[test]
    fn motion_roundtrip_and_seq() {
        let p = MotionPacket { session: 1, seq: u32::MAX, dx: -5, dy: 9, scroll_x: 0, scroll_y: 120 };
        assert_eq!(decode_motion(&encode_motion(&p)), Some(p));
        assert!(seq_newer(0, u32::MAX));
        assert!(!seq_newer(u32::MAX, 0));
        assert!(!seq_newer(5, 5));
    }
}

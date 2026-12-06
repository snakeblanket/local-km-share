//! Wire protocol. Serialized with `postcard`.
//!
//! * UDP: one `MotionPacket` per datagram (relative move + scroll, sequence numbered).
//! * TCP: length-prefixed (u32, big endian) `Msg` frames, at most `MAX_FRAME` bytes.

use crate::input::{Button, Edge};
use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};

pub const VERSION: u8 = 6;

/// Largest TCP frame accepted; bounds the allocation a peer can cause.
pub const MAX_FRAME: usize = 4 * 1024 * 1024;
/// Largest clipboard text that is shared (bytes of UTF-8).
pub const MAX_CLIPBOARD: usize = 1024 * 1024;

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
    fn oversized_frame_rejected() {
        let mut cur = io::Cursor::new(((MAX_FRAME + 1) as u32).to_be_bytes().to_vec());
        assert!(read_msg(&mut cur).is_err());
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

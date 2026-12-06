//! AEAD for UDP motion packets: `session u32 BE | seq u32 BE | ciphertext+tag`.
//! AAD is the first 8 bytes; nonce is `[0; 8] ++ seq BE`. Allocation-free on both sides.
//! Replay protection stays with the caller (`seq_newer`).

use crate::protocol::{decode_motion, encode_motion_into, MotionPacket};
use chacha20poly1305::aead::{AeadInOut, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce, Tag};

const HEADER: usize = 8;
const TAG: usize = 16;

fn nonce(seq: u32) -> Nonce {
    let mut n = [0u8; 12];
    n[8..].copy_from_slice(&seq.to_be_bytes());
    Nonce::from(n)
}

/// Sequence numbers at or above this are refused so a wrapped `seq` can never reuse a nonce.
pub const SEQ_LIMIT: u32 = 1 << 31;

/// Seals `m` into `out`, returning the datagram length (at most 64), or `None` when
/// `seq >= 2^31`. The caller must then end the session and re-handshake for fresh keys.
pub fn seal(key: &[u8; 32], session: u32, seq: u32, m: &MotionPacket, out: &mut [u8; 64]) -> Option<usize> {
    if seq >= SEQ_LIMIT {
        return None;
    }
    out[..4].copy_from_slice(&session.to_be_bytes());
    out[4..HEADER].copy_from_slice(&seq.to_be_bytes());
    // A MotionPacket encodes to at most 30 bytes, so this always fits.
    let n = encode_motion_into(m, &mut out[HEADER..HEADER + 32]).expect("motion packet fits");
    let (aad, body) = out.split_at_mut(HEADER);
    let tag = ChaCha20Poly1305::new(&Key::from(*key))
        .encrypt_inout_detached(&nonce(seq), aad, (&mut body[..n]).into())
        .expect("encrypting a short buffer cannot fail");
    body[n..n + TAG].copy_from_slice(&tag);
    Some(HEADER + n + TAG)
}

/// Authenticates and decodes a datagram for `session`; `None` for anything else
/// (old plaintext keepalives, wrong session/key, tampering).
pub fn open(key: &[u8; 32], session: u32, buf: &[u8]) -> Option<MotionPacket> {
    if buf.len() < HEADER + TAG + 1 || buf.len() > 64 || buf[..4] != session.to_be_bytes() {
        return None;
    }
    let seq = u32::from_be_bytes(buf[4..HEADER].try_into().ok()?);
    let mut tmp = [0u8; 64];
    let n = buf.len() - HEADER - TAG;
    tmp[..n].copy_from_slice(&buf[HEADER..HEADER + n]);
    let tag = Tag::try_from(&buf[HEADER + n..]).ok()?;
    ChaCha20Poly1305::new(&Key::from(*key))
        .decrypt_inout_detached(&nonce(seq), &buf[..HEADER], (&mut tmp[..n]).into(), &tag)
        .ok()?;
    let p = decode_motion(&tmp[..n])?;
    (p.session == session && p.seq == seq).then_some(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; 32] = [7; 32];
    fn pkt(session: u32, seq: u32) -> MotionPacket {
        MotionPacket { session, seq, dx: -5, dy: 9, scroll_x: 0, scroll_y: 120 }
    }

    #[test]
    fn seal_open_roundtrip() {
        let p = pkt(11, 42);
        let mut out = [0u8; 64];
        let n = seal(&KEY, 11, 42, &p, &mut out).unwrap();
        assert_eq!(open(&KEY, 11, &out[..n]), Some(p));
    }

    #[test]
    fn wrong_session_rejected() {
        let mut out = [0u8; 64];
        let n = seal(&KEY, 11, 42, &pkt(11, 42), &mut out).unwrap();
        assert_eq!(open(&KEY, 12, &out[..n]), None);
        assert_eq!(open(&[8; 32], 11, &out[..n]), None);
    }

    #[test]
    fn flipped_byte_rejected() {
        let mut out = [0u8; 64];
        let n = seal(&KEY, 11, 42, &pkt(11, 42), &mut out).unwrap();
        for i in 0..n {
            let mut b = out;
            b[i] ^= 0x01;
            assert_eq!(open(&KEY, 11, &b[..n]), None, "byte {i}");
        }
        assert_eq!(open(&KEY, 11, &out[..n - 1]), None);
    }

    #[test]
    fn plaintext_keepalive_not_motion() {
        assert_eq!(open(&KEY, 11, &[0xFF]), None); // the old plaintext keepalive
    }

    #[test]
    fn no_alloc_size() {
        let mut out = [0u8; 64];
        let p = MotionPacket {
            session: u32::MAX,
            seq: u32::MAX,
            dx: i32::MIN,
            dy: i32::MIN,
            scroll_x: i32::MIN,
            scroll_y: i32::MIN,
        };
        assert!(seal(&KEY, u32::MAX, SEQ_LIMIT - 1, &p, &mut out).unwrap() <= 64);
    }

    #[test]
    fn seal_refuses_seq_past_limit() {
        let mut out = [0u8; 64];
        assert!(seal(&KEY, 1, SEQ_LIMIT - 1, &pkt(1, SEQ_LIMIT - 1), &mut out).is_some());
        assert_eq!(seal(&KEY, 1, SEQ_LIMIT, &pkt(1, SEQ_LIMIT), &mut out), None);
        assert_eq!(seal(&KEY, 1, u32::MAX, &pkt(1, u32::MAX), &mut out), None);
    }
}

//! Encrypted TCP channel: a Noise KK handshake (both static keys known from pairing),
//! then every `Msg` travels as chunked AEAD records.
//!
//! Record = `u16 BE len` + Noise ciphertext (at most 65535 bytes). A message is
//! `u32 BE total_len` + the serialized `Msg`, split across as many records as needed.
//! Writer and reader hold independent nonce counters (they run on different threads).

use crate::identity::{Identity, NOISE_PARAMS};
use crate::protocol::{decode_msg, encode_msg, invalid, Msg, MAX_FRAME};
use hkdf::Hkdf;
use sha2::Sha256;
use snow::StatelessTransportState;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;

const MAX_RECORD: usize = 65535;
const TAG_LEN: usize = 16;
const MAX_PLAIN: usize = MAX_RECORD - TAG_LEN;
/// Cap on buffer capacity kept between messages (a large clipboard should not pin memory).
const KEEP_CAPACITY: usize = 64 * 1024;

#[derive(Debug)]
pub enum HandshakeError {
    /// The peer does not hold the static key we expect (or we do not hold theirs).
    BadPeerKey,
    Io(io::Error),
    Protocol(String),
}

impl std::fmt::Display for HandshakeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HandshakeError::BadPeerKey => f.write_str("the peer's static key does not match"),
            HandshakeError::Io(e) => write!(f, "{e}"),
            HandshakeError::Protocol(s) => f.write_str(s),
        }
    }
}

impl From<io::Error> for HandshakeError {
    fn from(e: io::Error) -> Self {
        HandshakeError::Io(e)
    }
}

impl From<snow::Error> for HandshakeError {
    fn from(e: snow::Error) -> Self {
        match e {
            snow::Error::Decrypt | snow::Error::Dh => HandshakeError::BadPeerKey,
            e => HandshakeError::Protocol(e.to_string()),
        }
    }
}

/// Symmetric keys for the UDP motion packets, derived from the handshake.
#[derive(Clone, Copy)]
pub struct UdpKeys {
    pub send: [u8; 32],
    pub recv: [u8; 32],
}

pub struct SecureWriter {
    state: Arc<StatelessTransportState>,
    nonce: u64,
    plain: Vec<u8>,
    out: Vec<u8>,
}

pub struct SecureReader {
    state: Arc<StatelessTransportState>,
    nonce: u64,
    cipher: Vec<u8>,
    plain: Vec<u8>,
    msg: Vec<u8>,
}

pub struct Keys {
    pub tx: SecureWriter,
    pub rx: SecureReader,
    pub udp: UdpKeys,
    /// Public transcript hash: `conn` derives the UDP session id from it (both sides agree,
    /// new per handshake). Never use it as key material.
    pub handshake_hash: [u8; 32],
}

fn trim(v: &mut Vec<u8>) {
    v.clear();
    if v.capacity() > KEEP_CAPACITY {
        v.shrink_to(KEEP_CAPACITY);
    }
}

impl SecureWriter {
    /// Encrypts and writes one message with a single `write_all`.
    pub fn write_msg(&mut self, w: &mut impl Write, m: &Msg) -> io::Result<()> {
        let mut plain = std::mem::take(&mut self.plain);
        let r = self.write_msg_inner(w, m, &mut plain);
        self.plain = plain;
        trim(&mut self.plain);
        r
    }

    fn write_msg_inner(&mut self, w: &mut impl Write, m: &Msg, plain: &mut Vec<u8>) -> io::Result<()> {
        encode_msg(m, plain)?;
        let total = plain.len() as u32;
        plain.splice(0..0, total.to_be_bytes());
        self.out.clear();
        for chunk in plain.chunks(MAX_PLAIN) {
            self.seal_record(chunk)?;
        }
        let r = w.write_all(&self.out);
        trim(&mut self.out);
        r
    }

    fn seal_record(&mut self, plain: &[u8]) -> io::Result<()> {
        let start = self.out.len();
        self.out.resize(start + 2 + plain.len() + TAG_LEN, 0);
        let n = self
            .state
            .write_message(self.nonce, plain, &mut self.out[start + 2..])
            .map_err(invalid)?;
        self.nonce = self.nonce.checked_add(1).ok_or_else(|| invalid("nonce exhausted"))?;
        self.out[start..start + 2].copy_from_slice(&(n as u16).to_be_bytes());
        self.out.truncate(start + 2 + n);
        Ok(())
    }
}

impl SecureReader {
    /// Reads and decrypts one message. Any authentication failure is `InvalidData`.
    pub fn read_msg(&mut self, r: &mut impl Read) -> io::Result<Msg> {
        self.msg.clear();
        let mut total: Option<usize> = None;
        loop {
            let mut len = [0u8; 2];
            r.read_exact(&mut len)?;
            let len = u16::from_be_bytes(len) as usize;
            self.cipher.resize(len, 0);
            r.read_exact(&mut self.cipher)?;
            self.plain.resize(len, 0);
            let n = self
                .state
                .read_message(self.nonce, &self.cipher, &mut self.plain)
                .map_err(|_| invalid("record failed authentication"))?;
            self.nonce = self.nonce.checked_add(1).ok_or_else(|| invalid("nonce exhausted"))?;
            let mut body = &self.plain[..n];
            match total {
                None => {
                    if body.len() < 4 {
                        return Err(invalid("short first record"));
                    }
                    let t = u32::from_be_bytes([body[0], body[1], body[2], body[3]]) as usize;
                    if t > MAX_FRAME {
                        return Err(invalid(format!("frame too large ({t} bytes)")));
                    }
                    total = Some(t);
                    body = &body[4..];
                }
                Some(_) if body.is_empty() => return Err(invalid("empty continuation record")),
                Some(_) => {}
            }
            let t = total.unwrap();
            if self.msg.len() + body.len() > t {
                return Err(invalid("record overruns message length"));
            }
            self.msg.extend_from_slice(body);
            if self.msg.len() == t {
                break;
            }
        }
        let m = decode_msg(&self.msg);
        trim(&mut self.msg);
        trim(&mut self.cipher);
        trim(&mut self.plain);
        m
    }
}

fn write_record(s: &mut impl Write, data: &[u8]) -> io::Result<()> {
    let mut v = Vec::with_capacity(2 + data.len());
    v.extend_from_slice(&(data.len() as u16).to_be_bytes());
    v.extend_from_slice(data);
    s.write_all(&v)
}

fn read_record(s: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut len = [0u8; 2];
    s.read_exact(&mut len)?;
    let mut v = vec![0u8; u16::from_be_bytes(len) as usize];
    s.read_exact(&mut v)?;
    Ok(v)
}

/// Runs the Noise KK handshake over `stream`. `peer_pub` is the trusted peer's static key;
/// the dialer is the initiator.
pub fn handshake(
    stream: &mut TcpStream,
    me: &Identity,
    peer_pub: &[u8; 32],
    initiator: bool,
) -> Result<Keys, HandshakeError> {
    let params = NOISE_PARAMS.parse().map_err(|e: snow::Error| HandshakeError::Protocol(e.to_string()))?;
    let builder = snow::Builder::new(params).local_private_key(&me.private_key)?.remote_public_key(peer_pub)?;
    let mut hs = if initiator { builder.build_initiator()? } else { builder.build_responder()? };
    let mut buf = vec![0u8; MAX_RECORD];
    // KK: -> e, es, ss    <- e, ee, se
    if initiator {
        let n = hs.write_message(&[], &mut buf)?;
        write_record(stream, &buf[..n])?;
        let msg = read_record(stream)?;
        hs.read_message(&msg, &mut buf)?;
    } else {
        let msg = read_record(stream)?;
        hs.read_message(&msg, &mut buf)?;
        let n = hs.write_message(&[], &mut buf)?;
        write_record(stream, &buf[..n])?;
    }
    if !hs.is_handshake_finished() {
        return Err(HandshakeError::Protocol("handshake did not finish".into()));
    }
    // The handshake hash is public to anyone who knows both static keys, so it is only the
    // salt; the secret input is the raw Noise split output.
    let hash: [u8; 32] = hs
        .get_handshake_hash()
        .try_into()
        .map_err(|_| HandshakeError::Protocol("unexpected handshake hash length".into()))?;
    let (k1, k2) = hs.dangerously_get_raw_split();
    let mut ikm = [k1, k2].concat();
    let hkdf = Hkdf::<Sha256>::new(Some(&hash), &ikm);
    ikm.iter_mut().for_each(|b| *b = 0);
    let derive = |info: &[u8]| {
        let mut k = [0u8; 32];
        hkdf.expand(info, &mut k).expect("32 bytes is a valid HKDF length");
        k
    };
    let (i2r, r2i) = (derive(b"lkvm udp i->r"), derive(b"lkvm udp r->i"));
    let udp = if initiator { UdpKeys { send: i2r, recv: r2i } } else { UdpKeys { send: r2i, recv: i2r } };
    let state = Arc::new(hs.into_stateless_transport_mode()?);
    Ok(Keys {
        tx: SecureWriter { state: state.clone(), nonce: 0, plain: Vec::new(), out: Vec::new() },
        rx: SecureReader { state, nonce: 0, cipher: Vec::new(), plain: Vec::new(), msg: Vec::new() },
        udp,
        handshake_hash: hash,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn ident() -> Identity {
        let kp = snow::Builder::new(NOISE_PARAMS.parse().unwrap()).generate_keypair().unwrap();
        Identity {
            device_id: hex::encode(&kp.public[..8]),
            private_key: kp.private.try_into().unwrap(),
            public_key: kp.public.try_into().unwrap(),
        }
    }

    /// Runs both sides of a handshake over loopback. `expect_*` is the key each side believes the other has.
    fn pair_with(
        init: &Identity,
        resp: &Identity,
        init_expects: [u8; 32],
        resp_expects: [u8; 32],
    ) -> (Result<(Keys, TcpStream), HandshakeError>, Result<(Keys, TcpStream), HandshakeError>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let resp = resp.clone();
        let t = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            s.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
            handshake(&mut s, &resp, &resp_expects, false).map(|k| (k, s))
        });
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
        let i = handshake(&mut s, init, &init_expects, true).map(|k| (k, s));
        (i, t.join().unwrap())
    }

    fn pair() -> ((Keys, TcpStream), (Keys, TcpStream)) {
        let (a, b) = (ident(), ident());
        let (i, r) = pair_with(&a, &b, b.public_key, a.public_key);
        (i.ok().unwrap(), r.ok().unwrap())
    }

    fn samples() -> Vec<Msg> {
        vec![
            Msg::Key { vk: 0x41, down: true },
            Msg::Motion { dx: -3, dy: 4, scroll_x: 0, scroll_y: 120 },
            Msg::Clipboard { text: "가".repeat(400_000) },
            Msg::Heartbeat,
        ]
    }

    #[test]
    fn kk_roundtrip() {
        let ((ik, is), (rk, rs)) = pair();
        let msgs = samples();
        // Both directions at once so the large clipboard cannot deadlock on socket buffers.
        let run = |keys: Keys, mut stream: TcpStream, msgs: Vec<Msg>| {
            let Keys { mut tx, mut rx, .. } = keys;
            let mut w = stream.try_clone().unwrap();
            let n = msgs.len();
            let writer = std::thread::spawn(move || {
                for m in &msgs {
                    tx.write_msg(&mut w, m).unwrap();
                }
            });
            let got: Vec<Msg> = (0..n).map(|_| rx.read_msg(&mut stream).unwrap()).collect();
            writer.join().unwrap();
            got
        };
        let m2 = msgs.clone();
        let t = std::thread::spawn(move || run(rk, rs, m2));
        let from_resp = run(ik, is, msgs.clone());
        let from_init = t.join().unwrap();
        assert_eq!(from_resp, msgs);
        assert_eq!(from_init, msgs);
    }

    #[test]
    fn wrong_static_key_rejected() {
        let (a, b, c) = (ident(), ident(), ident());
        // Responder expects key A, initiator is actually B.
        let (i, r) = pair_with(&b, &c, c.public_key, a.public_key);
        assert!(i.is_err());
        assert!(matches!(r, Err(HandshakeError::BadPeerKey) | Err(HandshakeError::Io(_))));
    }

    #[test]
    fn tampered_record_rejected() {
        let ((mut ik, _is), (mut rk, _rs)) = pair();
        let mut wire = Vec::new();
        ik.tx.write_msg(&mut wire, &Msg::Key { vk: 1, down: true }).unwrap();
        let last = wire.len() - 1;
        wire[last] ^= 1;
        let err = rk.rx.read_msg(&mut io::Cursor::new(wire)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn udp_keys_mirror() {
        let ((ik, _is), (rk, _rs)) = pair();
        assert_eq!(ik.udp.send, rk.udp.recv);
        assert_eq!(ik.udp.recv, rk.udp.send);
        assert_ne!(ik.udp.send, ik.udp.recv);
    }

    #[test]
    fn udp_keys_fresh_per_handshake() {
        let (a, b) = (ident(), ident());
        let (i1, _) = pair_with(&a, &b, b.public_key, a.public_key);
        let (i2, _) = pair_with(&a, &b, b.public_key, a.public_key);
        let (k1, k2) = (i1.ok().unwrap().0, i2.ok().unwrap().0);
        assert_ne!(k1.udp.send, k2.udp.send);
        assert_ne!(k1.udp.recv, k2.udp.recv);
    }

    #[test]
    fn udp_keys_not_derivable_from_public_data() {
        let ((ik, _is), _) = pair();
        let hk = Hkdf::<Sha256>::new(None, &ik.handshake_hash);
        let mut old = [0u8; 32];
        hk.expand(b"lkvm udp i->r", &mut old).unwrap();
        assert_ne!(ik.udp.send, old);
        let mut old = [0u8; 32];
        hk.expand(b"lkvm udp r->i", &mut old).unwrap();
        assert_ne!(ik.udp.recv, old);
    }
}

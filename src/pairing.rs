//! Pairing: a one-time SPAKE2 exchange over a 6-digit code that lets two devices swap
//! their identities (`Introduce`) authenticated by the shared code.

use crate::protocol::{read_msg, write_msg, Msg, Os};
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use hkdf::Hkdf;
use rand::rngs::OsRng;
use rand::{Rng, RngCore};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use spake2::{Ed25519Group, Identity as SpakeIdentity, Password, Spake2};
use std::io::{self, Read, Write};

/// What a device tells its peer about itself while pairing.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Introduce {
    pub device_id: String,
    pub name: String,
    pub os: Os,
    pub public_key: [u8; 32],
}

#[derive(Debug)]
pub enum PairError {
    WrongCode,
    /// Failed (I/O, EOF, timeout, bad message) after the peer's `PairSpake` arrived. From
    /// then on our sealed message lets the peer test one guess offline, so callers count
    /// this like a wrong code.
    AfterSpake(String),
    Io(io::Error),
    Protocol(String),
}

/// A fresh pairing code: 6 decimal digits, uniform over 000000..=999999.
pub fn new_code() -> String {
    format!("{:06}", OsRng.gen_range(0..1_000_000u32))
}

impl std::fmt::Display for PairError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PairError::WrongCode => f.write_str("wrong code"),
            PairError::AfterSpake(s) => write!(f, "pairing aborted after the key exchange: {s}"),
            PairError::Io(e) => write!(f, "{e}"),
            PairError::Protocol(s) => f.write_str(s),
        }
    }
}

impl From<io::Error> for PairError {
    fn from(e: io::Error) -> Self {
        PairError::Io(e)
    }
}

const SPAKE_ID: &[u8] = b"lkvm-pair-v6";
const SEAL_I2R: &[u8] = b"lkvm pair seal i->r";
const SEAL_R2I: &[u8] = b"lkvm pair seal r->i";

/// The responder (listener) side. Same exchange as `initiate`; SPAKE2 is symmetric.
pub fn respond<S: Read + Write>(s: &mut S, me: &Introduce, code: &str) -> Result<Introduce, PairError> {
    exchange(s, me, code, false)
}

/// The initiator (dialer) side.
pub fn initiate<S: Read + Write>(s: &mut S, me: &Introduce, code: &str) -> Result<Introduce, PairError> {
    exchange(s, me, code, true)
}

/// Ordering (identical on both sides, so neither waits on the other before writing):
/// 1. both send `PairSpake`, then both read the peer's;
/// 2. both send `PairSealed`, then both read the peer's.
///
/// Each message is small, so the writes complete into the TCP buffers without a reader.
/// Never put the code or derived keys into an error.
fn exchange<S: Read + Write>(s: &mut S, me: &Introduce, code: &str, initiator: bool) -> Result<Introduce, PairError> {
    let (spake, out) =
        Spake2::<Ed25519Group>::start_symmetric(&Password::new(code.as_bytes()), &SpakeIdentity::new(SPAKE_ID));
    write_msg(s, &Msg::PairSpake { msg: out })?;
    let theirs = match read_msg(s)? {
        Msg::PairSpake { msg } => msg,
        _ => return Err(PairError::Protocol("expected PairSpake".into())),
    };
    finish(s, me, spake, &theirs, initiator).map_err(|e| match e {
        PairError::WrongCode => PairError::WrongCode,
        PairError::AfterSpake(m) => PairError::AfterSpake(m),
        other => PairError::AfterSpake(other.to_string()),
    })
}

/// Everything after the peer's `PairSpake` was received.
fn finish<S: Read + Write>(
    s: &mut S,
    me: &Introduce,
    spake: Spake2<Ed25519Group>,
    theirs: &[u8],
    initiator: bool,
) -> Result<Introduce, PairError> {
    let shared = spake.finish(theirs).map_err(|_| PairError::Protocol("invalid SPAKE2 message".into()))?;
    // One key per direction, so a reflected message (our own sealed Introduce echoed back)
    // does not decrypt.
    let hk = Hkdf::<Sha256>::new(None, &shared);
    let (mut k_i2r, mut k_r2i) = ([0u8; 32], [0u8; 32]);
    hk.expand(SEAL_I2R, &mut k_i2r)
        .and_then(|_| hk.expand(SEAL_R2I, &mut k_r2i))
        .map_err(|_| PairError::Protocol("key derivation failed".into()))?;
    let (send_key, recv_key) = if initiator { (k_i2r, k_r2i) } else { (k_r2i, k_i2r) };
    let seal = ChaCha20Poly1305::new(Key::from_slice(&send_key));
    let open = ChaCha20Poly1305::new(Key::from_slice(&recv_key));

    let plain = postcard::to_stdvec(me).map_err(|_| PairError::Protocol("encoding introduce failed".into()))?;
    let mut nonce = [0u8; 12];
    OsRng.fill_bytes(&mut nonce);
    let ct = seal
        .encrypt(Nonce::from_slice(&nonce), plain.as_slice())
        .map_err(|_| PairError::Protocol("sealing failed".into()))?;
    write_msg(s, &Msg::PairSealed { nonce, ct })?;

    match read_msg(s)? {
        Msg::PairSealed { nonce, ct } => match open.decrypt(Nonce::from_slice(&nonce), ct.as_slice()) {
            Ok(plain) => {
                let them: Introduce =
                    postcard::from_bytes(&plain).map_err(|_| PairError::Protocol("bad introduce".into()))?;
                if them.public_key == me.public_key || them.device_id == me.device_id {
                    return Err(PairError::Protocol("peer introduced itself as this device".into()));
                }
                Ok(them)
            }
            Err(_) => {
                // Tell the peer, then consume its own PairFailed (EOF or any error is fine) so
                // the stream is clean for the next attempt.
                let _ = write_msg(s, &Msg::PairFailed);
                let _ = read_msg(s);
                Err(PairError::WrongCode)
            }
        },
        Msg::PairFailed => {
            // The peer failed first; answer in kind so its discard-read completes.
            let _ = write_msg(s, &Msg::PairFailed);
            Err(PairError::WrongCode)
        }
        _ => Err(PairError::Protocol("expected PairSealed".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};
    use std::thread;

    fn pair() -> (TcpStream, TcpStream) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (s, _) = l.accept().unwrap();
        (c, s)
    }

    fn intro(n: u8) -> Introduce {
        Introduce {
            device_id: format!("dev{n}"),
            name: format!("name{n}"),
            os: if n == 0 { Os::Windows } else { Os::MacOS },
            public_key: [n; 32],
        }
    }

    fn run(code_a: &'static str, code_b: &'static str) -> (Result<Introduce, PairError>, Result<Introduce, PairError>) {
        let (mut a, mut b) = pair();
        let ta = thread::spawn(move || initiate(&mut a, &intro(1), code_a));
        let tb = thread::spawn(move || respond(&mut b, &intro(2), code_b));
        (ta.join().unwrap(), tb.join().unwrap())
    }

    #[test]
    fn same_code_pairs() {
        let (a, b) = run("123456", "123456");
        assert_eq!(a.unwrap(), intro(2));
        assert_eq!(b.unwrap(), intro(1));
    }

    #[test]
    fn wrong_code_fails_both_sides() {
        let (a, b) = run("123456", "654321");
        assert!(matches!(a, Err(PairError::WrongCode)), "{a:?}");
        assert!(matches!(b, Err(PairError::WrongCode)), "{b:?}");
    }

    /// A stream that hands back whatever was written to it (an attacker reflecting messages).
    struct Echo(std::collections::VecDeque<u8>);
    impl Read for Echo {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = buf.len().min(self.0.len());
            for b in buf.iter_mut().take(n) {
                *b = self.0.pop_front().unwrap();
            }
            Ok(n)
        }
    }
    impl Write for Echo {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.extend(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn reflected_messages_do_not_pair() {
        for initiator in [true, false] {
            let mut s = Echo(Default::default());
            let me = intro(1);
            let r = if initiator { initiate(&mut s, &me, "123456") } else { respond(&mut s, &me, "123456") };
            assert!(matches!(r, Err(PairError::WrongCode)), "{r:?}");
        }
    }

    #[test]
    fn peer_claiming_our_identity_is_rejected() {
        let (mut a, mut b) = pair();
        let ta = thread::spawn(move || initiate(&mut a, &intro(1), "123456"));
        let tb = thread::spawn(move || respond(&mut b, &intro(1), "123456"));
        // Detected after the key exchange, so it counts like a wrong code.
        assert!(matches!(ta.join().unwrap(), Err(PairError::AfterSpake(_))));
        assert!(matches!(tb.join().unwrap(), Err(PairError::AfterSpake(_))));
    }

    #[test]
    fn retry_after_wrong_code_on_same_stream() {
        let (mut a, mut b) = pair();
        let ta = thread::spawn(move || {
            let first = initiate(&mut a, &intro(1), "111111");
            let second = initiate(&mut a, &intro(1), "222222");
            (first, second)
        });
        let tb = thread::spawn(move || {
            let first = respond(&mut b, &intro(2), "999999");
            let second = respond(&mut b, &intro(2), "222222");
            (first, second)
        });
        let (a1, a2) = ta.join().unwrap();
        let (b1, b2) = tb.join().unwrap();
        assert!(matches!(a1, Err(PairError::WrongCode)), "{a1:?}");
        assert!(matches!(b1, Err(PairError::WrongCode)), "{b1:?}");
        assert_eq!(a2.unwrap(), intro(2));
        assert_eq!(b2.unwrap(), intro(1));
    }

    fn scripted(msgs: &[Msg]) -> Echo {
        let mut buf = Vec::new();
        for m in msgs {
            write_msg(&mut buf, m).unwrap();
        }
        Echo(buf.into())
    }

    #[test]
    fn unexpected_or_malformed_messages_are_protocol_errors() {
        for first in [Msg::Heartbeat, Msg::PairSpake { msg: vec![1, 2, 3] }, Msg::PairSpake { msg: vec![] }] {
            // Before the peer's PairSpake: Protocol; a bad PairSpake itself: AfterSpake.
            let first_is_spake = matches!(first, Msg::PairSpake { .. });
            let mut s = scripted(&[first]);
            let r = respond(&mut s, &intro(1), "123456");
            assert!(
                if first_is_spake {
                    matches!(r, Err(PairError::AfterSpake(_)))
                } else {
                    matches!(r, Err(PairError::Protocol(_)))
                },
                "{r:?}"
            );
        }
        // Garbage that is not even a frame.
        let mut s = Echo(vec![0xff; 16].into());
        assert!(respond(&mut s, &intro(1), "123456").is_err());
    }

    #[test]
    fn new_code_format() {
        assert!((0..1000).any(|_| new_code().starts_with('0')));
        for _ in 0..1000 {
            let c = new_code();
            assert_eq!(c.len(), 6);
            assert!(c.bytes().all(|b| b.is_ascii_digit()), "{c}");
        }
    }
}

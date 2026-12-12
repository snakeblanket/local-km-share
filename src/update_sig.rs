//! Signatures of update packages, shared by the app (verifying) and `examples/update_sign.rs`
//! (signing, in the release workflow), so both build the signed message the same way.

use ed25519_dalek::{Signature, VerifyingKey};

/// Separates these signatures from any other use of the key.
const DOMAIN: &[u8] = b"LocalKVM update v1\0";

/// The bytes that are signed: the file name (it carries the version) and the file itself.
pub fn message(name: &str, data: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(DOMAIN.len() + name.len() + 1 + data.len());
    m.extend_from_slice(DOMAIN);
    m.extend_from_slice(name.as_bytes());
    m.push(0);
    m.extend_from_slice(data);
    m
}

/// `N` bytes from `2 * N` hex digits (surrounding whitespace allowed), nothing else.
pub fn decode_hex<const N: usize>(s: &str) -> Option<[u8; N]> {
    let mut out = [0u8; N];
    hex::decode_to_slice(s.trim(), &mut out).ok()?;
    Some(out)
}

/// Checks that `sig_hex` is a signature of file `name` with contents `data` by `key_hex`.
pub fn verify(key_hex: &str, name: &str, data: &[u8], sig_hex: &str) -> Result<(), &'static str> {
    let key = decode_hex::<32>(key_hex).ok_or("the update key is not 64 hex digits")?;
    let key = VerifyingKey::from_bytes(&key).map_err(|_| "the update key is not a valid key")?;
    let sig = decode_hex::<64>(sig_hex).ok_or("the signature is not 128 hex digits")?;
    key.verify_strict(&message(name, data), &Signature::from_bytes(&sig))
        .map_err(|_| "the signature does not match the file")
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    fn key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    fn public_hex(k: &SigningKey) -> String {
        hex::encode(k.verifying_key().to_bytes())
    }

    fn sign(k: &SigningKey, name: &str, data: &[u8]) -> String {
        hex::encode(k.sign(&message(name, data)).to_bytes())
    }

    #[test]
    fn a_good_signature_verifies() {
        let k = key(1);
        let sig = sign(&k, "LocalKVM-0.6.0.dmg", b"dmg bytes");
        assert_eq!(verify(&public_hex(&k), "LocalKVM-0.6.0.dmg", b"dmg bytes", &sig), Ok(()));
        // A signature file ends with a newline when written by a shell.
        assert_eq!(verify(&public_hex(&k), "LocalKVM-0.6.0.dmg", b"dmg bytes", &format!("{sig}\n")), Ok(()));
    }

    #[test]
    fn changed_bytes_or_a_different_name_or_key_fail() {
        let k = key(1);
        let sig = sign(&k, "LocalKVM-0.6.0.dmg", b"dmg bytes");
        let public = public_hex(&k);
        assert!(verify(&public, "LocalKVM-0.6.0.dmg", b"dmg byteZ", &sig).is_err());
        assert!(
            verify(&public, "LocalKVM-0.5.0.dmg", b"dmg bytes", &sig).is_err(),
            "an old name must not pass as a new one"
        );
        assert!(verify(&public_hex(&key(2)), "LocalKVM-0.6.0.dmg", b"dmg bytes", &sig).is_err());
    }

    #[test]
    fn the_name_and_bytes_cannot_trade_places() {
        let k = key(1);
        let sig = sign(&k, "a", b"bc");
        assert!(verify(&public_hex(&k), "ab", b"c", &sig).is_err());
    }

    #[test]
    fn malformed_input_is_an_error_not_a_panic() {
        let k = key(1);
        let sig = sign(&k, "n", b"d");
        let public = public_hex(&k);
        for bad in ["", "zz", &sig[..127], &format!("{sig}00")] {
            assert!(verify(&public, "n", b"d", bad).is_err(), "{bad:?}");
        }
        for bad in ["", "00", &public[..63], &format!("{public}00")] {
            assert!(verify(bad, "n", b"d", &sig).is_err(), "{bad:?}");
        }
    }
}

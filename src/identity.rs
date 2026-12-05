#![allow(dead_code)] // consumed by the pairing/connection tasks that follow

use anyhow::{bail, Context, Result};
use std::path::Path;

/// Noise pattern used for the encrypted channel (dialer is initiator).
pub const NOISE_PARAMS: &str = "Noise_KK_25519_ChaChaPoly_BLAKE2s";

/// This device's long-term identity: a random id and an X25519 static keypair.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    /// 16 lowercase hex characters (first 8 bytes of the public key).
    pub device_id: String,
    pub private_key: [u8; 32],
    pub public_key: [u8; 32],
}

impl Identity {
    /// Loads `identity.key` from `dir`, creating it (mode 0600 on unix) on first run.
    pub fn load_or_create(dir: &Path) -> Result<Identity> {
        let path = dir.join("identity.key");
        match std::fs::read_to_string(&path) {
            Ok(text) => return Self::parse(&text).with_context(|| format!("parsing {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        }
        let params = NOISE_PARAMS.parse().expect("valid noise params");
        let kp = snow::Builder::new(params).generate_keypair().context("generating device key")?;
        let id = Identity {
            device_id: hex::encode(&kp.public[..8]),
            private_key: kp.private.try_into().map_err(|_| anyhow::anyhow!("bad private key length"))?,
            public_key: kp.public.try_into().map_err(|_| anyhow::anyhow!("bad public key length"))?,
        };
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        write_private(&path, &id.serialize()).with_context(|| format!("writing {}", path.display()))?;
        Ok(id)
    }

    fn serialize(&self) -> String {
        format!(
            "device_id={}\nprivate_key={}\npublic_key={}\n",
            self.device_id,
            hex::encode(self.private_key),
            hex::encode(self.public_key)
        )
    }

    fn parse(text: &str) -> Result<Identity> {
        let field = |name: &str| -> Result<&str> {
            text.lines()
                .find_map(|l| l.strip_prefix(name).and_then(|r| r.strip_prefix('=')))
                .map(str::trim)
                .with_context(|| format!("missing {name}"))
        };
        let key = |name: &str| -> Result<[u8; 32]> {
            hex::decode(field(name)?)?.try_into().map_err(|_| anyhow::anyhow!("{name} must be 32 bytes"))
        };
        let device_id = field("device_id")?.to_string();
        if device_id.len() != 16 || !device_id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
            bail!("device_id must be 16 lowercase hex characters");
        }
        Ok(Identity { device_id, private_key: key("private_key")?, public_key: key("public_key")? })
    }
}

fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    opts.open(path)?.write_all(text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("lkvm-identity-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn identity_persists() {
        let dir = temp_dir("persist");
        let a = Identity::load_or_create(&dir).unwrap();
        let b = Identity::load_or_create(&dir).unwrap();
        assert_eq!(a, b);
        assert_eq!(a.device_id.len(), 16);
        assert!(a.device_id.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)));
        assert_ne!(a.private_key, a.public_key);
    }

    #[cfg(unix)]
    #[test]
    fn identity_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("private");
        Identity::load_or_create(&dir).unwrap();
        let mode = std::fs::metadata(dir.join("identity.key")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

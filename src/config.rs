use crate::input::Edge;
use crate::keymap::ModMap;
use crate::protocol::Os;
use anyhow::{Context, Result};
use clap::Parser;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

/// The engine is only started by the GUI (or by hand for debugging) as
/// `local-kvm --supervised --config <path>`.
#[derive(Parser, Debug)]
#[command(name = "local-kvm", version, about = "Share mouse and keyboard between Windows and macOS over LAN")]
pub struct Cli {
    /// Settings file (config.toml).
    #[arg(long, required = true)]
    pub config: PathBuf,
    /// Run as the engine of a GUI: print `@status:` lines and exit when stdin closes.
    #[arg(long, required = true)]
    pub supervised: bool,
}

/// The one trusted peer (pairing a new one replaces it).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct PeerRecord {
    pub id: String,
    pub name: String,
    pub os: Os,
    #[serde(with = "hex_key")]
    pub public_key: [u8; 32],
    /// Edge of this screen the peer is on (crossing it moves control there).
    pub edge: Edge,
    pub last_addr: Option<SocketAddr>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Settings {
    pub device_name: String,
    /// Share clipboard text.
    pub clipboard: bool,
    pub invert_scroll_x: bool,
    pub invert_scroll_y: bool,
    /// Pixels the cursor is placed inside the edge after a switch, to avoid ping-pong.
    pub edge_inset: i32,
    pub keymap: ModMap,
    /// Absent, or a v5 config's `peer = "ip:port"` string, means unpaired; a malformed `[peer]` table is an error.
    #[serde(deserialize_with = "lenient_peer", skip_serializing_if = "Option::is_none")]
    pub peer: Option<PeerRecord>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            device_name: default_device_name(),
            clipboard: true,
            invert_scroll_x: false,
            invert_scroll_y: false,
            edge_inset: 16,
            keymap: ModMap::default(),
            peer: None,
        }
    }
}

impl Settings {
    /// Reads `path`; a missing file gives the defaults. Unknown keys (v5 `role`, `bind`, ...) are ignored.
    pub fn load(path: &Path) -> Result<Settings> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Settings::default()),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let mut s: Settings = toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        s.edge_inset = s.edge_inset.max(2);
        Ok(s)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let text = toml::to_string_pretty(self).context("serializing settings")?;
        std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))
    }
}

pub fn config_dir() -> PathBuf {
    let base = if cfg!(windows) {
        std::env::var_os("APPDATA").map(PathBuf::from)
    } else if cfg!(target_os = "macos") {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Application Support"))
    } else {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config"))
    };
    base.unwrap_or_else(|| PathBuf::from(".")).join("local-kvm")
}

fn default_device_name() -> String {
    let name = if cfg!(target_os = "macos") {
        std::process::Command::new("scutil")
            .args(["--get", "ComputerName"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8(o.stdout).ok())
    } else if cfg!(windows) {
        std::env::var("COMPUTERNAME").ok()
    } else {
        None
    };
    name.map(|n| n.trim().to_string()).filter(|n| !n.is_empty()).unwrap_or_else(|| "Computer".into())
}

fn lenient_peer<'de, D: Deserializer<'de>>(d: D) -> Result<Option<PeerRecord>, D::Error> {
    match toml::Value::deserialize(d)? {
        // v5 stored `peer = "ip:port"`; that is not a pairing, so treat it as unpaired.
        toml::Value::String(_) => Ok(None),
        v => v.try_into().map_err(serde::de::Error::custom),
    }
}

/// serde adapter: `[u8; 32]` as a 64-char lowercase hex string.
mod hex_key {
    use super::*;

    pub fn serialize<S: Serializer>(k: &[u8; 32], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&hex::encode(k))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; 32], D::Error> {
        let text = String::deserialize(d)?;
        let bytes = hex::decode(&text).map_err(serde::de::Error::custom)?;
        bytes.try_into().map_err(|_| serde::de::Error::custom("public_key must be 64 hex characters"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lkvm-config-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("config.toml")
    }

    #[test]
    fn settings_roundtrip() {
        let path = temp_path("roundtrip");
        let s = Settings {
            device_name: "Desk".into(),
            clipboard: false,
            invert_scroll_y: true,
            edge_inset: 30,
            peer: Some(PeerRecord {
                id: "0123456789abcdef".into(),
                name: "Laptop".into(),
                os: Os::MacOS,
                public_key: [0xab; 32],
                edge: Edge::Left,
                last_addr: Some("192.168.0.10:24800".parse().unwrap()),
            }),
            ..Settings::default()
        };
        s.save(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains(&format!("public_key = \"{}\"", "ab".repeat(32))), "{text}");
        assert_eq!(Settings::load(&path).unwrap(), s);
    }

    #[test]
    fn v5_config_is_ignored_gracefully() {
        let path = temp_path("v5");
        std::fs::write(
            &path,
            "role = \"client\"\npeer = \"1.2.3.4:24800\"\nbind = \"0.0.0.0:24801\"\nedge = \"left\"\n[keymap]\nlctrl = \"command\"\n",
        )
        .unwrap();
        let s = Settings::load(&path).unwrap();
        assert_eq!(s.peer, None);
        assert!(s.clipboard);
        assert_eq!(s.edge_inset, 16);
        assert_eq!(s.keymap.lctrl, crate::keymap::MacMod::Command);
    }

    #[test]
    fn malformed_v6_peer_is_an_error() {
        let path = temp_path("malformed");
        std::fs::write(
            &path,
            "[peer]\nid = \"0123456789abcdef\"\nname = \"x\"\nos = \"MacOS\"\npublic_key = \"nothex\"\nedge = \"left\"\n",
        )
        .unwrap();
        assert!(Settings::load(&path).is_err());
    }

    #[test]
    fn missing_file_gives_defaults() {
        let s = Settings::load(&temp_path("missing")).unwrap();
        assert_eq!(s.peer, None);
    }
}

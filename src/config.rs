use crate::input::{Edge, Hotkey};
use crate::keymap::ModMap;
use crate::protocol::Os;
use crate::win::user::as_user;
use anyhow::{Context, Result};
use clap::Parser;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// The engine is only started by the GUI (or by hand for debugging) as
/// `local-kvm --supervised --config <path>`.
#[derive(Parser, Debug)]
#[command(name = "local-kvm", version, about = "Share mouse and keyboard between Windows and macOS over LAN")]
pub struct Cli {
    /// Settings file (config.toml).
    #[arg(long, required = true)]
    pub config: PathBuf,
    /// Run as the engine of a GUI: JSON-line events on stdout, commands on stdin, exit when stdin closes.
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
    /// `edge` changed here (or this side started a pairing) and the peer has not confirmed it
    /// yet (`LayoutAck`): send `SetLayout` when the next session goes live.
    #[serde(default)]
    pub layout_dirty: bool,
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
    /// GUI language.
    pub language: Language,
    /// The GUI checks GitHub for a newer release (the engine ignores this).
    pub check_updates: bool,
    /// Moving the cursor onto the peer's edge hands control over. Off: only the switch hotkey does.
    pub edge_crossing: bool,
    /// Hands control to the peer, takes it back, or takes it from the peer. `None` (`"off"`) disables it.
    #[serde(with = "hotkey_opt")]
    pub switch_hotkey: Option<Hotkey>,
    /// Windows: run the engine through the service, so that admin windows and the lock screen
    /// can be controlled too (the GUI reads it; macOS ignores it).
    pub service_mode: bool,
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
            language: Language::System,
            check_updates: true,
            edge_crossing: true,
            switch_hotkey: Some(Hotkey::SWITCH),
            service_mode: true,
            peer: None,
        }
    }
}

/// GUI language; `System` follows the OS.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    #[default]
    System,
    Ko,
    En,
}

/// Everything the GUI edits (`Command::UpdatePrefs`): all settings except the peer record,
/// which is the engine's.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Prefs {
    pub device_name: String,
    pub clipboard: bool,
    pub invert_scroll_x: bool,
    pub invert_scroll_y: bool,
    pub edge_inset: i32,
    pub keymap: ModMap,
    pub language: Language,
    pub check_updates: bool,
    pub edge_crossing: bool,
    #[serde(with = "hotkey_opt")]
    pub switch_hotkey: Option<Hotkey>,
    pub service_mode: bool,
}

impl Prefs {
    pub fn of(s: &Settings) -> Prefs {
        Prefs {
            device_name: s.device_name.clone(),
            clipboard: s.clipboard,
            invert_scroll_x: s.invert_scroll_x,
            invert_scroll_y: s.invert_scroll_y,
            edge_inset: s.edge_inset,
            keymap: s.keymap.clone(),
            language: s.language,
            check_updates: s.check_updates,
            edge_crossing: s.edge_crossing,
            switch_hotkey: s.switch_hotkey,
            service_mode: s.service_mode,
        }
    }

    /// Copies these preferences into `s`, leaving `s.peer` alone; `edge_inset` is clamped to 2..=200.
    pub fn apply(&self, s: &mut Settings) {
        s.device_name = self.device_name.clone();
        s.clipboard = self.clipboard;
        s.invert_scroll_x = self.invert_scroll_x;
        s.invert_scroll_y = self.invert_scroll_y;
        s.edge_inset = self.edge_inset.clamp(2, 200);
        s.keymap = self.keymap.clone();
        s.language = self.language;
        s.check_updates = self.check_updates;
        s.edge_crossing = self.edge_crossing;
        s.switch_hotkey = self.switch_hotkey;
        s.service_mode = self.service_mode;
    }
}

impl Settings {
    /// Reads `path`; a missing file gives the defaults. Unknown keys (v5 `role`, `bind`, ...) are ignored.
    pub fn load(path: &Path) -> Result<Settings> {
        let text = match as_user(|| std::fs::read_to_string(path)).and_then(|r| r) {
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
            as_user(|| std::fs::create_dir_all(dir))
                .and_then(|r| r)
                .with_context(|| format!("creating {}", dir.display()))?;
        }
        let text = toml::to_string_pretty(self).context("serializing settings")?;
        write_atomic(path, text.as_bytes(), false).with_context(|| format!("writing {}", path.display()))
    }
}

/// Writes a temp file (`path.{pid}.{n}.tmp`, unique per call so concurrent writers never
/// share one) in the same directory, fsyncs it, then renames it over `path`, so a crash
/// leaves either the old or the new file, never a truncated one. With `private` the
/// file is created 0600 on unix; otherwise an existing file's permissions carry over.
/// The engine of the service does all of it as the user (`as_user`).
pub(crate) fn write_atomic(path: &Path, data: &[u8], private: bool) -> std::io::Result<()> {
    static NEXT_TMP: AtomicU64 = AtomicU64::new(0);
    let n = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".{}.{n}.tmp", std::process::id()));
    let tmp = PathBuf::from(tmp);
    as_user(|| replace(path, &tmp, data, private)).and_then(|r| r)
}

fn replace(path: &Path, tmp: &Path, data: &[u8], private: bool) -> std::io::Result<()> {
    use std::io::Write;
    let result = (|| {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        if private {
            std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        }
        let mut f = opts.open(tmp)?;
        if private {
            #[cfg(unix)]
            f.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
        } else if let Ok(meta) = std::fs::metadata(path) {
            f.set_permissions(meta.permissions())?;
        }
        f.write_all(data)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(tmp, path)?;
        // Make the rename itself durable.
        #[cfg(unix)]
        if let Some(dir) = path.parent() {
            if let Ok(d) = std::fs::File::open(if dir.as_os_str().is_empty() { Path::new(".") } else { dir }) {
                let _ = d.sync_all();
            }
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(tmp);
    }
    result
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

/// serde adapter: `Option<Hotkey>` as "ctrl+alt+k", or "off". A text that does not parse is
/// logged and replaced by the default, so a typo never stops the app from starting.
mod hotkey_opt {
    use super::*;

    pub fn serialize<S: Serializer>(k: &Option<Hotkey>, s: S) -> Result<S::Ok, S::Error> {
        match k {
            Some(k) => s.serialize_str(&k.to_string()),
            None => s.serialize_str("off"),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Hotkey>, D::Error> {
        let text = String::deserialize(d)?;
        if matches!(text.trim().to_ascii_lowercase().as_str(), "off" | "none" | "") {
            return Ok(None);
        }
        Ok(Some(Hotkey::parse(&text).unwrap_or_else(|| {
            log::warn!("switch_hotkey {text:?} is not a key chord like \"ctrl+alt+k\"; using the default");
            Hotkey::SWITCH
        })))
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
    fn old_config_defaults_to_service_mode() {
        assert!(toml::from_str::<Settings>("").unwrap().service_mode);
        assert!(!toml::from_str::<Settings>("service_mode = false").unwrap().service_mode);
        assert!(Prefs::of(&Settings::default()).service_mode);
    }

    #[test]
    fn switch_settings_defaults_and_overrides() {
        let d = Settings::default();
        assert!(d.edge_crossing);
        assert_eq!(d.switch_hotkey, Some(Hotkey::SWITCH));
        let s: Settings = toml::from_str("edge_crossing = false\nswitch_hotkey = \"alt+shift+f9\"").unwrap();
        assert!(!s.edge_crossing);
        assert_eq!(s.switch_hotkey, Hotkey::parse("alt+shift+f9"));
        let s: Settings = toml::from_str("switch_hotkey = \"off\"").unwrap();
        assert_eq!(s.switch_hotkey, None);
        // A typo falls back to the default instead of failing to load.
        let s: Settings = toml::from_str("switch_hotkey = \"ctrl+spacebar\"").unwrap();
        assert_eq!(s.switch_hotkey, Some(Hotkey::SWITCH));
        // Round trip, including "off".
        for k in [Some(Hotkey::SWITCH), None] {
            let s = Settings { switch_hotkey: k, edge_crossing: false, ..Settings::default() };
            let back: Settings = toml::from_str(&toml::to_string(&s).unwrap()).unwrap();
            assert_eq!(back.switch_hotkey, k);
            assert!(!back.edge_crossing);
        }
    }

    #[test]
    fn prefs_carry_edge_crossing_and_the_hotkey() {
        let mut s = Settings { switch_hotkey: None, ..Settings::default() };
        let mut p = Prefs::of(&s);
        assert_eq!(p.switch_hotkey, None);
        p.edge_crossing = false;
        p.switch_hotkey = Hotkey::parse("alt+f2");
        p.apply(&mut s);
        assert!(!s.edge_crossing);
        assert_eq!(s.switch_hotkey, Hotkey::parse("alt+f2"));
        // Over the engine's JSON line protocol, with "off" too.
        for k in [Hotkey::parse("alt+f2"), None] {
            p.switch_hotkey = k;
            let back: Prefs = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
            assert_eq!(back, p);
        }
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
                layout_dirty: true,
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

    /// The new file replaces the old one by rename (a crash mid-write leaves the old file
    /// whole): a hard link to the old file keeps the old content, and no temp file remains.
    #[test]
    fn save_replaces_atomically() {
        let path = temp_path("atomic");
        let old = Settings { device_name: "Old".into(), ..Settings::default() };
        old.save(&path).unwrap();
        let link = path.with_file_name("link.toml");
        let _ = std::fs::remove_file(&link);
        std::fs::hard_link(&path, &link).unwrap();
        let new = Settings { device_name: "New".into(), ..Settings::default() };
        new.save(&path).unwrap();
        assert_eq!(Settings::load(&path).unwrap(), new);
        assert_eq!(Settings::load(&link).unwrap(), old);
        let names: Vec<_> =
            std::fs::read_dir(path.parent().unwrap()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert!(!names.iter().any(|n| n.to_string_lossy().ends_with(".tmp")), "{names:?}");
    }

    #[cfg(unix)]
    #[test]
    fn save_keeps_private_mode() {
        use std::os::unix::fs::PermissionsExt;
        let path = temp_path("mode");
        Settings::default().save(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        Settings::default().save(&path).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn prefs_apply_keeps_peer() {
        let peer = PeerRecord {
            id: "0123456789abcdef".into(),
            name: "Laptop".into(),
            os: Os::MacOS,
            public_key: [7; 32],
            edge: Edge::Left,
            last_addr: None,
            layout_dirty: false,
        };
        let mut s = Settings { peer: Some(peer.clone()), ..Settings::default() };
        let p = Prefs {
            device_name: "새 이름".into(),
            clipboard: false,
            edge_inset: 999,
            language: Language::En,
            check_updates: false,
            ..Prefs::of(&s)
        };
        p.apply(&mut s);
        assert_eq!(s.peer, Some(peer));
        assert_eq!(s.device_name, "새 이름");
        assert!(!s.clipboard);
        assert_eq!(s.edge_inset, 200);
        assert_eq!(s.language, Language::En);
        assert!(!s.check_updates);
        Prefs { edge_inset: 0, ..Prefs::of(&s) }.apply(&mut s);
        assert_eq!(s.edge_inset, 2);
    }

    #[test]
    fn language_serializes_lowercase() {
        let path = temp_path("language");
        Settings { language: Language::Ko, ..Settings::default() }.save(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("language = \"ko\""), "{text}");
        assert_eq!(Settings::load(&path).unwrap().language, Language::Ko);
        std::fs::write(&path, "device_name = \"x\"\n").unwrap();
        assert_eq!(Settings::load(&path).unwrap().language, Language::System);
    }

    /// Concurrent writers of the same file used to share one `.tmp` name and race.
    #[test]
    fn atomic_tmp_names_unique() {
        let path = temp_path("tmpnames");
        let threads: Vec<_> = (0..2)
            .map(|t| {
                let path = path.clone();
                std::thread::spawn(move || {
                    for i in 0..50 {
                        let s = Settings { device_name: format!("t{t}-{i}"), ..Settings::default() };
                        s.save(&path).unwrap();
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        Settings::load(&path).unwrap();
    }

    #[test]
    fn missing_file_gives_defaults() {
        let s = Settings::load(&temp_path("missing")).unwrap();
        assert_eq!(s.peer, None);
    }
}

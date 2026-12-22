//! Checks GitHub for a newer release (with the system `curl`, no HTTP crate) and decides
//! when to check.

use serde::Deserialize;
use std::time::{Duration, Instant};

const LATEST_URL: &str = "https://api.github.com/repos/snakeblanket/local-km-share/releases/latest";
/// The first check after startup.
pub const FIRST_CHECK_AFTER: Duration = Duration::from_secs(10);
/// Then one check per this long.
pub const CHECK_EVERY: Duration = Duration::from_secs(24 * 60 * 60);

/// What a check found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// A release newer than this build.
    Newer(Release),
    /// GitHub answered and this build is the latest.
    Current,
    /// No usable answer (offline, no `curl`, rate limit, an error reply).
    Failed,
}

/// Where a check the user asked for stands (the settings window shows it).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CheckState {
    #[default]
    Idle,
    Checking,
    Current,
    Failed,
}

/// Where the download of the newer release's package stands (the shell sets it).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PkgState {
    /// Nothing downloaded: no package, no key, a failed download, or not started.
    #[default]
    None,
    Downloading,
    /// Downloaded and its signature checked: [Update now] can install it.
    Ready,
    /// Being installed; the app quits, or is ended by setup, when that goes well.
    Installing,
}

/// A release newer than this build.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    /// The tag as published, e.g. "v0.3.0".
    pub version: String,
    /// Its release page.
    pub url: String,
    /// The file the app can install itself on this system; `None` when the release has none
    /// (or only without its signature), and the user installs from the release page.
    pub package: Option<Package>,
}

/// An installable file of a release and the signature that goes with it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Package {
    /// The file name, e.g. "LocalKVM-0.6.0.dmg" (the version is part of what is signed).
    pub name: String,
    pub url: String,
    /// The `.sig` file next to it.
    pub sig_url: String,
    /// Bytes, as the release reports them.
    pub size: u64,
}

/// Where release files may be downloaded from.
pub const DOWNLOADS: &str = "https://github.com/snakeblanket/local-km-share/releases/download/";
/// The largest package the app downloads (the DMG is about 10 MB). The signature check holds
/// the file in memory twice, so this stays small.
pub const MAX_PACKAGE: u64 = 64 * 1024 * 1024;

/// What the "Update now" button may offer: a package that was downloaded for the release the
/// user is told about is ready; one for another version (a newer release turned up while it
/// downloaded) is not.
pub fn ready_state(shown_version: Option<&str>, file_version: &str) -> PkgState {
    if shown_version == Some(file_version) {
        PkgState::Ready
    } else {
        PkgState::None
    }
}

/// `curl` as the update check and the download run it: by its system path (not whatever
/// the search path finds first), without a console window on Windows.
pub fn curl_command() -> std::process::Command {
    #[cfg(windows)]
    let mut cmd = {
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        std::process::Command::new(std::path::Path::new(&root).join("System32").join("curl.exe"))
    };
    #[cfg(not(windows))]
    let mut cmd = std::process::Command::new(if cfg!(target_os = "macos") { "/usr/bin/curl" } else { "curl" });
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd.stdin(std::process::Stdio::null());
    cmd
}

/// What the app installs on this system.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// macOS: the disk image.
    Dmg,
    /// Windows: the installer.
    Setup,
}

impl Kind {
    pub fn here() -> Option<Kind> {
        if cfg!(target_os = "macos") {
            Some(Kind::Dmg)
        } else if cfg!(windows) {
            Some(Kind::Setup)
        } else {
            None
        }
    }

    /// The release file name for `version` (digits and dots, no "v").
    pub fn file_name(self, version: &str) -> String {
        match self {
            Kind::Dmg => format!("LocalKVM-{version}.dmg"),
            Kind::Setup => format!("LocalKVM-{version}-windows-x64-setup.exe"),
        }
    }
}

/// One file attached to a release, as GitHub lists it.
#[derive(Deserialize)]
struct Asset {
    #[serde(default)]
    name: String,
    #[serde(default)]
    browser_download_url: String,
    #[serde(default)]
    size: u64,
}

/// The installable file of release `tag` among `assets`: the one named for `kind` and the
/// version, with its `.sig`, both downloadable from this repository's releases, of a plausible
/// size. Anything else is `None`.
fn pick_package(tag: &str, kind: Kind, assets: &[Asset]) -> Option<Package> {
    let version = tag.strip_prefix('v').unwrap_or(tag);
    let name = kind.file_name(version);
    let sig_name = format!("{name}.sig");
    let find = |n: &str| assets.iter().find(|a| a.name == n && a.browser_download_url.starts_with(DOWNLOADS));
    let (file, sig) = (find(&name)?, find(&sig_name)?);
    (file.size > 0 && file.size <= MAX_PACKAGE).then(|| Package {
        name,
        url: file.browser_download_url.clone(),
        sig_url: sig.browser_download_url.clone(),
        size: file.size,
    })
}

/// Whether a check is due at `now`: checks are on, and either none has run yet and
/// `FIRST_CHECK_AFTER` has passed since `started`, or `CHECK_EVERY` has passed since the
/// last one began.
pub fn check_due(enabled: bool, started: Instant, last: Option<Instant>, now: Instant) -> bool {
    enabled
        && match last {
            None => now.saturating_duration_since(started) >= FIRST_CHECK_AFTER,
            Some(t) => now.saturating_duration_since(t) >= CHECK_EVERY,
        }
}

/// "v1.2.3" or "1.2.3" as numbers; anything else (fewer or more parts, a suffix) is `None`.
fn parse_version(s: &str) -> Option<(u64, u64, u64)> {
    let s = s.trim();
    let s = s.strip_prefix('v').unwrap_or(s);
    let mut parts = s.split('.').map(|p| p.parse::<u64>().ok());
    let v = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(v)
}

/// Whether `tag` names a version above `current`; false when either does not parse.
pub fn is_newer(tag: &str, current: &str) -> bool {
    matches!((parse_version(tag), parse_version(current)), (Some(t), Some(c)) if t > c)
}

/// Reads a GitHub "latest release" reply. A reply that is not a release (an error such as
/// `{"message": "Not Found", ...}`, or not JSON) is `Failed`; drafts, prereleases and page
/// links that are not on github.com count as no newer release.
pub fn classify(json: &str, current: &str) -> Outcome {
    #[derive(Deserialize)]
    struct Reply {
        tag_name: String,
        html_url: String,
        #[serde(default)]
        draft: bool,
        #[serde(default)]
        prerelease: bool,
        #[serde(default)]
        assets: Vec<Asset>,
    }
    let Ok(r) = serde_json::from_str::<Reply>(json) else { return Outcome::Failed };
    if r.draft || r.prerelease || !r.html_url.starts_with("https://github.com/") || !is_newer(&r.tag_name, current) {
        return Outcome::Current;
    }
    let package = Kind::here().and_then(|k| pick_package(&r.tag_name, k, &r.assets));
    Outcome::Newer(Release { version: r.tag_name, url: r.html_url, package })
}

/// Asks GitHub for the latest release (blocking, at most ~10 s). Any failure, including 404
/// while the repository is private, is `Failed`.
pub fn check() -> Outcome {
    let current = env!("CARGO_PKG_VERSION");
    let mut cmd = curl_command();
    cmd.args(["-fsSL", "--max-time", "10", "-H", "Accept: application/vnd.github+json", "-H"])
        .arg(format!("User-Agent: local-kvm/{current}"))
        .arg(LATEST_URL);
    let out = match cmd.output() {
        Ok(o) => o,
        Err(e) => {
            log::debug!("update check: cannot run curl: {e}");
            return Outcome::Failed;
        }
    };
    if !out.status.success() {
        log::debug!("update check: curl {} ({})", out.status, String::from_utf8_lossy(&out.stderr).trim());
        return Outcome::Failed;
    }
    let outcome = classify(&String::from_utf8_lossy(&out.stdout), current);
    if outcome == Outcome::Current {
        log::debug!("update check: no newer release");
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_comparison() {
        assert!(is_newer("v0.3.0", "0.2.0"));
        assert!(is_newer("0.2.1", "0.2.0"));
        assert!(is_newer("v1.0.0", "0.9.9"));
        assert!(is_newer("v0.10.0", "0.9.0"), "numeric, not text");
        assert!(!is_newer("v0.2.0", "0.2.0"));
        assert!(!is_newer("v0.1.9", "0.2.0"));
        for bad in ["", "v", "latest", "v0.3", "v0.3.0.1", "v0.3.0-beta", "v0.x.0", "vv0.3.0"] {
            assert!(!is_newer(bad, "0.2.0"), "{bad:?}");
        }
        assert!(!is_newer("v9.9.9", "not a version"));
    }

    #[test]
    fn release_json() {
        let sample = r#"{
            "url": "https://api.github.com/repos/snakeblanket/local-km-share/releases/1",
            "html_url": "https://github.com/snakeblanket/local-km-share/releases/tag/v0.3.0",
            "id": 1, "tag_name": "v0.3.0", "name": "0.3.0",
            "draft": false, "prerelease": false,
            "assets": [{"name": "LocalKVM.dmg", "size": 123}],
            "body": "notes"
        }"#;
        assert_eq!(
            classify(sample, "0.2.0"),
            Outcome::Newer(Release {
                version: "v0.3.0".into(),
                url: "https://github.com/snakeblanket/local-km-share/releases/tag/v0.3.0".into(),
                package: None,
            })
        );
        assert_eq!(classify(sample, "0.3.0"), Outcome::Current, "not newer");
        assert_eq!(classify(sample, "0.4.0"), Outcome::Current, "older than this build");
        let not_found = r#"{"message":"Not Found","documentation_url":"https://docs.github.com/rest/releases/releases#get-the-latest-release","status":"404"}"#;
        assert_eq!(classify(not_found, "0.2.0"), Outcome::Failed);
        assert_eq!(classify("", "0.2.0"), Outcome::Failed);
        assert_eq!(classify("<html>", "0.2.0"), Outcome::Failed);
        let pre = sample.replace(r#""prerelease": false"#, r#""prerelease": true"#);
        assert_eq!(classify(&pre, "0.2.0"), Outcome::Current);
        let draft = sample.replace(r#""draft": false"#, r#""draft": true"#);
        assert_eq!(classify(&draft, "0.2.0"), Outcome::Current);
        let elsewhere = sample.replace("https://github.com/", "https://example.com/");
        assert_eq!(classify(&elsewhere, "0.2.0"), Outcome::Current);
    }

    #[test]
    fn check_schedule() {
        let t0 = Instant::now();
        let s = |n: u64| t0 + Duration::from_secs(n);
        assert!(!check_due(true, t0, None, s(9)));
        assert!(check_due(true, t0, None, s(10)));
        assert!(!check_due(true, t0, Some(s(10)), s(10 + 24 * 3600 - 1)));
        assert!(check_due(true, t0, Some(s(10)), s(10 + 24 * 3600)));
        assert!(!check_due(false, t0, None, s(100)), "off: never");
        assert!(!check_due(false, t0, Some(s(10)), s(10 + 48 * 3600)), "off: never");
    }

    fn asset(name: &str, url_dir: &str, size: u64) -> Asset {
        Asset { name: name.into(), browser_download_url: format!("{url_dir}{name}"), size }
    }

    const OK_DIR: &str = "https://github.com/snakeblanket/local-km-share/releases/download/v0.6.0/";

    #[test]
    fn a_finished_download_is_ready_only_for_the_release_shown() {
        assert_eq!(ready_state(Some("v0.6.0"), "v0.6.0"), PkgState::Ready);
        assert_eq!(ready_state(Some("v0.6.1"), "v0.6.0"), PkgState::None, "a newer release was found meanwhile");
        assert_eq!(ready_state(None, "v0.6.0"), PkgState::None);
    }

    #[test]
    fn package_is_the_signed_file_for_this_version() {
        let assets = [
            asset("LocalKVM-0.6.0.dmg", OK_DIR, 10_000_000),
            asset("LocalKVM-0.6.0.dmg.sig", OK_DIR, 129),
            asset("LocalKVM-0.6.0-windows-x64-setup.exe", OK_DIR, 5_000_000),
            asset("LocalKVM-0.6.0-windows-x64-setup.exe.sig", OK_DIR, 129),
            asset("LocalKVM-0.6.0-windows-x64.exe", OK_DIR, 5_000_000),
        ];
        let dmg = pick_package("v0.6.0", Kind::Dmg, &assets).unwrap();
        assert_eq!(dmg.name, "LocalKVM-0.6.0.dmg");
        assert_eq!(dmg.url, format!("{OK_DIR}LocalKVM-0.6.0.dmg"));
        assert_eq!(dmg.sig_url, format!("{OK_DIR}LocalKVM-0.6.0.dmg.sig"));
        assert_eq!(dmg.size, 10_000_000);
        let setup = pick_package("v0.6.0", Kind::Setup, &assets).unwrap();
        assert_eq!(setup.name, "LocalKVM-0.6.0-windows-x64-setup.exe");
    }

    #[test]
    fn package_needs_its_signature_and_a_trusted_address() {
        let dmg =
            |dir: &str, size| vec![asset("LocalKVM-0.6.0.dmg", dir, size), asset("LocalKVM-0.6.0.dmg.sig", dir, 129)];
        assert!(pick_package("v0.6.0", Kind::Dmg, &dmg(OK_DIR, 1)).is_some());
        assert!(pick_package("v0.6.0", Kind::Dmg, &dmg(OK_DIR, 0)).is_none(), "empty file");
        assert!(pick_package("v0.6.0", Kind::Dmg, &dmg(OK_DIR, MAX_PACKAGE + 1)).is_none(), "too big");
        assert!(pick_package("v0.6.0", Kind::Dmg, &dmg("https://example.com/", 1)).is_none(), "elsewhere");
        let other_repo = "https://github.com/someone/else/releases/download/v0.6.0/";
        assert!(pick_package("v0.6.0", Kind::Dmg, &dmg(other_repo, 1)).is_none(), "another repository");
        let unsigned = [asset("LocalKVM-0.6.0.dmg", OK_DIR, 1)];
        assert!(pick_package("v0.6.0", Kind::Dmg, &unsigned).is_none(), "no .sig");
        let old = [asset("LocalKVM-0.5.0.dmg", OK_DIR, 1), asset("LocalKVM-0.5.0.dmg.sig", OK_DIR, 129)];
        assert!(pick_package("v0.6.0", Kind::Dmg, &old).is_none(), "a file of another version");
        assert!(pick_package("v0.6.0", Kind::Setup, &dmg(OK_DIR, 1)).is_none(), "wrong system");
    }

    #[test]
    fn release_json_carries_the_package_of_this_system() {
        let json = format!(
            r#"{{"html_url":"https://github.com/snakeblanket/local-km-share/releases/tag/v0.6.0","tag_name":"v0.6.0",
            "assets":[
              {{"name":"LocalKVM-0.6.0.dmg","browser_download_url":"{d}LocalKVM-0.6.0.dmg","size":1000}},
              {{"name":"LocalKVM-0.6.0.dmg.sig","browser_download_url":"{d}LocalKVM-0.6.0.dmg.sig","size":129}},
              {{"name":"LocalKVM-0.6.0-windows-x64-setup.exe","browser_download_url":"{d}LocalKVM-0.6.0-windows-x64-setup.exe","size":1000}},
              {{"name":"LocalKVM-0.6.0-windows-x64-setup.exe.sig","browser_download_url":"{d}LocalKVM-0.6.0-windows-x64-setup.exe.sig","size":129}}
            ]}}"#,
            d = OK_DIR
        );
        let Outcome::Newer(r) = classify(&json, "0.5.0") else { panic!("not newer") };
        assert_eq!(r.package.is_some(), Kind::here().is_some());
        if let Some(p) = r.package {
            assert_eq!(p.name, Kind::here().unwrap().file_name("0.6.0"));
        }
    }
}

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

/// A release newer than this build.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    /// The tag as published, e.g. "v0.3.0".
    pub version: String,
    /// Its release page.
    pub url: String,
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
    }
    let Ok(r) = serde_json::from_str::<Reply>(json) else { return Outcome::Failed };
    if r.draft || r.prerelease || !r.html_url.starts_with("https://github.com/") || !is_newer(&r.tag_name, current) {
        return Outcome::Current;
    }
    Outcome::Newer(Release { version: r.tag_name, url: r.html_url })
}

/// Asks GitHub for the latest release (blocking, at most ~10 s). Any failure, including 404
/// while the repository is private, is `Failed`.
pub fn check() -> Outcome {
    let current = env!("CARGO_PKG_VERSION");
    let mut cmd = std::process::Command::new("curl");
    cmd.args(["-fsSL", "--max-time", "10", "-H", "Accept: application/vnd.github+json", "-H"])
        .arg(format!("User-Agent: local-kvm/{current}"))
        .arg(LATEST_URL)
        .stdin(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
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
                url: "https://github.com/snakeblanket/local-km-share/releases/tag/v0.3.0".into()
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
}

//! Downloads an update package, checks its signature and hands it to the system's installer.
//! Nothing here runs without a public key in `update_key.hex` (see `public_key`).

use super::update::{Package, DOWNLOADS, MAX_PACKAGE};
use crate::update_sig;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};

/// The key the release files are signed with, `None` while `update_key.hex` is empty: the app
/// then installs nothing by itself and sends the user to the release page.
pub fn public_key() -> Option<&'static str> {
    let key = include_str!("update_key.hex").trim();
    (!key.is_empty()).then_some(key)
}

/// Where packages are kept: next to the settings, emptied before each download and at startup.
pub fn update_dir() -> PathBuf {
    crate::config::config_dir().join("update")
}

/// Removes what an earlier run downloaded (the installed version no longer needs it).
pub fn clean() {
    let _ = std::fs::remove_dir_all(update_dir());
}

/// Downloads `url` to `dest` over `proto` ("=https"; the tests use "=file"), at most `max`
/// bytes, redirects included (GitHub serves release files from another host).
fn download_with(proto: &str, url: &str, dest: &Path, max: u64) -> Result<(), String> {
    let out = super::update::curl_command()
        .args(["-fsSL", "--max-time", "900", "--proto", proto, "--proto-redir", proto, "--max-filesize"])
        .arg(max.to_string())
        .arg("-o")
        .arg(dest)
        .arg(url)
        .output()
        .map_err(|e| format!("cannot run curl: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!("download failed ({}): {}", out.status, String::from_utf8_lossy(&out.stderr).trim()))
    }
}

/// `dir/<name>.sig` holds the signature of `dir/<name>`.
fn sig_path(file: &Path) -> PathBuf {
    let mut p = file.as_os_str().to_owned();
    p.push(".sig");
    PathBuf::from(p)
}

/// Checks the signature next to `file` against `key`, for the release file called `name`.
pub fn verify_file(file: &Path, name: &str, key: &str) -> Result<(), String> {
    let data = std::fs::read(file).map_err(|e| format!("{}: {e}", file.display()))?;
    let sig = std::fs::read_to_string(sig_path(file)).map_err(|e| format!("signature: {e}"))?;
    update_sig::verify(key, name, &data, &sig).map_err(str::to_string)
}

fn fetch_with(proto: &str, pkg: &Package, key: &str, dir: &Path) -> Result<PathBuf, String> {
    // Only what this download leaves is ever installed.
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let file = dir.join(&pkg.name);
    let result = (|| {
        download_with(proto, &pkg.sig_url, &sig_path(&file), 1024)?;
        download_with(proto, &pkg.url, &file, MAX_PACKAGE)?;
        let len = std::fs::metadata(&file).map_err(|e| e.to_string())?.len();
        if len != pkg.size {
            return Err(format!("the file is {len} bytes, the release says {}", pkg.size));
        }
        verify_file(&file, &pkg.name, key)
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_dir_all(dir);
        return Err(e);
    }
    Ok(file)
}

/// Downloads `pkg` into `dir` and checks its signature. The file is returned only when the
/// signature matches; on any failure nothing is left in `dir`.
pub fn fetch(pkg: &Package, key: &str, dir: &Path) -> Result<PathBuf, String> {
    if !pkg.url.starts_with(DOWNLOADS) || !pkg.sig_url.starts_with(DOWNLOADS) {
        return Err("the package is not on this repository's releases".into());
    }
    fetch_with("=https", pkg, key, dir)
}

#[cfg(any(windows, test))]
/// The Windows installer's command line: silent, no restart, and (as `/RELAUNCH=1`, read by
/// installer/windows/LocalKVM.iss) start the app again when done.
pub fn setup_args() -> [&'static str; 4] {
    ["/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART", "/RELAUNCH=1"]
}

#[cfg(any(target_os = "macos", test))]
/// The app bundle `exe` runs from (".../LocalKVM.app/Contents/MacOS/local-kvm"); `None` when
/// it is not inside one (a build run from `target/`).
pub fn app_bundle_of(exe: &Path) -> Option<PathBuf> {
    let macos = exe.parent()?;
    let contents = macos.parent()?;
    let app = contents.parent()?;
    let ok = macos.file_name()? == "MacOS"
        && contents.file_name()? == "Contents"
        && app.extension().is_some_and(|e| e == "app");
    ok.then(|| app.to_path_buf())
}

#[cfg(any(target_os = "macos", test))]
/// The team in `codesign -dv` output ("TeamIdentifier=ABCDE12345"); `None` for "not set"
/// (an ad-hoc signature) or no such line.
pub fn team_id(codesign_output: &str) -> Option<&str> {
    let id = codesign_output.lines().find_map(|l| l.trim().strip_prefix("TeamIdentifier="))?.trim();
    (!id.is_empty() && id != "not set").then_some(id)
}

#[cfg(any(target_os = "macos", test))]
fn sh_quote(p: &Path) -> String {
    format!("'{}'", p.to_string_lossy().replace('\'', "'\\''"))
}

#[cfg(any(target_os = "macos", test))]
/// The shell script that, once process `pid` has exited, puts `new` in place of `app` (keeping
/// the old one as `old` until the new one is in, and putting it back if that fails) and opens it.
pub fn swap_script(pid: u32, new: &Path, app: &Path, old: &Path) -> String {
    let (new, app, old) = (sh_quote(new), sh_quote(app), sh_quote(old));
    // Waits up to a minute for the app to exit; if it does not, nothing is changed. A leftover
    // `old` that cannot be removed would make `mv app old` move the app *into* it, so that
    // case leaves everything as it is too.
    format!(
        "n=0\n\
         while kill -0 {pid} 2>/dev/null && [ $n -lt 300 ]; do sleep 0.2; n=$((n+1)); done\n\
         if kill -0 {pid} 2>/dev/null; then rm -rf {new}; exit 0; fi\n\
         rm -rf {old}\n\
         if [ -e {old} ]; then rm -rf {new}; open {app}; exit 0; fi\n\
         if mv {app} {old}; then\n\
         \x20 if mv {new} {app}; then rm -rf {old}; else mv {old} {app}; rm -rf {new}; fi\n\
         else rm -rf {new}; fi\n\
         open {app}\n"
    )
}

/// Hands the verified package at `file` to the system's installer. `Ok(None)` (macOS): the
/// caller must quit the app, which the swap script waits for before it replaces it.
/// `Ok(Some(setup))` (Windows): the app must keep running. Setup asks for elevation first (a
/// UAC prompt that the other computer can answer only while the engine runs, and that can be
/// declined), and then ends the app itself; the caller watches it with `setup_over`.
pub fn install(file: &Path, pkg: &Package, key: &str) -> Result<Option<Child>, String> {
    // Checked again here: the file sat on disk since the download.
    verify_file(file, &pkg.name, key)?;
    install_verified(file)
}

/// Why setup is over, from polling it: `None` while it runs. It ends the app before it
/// replaces anything, so one that is over while the app still runs did not update it.
pub fn setup_over<S: std::fmt::Display>(polled: std::io::Result<Option<S>>) -> Option<String> {
    match polled {
        Ok(None) => None,
        Ok(Some(status)) => Some(format!("update setup ended without installing ({status})")),
        Err(e) => Some(format!("cannot watch the update setup: {e}")),
    }
}

/// The registry key the installer (installer/windows/LocalKVM.iss, its AppId) writes for the
/// installed app.
#[cfg(windows)]
const UNINSTALL_KEY: &str =
    r"HKLM\Software\Microsoft\Windows\CurrentVersion\Uninstall\{0C3F2396-5F37-4925-9989-D94855F13026}_is1";

/// The folder in `reg query ... /v InstallLocation` output
/// ("    InstallLocation    REG_SZ    C:\Users\me\AppData\Local\Programs\Local KVM\").
#[cfg(any(windows, test))]
pub fn parse_install_location(reg_output: &str) -> Option<String> {
    let line = reg_output.lines().find(|l| l.trim_start().starts_with("InstallLocation"))?;
    let (_, value) = line.split_once("REG_SZ")?;
    let value = value.trim().trim_end_matches('\\');
    (!value.is_empty()).then(|| value.to_string())
}

/// Whether `exe_dir` is `installed` (Windows paths: case does not matter, a trailing
/// backslash does not either).
#[cfg(any(windows, test))]
pub fn is_installed_copy(exe_dir: &str, installed: &str) -> bool {
    let norm = |s: &str| s.trim_end_matches(['\\', '/']).to_lowercase().replace('/', "\\");
    !installed.is_empty() && norm(exe_dir) == norm(installed)
}

#[cfg(windows)]
fn install_verified(file: &Path) -> Result<Option<Child>, String> {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    // The installer replaces the installed copy. A portable exe (or any other copy) would be
    // left old while a second, new copy appeared: that one updates by hand.
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let dir = exe.parent().and_then(|d| d.to_str()).ok_or("the app's folder is not text")?.to_string();
    let reg = std::env::var_os("SystemRoot")
        .map(|r| Path::new(&r).join("System32").join("reg.exe"))
        .unwrap_or_else(|| "reg".into());
    let out = Command::new(reg)
        .args(["query", UNINSTALL_KEY, "/v", "InstallLocation"])
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .output()
        .map_err(|e| format!("cannot read the install location: {e}"))?;
    let installed = parse_install_location(&String::from_utf8_lossy(&out.stdout)).unwrap_or_default();
    if !is_installed_copy(&dir, &installed) {
        return Err("this copy was not installed by the installer".into());
    }
    Command::new(file)
        .args(setup_args())
        .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
        .spawn()
        .map(Some)
        .map_err(|e| format!("cannot start the installer: {e}"))
}

#[cfg(target_os = "macos")]
fn install_verified(file: &Path) -> Result<Option<Child>, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let app = app_bundle_of(&exe).ok_or("this build does not run from an app bundle")?;
    let parent = app.parent().ok_or("the app has no folder")?;
    let new = parent.join(".LocalKVM-update.app");
    let old = parent.join(".LocalKVM-old.app");
    let mount = file.with_extension("mount");
    let _ = std::fs::remove_dir_all(&new);

    let run = |mut c: Command, what: &str| -> Result<String, String> {
        let out = c.output().map_err(|e| format!("{what}: {e}"))?;
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        if out.status.success() {
            Ok(text)
        } else {
            Err(format!("{what} failed: {}", text.trim()))
        }
    };

    std::fs::create_dir_all(&mount).map_err(|e| format!("{}: {e}", mount.display()))?;
    let mut attach = Command::new("/usr/bin/hdiutil");
    attach.args(["attach", "-nobrowse", "-readonly", "-noverify", "-noautoopen", "-mountpoint"]).arg(&mount).arg(file);
    run(attach, "mounting the disk image")?;
    let mut copy = Command::new("/usr/bin/ditto");
    copy.arg(mount.join("LocalKVM.app")).arg(&new);
    let copied = run(copy, "copying the app");
    let mut detach = Command::new("/usr/bin/hdiutil");
    detach.args(["detach", "-force"]).arg(&mount);
    let _ = run(detach, "unmounting the disk image");
    let _ = std::fs::remove_dir_all(&mount);

    let checked = copied.and_then(|_| check_new_app(&new, &app, &run));
    if let Err(e) = checked {
        let _ = std::fs::remove_dir_all(&new);
        return Err(e);
    }

    let script = swap_script(std::process::id(), &new, &app, &old);
    use std::os::unix::process::CommandExt;
    Command::new("/bin/sh")
        .args(["-c", &script])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn()
        .map(|_| None)
        .map_err(|e| {
            let _ = std::fs::remove_dir_all(&new);
            format!("cannot start the swap: {e}")
        })
}

/// The copied app must be validly signed and by the same team as the one that runs.
#[cfg(target_os = "macos")]
fn check_new_app(new: &Path, app: &Path, run: &dyn Fn(Command, &str) -> Result<String, String>) -> Result<(), String> {
    let mut verify = Command::new("/usr/bin/codesign");
    verify.args(["--verify", "--deep", "--strict"]).arg(new);
    run(verify, "checking the new app's signature")?;
    let team = |p: &Path| -> Result<String, String> {
        let mut c = Command::new("/usr/bin/codesign");
        c.args(["-dv", "--verbose=2"]).arg(p);
        let out = run(c, "reading the signature")?;
        team_id(&out).map(str::to_string).ok_or_else(|| "an app without a team signature".to_string())
    };
    let (mine, theirs) = (team(app)?, team(new)?);
    if mine == theirs {
        Ok(())
    } else {
        Err("the new app is signed by another team".into())
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
fn install_verified(_file: &Path) -> Result<Option<Child>, String> {
    Err("automatic installation is not supported on this system".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    fn temp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lkvm-updater-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn key() -> (SigningKey, String) {
        let k = SigningKey::from_bytes(&[9; 32]);
        let public = hex::encode(k.verifying_key().to_bytes());
        (k, public)
    }

    /// A "release" in `dir`: the package, its signature, and a `Package` pointing at them with
    /// file:// addresses.
    fn release(dir: &Path, k: &SigningKey, name: &str, data: &[u8], signed_name: &str) -> Package {
        std::fs::write(dir.join(name), data).unwrap();
        let sig = hex::encode(k.sign(&update_sig::message(signed_name, data)).to_bytes());
        std::fs::write(dir.join(format!("{name}.sig")), format!("{sig}\n")).unwrap();
        Package {
            name: name.into(),
            url: format!("file://{}", dir.join(name).display()),
            sig_url: format!("file://{}.sig", dir.join(name).display()),
            size: data.len() as u64,
        }
    }

    #[test]
    fn the_embedded_key_is_empty_or_a_valid_key() {
        if let Some(k) = public_key() {
            let bytes = update_sig::decode_hex::<32>(k).expect("update_key.hex must hold 64 hex digits");
            ed25519_dalek::VerifyingKey::from_bytes(&bytes).expect("update_key.hex must be a valid public key");
        }
    }

    #[test]
    fn a_signed_package_is_fetched() {
        let (k, public) = key();
        let src = temp("ok-src");
        let pkg = release(&src, &k, "LocalKVM-0.6.0.dmg", b"disk image", "LocalKVM-0.6.0.dmg");
        let dir = temp("ok-dir");
        let file = fetch_with("=file", &pkg, &public, &dir).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"disk image");
        assert_eq!(verify_file(&file, "LocalKVM-0.6.0.dmg", &public), Ok(()));
    }

    #[test]
    fn a_wrong_signature_leaves_nothing_behind() {
        let (k, public) = key();
        let src = temp("bad-src");
        // Signed as another version's file: the replay of an old release.
        let pkg = release(&src, &k, "LocalKVM-0.6.0.dmg", b"disk image", "LocalKVM-0.5.0.dmg");
        let dir = temp("bad-dir");
        assert!(fetch_with("=file", &pkg, &public, &dir).is_err());
        assert!(!dir.exists(), "no half-trusted file may stay");
        // Another key.
        let pkg = release(&src, &k, "LocalKVM-0.6.0.dmg", b"disk image", "LocalKVM-0.6.0.dmg");
        let other = hex::encode(SigningKey::from_bytes(&[3; 32]).verifying_key().to_bytes());
        assert!(fetch_with("=file", &pkg, &other, &dir).is_err());
        assert!(!dir.exists());
    }

    #[test]
    fn a_size_that_differs_from_the_release_is_refused() {
        let (k, public) = key();
        let src = temp("size-src");
        let mut pkg = release(&src, &k, "LocalKVM-0.6.0.dmg", b"disk image", "LocalKVM-0.6.0.dmg");
        pkg.size += 1;
        let dir = temp("size-dir");
        assert!(fetch_with("=file", &pkg, &public, &dir).is_err());
        assert!(!dir.exists());
    }

    #[test]
    fn a_download_from_anywhere_but_the_releases_is_refused() {
        let (_, public) = key();
        let pkg = Package {
            name: "LocalKVM-0.6.0.dmg".into(),
            url: "https://example.com/LocalKVM-0.6.0.dmg".into(),
            sig_url: format!("{DOWNLOADS}v0.6.0/LocalKVM-0.6.0.dmg.sig"),
            size: 1,
        };
        assert!(fetch(&pkg, &public, &temp("host-dir")).is_err());
    }

    #[test]
    fn a_file_changed_after_the_download_fails_the_check_before_install() {
        let (k, public) = key();
        let src = temp("swap-src");
        let pkg = release(&src, &k, "LocalKVM-0.6.0.dmg", b"disk image", "LocalKVM-0.6.0.dmg");
        let dir = temp("swap-dir");
        let file = fetch_with("=file", &pkg, &public, &dir).unwrap();
        std::fs::write(&file, b"something else").unwrap();
        assert!(install(&file, &pkg, &public).is_err());
    }

    #[test]
    fn setup_is_watched_until_it_is_over() {
        assert_eq!(setup_over(Ok(None::<i32>)), None);
        assert!(setup_over(Ok(Some(5))).unwrap().contains("(5)"), "declined or failed: said so");
        assert!(setup_over(Ok(Some(0))).is_some(), "still running means not updated");
        assert!(setup_over::<i32>(Err(std::io::ErrorKind::Other.into())).is_some());
    }

    #[test]
    fn setup_runs_silently_and_relaunches() {
        let a = setup_args();
        assert!(a.contains(&"/VERYSILENT") && a.contains(&"/NORESTART") && a.contains(&"/RELAUNCH=1"));
    }

    #[test]
    fn the_app_bundle_is_found_from_the_executable() {
        let exe = Path::new("/Applications/LocalKVM.app/Contents/MacOS/local-kvm");
        assert_eq!(app_bundle_of(exe), Some(PathBuf::from("/Applications/LocalKVM.app")));
        assert_eq!(app_bundle_of(Path::new("/work/target/release/local-kvm")), None);
        assert_eq!(app_bundle_of(Path::new("/x/Contents/MacOS/local-kvm")), None, "no .app");
        assert_eq!(app_bundle_of(Path::new("local-kvm")), None);
    }

    #[test]
    fn team_id_from_codesign_output() {
        let out = "Executable=/A/LocalKVM.app/Contents/MacOS/local-kvm\nIdentifier=kr.bainble.lkvm\nTeamIdentifier=ABCDE12345\n";
        assert_eq!(team_id(out), Some("ABCDE12345"));
        assert_eq!(team_id("Identifier=x\nTeamIdentifier=not set\n"), None, "ad-hoc signature");
        assert_eq!(team_id("Identifier=x\n"), None);
        assert_eq!(team_id("TeamIdentifier=\n"), None);
    }

    #[test]
    fn the_install_location_is_read_from_reg_output() {
        let out = "\r\nHKEY_CURRENT_USER\\Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\{X}_is1\r\n    InstallLocation    REG_SZ    C:\\Users\\me\\AppData\\Local\\Programs\\Local KVM\\\r\n\r\n";
        assert_eq!(parse_install_location(out).as_deref(), Some(r"C:\Users\me\AppData\Local\Programs\Local KVM"));
        assert_eq!(parse_install_location("ERROR: The system was unable to find the specified registry key"), None);
        assert_eq!(parse_install_location("    InstallLocation    REG_SZ    \r\n"), None);
    }

    #[test]
    fn only_the_installed_copy_updates_itself() {
        let installed = r"C:\Users\me\AppData\Local\Programs\Local KVM";
        assert!(is_installed_copy(installed, installed));
        assert!(is_installed_copy(r"c:\users\ME\appdata\local\programs\local kvm", &format!("{installed}\\")));
        assert!(!is_installed_copy(r"C:\Users\me\Downloads", installed), "a portable exe elsewhere");
        assert!(!is_installed_copy(r"C:\Users\me\Downloads", ""), "not installed at all");
    }

    #[test]
    fn the_swap_script_waits_for_the_app_and_can_undo() {
        let s = swap_script(
            42,
            Path::new("/Apps/.new.app"),
            Path::new("/Apps/Local KVM's.app"),
            Path::new("/Apps/.old.app"),
        );
        assert!(s.contains("while kill -0 42 "));
        assert!(s.contains("[ $n -lt 300 ]"), "the wait for the app ends");
        assert!(s.contains("if [ -e '/Apps/.old.app' ]"), "an old copy that cannot be removed stops the swap");
        assert!(s.contains("'/Apps/Local KVM'\\''s.app'"), "a quote in a path stays inside the quoting: {s}");
        let (mv_old, mv_new) = (s.find("mv '/Apps/Local").unwrap(), s.find("mv '/Apps/.new.app'").unwrap());
        assert!(mv_old < mv_new, "the old app moves away before the new one moves in");
        assert!(
            s.contains("else mv '/Apps/.old.app' '/Apps/Local KVM'\\''s.app'"),
            "the old app comes back if the swap fails"
        );
        assert!(s.trim_end().ends_with("open '/Apps/Local KVM'\\''s.app'"));
    }
}

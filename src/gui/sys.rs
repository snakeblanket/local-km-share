//! OS helpers for the GUI: permissions probe, autostart, firewall, single instance.

use crate::platform::PermissionStatus;
use anyhow::Result;
use std::fs::{File, TryLockError};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::mpsc::{channel, Receiver};
use std::time::Duration;

pub const INSTANCE_PORT: u16 = 24801;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))] // used on macOS and in tests
const LABEL: &str = "kr.bainble.lkvm";
#[cfg_attr(not(windows), allow(dead_code))] // used on Windows and in tests
const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// How long a permission probe may take before it is killed and counts as failed.
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// What to assume about permissions when nothing better is known (only for the very
/// first startup decision): all false on macOS, all true elsewhere.
pub fn default_permissions() -> PermissionStatus {
    let granted = !cfg!(target_os = "macos");
    PermissionStatus { accessibility: granted, input_monitoring: granted }
}

/// Runs `<exe> --check-permissions` in a fresh process (macOS only reports
/// Input Monitoring grants to new processes), killed after `PROBE_TIMEOUT`.
/// `None` (unknown) when it fails, times out or prints no status.
pub fn probe_permissions() -> Option<PermissionStatus> {
    let exe = std::env::current_exe().ok()?;
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("--check-permissions");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = run_bounded(cmd, PROBE_TIMEOUT);
    if out.is_none() {
        log::warn!("permission probe failed or took longer than {PROBE_TIMEOUT:?}");
    }
    parse_probe(out.as_deref())
}

/// The status in a probe's output (its last JSON line); `None` when there is none.
fn parse_probe(out: Option<&str>) -> Option<PermissionStatus> {
    out?.lines().rev().find_map(|l| serde_json::from_str::<PermissionStatus>(l.trim()).ok())
}

/// Runs `cmd` and returns its stdout, or `None` when it cannot start or is still running
/// after `timeout` (it is then killed). The output must be small (it is read after exit).
fn run_bounded(mut cmd: std::process::Command, timeout: Duration) -> Option<String> {
    use std::io::Read;
    use std::process::Stdio;
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let mut out = String::new();
    child.stdout.take()?.read_to_string(&mut out).ok()?;
    Some(out)
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn launch_agent_plist(exe: &Path) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{LABEL}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{}</string>
  </array>
  <key>RunAtLoad</key><true/>
</dict>
</plist>
"#,
        xml_escape(&exe.to_string_lossy())
    )
}

#[cfg_attr(not(windows), allow(dead_code))]
pub fn reg_run_args(exe: &Path, on: bool) -> Vec<String> {
    let mut v: Vec<String> = if on {
        vec![
            "add".into(),
            RUN_KEY.into(),
            "/v".into(),
            "LocalKVM".into(),
            "/t".into(),
            "REG_SZ".into(),
            "/d".into(),
            format!("\"{}\"", exe.display()),
        ]
    } else {
        vec!["delete".into(), RUN_KEY.into(), "/v".into(), "LocalKVM".into()]
    };
    v.push("/f".into());
    v
}

#[cfg_attr(not(windows), allow(dead_code))]
pub fn firewall_cmdline(exe: &Path) -> String {
    format!(
        "netsh advfirewall firewall delete rule name=\"Local KVM\" & netsh advfirewall firewall add rule name=\"Local KVM\" dir=in action=allow program=\"{}\" enable=yes profile=private",
        exe.display()
    )
}

#[cfg(target_os = "macos")]
fn plist_path() -> Option<std::path::PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(Path::new(&home).join("Library/LaunchAgents").join(format!("{LABEL}.plist")))
}

#[cfg(windows)]
fn reg(args: &[String]) -> std::io::Result<std::process::ExitStatus> {
    use std::os::windows::process::CommandExt;
    std::process::Command::new("reg")
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
}

pub fn autostart_enabled() -> bool {
    #[cfg(target_os = "macos")]
    {
        plist_path().is_some_and(|p| p.exists())
    }
    #[cfg(windows)]
    {
        let args: Vec<String> = ["query", RUN_KEY, "/v", "LocalKVM"].map(String::from).to_vec();
        reg(&args).is_ok_and(|s| s.success())
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        false
    }
}

pub fn set_autostart(on: bool) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        let path = plist_path().ok_or_else(|| anyhow::anyhow!("HOME is not set"))?;
        if on {
            let exe = std::env::current_exe()?;
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::write(&path, launch_agent_plist(&exe))?;
        } else if path.exists() {
            std::fs::remove_file(&path)?;
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        let exe = std::env::current_exe()?;
        let status = reg(&reg_run_args(&exe, on))?;
        // Deleting a value that does not exist is not an error for us.
        if !status.success() && (on || autostart_enabled()) {
            anyhow::bail!("reg.exe failed: {status}");
        }
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = on;
        Ok(())
    }
}

/// Windows: re-adds the inbound firewall rule elevated (UAC prompt) and waits for it,
/// so call it off the UI thread. Fails when the prompt is declined or netsh fails.
pub fn fix_firewall() -> Result<()> {
    #[cfg(windows)]
    {
        use windows::core::{w, PCWSTR};
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Com::{
            CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
        };
        use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject, INFINITE};
        use windows::Win32::UI::Shell::{
            ShellExecuteExW, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
        };
        use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
        let exe = std::env::current_exe()?;
        let params: Vec<u16> = format!("/c {}", firewall_cmdline(&exe)).encode_utf16().chain(Some(0)).collect();
        let mut info = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
            lpVerb: w!("runas"),
            lpFile: w!("cmd.exe"),
            lpParameters: PCWSTR(params.as_ptr()),
            nShow: SW_HIDE.0,
            ..Default::default()
        };
        // ShellExecuteEx may hand off to shell extensions, which need COM on this thread.
        let com = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
        let launched = unsafe { ShellExecuteExW(&mut info) };
        if com.is_ok() {
            unsafe { CoUninitialize() };
        }
        // A declined UAC prompt fails here (ERROR_CANCELLED).
        launched.map_err(|e| anyhow::anyhow!("firewall elevation was cancelled or failed: {e}"))?;
        let process = info.hProcess;
        if process.is_invalid() {
            anyhow::bail!("firewall command started without a process handle");
        }
        let mut code = 0u32;
        let waited = unsafe {
            WaitForSingleObject(process, INFINITE);
            let r = GetExitCodeProcess(process, &mut code);
            let _ = CloseHandle(process);
            r
        };
        waited.map_err(|e| anyhow::anyhow!("reading the firewall command's result: {e}"))?;
        if code != 0 {
            anyhow::bail!("netsh failed (exit code {code})");
        }
    }
    Ok(())
}

pub enum Instance {
    /// This is the only GUI. `show`: one () per "show" request from a later launch (silent
    /// when the signalling port could not be bound). `_lock` holds the instance lock for
    /// as long as it lives.
    Primary {
        show: Receiver<()>,
        _lock: Option<File>,
    },
    Secondary,
}

/// The reply to "show", so a launch can tell our instance from another program on the port.
const ACK: &str = "ok lkvm";
const ACK_WAIT: Duration = Duration::from_millis(500);

/// One GUI per user. The lock is an OS file lock on `lock_path` (released when the process
/// ends, even on a crash); 127.0.0.1:`port` only carries "show" requests, so another
/// program holding that port cannot stop the app from starting.
///
/// Lock taken: Primary (listening on `port` when it can). Lock held by another process:
/// asks it to show its window and returns Secondary. The lock file cannot be used at all:
/// logs a warning and runs as Primary without it.
pub fn single_instance(lock_path: &Path, port: u16) -> Instance {
    let lock = match lock_file(lock_path) {
        Ok(Some(f)) => Some(f),
        Ok(None) => {
            if !signal(port) {
                log::warn!("the running Local KVM did not answer on 127.0.0.1:{port}; its window was not shown");
            }
            return Instance::Secondary;
        }
        Err(e) => {
            log::warn!("single-instance lock {}: {e}; continuing without it", lock_path.display());
            None
        }
    };
    let show = match TcpListener::bind(("127.0.0.1", port)) {
        Ok(l) => primary(l),
        Err(e) => {
            log::warn!("cannot listen on 127.0.0.1:{port} ({e}); a second launch will not show this window");
            let (tx, rx) = channel();
            std::mem::forget(tx); // keep the receiver open but silent
            rx
        }
    };
    Instance::Primary { show, _lock: lock }
}

/// Opens and locks `path`: `Ok(None)` when another process holds the lock.
fn lock_file(path: &Path) -> std::io::Result<Option<File>> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(path)?;
    match f.try_lock() {
        Ok(()) => Ok(Some(f)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

/// Serves "show" requests on `listener`: one () per request, each answered with `ACK`.
fn primary(listener: TcpListener) -> Receiver<()> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let tx = tx.clone();
            std::thread::spawn(move || {
                let Ok(mut out) = conn.try_clone() else { return };
                for line in BufReader::new(conn).lines().map_while(|l| l.ok()) {
                    if line.trim() == "show" {
                        if tx.send(()).is_err() {
                            return;
                        }
                        let _ = writeln!(out, "{ACK}");
                    }
                }
            });
        }
    });
    rx
}

/// Asks the instance on `port` to show its window; true when it acknowledged within `ACK_WAIT`.
fn signal(port: u16) -> bool {
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut s) = TcpStream::connect_timeout(&addr, ACK_WAIT) else { return false };
    if s.set_read_timeout(Some(ACK_WAIT)).is_err() || s.write_all(b"show\n").is_err() {
        return false;
    }
    let mut line = String::new();
    BufReader::new(s).read_line(&mut line).is_ok() && line.trim() == ACK
}

/// The id the app's notifications are shown under: the macOS bundle id, and on Windows the
/// AppUserModelID registered by `reg_app_id_args`.
const APP_ID: &str = "kr.bainble.lkvm";

/// `reg` arguments that register `APP_ID` with the name "Local KVM" for toast notifications.
/// Without a registered id Windows may drop the toast; this works for the installed app and
/// for the portable exe alike (no shortcut needed).
#[cfg_attr(not(windows), allow(dead_code))]
fn reg_app_id_args() -> Vec<String> {
    let key = format!(r"HKCU\Software\Classes\AppUserModelId\{APP_ID}");
    ["add", key.as_str(), "/v", "DisplayName", "/t", "REG_SZ", "/d", "Local KVM", "/f"].map(String::from).to_vec()
}

/// Shows an OS notification (a banner in the notification center / a toast). It runs on
/// its own thread and only logs when it fails (for example a dev build outside an app
/// bundle on macOS, or notifications turned off by the user).
pub fn notify(title: &str, body: &str) {
    let (title, body) = (title.to_string(), body.to_string());
    let spawned = std::thread::Builder::new().name("notify".into()).spawn(move || show_notification(&title, &body));
    if let Err(e) = spawned {
        log::warn!("cannot show a notification: {e}");
    }
}

fn show_notification(title: &str, body: &str) {
    static SETUP: std::sync::Once = std::sync::Once::new();
    SETUP.call_once(|| {
        #[cfg(target_os = "macos")]
        if let Err(e) = notify_rust::set_application(APP_ID) {
            log::warn!("notifications will not carry the app's name: {e}");
        }
        #[cfg(windows)]
        if !reg(&reg_app_id_args()).is_ok_and(|s| s.success()) {
            log::warn!("cannot register the notification id");
        }
    });
    let mut n = notify_rust::Notification::new();
    n.summary(title).body(body);
    #[cfg(windows)]
    n.app_id(APP_ID);
    if let Err(e) = n.show() {
        log::warn!("cannot show a notification: {e}");
    }
}

/// The one argument that makes Explorer select `path`: Explorer wants `/select,"<path>"`
/// (the quotes around the path only), which Rust's own argument quoting does not produce.
#[cfg(any(windows, test))]
fn explorer_select_arg(path: &Path) -> String {
    format!("/select,\"{}\"", path.display())
}

/// Shows `path` in Finder / Explorer (selected, in its folder).
pub fn reveal_in_file_manager(path: &Path) {
    #[cfg(target_os = "macos")]
    {
        if let Err(e) = std::process::Command::new("open").arg("-R").arg(path).spawn() {
            log::warn!("cannot show {}: {e}", path.display());
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // `raw_arg`: the argument is passed exactly as built; no shell is involved.
        let mut cmd = std::process::Command::new("explorer.exe");
        cmd.raw_arg(explorer_select_arg(path));
        if let Err(e) = cmd.spawn() {
            log::warn!("cannot show {}: {e}", path.display());
        }
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        log::warn!("cannot show {}: not supported on this OS", path.display());
    }
}

/// Opens `url` in the default browser (macOS `open`, Windows ShellExecuteW "open").
pub fn open_url(url: &str) {
    #[cfg(target_os = "macos")]
    {
        if let Err(e) = std::process::Command::new("open").arg(url).spawn() {
            log::warn!("cannot open {url}: {e}");
        }
    }
    #[cfg(windows)]
    {
        use windows::core::{w, PCWSTR};
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        let wide: Vec<u16> = url.encode_utf16().chain(Some(0)).collect();
        let h = unsafe {
            ShellExecuteW(None, w!("open"), PCWSTR(wide.as_ptr()), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL)
        };
        // Per the ShellExecute contract, values > 32 mean success.
        if (h.0 as isize) <= 32 {
            log::warn!("cannot open {url} (code {})", h.0 as isize);
        }
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        log::warn!("cannot open {url}: not supported on this OS");
    }
}

pub fn copy_to_clipboard(text: &str) {
    if let Ok(mut cb) = arboard::Clipboard::new() {
        let _ = cb.set_text(text.to_string());
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn app_id_registration_args() {
        assert_eq!(
            super::reg_app_id_args(),
            [
                "add",
                r"HKCU\Software\Classes\AppUserModelId\kr.bainble.lkvm",
                "/v",
                "DisplayName",
                "/t",
                "REG_SZ",
                "/d",
                "Local KVM",
                "/f"
            ]
        );
    }

    #[test]
    fn explorer_select_argument_quotes_the_path_itself() {
        use super::explorer_select_arg;
        use std::path::Path;
        assert_eq!(
            explorer_select_arg(Path::new(r"C:\Users\a\Downloads\report (1).pdf")),
            r#"/select,"C:\Users\a\Downloads\report (1).pdf""#
        );
        assert_eq!(explorer_select_arg(Path::new(r"C:\a,b\c.txt")), r#"/select,"C:\a,b\c.txt""#);
    }

    use super::*;
    use std::path::Path;
    use std::time::Duration;

    #[test]
    fn plist_escapes_and_runs_at_load() {
        let p = launch_agent_plist(Path::new("/Applications/Local KVM & Co.app/Contents/MacOS/local-kvm"));
        assert!(p.contains("<string>kr.bainble.lkvm</string>"));
        assert!(p.contains("<key>RunAtLoad</key><true/>"));
        assert!(p.contains("Local KVM &amp; Co.app"));
    }

    #[test]
    fn reg_args() {
        const KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
        assert_eq!(
            reg_run_args(Path::new(r"C:\Apps\local-kvm.exe"), true),
            vec!["add", KEY, "/v", "LocalKVM", "/t", "REG_SZ", "/d", r#""C:\Apps\local-kvm.exe""#, "/f"]
        );
        assert_eq!(
            reg_run_args(Path::new(r"C:\Apps\local-kvm.exe"), false),
            vec!["delete", KEY, "/v", "LocalKVM", "/f"]
        );
    }

    #[test]
    fn firewall_cmdline_shape() {
        assert_eq!(
            firewall_cmdline(Path::new(r"C:\My Apps\local-kvm.exe")),
            r#"netsh advfirewall firewall delete rule name="Local KVM" & netsh advfirewall firewall add rule name="Local KVM" dir=in action=allow program="C:\My Apps\local-kvm.exe" enable=yes profile=private"#
        );
    }

    fn lock_path(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("lkvm-instance-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("gui.lock")
    }

    /// I-7: the listener stays bound throughout (no free-then-rebind race on the port).
    #[test]
    fn second_instance_signals_first() {
        let path = lock_path("signal");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let _lock = lock_file(&path).unwrap().expect("first lock");
        let rx = primary(listener);
        assert!(matches!(single_instance(&path, port), Instance::Secondary));
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)), Ok(()));
        assert!(signal(port), "the primary acknowledges");
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)), Ok(()));
    }

    /// I-5: another program listening on the signalling port must not stop the app, and
    /// is not mistaken for our instance.
    #[test]
    fn foreign_listener_does_not_block_startup() {
        let path = lock_path("foreign");
        let foreign = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = foreign.local_addr().unwrap().port();
        let first = single_instance(&path, port);
        assert!(matches!(first, Instance::Primary { .. }), "a foreign listener made us secondary");
        let t = std::time::Instant::now();
        assert!(!signal(port), "no ack from a foreign program");
        assert!(t.elapsed() < Duration::from_secs(2));
        // The lock, not the port, decides: a second launch is still secondary.
        assert!(matches!(single_instance(&path, port), Instance::Secondary));
        drop(first);
        // Another test forking a child can hold a duplicate of the descriptor for an
        // instant (until the child's exec closes it), so allow a moment.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let freed = loop {
            if lock_file(&path).unwrap().is_some() {
                break true;
            }
            if std::time::Instant::now() >= deadline {
                break false;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(freed, "lock released");
    }

    /// A probe that fails or prints no status is unknown, not "no permissions".
    #[test]
    fn probe_output_parsing() {
        assert_eq!(parse_probe(None), None);
        assert_eq!(parse_probe(Some("")), None);
        assert_eq!(parse_probe(Some("garbage\n")), None);
        assert_eq!(
            parse_probe(Some("log line\n{\"accessibility\":true,\"input_monitoring\":false}\n")),
            Some(PermissionStatus { accessibility: true, input_monitoring: false })
        );
    }

    /// I-6: a permission probe that hangs is killed and counts as failed.
    #[cfg(unix)]
    #[test]
    fn bounded_command_is_killed_on_timeout() {
        let t = std::time::Instant::now();
        let mut cmd = std::process::Command::new("sleep");
        cmd.arg("5");
        assert_eq!(run_bounded(cmd, Duration::from_millis(300)), None);
        assert!(t.elapsed() < Duration::from_secs(2), "took {:?}", t.elapsed());
        let mut cmd = std::process::Command::new("echo");
        cmd.arg("hi");
        assert_eq!(run_bounded(cmd, Duration::from_secs(3)).as_deref(), Some("hi\n"));
    }
}

//! OS helpers for the GUI: permissions probe, autostart, firewall, single instance.

use crate::platform::PermissionStatus;
use anyhow::Result;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::mpsc::{channel, Receiver};

pub const INSTANCE_PORT: u16 = 24801;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))] // used on macOS and in tests
const LABEL: &str = "kr.bainble.lkvm";
#[cfg_attr(not(windows), allow(dead_code))] // used on Windows and in tests
const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Runs `<exe> --check-permissions` in a fresh process (macOS only reports
/// Input Monitoring grants to new processes). Failure: all false on macOS, all true elsewhere.
pub fn probe_permissions() -> PermissionStatus {
    let fallback = !cfg!(target_os = "macos");
    let fail = PermissionStatus { accessibility: fallback, input_monitoring: fallback };
    let Ok(exe) = std::env::current_exe() else { return fail };
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("--check-permissions");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let Ok(out) = cmd.output() else { return fail };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .rev()
        .find_map(|l| serde_json::from_str::<PermissionStatus>(l.trim()).ok())
        .unwrap_or(fail)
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
        vec!["add".into(), RUN_KEY.into(), "/v".into(), "LocalKVM".into(), "/t".into(), "REG_SZ".into(), "/d".into(), format!("\"{}\"", exe.display())]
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

/// Windows: re-adds the inbound firewall rule elevated (UAC prompt).
pub fn fix_firewall() -> Result<()> {
    #[cfg(windows)]
    {
        use windows::core::{w, PCWSTR};
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
        let exe = std::env::current_exe()?;
        let params: Vec<u16> = format!("/c {}", firewall_cmdline(&exe)).encode_utf16().chain(Some(0)).collect();
        let h = unsafe {
            ShellExecuteW(None, w!("runas"), w!("cmd.exe"), PCWSTR(params.as_ptr()), PCWSTR::null(), SW_HIDE)
        };
        // Per the ShellExecute contract, values > 32 mean success.
        if (h.0 as isize) <= 32 {
            anyhow::bail!("firewall elevation was cancelled or failed (code {})", h.0 as isize);
        }
    }
    Ok(())
}

pub enum Instance {
    Primary(Receiver<()>),
    Secondary,
}

/// Binds 127.0.0.1:port. Primary: a thread sends () for every "show" line received.
/// Port already taken: asks the running instance to show itself and returns Secondary.
pub fn single_instance(port: u16) -> Instance {
    match TcpListener::bind(("127.0.0.1", port)) {
        Ok(listener) => {
            let (tx, rx) = channel();
            std::thread::spawn(move || {
                for conn in listener.incoming().flatten() {
                    let tx = tx.clone();
                    std::thread::spawn(move || {
                        for line in BufReader::new(conn).lines().map_while(|l| l.ok()) {
                            if line.trim() == "show" && tx.send(()).is_err() {
                                return;
                            }
                        }
                    });
                }
            });
            Instance::Primary(rx)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
            if let Ok(mut s) = TcpStream::connect(("127.0.0.1", port)) {
                let _ = s.write_all(b"show\n");
            }
            Instance::Secondary
        }
        Err(e) => {
            log::warn!("single-instance bind failed: {e}; continuing without it");
            let (tx, rx) = channel();
            std::mem::forget(tx); // keep the receiver open but silent
            Instance::Primary(rx)
        }
    }
}

pub fn copy_to_clipboard(text: &str) {
    if let Ok(mut cb) = arboard::Clipboard::new() {
        let _ = cb.set_text(text.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::time::Duration;

    #[test]
    fn plist_escapes_and_runs_at_load() {
        let p = launch_agent_plist(Path::new(
            "/Applications/Local KVM & Co.app/Contents/MacOS/local-kvm",
        ));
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

    #[test]
    fn second_instance_signals_first() {
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let Instance::Primary(rx) = single_instance(port) else { panic!("expected primary") };
        assert!(matches!(single_instance(port), Instance::Secondary));
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)), Ok(()));
    }
}

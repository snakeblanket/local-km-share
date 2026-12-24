//! The pure part of the service mode: who gets an engine, what it is started with, and the
//! names both sides use. `win::service` and the `--engine` and `--helper` modes act on it.

use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::path::PathBuf;

pub const SERVICE_NAME: &str = "LocalKVM";
/// Where the GUI asks the service for an engine: one JSON line each way (`"start"`, then a
/// `Reply`). The engine lives while the connection stays open.
pub const CONTROL_PIPE: &str = r"\\.\pipe\LocalKVM.control";
/// The two refusals that pass by themselves: the GUI asks again instead of doing without the
/// service.
pub const NOT_CONSOLE: &str = "not the console session";
pub const ALREADY_RUNNING: &str = "an engine is already running";
/// What `WTSGetActiveConsoleSessionId` gives while no session has the console.
pub const NO_SESSION: u32 = u32::MAX;

/// The engine's GUI pipe: events one way, commands the other.
pub fn engine_pipe(session: u32) -> String {
    format!(r"\\.\pipe\LocalKVM.engine.{session}")
}

/// The engine's helper pipe (`helper` frames).
pub fn helper_pipe(session: u32) -> String {
    format!(r"\\.\pipe\LocalKVM.helper.{session}")
}

/// The event with which the service tells its engine, process `pid`, to stop.
pub fn stop_event(pid: u32) -> String {
    format!(r"Global\LocalKVM.engine.{pid}.stop")
}

/// The event with which engine `pid` asks the service for the Ctrl+Alt+Del screen.
pub fn sas_event(pid: u32) -> String {
    format!(r"Global\LocalKVM.engine.{pid}.sas")
}

/// Whether the Windows path `path` lies inside `folder` (here: only administrators write
/// under Program Files). Text only, so anything with `..` does not.
pub fn in_folder(path: &str, folder: &str) -> bool {
    let folder = folder.trim_end_matches('\\').to_lowercase();
    !folder.is_empty()
        && !path.split('\\').any(|part| part == "..")
        && path.to_lowercase().strip_prefix(&folder).is_some_and(|rest| rest.starts_with('\\'))
}

/// The executable in a service's command line (`"<exe>" --service`).
pub fn command_exe(command: &str) -> &str {
    match command.strip_prefix('"') {
        Some(quoted) => quoted.split('"').next().unwrap_or_default(),
        None => command.split(" --").next().unwrap_or_default().trim_end(),
    }
}

/// Whether the service whose executable is `registered` serves the copy at `exe` (Windows
/// paths: case does not matter). The pipes accept only the same executable.
pub fn service_runs(registered: &str, exe: &str) -> bool {
    registered.to_lowercase() == exe.to_lowercase()
}

/// What the service does with a request to start an engine.
#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    Start,
    /// End the running engine, then start one.
    Replace,
    Refuse,
}

/// `running` is the session of the engine there is, `requester` that of the asking process.
/// Only the console session gets an engine, and there is never a second one.
pub fn decide(running: Option<u32>, requester: u32, console: u32) -> Decision {
    match running {
        _ if requester != console => Decision::Refuse,
        None => Decision::Start,
        Some(session) if session == requester => Decision::Refuse,
        Some(_) => Decision::Replace,
    }
}

/// Whether the engine of session `engine` is to end: the console went to another session, or
/// `gone` (a session just logged off or disconnected from the console) is its own.
pub fn must_end(engine: u32, console: u32, gone: Option<u32>) -> bool {
    gone == Some(engine) || (console != NO_SESSION && console != engine)
}

/// The command line the service starts the engine with. Windows paths cannot contain `"`.
pub fn engine_cmdline(exe: &str, session: u32, config: &str) -> String {
    format!(r#""{exe}" --engine --session {session} --config "{config}""#)
}

/// The process modes besides the GUI and its own child engine.
#[derive(Debug, PartialEq, Eq)]
pub enum Mode {
    Service,
    Engine { session: u32, config: PathBuf },
    Helper { session: u32 },
}

/// The mode `args` (without the program name) ask for, if it is one of these.
pub fn parse_mode(args: &[OsString]) -> Option<Mode> {
    let session = |value: &OsString| value.to_str()?.parse().ok();
    match args {
        [mode] if mode == "--service" => Some(Mode::Service),
        [mode, s, n, c, path] if mode == "--engine" && s == "--session" && c == "--config" => {
            Some(Mode::Engine { session: session(n)?, config: path.into() })
        }
        [mode, s, n] if mode == "--helper" && s == "--session" => Some(Mode::Helper { session: session(n)? }),
        _ => None,
    }
}

/// Whether `line` from a control client is the one request there is.
pub fn is_start_request(line: &[u8]) -> bool {
    serde_json::from_slice::<String>(line).is_ok_and(|request| request == "start")
}

/// The service's answer to it.
#[derive(Serialize, Deserialize, Debug)]
pub struct Reply {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

pub fn reply_line(result: Result<(), &str>) -> String {
    let reply = Reply { ok: result.is_ok(), error: result.err().map(str::to_owned) };
    // A struct of a bool and a string cannot fail to serialize.
    let mut line = serde_json::to_string(&reply).unwrap_or_default();
    line.push('\n');
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    #[test]
    fn each_engine_has_its_own_secure_attention_event() {
        assert_eq!(sas_event(7), r"Global\LocalKVM.engine.7.sas");
    }

    #[test]
    fn one_engine_for_the_console_session_only() {
        assert_eq!(decide(None, 1, 1), Decision::Start);
        assert_eq!(decide(None, 2, 1), Decision::Refuse);
        assert_eq!(decide(Some(1), 1, 1), Decision::Refuse);
        assert_eq!(decide(Some(1), 2, 2), Decision::Replace);
    }

    #[test]
    fn cmdline_quotes_spaces_and_korean() {
        assert_eq!(
            engine_cmdline(
                r"C:\Program Files\Local KVM\local-kvm.exe",
                2,
                r"C:\Users\홍 길동\AppData\Roaming\local-kvm\config.toml"
            ),
            r#""C:\Program Files\Local KVM\local-kvm.exe" --engine --session 2 --config "C:\Users\홍 길동\AppData\Roaming\local-kvm\config.toml""#
        );
    }

    #[test]
    fn an_engine_ends_with_its_session() {
        assert!(!must_end(1, 1, None));
        assert!(!must_end(1, 1, Some(2)));
        assert!(must_end(1, 1, Some(1)), "logged off or disconnected");
        assert!(must_end(1, 2, None), "another session has the console");
        // Between two console sessions there is none: the notifications settle it.
        assert!(!must_end(1, NO_SESSION, None));
    }

    #[test]
    fn only_the_exact_mode_arguments_are_a_mode() {
        let parse = |args: &[&str]| parse_mode(&args.iter().map(OsString::from).collect::<Vec<_>>());
        assert_eq!(parse(&["--service"]), Some(Mode::Service));
        let engine = Mode::Engine { session: 2, config: r"C:\Users\홍 길동\config.toml".into() };
        assert_eq!(parse(&["--engine", "--session", "2", "--config", r"C:\Users\홍 길동\config.toml"]), Some(engine));
        assert_eq!(parse(&["--helper", "--session", "3"]), Some(Mode::Helper { session: 3 }));
        for other in [
            &[][..],
            &["--supervised"],
            &["--service", "x"],
            &["--engine", "--session", "2"],
            &["--engine", "--session", "x", "--config", "c"],
            &["--helper", "--session", "-1"],
            &["--config", "c", "--supervised"],
        ] {
            assert_eq!(parse(other), None, "{other:?}");
        }
    }

    #[test]
    fn control_protocol_lines() {
        assert!(is_start_request(b"\"start\"\n"));
        assert!(is_start_request(b"\"start\"\r\n"));
        for bad in [&b"start\n"[..], b"\"stop\"\n", b"{\"start\":1}\n", b"\xff\n", b"\n"] {
            assert!(!is_start_request(bad), "{bad:?}");
        }
        assert_eq!(reply_line(Ok(())), "{\"ok\":true}\n");
        assert_eq!(reply_line(Err("no \"user\"")), "{\"ok\":false,\"error\":\"no \\\"user\\\"\"}\n");
    }

    #[test]
    fn a_log_goes_only_under_program_files() {
        let pf = r"C:\Program Files";
        assert!(in_folder(r"C:\Program Files\Local KVM\local-kvm.exe", pf));
        assert!(in_folder(r"c:\program files\Local KVM\local-kvm.exe", r"C:\Program Files\"));
        for other in [
            r"C:\Users\a\Downloads\local-kvm.exe",
            r"C:\Program Files (x86)\x\local-kvm.exe",
            r"C:\Program Files\..\Users\a\local-kvm.exe",
        ] {
            assert!(!in_folder(other, pf), "{other}");
        }
        assert!(!in_folder(r"C:\x.exe", ""));
    }

    #[test]
    fn a_service_serves_only_its_own_executable() {
        let installed = r"C:\Program Files\Local KVM\local-kvm.exe";
        assert_eq!(command_exe(&format!(r#""{installed}" --service"#)), installed);
        assert_eq!(command_exe(r"C:\kvm\local-kvm.exe --service"), r"C:\kvm\local-kvm.exe");
        assert_eq!(command_exe(""), "");
        assert!(service_runs(installed, &installed.to_uppercase()));
        assert!(!service_runs(installed, r"C:\Users\a\Downloads\local-kvm.exe"), "a portable copy");
    }

    #[test]
    fn pipe_names() {
        assert_eq!(CONTROL_PIPE, r"\\.\pipe\LocalKVM.control");
        assert_eq!(engine_pipe(3), r"\\.\pipe\LocalKVM.engine.3");
        assert_eq!(helper_pipe(3), r"\\.\pipe\LocalKVM.helper.3");
        assert_eq!(stop_event(42), r"Global\LocalKVM.engine.42.stop");
    }
}

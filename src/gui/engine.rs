//! The engine child process: this same binary run as `--config <file> --supervised`.
//! Its stdout carries JSON events, its stderr log lines, and its stdin our commands.

use crate::ipc::{Command, Event};
use anyhow::{Context as _, Result};
use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ExitStatus, Stdio};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

/// One line from the engine.
#[derive(Debug)]
pub enum Incoming {
    Event(Event),
    Line(String),
}

/// A line that parses as an `Event` is one; anything else is a log line.
pub fn parse_line(line: &str) -> Incoming {
    match serde_json::from_str::<Event>(line) {
        Ok(ev) => Incoming::Event(ev),
        Err(_) => Incoming::Line(line.to_string()),
    }
}

pub struct EngineProcess {
    child: Child,
    stdin: Option<ChildStdin>,
}

/// Forwards each line of `r` (lossy UTF-8, trailing newline removed) until EOF. `events`
/// parses JSON events; otherwise every line is a log line. Calls `wake` after each line.
fn pump(r: impl Read + Send + 'static, events: bool, tx: Sender<Incoming>, wake: Arc<dyn Fn() + Send + Sync>) {
    let _ = thread::Builder::new().name("engine-pipe".into()).spawn(move || {
        let mut r = BufReader::new(r);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match r.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let line = String::from_utf8_lossy(&buf);
            let line = line.trim_end_matches(['\r', '\n']);
            if line.is_empty() {
                continue;
            }
            let msg = if events { parse_line(line) } else { Incoming::Line(line.to_string()) };
            if tx.send(msg).is_err() {
                break;
            }
            wake();
        }
    });
}

impl EngineProcess {
    /// Starts the engine with `config`. Its lines arrive on `tx`; `wake` runs after each
    /// one (e.g. to repaint the GUI).
    pub fn spawn(config: &Path, tx: Sender<Incoming>, wake: impl Fn() + Send + Sync + 'static) -> Result<EngineProcess> {
        let exe = std::env::current_exe().context("locating own executable")?;
        let mut cmd = std::process::Command::new(exe);
        cmd.arg("--config").arg(config).arg("--supervised");
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let mut child = cmd.spawn().context("starting engine")?;
        let stdin = child.stdin.take();
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(wake);
        if let Some(out) = child.stdout.take() {
            pump(out, true, tx.clone(), wake.clone());
        }
        if let Some(err) = child.stderr.take() {
            pump(err, false, tx, wake);
        }
        Ok(EngineProcess { child, stdin })
    }

    /// Writes one command line.
    pub fn send(&mut self, c: &Command) -> io::Result<()> {
        let stdin = self.stdin.as_mut().ok_or_else(|| io::Error::from(io::ErrorKind::BrokenPipe))?;
        let mut line = serde_json::to_string(c).map_err(io::Error::other)?;
        line.push('\n');
        stdin.write_all(line.as_bytes())?;
        stdin.flush()
    }

    /// The exit status once the engine has exited.
    pub fn exited(&mut self) -> Option<ExitStatus> {
        self.child.try_wait().ok().flatten()
    }

    /// Closing stdin tells the engine to release keys/buttons and exit; kill it if it has
    /// not within 1.5 s.
    pub fn stop(mut self) {
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_millis(1500);
        while Instant::now() < deadline {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            thread::sleep(Duration::from_millis(30));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// How often an engine that exits unexpectedly is restarted.
#[derive(Default, Debug)]
pub struct RestartPolicy {
    exits: VecDeque<Instant>,
}

impl RestartPolicy {
    const MAX: usize = 3;
    const WINDOW: Duration = Duration::from_secs(60);

    /// Records an exit at `now`; true if the engine should be restarted (at most 3 exits
    /// within 60 s).
    pub fn on_exit(&mut self, now: Instant) -> bool {
        while self.exits.front().is_some_and(|&t| now.saturating_duration_since(t) >= Self::WINDOW) {
            self.exits.pop_front();
        }
        if self.exits.len() >= Self::MAX {
            return false;
        }
        self.exits.push_back(now);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::Event;
    use std::time::{Duration, Instant};

    #[test]
    fn parse_line_variants() {
        assert!(matches!(parse_line(r#"{"type":"Unpaired"}"#), Incoming::Event(Event::Unpaired)));
        assert!(matches!(parse_line("INFO conn: hello"), Incoming::Line(l) if l == "INFO conn: hello"));
        assert!(matches!(parse_line(r#"{"type":"Nope"}"#), Incoming::Line(_)));
    }

    #[test]
    fn restart_policy() {
        let t0 = Instant::now();
        let s = |n| t0 + Duration::from_secs(n);
        let mut p = RestartPolicy::default();
        assert!(p.on_exit(s(0)));
        assert!(p.on_exit(s(10)));
        assert!(p.on_exit(s(20)));
        assert!(!p.on_exit(s(30)));
        assert!(p.on_exit(s(90)));
    }
}

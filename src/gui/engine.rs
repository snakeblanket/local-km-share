//! The engine as the GUI sees it. Either a child process (this same binary run as
//! `--config <file> --supervised`): its stdout carries JSON events, its stderr log lines and
//! its stdin our commands. Or, on Windows in service mode, the engine the service starts as
//! SYSTEM, reached over named pipes, with a `--helper` child for the clipboard and files.

use crate::ipc::{Command, Event};
use crate::svcpolicy::{Reply, ALREADY_RUNNING, NOT_CONSOLE};
use anyhow::{Context as _, Result};
use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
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

/// A line tagged with the generation of the engine process it came from.
pub type Tagged = (u64, Incoming);

/// Whether a line from engine generation `gen` still counts while `live` is the running
/// engine's generation (`None`: none runs). Events from an older (or stopped) engine are
/// dropped, so they cannot change the state of a newer one; log lines are always kept.
pub fn is_current(live: Option<u64>, gen: u64, msg: &Incoming) -> bool {
    matches!(msg, Incoming::Line(_)) || live == Some(gen)
}

/// What an engine told to stop, and then its helper, get before they are killed.
const STOP_GRACE: Duration = Duration::from_millis(1500);

type Wake = Arc<dyn Fn() + Send + Sync>;
/// Starts the helper of the engine in a session.
type HelperSpawn = Box<dyn FnMut(u32) -> io::Result<Child>>;

/// The connection to an engine the service started.
#[cfg_attr(not(windows), allow(dead_code))] // only Windows connects to the service
pub struct Link {
    /// The engine pipe: events and log lines.
    r: Box<dyn Read + Send>,
    /// The engine pipe: commands.
    w: Box<dyn Write + Send>,
    /// The control connection; the engine lives while it is open.
    control: Box<dyn Send>,
    session: u32,
}

/// Why the service gave no engine.
#[derive(Debug)]
#[cfg_attr(not(windows), allow(dead_code))]
pub enum NoEngine {
    /// It will by itself later: ask again.
    Refused(String),
    /// It cannot be used.
    Broken(String),
}

/// What asking the service came to.
enum Opened {
    Service(Link),
    /// Do without the service, for this reason.
    User(String),
    Wait(String),
}

/// Whether to run through the service: only on Windows, when wanted and `connect` succeeds;
/// else why not, if it was tried.
fn choose_mode(windows: bool, wanted: bool, connect: impl FnOnce() -> Result<(), String>) -> (bool, Option<String>) {
    if !(windows && wanted) {
        return (false, None);
    }
    match connect() {
        Ok(()) => (true, None),
        Err(why) => (false, Some(why)),
    }
}

/// Asks the service for an engine. A session that is not at the console never does without
/// the service: a user's engine there would be of no use, and a second one.
fn open_service(connect: impl FnOnce() -> Result<Link, NoEngine>, console: impl FnOnce() -> bool) -> Opened {
    let (mut link, mut refused) = (None, None);
    let (_, broken) = choose_mode(true, true, || match connect() {
        Ok(l) => {
            link = Some(l);
            Ok(())
        }
        // The service is there, so this is still its mode.
        Err(NoEngine::Refused(why)) => {
            refused = Some(why);
            Ok(())
        }
        Err(NoEngine::Broken(why)) => Err(why),
    });
    match (link, refused, broken) {
        (Some(link), ..) => Opened::Service(link),
        (_, Some(why), _) => Opened::Wait(why),
        (.., Some(why)) if console() => Opened::User(why),
        (.., why) => Opened::Wait(why.unwrap_or_default()),
    }
}

/// The service's reply to the start request.
#[cfg_attr(not(windows), allow(dead_code))]
fn read_reply(line: &[u8]) -> Result<(), NoEngine> {
    let reply: Reply = serde_json::from_slice(line)
        .map_err(|e| NoEngine::Broken(format!("unreadable reply from the service: {e}")))?;
    if reply.ok {
        return Ok(());
    }
    let why = reply.error.unwrap_or_default();
    Err(match why.as_str() {
        NOT_CONSOLE | ALREADY_RUNNING => NoEngine::Refused(why),
        _ => NoEngine::Broken(format!("the service did not start the engine: {why}")),
    })
}

/// Whether this session is the one at the screen (always, outside Windows).
pub fn in_console_session() -> bool {
    #[cfg(windows)]
    {
        use crate::win::service::{console_session, own_session};
        own_session().map_or(true, |own| own == console_session())
    }
    #[cfg(not(windows))]
    true
}

/// The Windows side of asking the service.
#[cfg(windows)]
mod service_link {
    use super::{read_reply, Link, NoEngine};
    use crate::svcpolicy::{engine_pipe, CONTROL_PIPE};
    use crate::win::pipe::{self, Duplex};
    use std::fs::File;
    use std::io::Write;
    use std::thread;
    use std::time::{Duration, Instant};

    const CONTROL_WAIT: Duration = Duration::from_secs(3);
    /// The service holds a request while an earlier engine is still ending.
    const REPLY_WAIT: Duration = Duration::from_secs(15);
    /// Less than the 10 s the engine waits for us.
    const ENGINE_WAIT: Duration = Duration::from_secs(8);
    /// How long a given-up engine gets to be gone, so that its port is free.
    const GONE_WAIT: Duration = Duration::from_secs(8);

    pub fn connect() -> Result<Link, NoEngine> {
        let broken = |what: &str, e: &dyn std::fmt::Display| NoEngine::Broken(format!("{what}: {e}"));
        let session = crate::win::service::own_session().map_err(|e| broken("no session id", &e))?;
        let Duplex { mut r, mut w } =
            pipe::connect(CONTROL_PIPE, CONTROL_WAIT).map_err(|e| broken("cannot reach the service", &e))?;
        w.write_all(b"\"start\"\n").map_err(|e| broken("cannot ask the service", &e))?;
        let line = read_line(&mut r, REPLY_WAIT).map_err(|e| broken("no reply from the service", &e))?;
        read_reply(&line)?;
        match pipe::connect(&engine_pipe(session), ENGINE_WAIT) {
            Ok(engine) => Ok(Link { r: Box::new(engine.r), w: Box::new(engine.w), control: Box::new((r, w)), session }),
            Err(e) => {
                // Closing our half makes the service end the engine; it closes its own then.
                drop(w);
                let deadline = Instant::now() + GONE_WAIT;
                while pipe::read_ready(&mut r, &mut [0; 64]).is_ok() && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(50));
                }
                Err(broken("cannot reach the engine", &e))
            }
        }
    }

    /// One line, without ever blocking on a service that says nothing.
    fn read_line(r: &mut File, wait: Duration) -> std::io::Result<Vec<u8>> {
        let deadline = Instant::now() + wait;
        let (mut line, mut buf) = (Vec::new(), [0; 256]);
        while !line.contains(&b'\n') {
            let n = pipe::read_ready(r, &mut buf)?;
            line.extend_from_slice(&buf[..n]);
            if n == 0 {
                if Instant::now() >= deadline {
                    return Err(std::io::ErrorKind::TimedOut.into());
                }
                thread::sleep(Duration::from_millis(20));
            }
        }
        Ok(line)
    }
}

#[cfg(not(windows))]
mod service_link {
    pub fn connect() -> Result<super::Link, super::NoEngine> {
        Err(super::NoEngine::Broken("there is no service on this system".into()))
    }
}

/// This executable, run without a console window.
fn own_command() -> io::Result<std::process::Command> {
    #[allow(unused_mut)]
    let mut cmd = std::process::Command::new(std::env::current_exe()?);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    Ok(cmd)
}

fn spawn_helper(session: u32) -> io::Result<Child> {
    let mut cmd = own_command()?;
    cmd.args(["--helper", "--session", &session.to_string()]);
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn()
}

enum Backend {
    Child {
        child: Child,
        stdin: Option<ChildStdin>,
    },
    /// The service is being asked, on another thread.
    Starting(Receiver<Opened>, HelperSpawn),
    Service(Service),
    /// The start came to nothing.
    Over,
}

struct Service {
    w: Box<dyn Write + Send>,
    _control: Box<dyn Send>,
    /// The engine pipe has ended.
    ended: Arc<AtomicBool>,
    helper: Helper,
}

struct Helper {
    session: u32,
    spawn: HelperSpawn,
    child: Option<Child>,
    restarts: RestartPolicy,
}

impl Helper {
    fn start(&mut self, out: &Output) {
        match (self.spawn)(self.session) {
            Ok(mut child) => {
                if let Some(err) = child.stderr.take() {
                    out.pump(err, false, None);
                }
                self.child = Some(child);
            }
            Err(e) => out.line(format!("cannot start the clipboard and file helper: {e}")),
        }
    }

    /// Starts a helper that exited again, as often as `RestartPolicy` allows.
    fn tend(&mut self, out: &Output) {
        let Some(child) = &mut self.child else { return };
        let Ok(Some(status)) = child.try_wait() else { return };
        self.child = None;
        if self.restarts.on_exit(Instant::now()) {
            out.line(format!("the clipboard and file helper exited ({status}); starting it again"));
            self.start(out);
        } else {
            out.line(format!("the clipboard and file helper keeps exiting ({status}); sharing is off"));
        }
    }
}

/// No helper outlives its engine's handle.
impl Drop for Helper {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Where the lines of one engine generation go.
struct Output {
    generation: u64,
    tx: Sender<Tagged>,
    wake: Wake,
}

impl Output {
    fn pump(&self, r: impl Read + Send + 'static, events: bool, ended: Option<Arc<AtomicBool>>) {
        pump(r, events, self.generation, self.tx.clone(), self.wake.clone(), ended);
    }

    /// A log line of the GUI's own.
    fn line(&self, line: String) {
        let _ = self.tx.send((self.generation, Incoming::Line(line)));
        (self.wake)();
    }
}

/// How a start that was not done at once ended.
#[derive(Debug)]
pub enum Started {
    Ready,
    /// No engine for now: ask again later.
    Wait(String),
    Failed(String),
}

pub struct EngineProcess {
    backend: Backend,
    config: PathBuf,
    out: Output,
    fallback: Option<String>,
}

/// Forwards each line of `r` (lossy UTF-8, trailing newline removed), tagged with `gen`,
/// until EOF. `events` parses JSON events; otherwise every line is a log line. Calls
/// `wake` after each line.
fn pump(
    r: impl Read + Send + 'static,
    events: bool,
    gen: u64,
    tx: Sender<Tagged>,
    wake: Wake,
    ended: Option<Arc<AtomicBool>>,
) {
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
            if tx.send((gen, msg)).is_err() {
                break;
            }
            wake();
        }
        if let Some(ended) = ended {
            ended.store(true, Ordering::SeqCst);
            wake();
        }
    });
}

impl EngineProcess {
    /// Starts the engine with `config` as generation `generation`. Its lines arrive on
    /// `tx` tagged with it; `wake` runs after each one (e.g. to repaint the GUI). With
    /// `service` on Windows the service is asked in the background: see `poll_start`.
    pub fn spawn(
        config: &Path,
        generation: u64,
        tx: Sender<Tagged>,
        wake: impl Fn() + Send + Sync + 'static,
        service: bool,
    ) -> Result<EngineProcess> {
        let wake: Wake = Arc::new(wake);
        if cfg!(windows) && service {
            let open = || open_service(service_link::connect, in_console_session);
            return Self::starting(config, generation, tx, wake, open, Box::new(spawn_helper));
        }
        let out = Output { generation, tx, wake };
        let backend = Self::child(config, &out)?;
        Ok(EngineProcess { backend, config: config.into(), out, fallback: None })
    }

    fn starting(
        config: &Path,
        generation: u64,
        tx: Sender<Tagged>,
        wake: Wake,
        open: impl FnOnce() -> Opened + Send + 'static,
        helper: HelperSpawn,
    ) -> Result<EngineProcess> {
        let (opened_tx, opened_rx) = mpsc::channel();
        let done = wake.clone();
        thread::Builder::new()
            .name("engine-start".into())
            .spawn(move || {
                // Nobody waiting any more: the link drops here, and the engine ends with it.
                let _ = opened_tx.send(open());
                done();
            })
            .context("starting engine")?;
        let out = Output { generation, tx, wake };
        Ok(EngineProcess { backend: Backend::Starting(opened_rx, helper), config: config.into(), out, fallback: None })
    }

    fn child(config: &Path, out: &Output) -> Result<Backend> {
        let mut cmd = own_command().context("locating own executable")?;
        cmd.arg("--config").arg(config).arg("--supervised");
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = cmd.spawn().context("starting engine")?;
        let stdin = child.stdin.take();
        if let Some(stdout) = child.stdout.take() {
            out.pump(stdout, true, None);
        }
        if let Some(stderr) = child.stderr.take() {
            out.pump(stderr, false, None);
        }
        Ok(Backend::Child { child, stdin })
    }

    /// Whether the engine can be talked to.
    pub fn is_ready(&self) -> bool {
        matches!(self.backend, Backend::Child { .. } | Backend::Service(_))
    }

    /// Why service mode was not used, though it was wanted.
    pub fn fallback(&self) -> Option<&str> {
        self.fallback.as_deref()
    }

    /// Takes the outcome of a start that was not done at once: `Some` one time.
    pub fn poll_start(&mut self) -> Option<Started> {
        let Backend::Starting(rx, _) = &self.backend else { return None };
        let opened = match rx.try_recv() {
            Ok(opened) => Some(opened),
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => None,
        };
        let Backend::Starting(_, spawn) = std::mem::replace(&mut self.backend, Backend::Over) else { return None };
        Some(match opened {
            Some(Opened::Service(link)) => {
                let ended = Arc::new(AtomicBool::new(false));
                self.out.pump(link.r, true, Some(ended.clone()));
                let mut helper =
                    Helper { session: link.session, spawn, child: None, restarts: RestartPolicy::default() };
                helper.start(&self.out);
                self.backend = Backend::Service(Service { w: link.w, _control: link.control, ended, helper });
                Started::Ready
            }
            Some(Opened::User(why)) => match Self::child(&self.config, &self.out) {
                Ok(backend) => {
                    self.backend = backend;
                    self.fallback = Some(why);
                    Started::Ready
                }
                Err(e) => Started::Failed(format!("{e:#} (the service was not used: {why})")),
            },
            Some(Opened::Wait(why)) => Started::Wait(why),
            None => Started::Failed("starting the engine ended without a result".into()),
        })
    }

    /// The generation this process was started as.
    pub fn generation(&self) -> u64 {
        self.out.generation
    }

    /// Writes one command line.
    pub fn send(&mut self, c: &Command) -> io::Result<()> {
        let broken = || io::Error::from(io::ErrorKind::BrokenPipe);
        let w: &mut dyn Write = match &mut self.backend {
            Backend::Child { stdin, .. } => stdin.as_mut().ok_or_else(broken)?,
            Backend::Service(service) => &mut service.w,
            Backend::Starting(..) | Backend::Over => return Err(broken()),
        };
        let mut line = serde_json::to_string(c).map_err(io::Error::other)?;
        line.push('\n');
        w.write_all(line.as_bytes())?;
        w.flush()
    }

    /// Why the engine is gone, once it is. Also looks after the helper of a service engine.
    pub fn exited(&mut self) -> Option<String> {
        match &mut self.backend {
            Backend::Child { child, .. } => child.try_wait().ok().flatten().map(|s| format!("engine exited ({s})")),
            Backend::Service(service) if service.ended.load(Ordering::SeqCst) => {
                Some("the engine of the service closed the connection".into())
            }
            Backend::Service(service) => {
                service.helper.tend(&self.out);
                None
            }
            Backend::Starting(..) | Backend::Over => None,
        }
    }

    /// Closing stdin (or the pipes) tells the engine to release keys/buttons and exit; it, or
    /// the helper of a service engine, is killed if it has not within 1.5 s. A start still
    /// under way is abandoned.
    pub fn stop(self) {
        let deadline = Instant::now() + STOP_GRACE;
        let wait = |done: &mut dyn FnMut() -> bool| {
            while Instant::now() < deadline {
                if done() {
                    return true;
                }
                thread::sleep(Duration::from_millis(30));
            }
            false
        };
        match self.backend {
            Backend::Child { mut child, stdin } => {
                drop(stdin);
                if !wait(&mut || matches!(child.try_wait(), Ok(Some(_)))) {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
            Backend::Service(Service { w, _control, ended, mut helper }) => {
                drop((w, _control));
                // The engine gone means its port is free; the helper ends with its pipe.
                wait(&mut || {
                    let helper_gone = helper.child.as_mut().is_none_or(|c| matches!(c.try_wait(), Ok(Some(_))));
                    ended.load(Ordering::SeqCst) && helper_gone
                });
                // Dropping `helper` kills what is left.
            }
            Backend::Starting(..) | Backend::Over => {}
        }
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
    #[cfg(unix)]
    use std::sync::atomic::{AtomicUsize, Ordering};
    #[cfg(unix)]
    use std::sync::mpsc::Receiver;
    use std::time::{Duration, Instant};

    #[test]
    fn parse_line_variants() {
        assert!(matches!(parse_line(r#"{"type":"Unpaired"}"#), Incoming::Event(Event::Unpaired)));
        assert!(matches!(parse_line("INFO conn: hello"), Incoming::Line(l) if l == "INFO conn: hello"));
        assert!(matches!(parse_line(r#"{"type":"Nope"}"#), Incoming::Line(_)));
    }

    /// M-1: lines carry their engine's generation, and events from an older engine (or
    /// one already stopped) are dropped while its log lines are kept.
    #[test]
    fn stale_engine_events_are_dropped() {
        let (tx, rx) = std::sync::mpsc::channel();
        let out = "{\"type\":\"Unpaired\"}\nhello\n";
        pump(std::io::Cursor::new(out), true, 7, tx, Arc::new(|| {}), None);
        let got: Vec<Tagged> = rx.iter().collect(); // the pump drops `tx` at EOF
        assert_eq!(got.len(), 2);
        assert!(got.iter().all(|(g, _)| *g == 7));
        let (old_ev, old_line) = (&got[0].1, &got[1].1);
        assert!(matches!(old_ev, Incoming::Event(Event::Unpaired)));
        assert!(is_current(Some(7), 7, old_ev));
        assert!(!is_current(Some(8), 7, old_ev), "an event from before the restart");
        assert!(!is_current(None, 7, old_ev), "an event after the engine was marked down");
        assert!(is_current(Some(8), 7, old_line), "log lines are kept");
    }

    #[test]
    fn service_mode_falls_back_with_a_reason() {
        assert_eq!(choose_mode(true, true, || Ok(())), (true, None));
        assert_eq!(choose_mode(true, true, || Err("not installed".into())), (false, Some("not installed".into())));
        assert_eq!(choose_mode(true, false, || panic!()), (false, None));
        assert_eq!(choose_mode(false, true, || panic!()), (false, None));
    }

    fn link() -> (Link, std::io::PipeWriter, std::io::PipeReader) {
        let (r, events) = std::io::pipe().unwrap();
        let (commands, w) = std::io::pipe().unwrap();
        (Link { r: Box::new(r), w: Box::new(w), control: Box::new(()), session: 3 }, events, commands)
    }

    #[test]
    fn a_refused_or_displaced_start_waits_and_never_falls_back() {
        let refused = || Err(NoEngine::Refused("not the console session".into()));
        assert!(matches!(open_service(refused, || true), Opened::Wait(e) if e == "not the console session"));
        let broken = || Err(NoEngine::Broken("gone".into()));
        assert!(matches!(open_service(broken, || false), Opened::Wait(e) if e == "gone"));
        assert!(matches!(open_service(broken, || true), Opened::User(e) if e == "gone"));
        assert!(matches!(open_service(|| Ok(link().0), || true), Opened::Service(_)));
    }

    #[test]
    fn only_passing_refusals_are_waited_out() {
        use crate::svcpolicy::{reply_line, ALREADY_RUNNING, NOT_CONSOLE};
        assert!(read_reply(reply_line(Ok(())).as_bytes()).is_ok());
        for passing in [NOT_CONSOLE, ALREADY_RUNNING] {
            let got = read_reply(reply_line(Err(passing)).as_bytes());
            assert!(matches!(got, Err(NoEngine::Refused(e)) if e == passing));
        }
        let got = read_reply(reply_line(Err("no winlogon.exe")).as_bytes());
        assert!(matches!(got, Err(NoEngine::Broken(e)) if e.contains("no winlogon.exe")));
        assert!(matches!(read_reply(b"junk\n"), Err(NoEngine::Broken(_))));
    }

    #[cfg(unix)]
    fn wait_for<T>(mut f: impl FnMut() -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(v) = f() {
                return v;
            }
            assert!(Instant::now() < deadline, "timed out");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// An engine of the service over in-memory pipes, its helper a `command` (run by `sh`).
    #[cfg(unix)]
    fn service_engine(command: &'static str) -> (EngineProcess, Receiver<Tagged>, TestPipes) {
        let (tx, rx) = std::sync::mpsc::channel();
        let (link, events, commands) = link();
        let spawned = Arc::new(AtomicUsize::new(0));
        let count = spawned.clone();
        let helper: HelperSpawn = Box::new(move |session| {
            assert_eq!(session, 3);
            count.fetch_add(1, Ordering::SeqCst);
            std::process::Command::new("sh").args(["-c", command]).stderr(Stdio::piped()).spawn()
        });
        let mut e =
            EngineProcess::starting(Path::new("x"), 5, tx, Arc::new(|| {}), move || Opened::Service(link), helper)
                .unwrap();
        assert!(!e.is_ready(), "nothing blocks the caller");
        assert!(matches!(wait_for(|| e.poll_start()), Started::Ready));
        assert!(e.is_ready() && e.fallback().is_none());
        (e, rx, TestPipes { events, commands, spawned })
    }

    #[cfg(unix)]
    struct TestPipes {
        events: std::io::PipeWriter,
        commands: std::io::PipeReader,
        spawned: Arc<AtomicUsize>,
    }

    #[cfg(unix)]
    #[test]
    fn a_service_engine_speaks_over_its_pipes_and_ends_with_them() {
        let (mut e, rx, mut p) = service_engine("sleep 30");
        p.events.write_all(b"{\"type\":\"Unpaired\"}\n").unwrap();
        let (gen, msg) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(gen == 5 && matches!(msg, Incoming::Event(Event::Unpaired)));
        assert_eq!(e.exited(), None);
        e.send(&Command::CancelPair).unwrap();
        drop(p.events);
        assert!(wait_for(|| e.exited()).contains("engine"));

        // Stop: the command pipe closes and a helper that stays is killed after the grace.
        let started = Instant::now();
        e.stop();
        assert!(started.elapsed() < Duration::from_secs(10), "the helper was not waited out");
        let mut sent = String::new();
        p.commands.read_to_string(&mut sent).unwrap();
        assert!(sent.contains("CancelPair"), "{sent}");
    }

    #[cfg(unix)]
    #[test]
    fn a_helper_that_exits_is_started_again_but_not_forever() {
        let (mut e, rx, p) = service_engine("true");
        wait_for(|| {
            assert_eq!(e.exited(), None, "the engine goes on");
            rx.try_iter().any(|(_, m)| matches!(m, Incoming::Line(l) if l.contains("keeps exiting"))).then_some(())
        });
        assert_eq!(p.spawned.load(Ordering::SeqCst), 1 + RestartPolicy::MAX);
        drop(p.events);
        e.stop();
    }

    #[cfg(unix)]
    #[test]
    fn a_waiting_start_is_reported() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let helper: HelperSpawn = Box::new(|_| panic!("no engine, no helper"));
        let open = || Opened::Wait("not the console session".into());
        let mut e = EngineProcess::starting(Path::new("x"), 1, tx, Arc::new(|| {}), open, helper).unwrap();
        assert!(matches!(wait_for(|| e.poll_start()), Started::Wait(r) if r == "not the console session"));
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

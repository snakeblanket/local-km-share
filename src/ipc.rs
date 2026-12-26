//! JSON-line IPC between the GUI and the supervised engine.
//!
//! Events go engine -> GUI on stdout, commands go GUI -> engine on stdin, one JSON object
//! per line. Logs stay on stderr. An engine that is not the GUI's child points the same
//! streams elsewhere ([`set_output`], [`commands_from`]) and may send its log lines along
//! ([`LogWriter`], [`log_line`]), through a queue ([`queued`]) so that a stalled reader
//! blocks nothing.

use crate::config::Prefs;
use crate::input::Edge;
use crate::protocol::Os;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::io::{BufRead, Read, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Searching,
    Connecting,
    Connected,
    Forwarding,
    Controlled,
    Paused,
    NeedsRepair,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct PeerSummary {
    pub id: String,
    pub name: String,
    pub os: Os,
    pub edge: Edge,
}

/// Which way a file travels, seen from this machine.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileDir {
    Send,
    Recv,
}

/// Where a file transfer stands.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum FileState {
    Progress {
        done: u64,
        total: u64,
    },
    /// Finished. `path` is where a received file was saved (`None` when sending).
    Done {
        path: Option<String>,
    },
    /// `reason`: "busy", "too_large", "unreadable", "not_connected", "paused", "cancelled",
    /// "disk" or "timeout".
    Failed {
        reason: String,
    },
}

/// Engine -> GUI.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(tag = "type")]
pub enum Event {
    /// Always the engine's first event: who this device is and the stored peer, if any.
    Ready {
        device_id: String,
        device_name: String,
        peer: Option<PeerSummary>,
    },
    Status {
        state: State,
    },
    Found {
        id: String,
        name: String,
        os: Os,
        addr: String,
    },
    Lost {
        id: String,
    },
    /// Pairing mode: show `code`; `peer_name` is the requesting device's (unverified) name.
    PairCode {
        code: String,
        peer_name: String,
    },
    PairNeedsCode {
        peer_name: String,
    },
    /// `error` when `ok` is false: "wrong_code" (try again), "too_many_attempts" (the third
    /// wrong code of one request: that request is over), "failed" (aborted after the key exchange, or a
    /// protocol/IO error), "rejected" (the other side is not in pairing mode), "unreachable",
    /// "timeout" (no code entered in time), "cancelled", "version" (incompatible version).
    PairResult {
        ok: bool,
        error: Option<String>,
    },
    Paired {
        peer: PeerSummary,
    },
    TrustBroken {
        peer_id: String,
    },
    /// The engine turned pairing mode off by itself (`reason`: "too_many_attempts" after
    /// 10 wrong codes in one pairing-mode session). The GUI closes its code screen; a new
    /// `PairingMode{on:true}` starts a fresh session.
    PairingModeOff {
        reason: String,
    },
    LayoutChanged {
        edge: Edge,
    },
    Unpaired,
    /// A message for the user's log view (e.g. a corrupt identity.key at startup).
    Log {
        line: String,
    },
    /// Progress of the file being sent or received (`name` is the file name only): file
    /// `index` of `count` in its batch (1 and 1 for a single file).
    File {
        dir: FileDir,
        name: String,
        state: FileState,
        #[serde(default = "one")]
        index: u32,
        #[serde(default = "one")]
        count: u32,
    },
    /// A batch of files (or a folder) was sent or received, or failed as a whole. `name` is
    /// the folder's name or the first file's; `count` the number of files offered, `ok` and
    /// `failed` how many arrived and how many did not.
    Batch {
        dir: FileDir,
        name: String,
        folder: bool,
        count: u32,
        ok: u32,
        failed: u32,
        result: BatchResult,
        /// It was a copied file list on its way to or from the clipboard (no "received"
        /// notice; the paste is the news).
        #[serde(default)]
        clip: bool,
        /// The files of a drag, on either side (no notice when it works; the drop is the news).
        #[serde(default)]
        drag: bool,
    },
}

fn one() -> u32 {
    1
}

/// How a batch of files ended.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum BatchResult {
    /// It ran to its end (some files may have failed: see `failed`). `path` is where a
    /// received batch went: the new folder, the single file, or the download folder.
    Done { path: Option<String> },
    /// It stopped: "busy", "too_large", "too_many", "invalid", "unreadable", "not_connected",
    /// "paused", "disk", "timeout" or "links" (a drag with symbolic links or special files).
    Failed { reason: String },
    /// Either user cancelled it.
    Cancelled,
}

/// GUI -> engine.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "type")]
pub enum Command {
    PairingMode {
        on: bool,
    },
    Pair {
        id: Option<String>,
        addr: Option<String>,
    },
    EnterCode {
        code: String,
    },
    SetEdge {
        edge: Edge,
    },
    Unpair,
    SetSharing {
        on: bool,
    },
    /// Ends this side's outbound pairing in progress (it reports `PairResult` "cancelled");
    /// nothing happens when none is in progress.
    CancelPair,
    /// The settings window is capturing a new switch hotkey (`on`) or stopped: while it is,
    /// the engine lets the hotkey through to the window instead of acting on it. It resumes
    /// by itself after `HOTKEY_RECORDING_SECS` if the window never says it stopped.
    RecordingHotkey {
        on: bool,
    },
    /// Replaces every setting except the peer record, saves them and applies them live.
    UpdatePrefs {
        prefs: Prefs,
    },
    /// Sends the files at `paths` to the peer, or with `folder` the folder at the first path
    /// (progress comes as `Event::File`, the result as `Event::Batch`).
    SendFiles {
        paths: Vec<String>,
        folder: bool,
    },
    /// Cancels the batches of files in progress, sending and receiving.
    CancelFiles,
    /// Raises the Ctrl+Alt+Del screen on the other computer.
    SecureAttention,
}

/// Where events (and [`LogWriter`] lines) go; `None` is stdout.
static OUTPUT: Mutex<Option<Box<dyn Write + Send>>> = Mutex::new(None);

fn output() -> MutexGuard<'static, Option<Box<dyn Write + Send>>> {
    // A writer that panicked must not silence every later event.
    OUTPUT.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Writes `bytes` (whole lines) in one piece and flushes; errors are ignored.
fn send(bytes: &[u8]) {
    let mut set = output();
    let mut stdout;
    let out: &mut dyn Write = match set.as_mut() {
        Some(w) => w,
        None => {
            stdout = std::io::stdout().lock();
            &mut stdout
        }
    };
    let _ = out.write_all(bytes);
    let _ = out.flush();
}

/// Sends events to `w` instead of stdout.
#[cfg_attr(not(windows), allow(dead_code))] // the SYSTEM engine's named pipe
pub fn set_output(w: Box<dyn Write + Send>) {
    *output() = Some(w);
}

/// Writes one event line to the output (stdout unless [`set_output`] changed it).
pub fn emit(ev: &Event) {
    let Ok(mut line) = serde_json::to_string(ev) else { return };
    line.push('\n');
    send(line.as_bytes());
}

/// Log lines on the same output as the events (`env_logger::Target::Pipe`). Only whole lines
/// are passed on, so a log line never splits an event line; an unfinished one is held back.
#[cfg_attr(not(windows), allow(dead_code))] // the SYSTEM engine's logger
#[derive(Default)]
pub struct LogWriter {
    partial: Vec<u8>,
}

impl Write for LogWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.partial.extend_from_slice(buf);
        if let Some(end) = self.partial.iter().rposition(|&b| b == b'\n') {
            send(&self.partial[..=end]);
            self.partial.drain(..=end);
        }
        Ok(buf.len())
    }

    /// Whole lines are already flushed by `write`.
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// One log record as one line of the output. Text from elsewhere (a peer's name, an error)
/// ends up in records, so line breaks are escaped: with them a record could pass for an event.
#[cfg_attr(not(windows), allow(dead_code))] // the SYSTEM engine's logger
pub fn log_line(time: impl fmt::Display, level: log::Level, target: &str, message: &fmt::Arguments) -> String {
    let message = message.to_string().replace('\r', "\\r").replace('\n', "\\n");
    format!("[{time} {level} {target}] {message}\n")
}

/// How many writes wait for a reader that is behind; more are dropped.
#[cfg_attr(not(windows), allow(dead_code))]
const QUEUE: usize = 4096;

/// A writer that never blocks: a thread of its own writes to the real one.
#[cfg_attr(not(windows), allow(dead_code))]
pub struct Queued {
    tx: SyncSender<Vec<u8>>,
    pending: Arc<AtomicUsize>,
}

/// Tells when what a `Queued` took has been written.
#[cfg_attr(not(windows), allow(dead_code))]
pub struct Drain {
    pending: Arc<AtomicUsize>,
}

/// Puts a queue before `w`, for an output whose reader may stall: `emit` and the logger hold
/// a lock while writing, so a blocked write would stop every thread that logs. The writing
/// thread neither logs nor emits (that lock is not reentrant).
#[cfg_attr(not(windows), allow(dead_code))] // the SYSTEM engine's named pipe
pub fn queued(mut w: impl Write + Send + 'static) -> std::io::Result<(Queued, Drain)> {
    let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(QUEUE);
    let pending = Arc::new(AtomicUsize::new(0));
    let written = pending.clone();
    thread::Builder::new().name("ipc-output".into()).spawn(move || {
        for bytes in rx {
            // A failed write means the reader is gone, which ends the engine elsewhere.
            let _ = w.write_all(&bytes).and_then(|()| w.flush());
            written.fetch_sub(1, Ordering::SeqCst);
        }
    })?;
    Ok((Queued { tx, pending: pending.clone() }, Drain { pending }))
}

impl Write for Queued {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.pending.fetch_add(1, Ordering::SeqCst);
        if self.tx.try_send(buf.to_vec()).is_err() {
            self.pending.fetch_sub(1, Ordering::SeqCst);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Drain {
    /// Waits until everything queued is written; false if that takes longer than `timeout`.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn wait(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while self.pending.load(Ordering::SeqCst) > 0 {
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(10));
        }
        true
    }
}

/// Longest accepted command line; longer lines are discarded.
const MAX_LINE: usize = 64 * 1024;

/// Reads commands until EOF or an I/O error, skipping blank, over-long, non-UTF-8 and
/// unparsable lines. Send errors (receiver dropped) are ignored. Returns the number of
/// commands parsed.
fn read_commands(mut r: impl BufRead, tx: &Sender<Command>) -> usize {
    let mut parsed = 0;
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match r.by_ref().take(MAX_LINE as u64 + 1).read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        if buf.last() != Some(&b'\n') && buf.len() > MAX_LINE {
            // Over-long: drop everything up to the next newline.
            loop {
                buf.clear();
                match r.by_ref().take(MAX_LINE as u64).read_until(b'\n', &mut buf) {
                    Ok(0) | Err(_) => return parsed,
                    Ok(_) if buf.last() == Some(&b'\n') => break,
                    Ok(_) => {}
                }
            }
            log::debug!("ignoring over-long command line");
            continue;
        }
        let Ok(line) = std::str::from_utf8(&buf) else {
            log::debug!("ignoring non-UTF-8 command line");
            continue;
        };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match serde_json::from_str::<Command>(line) {
            Ok(c) => {
                parsed += 1;
                let _ = tx.send(c);
            }
            Err(e) => log::debug!("ignoring unparsable command ({e}): {line}"),
        }
    }
    parsed
}

/// Spawns the stdin reader. EOF (GUI stopped or died) runs the shutdown path and exits.
pub fn commands() -> Receiver<Command> {
    // Not `stdin().lock()`: the lock cannot move to the reader thread.
    commands_from(std::io::BufReader::new(std::io::stdin()))
}

/// Spawns a command reader over `r`. EOF (GUI stopped or died) runs the shutdown path and
/// exits.
pub fn commands_from(r: impl BufRead + Send + 'static) -> Receiver<Command> {
    let (tx, rx) = mpsc::channel();
    let _ = thread::Builder::new().name("ipc-commands".into()).spawn(move || {
        read_commands(r, &tx);
        crate::status::shutdown(0);
    });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Prefs, Settings};
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::Duration;

    #[test]
    fn new_messages_roundtrip() {
        let ready = Event::Ready { device_id: "0123456789abcdef".into(), device_name: "맥".into(), peer: None };
        assert_eq!(serde_json::from_str::<Event>(&serde_json::to_string(&ready).unwrap()).unwrap(), ready);
        let s = serde_json::to_string(&Event::PairCode { code: "012345".into(), peer_name: "PC".into() }).unwrap();
        assert_eq!(s, r#"{"type":"PairCode","code":"012345","peer_name":"PC"}"#);
        for c in [Command::CancelPair, Command::UpdatePrefs { prefs: Prefs::of(&Settings::default()) }] {
            assert_eq!(serde_json::from_str::<Command>(&serde_json::to_string(&c).unwrap()).unwrap(), c);
        }
        assert!(serde_json::from_str::<Command>(r#"{"type":"ReloadSettings"}"#).is_err());
    }

    #[test]
    fn send_files_and_cancel_commands_roundtrip() {
        let c = Command::SendFiles { paths: vec!["/Users/a/문서.pdf".into(), "/b".into()], folder: false };
        let s = serde_json::to_string(&c).unwrap();
        assert_eq!(s, r#"{"type":"SendFiles","paths":["/Users/a/문서.pdf","/b"],"folder":false}"#);
        assert_eq!(serde_json::from_str::<Command>(&s).unwrap(), c);
        let c = Command::CancelFiles;
        let s = serde_json::to_string(&c).unwrap();
        assert_eq!(s, r#"{"type":"CancelFiles"}"#);
        assert_eq!(serde_json::from_str::<Command>(&s).unwrap(), c);
    }

    #[test]
    fn batch_event_roundtrips() {
        let results = [
            BatchResult::Done { path: Some("/d/사진".into()) },
            BatchResult::Done { path: None },
            BatchResult::Failed { reason: "too_many".into() },
            BatchResult::Cancelled,
        ];
        for dir in [FileDir::Send, FileDir::Recv] {
            for result in &results {
                let ev = Event::Batch {
                    dir,
                    name: "사진".into(),
                    folder: true,
                    count: 12,
                    ok: 11,
                    failed: 1,
                    result: result.clone(),
                    clip: false,
                    drag: true,
                };
                let s = serde_json::to_string(&ev).unwrap();
                assert_eq!(serde_json::from_str::<Event>(&s).unwrap(), ev);
            }
        }
    }

    #[test]
    fn file_event_without_a_position_means_one_of_one() {
        let s = r#"{"type":"File","dir":"Send","name":"a","state":{"Progress":{"done":1,"total":2}}}"#;
        let Event::File { index, count, .. } = serde_json::from_str::<Event>(s).unwrap() else { panic!() };
        assert_eq!((index, count), (1, 1));
    }

    #[test]
    fn file_event_roundtrips() {
        let states = [
            FileState::Progress { done: 10, total: 100 },
            FileState::Done { path: Some("/d/a.pdf".into()) },
            FileState::Done { path: None },
            FileState::Failed { reason: "too_large".into() },
        ];
        for dir in [FileDir::Send, FileDir::Recv] {
            for state in &states {
                let ev = Event::File { dir, name: "a.pdf".into(), state: state.clone(), index: 2, count: 5 };
                let s = serde_json::to_string(&ev).unwrap();
                assert_eq!(serde_json::from_str::<Event>(&s).unwrap(), ev);
            }
        }
    }

    #[test]
    fn event_json_shape() {
        let s = serde_json::to_string(&Event::Status { state: State::Connected }).unwrap();
        assert_eq!(s, r#"{"type":"Status","state":"Connected"}"#);
        let s = serde_json::to_string(&Event::Unpaired).unwrap();
        assert_eq!(s, r#"{"type":"Unpaired"}"#);
        let ev =
            Event::Paired { peer: PeerSummary { id: "a".into(), name: "n".into(), os: Os::MacOS, edge: Edge::Left } };
        let back: Event = serde_json::from_str(&serde_json::to_string(&ev).unwrap()).unwrap();
        assert_eq!(back, ev);
    }

    #[test]
    fn command_roundtrip() {
        let all = vec![
            Command::PairingMode { on: true },
            Command::Pair { id: Some("x".into()), addr: None },
            Command::Pair { id: None, addr: Some("1.2.3.4:24800".into()) },
            Command::EnterCode { code: "123456".into() },
            Command::SetEdge { edge: Edge::Top },
            Command::Unpair,
            Command::SetSharing { on: false },
        ];
        for c in all {
            let s = serde_json::to_string(&c).unwrap();
            assert_eq!(serde_json::from_str::<Command>(&s).unwrap(), c);
        }
    }

    #[test]
    fn unknown_command_ignored() {
        let input = "garbage\n{\"type\":\"Nope\"}\n{\"type\":\"Unpair\"}\n";
        let (tx, rx) = mpsc::channel();
        read_commands(input.as_bytes(), &tx);
        drop(tx);
        assert_eq!(rx.iter().collect::<Vec<_>>(), vec![Command::Unpair]);
    }

    #[derive(Clone, Default)]
    struct Shared(std::sync::Arc<Mutex<Vec<u8>>>);

    impl Write for Shared {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().write(buf)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Runs `f` with the output going to a buffer and returns what was written. The output is
    /// process-wide, so these tests take turns; it goes back to stdout afterwards.
    fn captured(f: impl FnOnce()) -> String {
        static TURN: Mutex<()> = Mutex::new(());
        let _turn = TURN.lock().unwrap_or_else(PoisonError::into_inner);
        let buf = Shared::default();
        set_output(Box::new(buf.clone()));
        f();
        *output() = None;
        let bytes = buf.0.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn emit_goes_to_the_set_output() {
        assert_eq!(captured(|| emit(&Event::Unpaired)), "{\"type\":\"Unpaired\"}\n");
    }

    #[test]
    fn log_writer_keeps_lines_whole() {
        let out = captured(|| {
            let mut log = LogWriter::default();
            log.write_all(b"a").unwrap();
            emit(&Event::Unpaired);
            log.write_all(b"b\n").unwrap();
        });
        assert_eq!(out, "{\"type\":\"Unpaired\"}\nab\n");
    }

    #[test]
    fn a_log_record_cannot_forge_an_event_line() {
        let forged = "peer name \n{\"type\":\"Unpaired\"}\r\n[\"Unpaired\"]\r{\"type\":\"Unpaired\"}";
        let line = log_line("2026-12-22T00:00:00Z", log::Level::Warn, "conn", &format_args!("{forged}"));
        assert_eq!(line.find('\n'), Some(line.len() - 1), "{line:?}");
        assert!(!line.contains('\r'), "{line:?}");
        assert!(serde_json::from_str::<Event>(line.trim_end()).is_err());
        assert!(line.starts_with("[2026-12-22T00:00:00Z WARN conn] peer name \\n{"), "{line:?}");
    }

    /// Takes nothing until the gate is opened, as a GUI that stopped reading.
    struct Gated(Arc<Mutex<()>>, Shared);

    impl Write for Gated {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let _open = self.0.lock().unwrap();
            self.1.write(buf)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_stalled_reader_does_not_block_the_writers() {
        let (gate, got) = (Arc::new(Mutex::new(())), Shared::default());
        let closed = gate.lock().unwrap();
        let (mut queued, drain) = queued(Gated(gate.clone(), got.clone())).unwrap();
        // More than the queue holds: the rest is dropped, and nothing waits.
        for i in 0..QUEUE * 2 {
            queued.write_all(format!("{i}\n").as_bytes()).unwrap();
            queued.flush().unwrap();
        }
        assert!(!drain.wait(Duration::from_millis(50)));
        drop(closed);
        assert!(drain.wait(Duration::from_secs(5)));
        let text = String::from_utf8(got.0.lock().unwrap().clone()).unwrap();
        let lines: Vec<usize> = text.lines().map(|l| l.parse().unwrap()).collect();
        assert!(lines.len() >= QUEUE && lines.len() <= QUEUE + 1, "{}", lines.len());
        assert!(lines.iter().copied().eq(0..lines.len()), "in order");
    }

    #[test]
    fn a_gone_reader_leaves_nothing_to_drain() {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let (mut queued, drain) = queued(writer).unwrap();
        for _ in 0..3 {
            queued.write_all(b"x\n").unwrap();
        }
        assert!(drain.wait(Duration::from_secs(5)));
    }

    fn run(bytes: &[u8]) -> (usize, Vec<Command>) {
        let (tx, rx) = mpsc::channel();
        let n = read_commands(std::io::Cursor::new(bytes.to_vec()), &tx);
        drop(tx);
        (n, rx.iter().collect())
    }

    #[test]
    fn dropped_receiver_keeps_reading() {
        let (tx, rx) = mpsc::channel();
        drop(rx);
        let input = b"{\"type\":\"Unpair\"}\n{\"type\":\"Unpair\"}\n{\"type\":\"Unpair\"}\n";
        assert_eq!(read_commands(std::io::Cursor::new(&input[..]), &tx), 3);
    }

    #[test]
    fn non_utf8_line_skipped() {
        let mut input = vec![0xff, 0xfe, b'\n'];
        input.extend_from_slice(b"{\"type\":\"Unpair\"}\n");
        assert_eq!(run(&input).1, vec![Command::Unpair]);
    }

    /// A valid EnterCode command line whose content (excluding the newline) is exactly `len` bytes.
    fn code_line(len: usize) -> (Vec<u8>, Command) {
        let (pre, post) = (r#"{"type":"EnterCode","code":""#, r#""}"#);
        let code = "7".repeat(len - pre.len() - post.len());
        (format!("{pre}{code}{post}").into_bytes(), Command::EnterCode { code })
    }

    #[test]
    fn overlong_line_skipped() {
        // Spaces then a valid command on ONE over-long line: without discard-to-newline the
        // leftover tail would parse and Unpair would be delivered. Only the next line may be.
        let mut input = vec![b' '; MAX_LINE + 5000];
        input.extend_from_slice(b"{\"type\":\"Unpair\"}\n{\"type\":\"EnterCode\",\"code\":\"1\"}\n");
        assert_eq!(run(&input).1, vec![Command::EnterCode { code: "1".into() }]);

        // Over-long but otherwise valid: must be discarded, only the next line is delivered.
        let (mut input, _) = code_line(MAX_LINE * 3 + 5);
        input.push(b'\n');
        input.extend_from_slice(b"{\"type\":\"Unpair\"}\n");
        assert_eq!(run(&input).1, vec![Command::Unpair]);

        // Boundary: content of exactly MAX_LINE bytes (plus newline) is accepted.
        let (mut input, cmd) = code_line(MAX_LINE);
        input.extend_from_slice(b"\n{\"type\":\"Unpair\"}\n");
        assert_eq!(run(&input).1, vec![cmd, Command::Unpair]);

        // MAX_LINE + 1 bytes of content is discarded.
        let (mut input, _) = code_line(MAX_LINE + 1);
        input.extend_from_slice(b"\n{\"type\":\"Unpair\"}\n");
        assert_eq!(run(&input).1, vec![Command::Unpair]);

        // An over-long final line without a newline is discarded and reading ends cleanly.
        let (mut input, _) = code_line(MAX_LINE + 10);
        input.insert(0, b'\n');
        assert_eq!(run(&input).1, vec![]);
    }

    #[test]
    fn final_line_without_newline_delivered() {
        assert_eq!(run(b"{\"type\":\"Unpair\"}").1, vec![Command::Unpair]);
    }

    #[test]
    fn blank_line_skipped() {
        assert_eq!(run(b"\n\n  \n{\"type\":\"Unpair\"}\n").1, vec![Command::Unpair]);
    }
}

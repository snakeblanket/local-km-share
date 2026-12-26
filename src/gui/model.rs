//! The GUI's pure state: engine events in (`apply`), user actions in (`act`), engine
//! commands out. Nothing here draws or does I/O.

use super::i18n::{file_error, fill, pair_error, Lang, T};
use crate::config::Prefs;
use crate::input::Edge;
use crate::ipc::{BatchResult, Command, Event, FileDir, FileState, PeerSummary, State};
use crate::protocol::Os;
use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::time::{Duration, Instant};

const MAX_LOG_LINES: usize = 500;
const DEFAULT_PORT: u16 = 24800;
/// FindDevice shown this long with nothing found → `NoDevicesYet`.
const NO_DEVICES_AFTER: Duration = Duration::from_secs(10);
/// `Connecting` this long → `SlowConnecting`.
const SLOW_CONNECTING_AFTER: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Screen {
    Hidden,
    Onboarding(Step),
    Settings(Tab),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Step {
    Permissions,
    FindDevice,
    EnterCode,
    ShowCode,
    Layout,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tab {
    Layout,
    Keyboard,
    General,
    Troubleshoot,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Pairing {
    Idle,
    /// We asked `name` to pair and wait for it to show a code.
    Dialing {
        name: String,
    },
    /// `name` shows a code; `submitted` until its `PairResult` arrives.
    NeedsCode {
        name: String,
        error: Option<T>,
        submitted: bool,
    },
    /// Another device asked us; `name` must enter `code`.
    /// `notice`: the other side typed a wrong code (the same code stays valid).
    ShowingCode {
        code: String,
        name: String,
        notice: Option<T>,
    },
    Failed {
        error: T,
        name: String,
    },
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Found {
    pub id: String,
    pub name: String,
    pub os: Os,
    pub addr: String,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Confirm {
    /// Replace the stored peer: pair with `new_id`/`new_addr`, or just open FindDevice when both are `None`.
    Replace {
        new_id: Option<String>,
        new_addr: Option<String>,
    },
    Unpair,
}

#[derive(Clone, PartialEq, Debug)]
pub enum Action {
    PermissionsOk,
    PickDevice(String),
    ManualAddr(String),
    CodeChanged(String),
    CancelPairing,
    RetryPairingMode,
    SetEdge(Edge),
    FinishOnboarding,
    OpenSettings(Tab),
    NewDevice,
    Repair,
    AskUnpair,
    ConfirmYes,
    ConfirmNo,
    CloseWindow,
    SetSharing(bool),
    /// The settings window starts or stops capturing a new switch hotkey.
    RecordHotkey(bool),
    SetPrefs(Prefs),
    EngineStarted,
    EngineExited {
        permissions_ok: bool,
    },
    /// Show the hidden window (second launch, tray "Settings…") on `reopen_screen`'s choice.
    Reopen {
        permissions_ok: bool,
    },
}

pub struct Model {
    /// The file being sent, or the last one for `FILE_SHOWN` after it ended.
    pub file_out: Option<FileStatus>,
    /// The same for the file being received.
    pub file_in: Option<FileStatus>,
    /// Where the last received file was saved.
    pub last_received: Option<PathBuf>,
    /// News for the shell to show as OS notifications (`take_notices`).
    notices: Vec<Notice>,
    pub screen: Screen,
    pub state: Option<State>,
    /// This device's (id, name), from `Ready`.
    pub me: Option<(String, String)>,
    pub peer: Option<PeerSummary>,
    pub found: Vec<Found>,
    pub pairing: Pairing,
    pub confirm: Option<Confirm>,
    pub sharing: bool,
    pub prefs: Prefs,
    pub engine_running: bool,
    pub error: Option<String>,
    /// Why the running engine does without the service, though wanted (set by the shell).
    pub service_fallback: Option<String>,
    /// Why no engine runs yet while the service is waited for (set by the shell).
    pub service_waiting: Option<String>,
    /// A newer release found by the update check (set by the shell).
    pub update: Option<super::update::Release>,
    /// The download of that release's package (set by the shell).
    pub update_pkg: super::update::PkgState,
    /// Where a check the user asked for ([Check now]) stands (set by the shell).
    pub update_check: super::update::CheckState,
    pub log: VecDeque<String>,
    repair: bool,
    find_since: Option<Instant>,
    connecting_since: Option<Instant>,
    /// Commands caused by events (`apply`), collected by `take_commands`.
    outbox: Vec<Command>,
    /// The user already agreed to replace the stored peer in this pairing session (via
    /// `NewDevice` + confirm, or `Repair`); ends when the session ends.
    replace_ok: bool,
}

/// Something the user should hear about even with the tray hidden (an OS notification).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Notice {
    Received {
        batch: Batch,
    },
    Failed {
        dir: FileDir,
        batch: Batch,
        reason: String,
    },
    /// A copied file list could not go to or come from the other computer's clipboard.
    ClipFailed {
        dir: FileDir,
        reason: String,
    },
}

/// What a finished batch of files was: the name it is shown by, and how many files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Batch {
    /// The folder's name or the first file's.
    pub name: String,
    pub folder: bool,
    pub count: u32,
    pub ok: u32,
    pub failed: u32,
}

impl Batch {
    /// How the batch is called: the file, "a.jpg and 11 more", "photos (12 files)", or, when
    /// some files did not make it, "photos (11 of 12 files, 1 failed)".
    pub fn title(&self, lang: Lang) -> String {
        let n = self.count.to_string();
        if self.failed > 0 && self.ok > 0 {
            return T::FilePartial
                .s(lang)
                .replace("{ok}", &self.ok.to_string())
                .replace("{failed}", &self.failed.to_string())
                .replace("{n}", &n)
                .replace("{name}", &self.name);
        }
        if self.folder && self.count > 0 {
            return T::FileFolderOf.s(lang).replace("{n}", &n).replace("{name}", &self.name);
        }
        if !self.folder && self.count > 1 {
            let more = (self.count - 1).to_string();
            return T::FileAndMore.s(lang).replace("{n}", &more).replace("{name}", &self.name);
        }
        self.name.clone()
    }
}

impl Notice {
    /// The notification text.
    pub fn text(&self, lang: Lang) -> String {
        match self {
            Notice::Received { batch } => fill(T::FileReceived.s(lang), &batch.title(lang)),
            Notice::ClipFailed { dir, reason } => {
                let what = if *dir == FileDir::Send { T::ClipSendFailed } else { T::ClipReceiveFailed };
                format!("{} · {}", what.s(lang), file_error(reason).s(lang))
            }
            Notice::Failed { dir, batch, reason } => {
                let failed = if *dir == FileDir::Send { T::FileSendFailed } else { T::FileReceiveFailed };
                format!("{} · {}", fill(failed.s(lang), &batch.title(lang)), file_error(reason).s(lang))
            }
        }
    }
}

/// Reasons a copied file list did not go that the next handover tries again.
fn clip_will_retry(reason: &str) -> bool {
    matches!(reason, "busy" | "paused" | "peer_paused" | "not_connected" | "timeout" | "cancelled")
}

/// How long a finished or failed file transfer stays in the tray.
const FILE_SHOWN: Duration = Duration::from_secs(10);

/// The latest news of a file transfer in one direction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileStatus {
    /// The file being moved while in progress; the batch's own name once it is over.
    pub name: String,
    pub state: FileState,
    pub at: Instant,
    /// Position of the file in its batch while in progress.
    pub index: u32,
    pub count: u32,
    /// The finished batch (`None` while in progress).
    pub batch: Option<Batch>,
}

impl FileStatus {
    fn in_progress(&self) -> bool {
        matches!(self.state, FileState::Progress { .. })
    }

    /// The tray text; `None` once a finished transfer has been shown long enough.
    fn line(&self, dir: FileDir, lang: Lang, now: Instant) -> Option<String> {
        let (doing, done, failed) = match dir {
            FileDir::Send => (T::FileSending, T::FileSent, T::FileSendFailed),
            FileDir::Recv => (T::FileReceiving, T::FileReceived, T::FileReceiveFailed),
        };
        if !self.in_progress() && now.saturating_duration_since(self.at) > FILE_SHOWN {
            return None;
        }
        let title = self.batch.as_ref().map_or_else(|| self.name.clone(), |b| b.title(lang));
        Some(match &self.state {
            FileState::Progress { done: n, total } => {
                let percent = if *total == 0 { 0 } else { (n.saturating_mul(100) / total).min(100) };
                let what = if self.count > 1 {
                    let many = if dir == FileDir::Send { T::FileSendingN } else { T::FileReceivingN };
                    many.s(lang).replace("{i}", &self.index.to_string()).replace("{n}", &self.count.to_string())
                } else {
                    doing.s(lang).to_string()
                };
                format!("{} · {percent}%", fill(&what, &self.name))
            }
            FileState::Done { .. } => fill(done.s(lang), &title),
            FileState::Failed { reason } => {
                format!("{} · {}", fill(failed.s(lang), &title), file_error(reason).s(lang))
            }
        })
    }
}

/// FindDevice and the two code screens form one "new device" session with pairing mode on.
fn in_pairing_session(s: Screen) -> bool {
    matches!(s, Screen::Onboarding(Step::FindDevice | Step::EnterCode | Step::ShowCode))
}

impl Model {
    pub fn new(prefs: Prefs, peer: Option<PeerSummary>, permissions_ok: bool) -> Model {
        let screen = if !permissions_ok {
            Screen::Onboarding(Step::Permissions)
        } else if peer.is_none() {
            Screen::Onboarding(Step::FindDevice)
        } else {
            Screen::Hidden
        };
        Model {
            screen,
            state: None,
            me: None,
            peer,
            found: Vec::new(),
            pairing: Pairing::Idle,
            confirm: None,
            sharing: true,
            prefs,
            engine_running: false,
            error: None,
            service_fallback: None,
            service_waiting: None,
            update: None,
            update_pkg: super::update::PkgState::None,
            update_check: super::update::CheckState::Idle,
            file_out: None,
            file_in: None,
            last_received: None,
            notices: Vec::new(),
            log: VecDeque::new(),
            repair: false,
            find_since: None,
            connecting_since: None,
            outbox: Vec::new(),
            replace_ok: false,
        }
    }

    /// Commands caused by `apply` since the last call; the shell sends them like `act`'s.
    pub fn take_commands(&mut self) -> Vec<Command> {
        let out = std::mem::take(&mut self.outbox);
        if self.engine_running {
            out
        } else {
            Vec::new()
        }
    }

    /// Switches screens, turning pairing mode on when the session starts and off (cancelling
    /// a pairing in progress) when it ends.
    fn go(&mut self, to: Screen, now: Instant) -> Vec<Command> {
        let from = std::mem::replace(&mut self.screen, to);
        let mut out = Vec::new();
        let (was, is) = (in_pairing_session(from), in_pairing_session(to));
        if !was && is {
            out.push(Command::PairingMode { on: true });
        }
        if was && !is {
            self.replace_ok = false;
            if matches!(self.pairing, Pairing::Dialing { .. } | Pairing::NeedsCode { .. }) {
                out.push(Command::CancelPair);
            }
            self.pairing = Pairing::Idle;
            out.push(Command::PairingMode { on: false });
        }
        if to == Screen::Onboarding(Step::FindDevice) && from != to {
            self.find_since = Some(now);
        }
        out
    }

    fn pairing_name(&self) -> String {
        match &self.pairing {
            Pairing::Idle => String::new(),
            Pairing::Dialing { name }
            | Pairing::NeedsCode { name, .. }
            | Pairing::ShowingCode { name, .. }
            | Pairing::Failed { name, .. } => name.clone(),
        }
    }

    /// Back from a code screen to the device list (still the same pairing session).
    fn back_to_list(&mut self, now: Instant) {
        if in_pairing_session(self.screen) {
            let cmds = self.go(Screen::Onboarding(Step::FindDevice), now);
            self.outbox.extend(cmds);
        }
    }

    pub fn apply(&mut self, ev: Event, now: Instant) {
        match ev {
            Event::Ready { device_id, device_name, peer } => {
                self.me = Some((device_id, device_name));
                self.peer = peer;
                // A (re)started engine: its trust-broken flag is not persisted, and it
                // reports NeedsRepair again if it still applies.
                self.repair = false;
            }
            Event::Status { state } => {
                if state == State::Connecting {
                    if self.state != Some(State::Connecting) {
                        self.connecting_since = Some(now);
                    }
                } else {
                    self.connecting_since = None;
                }
                if state == State::NeedsRepair {
                    self.repair = true;
                }
                if !matches!(state, State::Connected | State::Forwarding | State::Controlled) {
                    self.drop_file_progress(); // the engine cancels what a lost connection carried
                }
                self.state = Some(state);
            }
            Event::Found { id, name, os, addr } => {
                match self.found.iter_mut().find(|f| f.id == id) {
                    Some(f) => {
                        f.name = name;
                        f.os = os;
                        f.addr = addr;
                    }
                    None => self.found.push(Found { id, name, os, addr }),
                }
                self.found.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
            }
            Event::Lost { id } => self.found.retain(|f| f.id != id),
            Event::PairCode { code, peer_name } => {
                // The engine is in pairing mode only while the list is shown.
                if self.screen == Screen::Onboarding(Step::FindDevice) {
                    self.pairing = Pairing::ShowingCode { code, name: peer_name, notice: None };
                    let cmds = self.go(Screen::Onboarding(Step::ShowCode), now);
                    self.outbox.extend(cmds);
                }
            }
            Event::PairNeedsCode { peer_name } => {
                if in_pairing_session(self.screen) {
                    self.pairing = Pairing::NeedsCode { name: peer_name, error: None, submitted: false };
                    let cmds = self.go(Screen::Onboarding(Step::EnterCode), now);
                    self.outbox.extend(cmds);
                }
            }
            Event::PairResult { ok: true, .. } => {} // `Paired` follows.
            Event::PairResult { ok: false, error } => {
                let error = error.unwrap_or_else(|| "failed".into());
                if error == "wrong_code" {
                    match &mut self.pairing {
                        Pairing::NeedsCode { error: e, submitted, .. } => {
                            *e = Some(T::ErrWrongCode);
                            *submitted = false;
                            return;
                        }
                        // The responder keeps waiting with the same code.
                        Pairing::ShowingCode { notice, .. } => {
                            *notice = Some(T::PeerWrongCode);
                            return;
                        }
                        _ => {}
                    }
                }
                // Idle: the user already cancelled (or closed) this pairing; its result is stale.
                if self.pairing == Pairing::Idle {
                    return;
                }
                self.pairing = Pairing::Failed { error: pair_error(&error), name: self.pairing_name() };
                self.back_to_list(now);
            }
            Event::Paired { peer } => {
                self.peer = Some(peer);
                self.repair = false;
                self.pairing = Pairing::Idle;
                let cmds = self.go(Screen::Onboarding(Step::Layout), now);
                self.outbox.extend(cmds);
            }
            Event::TrustBroken { .. } => self.repair = true,
            Event::PairingModeOff { reason } => {
                if in_pairing_session(self.screen) {
                    self.pairing = Pairing::Failed { error: pair_error(&reason), name: self.pairing_name() };
                    self.back_to_list(now);
                }
            }
            Event::LayoutChanged { edge } => {
                if let Some(p) = &mut self.peer {
                    p.edge = edge;
                }
            }
            Event::Unpaired => {
                self.peer = None;
                self.repair = false;
                if self.screen == Screen::Onboarding(Step::Layout) {
                    let cmds = self.go(Screen::Onboarding(Step::FindDevice), now);
                    self.outbox.extend(cmds);
                }
            }
            Event::Log { line } => self.push_log(line),
            Event::File { dir, name, state, index, count } => {
                let slot = FileStatus { name, state, at: now, index, count, batch: None };
                match dir {
                    FileDir::Send => self.file_out = Some(slot),
                    FileDir::Recv => self.file_in = Some(slot),
                }
            }
            Event::Batch { dir, result, ok, failed, clip: true, .. } => {
                // A copied file list: pasting is the news when it worked. Only a failure that
                // trying again will not mend is told (the rest happens again at the next handover).
                match dir {
                    FileDir::Send => self.file_out = None,
                    FileDir::Recv => self.file_in = None,
                }
                let reason = match result {
                    BatchResult::Done { .. } if failed > 0 => {
                        Some(if ok > 0 { "partial" } else { "failed" }.to_string())
                    }
                    BatchResult::Failed { reason } if !clip_will_retry(&reason) => Some(reason),
                    _ => None,
                };
                if let Some(reason) = reason {
                    self.push_log(format!("copied files not shared: {reason}"));
                    self.notices.push(Notice::ClipFailed { dir, reason });
                }
            }
            Event::Batch { dir, name, folder, count, ok, failed, result, drag, .. } => {
                let batch = Batch { name: name.clone(), folder, count, ok, failed };
                let verb = if dir == FileDir::Send { "sent" } else { "received" };
                let state = match result {
                    // Not a single file got through: that is a failure, not a success.
                    BatchResult::Done { .. } if ok == 0 && failed > 0 => FileState::Failed { reason: "failed".into() },
                    BatchResult::Done { path } => {
                        // A drag's files are not in the download folder, and the drop is the news.
                        if dir == FileDir::Recv && !drag {
                            if let Some(p) = &path {
                                self.last_received = Some(PathBuf::from(p));
                            }
                        }
                        self.push_log(format!("{verb} {name}: {ok} of {count} files, {failed} failed"));
                        if dir == FileDir::Recv && (ok > 0 || count == 0) && !(drag && failed == 0) {
                            // Some files short of the whole is not good news.
                            self.notices.push(if failed > 0 {
                                Notice::Failed { dir, batch: batch.clone(), reason: "partial".into() }
                            } else {
                                Notice::Received { batch: batch.clone() }
                            });
                        }
                        FileState::Done { path }
                    }
                    BatchResult::Failed { reason } => FileState::Failed { reason },
                    // The user's own doing: shown for a while in the tray, no notification.
                    BatchResult::Cancelled => FileState::Failed { reason: "cancelled".into() },
                };
                if let FileState::Failed { reason } = &state {
                    self.push_log(format!("files {name} not {verb}: {reason}"));
                    // Pausing and cancelling are the user's own doing: no news.
                    if reason != "paused" && reason != "cancelled" {
                        self.notices.push(Notice::Failed { dir, batch: batch.clone(), reason: reason.clone() });
                    }
                }
                let slot = FileStatus { name, state, at: now, index: count, count, batch: Some(batch) };
                match dir {
                    FileDir::Send => self.file_out = Some(slot),
                    FileDir::Recv => self.file_in = Some(slot),
                }
            }
        }
    }

    /// Starts pairing with a device (found `id` or manual `addr`).
    fn dial(&mut self, id: Option<String>, addr: Option<String>) -> Vec<Command> {
        let name = match (&id, &addr) {
            (Some(id), _) => self.found.iter().find(|f| &f.id == id).map_or_else(|| short_id(id), |f| f.name.clone()),
            (None, Some(addr)) => addr.clone(),
            (None, None) => return Vec::new(),
        };
        self.pairing = Pairing::Dialing { name };
        vec![Command::Pair { id, addr }]
    }

    /// Pairs, after confirming when that would replace a different stored peer.
    fn dial_or_confirm(&mut self, id: Option<String>, addr: Option<String>) -> Vec<Command> {
        let same = matches!((&self.peer, &id), (Some(p), Some(id)) if &p.id == id);
        if self.peer.is_some() && !same && !self.replace_ok {
            self.confirm = Some(Confirm::Replace { new_id: id, new_addr: addr });
            return Vec::new();
        }
        self.dial(id, addr)
    }

    /// Handles a user action; the returned commands go to the engine (none while it is not running).
    pub fn act(&mut self, a: Action, now: Instant) -> Vec<Command> {
        let out = self.act_inner(a, now);
        if self.engine_running {
            out
        } else {
            Vec::new()
        }
    }

    /// Actions that only mean something to a running engine. While it is stopped they are
    /// no-ops that leave the state untouched (a pending confirmation stays pending), so the
    /// model never shows an effect the engine did not get.
    fn needs_engine(&self, a: &Action) -> bool {
        match a {
            Action::PickDevice(_) | Action::ManualAddr(_) | Action::CodeChanged(_) | Action::SetEdge(_) => true,
            Action::ConfirmYes => {
                !matches!(self.confirm, Some(Confirm::Replace { new_id: None, new_addr: None }) | None)
            }
            _ => false,
        }
    }

    fn act_inner(&mut self, a: Action, now: Instant) -> Vec<Command> {
        if !self.engine_running && self.needs_engine(&a) {
            return Vec::new();
        }
        match a {
            Action::PermissionsOk => {
                if self.screen != Screen::Onboarding(Step::Permissions) {
                    return Vec::new();
                }
                let to = if self.peer.is_none() { Screen::Onboarding(Step::FindDevice) } else { Screen::Hidden };
                self.go(to, now)
            }
            Action::PickDevice(id) => self.dial_or_confirm(Some(id), None),
            Action::ManualAddr(s) => match parse_manual_addr(&s) {
                Some(addr) => self.dial_or_confirm(None, Some(addr)),
                None => Vec::new(),
            },
            Action::CodeChanged(s) => {
                let code = code_input_filter(&s);
                match &mut self.pairing {
                    Pairing::NeedsCode { error, submitted, .. } if !*submitted && code.len() == 6 => {
                        *submitted = true;
                        *error = None;
                        vec![Command::EnterCode { code }]
                    }
                    _ => Vec::new(),
                }
            }
            Action::CancelPairing => {
                let out = match self.pairing {
                    Pairing::Dialing { .. } | Pairing::NeedsCode { .. } => vec![Command::CancelPair],
                    // Ends the responder's pairing in progress and opens a fresh session.
                    Pairing::ShowingCode { .. } => {
                        vec![Command::PairingMode { on: false }, Command::PairingMode { on: true }]
                    }
                    _ => Vec::new(),
                };
                self.pairing = Pairing::Idle;
                if in_pairing_session(self.screen) {
                    let _ = self.go(Screen::Onboarding(Step::FindDevice), now); // same session: no commands
                }
                out
            }
            Action::RetryPairingMode => {
                if matches!(self.pairing, Pairing::Failed { .. }) {
                    self.pairing = Pairing::Idle;
                }
                if in_pairing_session(self.screen) {
                    vec![Command::PairingMode { on: true }]
                } else {
                    Vec::new()
                }
            }
            Action::SetEdge(edge) => {
                if let Some(p) = &mut self.peer {
                    p.edge = edge;
                }
                vec![Command::SetEdge { edge }]
            }
            Action::FinishOnboarding | Action::CloseWindow => {
                self.confirm = None;
                self.go(Screen::Hidden, now)
            }
            Action::OpenSettings(tab) => self.go(Screen::Settings(tab), now),
            Action::NewDevice => {
                if self.peer.is_some() {
                    self.confirm = Some(Confirm::Replace { new_id: None, new_addr: None });
                    Vec::new()
                } else {
                    self.go(Screen::Onboarding(Step::FindDevice), now)
                }
            }
            Action::Repair => {
                // Re-pairing: possibly the same machine with a new id, so no replace question.
                let out = self.go(Screen::Onboarding(Step::FindDevice), now);
                self.replace_ok = true;
                out
            }
            Action::AskUnpair => {
                if self.peer.is_some() {
                    self.confirm = Some(Confirm::Unpair);
                }
                Vec::new()
            }
            Action::ConfirmYes => match self.confirm.take() {
                Some(Confirm::Replace { new_id: None, new_addr: None }) => {
                    let out = self.go(Screen::Onboarding(Step::FindDevice), now);
                    self.replace_ok = true;
                    out
                }
                Some(Confirm::Replace { new_id, new_addr }) => self.dial(new_id, new_addr),
                Some(Confirm::Unpair) => vec![Command::Unpair],
                None => Vec::new(),
            },
            Action::ConfirmNo => {
                self.confirm = None;
                Vec::new()
            }
            Action::SetSharing(on) => {
                self.sharing = on;
                vec![Command::SetSharing { on }]
            }
            Action::RecordHotkey(on) => vec![Command::RecordingHotkey { on }],
            Action::SetPrefs(prefs) => {
                self.prefs = prefs.clone();
                vec![Command::UpdatePrefs { prefs }]
            }
            Action::EngineStarted => {
                self.engine_running = true;
                let mut out = Vec::new();
                if in_pairing_session(self.screen) {
                    out.push(Command::PairingMode { on: true });
                    self.find_since = Some(now);
                }
                if !self.sharing {
                    out.push(Command::SetSharing { on: false });
                }
                out
            }
            Action::Reopen { permissions_ok } => {
                if self.screen != Screen::Hidden {
                    return Vec::new();
                }
                // Something went wrong (broken config, engine keeps stopping): the
                // troubleshooting tab, also before the first pairing.
                if permissions_ok && self.error.is_some() {
                    return self.go(Screen::Settings(Tab::Troubleshoot), now);
                }
                match reopen_screen(permissions_ok, self.peer.is_some()) {
                    Screen::Onboarding(Step::FindDevice) => self.act_inner(Action::NewDevice, now),
                    to => self.go(to, now),
                }
            }
            Action::EngineExited { permissions_ok } => {
                self.engine_running = false;
                self.state = None;
                self.found.clear();
                self.pairing = Pairing::Idle;
                self.connecting_since = None;
                self.outbox.clear();
                self.confirm = None;
                self.drop_file_progress();
                if !permissions_ok {
                    self.screen = Screen::Onboarding(Step::Permissions);
                } else if in_pairing_session(self.screen) {
                    self.screen = Screen::Onboarding(Step::FindDevice);
                }
                Vec::new()
            }
        }
    }

    pub fn hint(&self, now: Instant) -> Option<T> {
        if self.screen == Screen::Onboarding(Step::FindDevice) && self.found.is_empty() {
            if let Some(t) = self.find_since {
                if now.saturating_duration_since(t) >= NO_DEVICES_AFTER {
                    return Some(T::NoDevicesYet);
                }
            }
        }
        if self.state == Some(State::Connecting) {
            if let Some(t) = self.connecting_since {
                if now.saturating_duration_since(t) >= SLOW_CONNECTING_AFTER {
                    return Some(T::SlowConnecting);
                }
            }
        }
        None
    }

    /// `TrustBroken` or `Status{NeedsRepair}` seen; cleared by `Paired`, `Unpaired` and `Ready`.
    pub fn needs_repair(&self) -> bool {
        self.repair
    }

    /// The notices raised since the last call, oldest first.
    pub fn take_notices(&mut self) -> Vec<Notice> {
        std::mem::take(&mut self.notices)
    }

    /// Forgets transfers that were still going (their result will not come).
    fn drop_file_progress(&mut self) {
        for slot in [&mut self.file_out, &mut self.file_in] {
            if slot.as_ref().is_some_and(FileStatus::in_progress) {
                *slot = None;
            }
        }
    }

    /// Tray lines for the file transfers worth showing now: sending first, then receiving.
    pub fn file_lines(&self, lang: Lang, now: Instant) -> Vec<String> {
        [(FileDir::Send, &self.file_out), (FileDir::Recv, &self.file_in)]
            .into_iter()
            .filter_map(|(dir, slot)| slot.as_ref()?.line(dir, lang, now))
            .collect()
    }

    /// Whether "Cancel transfer" has anything to cancel: a batch is on its way in or out.
    pub fn can_cancel_files(&self) -> bool {
        self.engine_running && [&self.file_out, &self.file_in].into_iter().flatten().any(FileStatus::in_progress)
    }

    /// Whether "Send files…" can do anything now: a connected, unpaused device and nothing
    /// still on its way out.
    pub fn can_send_file(&self) -> bool {
        self.engine_running
            && self.peer.is_some()
            && !self.repair
            && matches!(self.state, Some(State::Connected | State::Forwarding | State::Controlled))
            && !self.file_out.as_ref().is_some_and(FileStatus::in_progress)
    }

    /// Whether the other computer's Ctrl+Alt+Del screen can be asked for now: a reachable
    /// Windows peer, with sharing on.
    pub fn can_send_secure_attention(&self) -> bool {
        self.engine_running
            && self.sharing
            && !self.repair
            && self.peer.as_ref().is_some_and(|p| p.os == Os::Windows)
            && matches!(self.state, Some(State::Connected | State::Forwarding | State::Controlled))
    }

    pub fn push_log(&mut self, line: String) {
        if self.log.len() >= MAX_LOG_LINES {
            self.log.pop_front();
        }
        self.log.push_back(line);
    }
}

/// Where a hidden window reopens: the unfinished guide (permissions, then finding a
/// device), otherwise the settings.
pub fn reopen_screen(permissions_ok: bool, has_peer: bool) -> Screen {
    if !permissions_ok {
        Screen::Onboarding(Step::Permissions)
    } else if !has_peer {
        Screen::Onboarding(Step::FindDevice)
    } else {
        Screen::Settings(Tab::Layout)
    }
}

/// What the code boxes keep of typed text: ASCII digits only, at most 6.
pub fn code_input_filter(s: &str) -> String {
    s.chars().filter(char::is_ascii_digit).take(6).collect()
}

/// "ip", "ip:port" or "[v6]:port" → "ip:port" (port 24800 when absent). Host names are refused.
pub fn parse_manual_addr(s: &str) -> Option<String> {
    let s = s.trim();
    let addr = match s.parse::<SocketAddr>() {
        Ok(a) => a,
        Err(_) => SocketAddr::new(s.parse::<IpAddr>().ok()?, DEFAULT_PORT),
    };
    (addr.port() != 0).then(|| addr.to_string())
}

/// The first 6 characters of a device id, shown next to names so two screens can be matched.
pub fn short_id(id: &str) -> String {
    id.chars().take(6).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Settings;
    use crate::input::Edge;
    use crate::ipc::{BatchResult, Command as C, Event as E, FileDir, FileState, State};
    use crate::protocol::Os;
    use std::time::{Duration, Instant};

    const A: &str = "aaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbb";

    fn prefs() -> Prefs {
        Prefs::of(&Settings::default())
    }
    fn peer(id: &str, name: &str) -> PeerSummary {
        PeerSummary { id: id.into(), name: name.into(), os: Os::Windows, edge: Edge::Right }
    }
    fn found(id: &str, name: &str, addr: &str) -> E {
        E::Found { id: id.into(), name: name.into(), os: Os::Windows, addr: addr.into() }
    }
    fn secs(t0: Instant, n: u64) -> Instant {
        t0 + Duration::from_secs(n)
    }
    /// A model whose engine has started.
    fn running(peer: Option<PeerSummary>, t0: Instant) -> Model {
        let mut m = Model::new(prefs(), peer, true);
        m.act(Action::EngineStarted, t0);
        m
    }
    /// A dialer waiting for the code from `회사 PC` (A).
    fn needs_code(t0: Instant) -> Model {
        let mut m = running(None, t0);
        m.apply(found(A, "회사 PC", "10.0.0.2:24800"), t0);
        m.act(Action::PickDevice(A.into()), t0);
        m.apply(E::PairNeedsCode { peer_name: "회사 PC".into() }, t0);
        m
    }

    #[test]
    fn reopen_screen_cases() {
        assert_eq!(reopen_screen(false, true), Screen::Onboarding(Step::Permissions));
        assert_eq!(reopen_screen(false, false), Screen::Onboarding(Step::Permissions));
        assert_eq!(reopen_screen(true, false), Screen::Onboarding(Step::FindDevice));
        assert_eq!(reopen_screen(true, true), Screen::Settings(Tab::Layout));
    }

    #[test]
    fn reopen_from_hidden() {
        let t0 = Instant::now();
        // Guide closed on step 1: back to it.
        let mut m = Model::new(prefs(), None, false);
        m.act(Action::CloseWindow, t0);
        m.act(Action::Reopen { permissions_ok: false }, t0);
        assert_eq!(m.screen, Screen::Onboarding(Step::Permissions));
        // No peer yet: the device list, with pairing mode on.
        let mut m = running(None, t0);
        m.act(Action::CloseWindow, t0);
        assert_eq!(m.act(Action::Reopen { permissions_ok: true }, t0), vec![C::PairingMode { on: true }]);
        assert_eq!(m.screen, Screen::Onboarding(Step::FindDevice));
        // Paired: the settings.
        let mut m = running(Some(peer(B, "맥북")), t0);
        assert_eq!(m.act(Action::Reopen { permissions_ok: true }, t0), vec![]);
        assert_eq!(m.screen, Screen::Settings(Tab::Layout));
        // Already shown: unchanged.
        let mut m = running(None, t0);
        assert_eq!(m.act(Action::Reopen { permissions_ok: true }, t0), vec![]);
        assert_eq!(m.screen, Screen::Onboarding(Step::FindDevice));
    }

    /// I-3: with an error (broken config, engine keeps crashing) a reopen lands on the
    /// troubleshooting tab even before the first pairing; the guide can open it too.
    #[test]
    fn reopen_with_error_opens_troubleshoot() {
        let t0 = Instant::now();
        let mut m = Model::new(prefs(), None, true); // engine not running (broken config)
        m.error = Some("config.toml: bad".into());
        m.act(Action::CloseWindow, t0);
        m.act(Action::Reopen { permissions_ok: true }, t0);
        assert_eq!(m.screen, Screen::Settings(Tab::Troubleshoot));
        let mut m = running(None, t0);
        m.error = Some("engine keeps stopping".into());
        m.act(Action::CloseWindow, t0);
        assert_eq!(m.act(Action::Reopen { permissions_ok: true }, t0), vec![]);
        assert_eq!(m.screen, Screen::Settings(Tab::Troubleshoot));
        // Permissions still come first.
        let mut m = Model::new(prefs(), None, false);
        m.error = Some("x".into());
        m.act(Action::CloseWindow, t0);
        m.act(Action::Reopen { permissions_ok: false }, t0);
        assert_eq!(m.screen, Screen::Onboarding(Step::Permissions));
        // The guide's troubleshooting link leaves the pairing session.
        let mut m = running(None, t0);
        assert_eq!(m.act(Action::OpenSettings(Tab::Troubleshoot), t0), vec![C::PairingMode { on: false }]);
        assert_eq!(m.screen, Screen::Settings(Tab::Troubleshoot));
    }

    #[test]
    fn startup_screens() {
        assert_eq!(Model::new(prefs(), None, false).screen, Screen::Onboarding(Step::Permissions));
        assert_eq!(Model::new(prefs(), None, true).screen, Screen::Onboarding(Step::FindDevice));
        assert_eq!(Model::new(prefs(), Some(peer(B, "맥북")), true).screen, Screen::Hidden);
        assert_eq!(Model::new(prefs(), Some(peer(B, "맥북")), false).screen, Screen::Onboarding(Step::Permissions));
    }

    #[test]
    fn find_screen_toggles_pairing_mode() {
        let t0 = Instant::now();
        let mut m = Model::new(prefs(), None, true);
        assert_eq!(m.act(Action::EngineStarted, t0), vec![C::PairingMode { on: true }]);
        assert_eq!(m.act(Action::CloseWindow, t0), vec![C::PairingMode { on: false }]);
        assert_eq!(m.screen, Screen::Hidden);
        // With a peer the engine starts with nothing to send.
        let mut m = Model::new(prefs(), Some(peer(B, "맥북")), true);
        assert_eq!(m.act(Action::EngineStarted, t0), vec![]);
    }

    #[test]
    fn ready_and_log_before_ready() {
        let t0 = Instant::now();
        let mut m = running(None, t0);
        m.apply(E::Log { line: "identity.key corrupt".into() }, t0);
        m.apply(E::Ready { device_id: A.into(), device_name: "맥북".into(), peer: None }, t0);
        assert_eq!(m.me, Some((A.to_string(), "맥북".to_string())));
        assert_eq!(m.log.back().map(String::as_str), Some("identity.key corrupt"));
    }

    #[test]
    fn dialer_flow() {
        let t0 = Instant::now();
        let mut m = running(None, t0);
        m.apply(found(A, "회사 PC", "10.0.0.2:24800"), t0);
        assert_eq!(m.act(Action::PickDevice(A.into()), t0), vec![C::Pair { id: Some(A.into()), addr: None }]);
        assert_eq!(m.pairing, Pairing::Dialing { name: "회사 PC".into() });
        m.apply(E::PairNeedsCode { peer_name: "회사 PC".into() }, t0);
        assert_eq!(m.screen, Screen::Onboarding(Step::EnterCode));
        assert_eq!(m.take_commands(), vec![]);
        assert_eq!(m.act(Action::CodeChanged("481 9".into()), t0), vec![]);
        assert_eq!(m.act(Action::CodeChanged("481 920".into()), t0), vec![C::EnterCode { code: "481920".into() }]);
        m.apply(E::PairResult { ok: false, error: Some("wrong_code".into()) }, t0);
        assert_eq!(
            m.pairing,
            Pairing::NeedsCode { name: "회사 PC".into(), error: Some(T::ErrWrongCode), submitted: false }
        );
        assert_eq!(m.screen, Screen::Onboarding(Step::EnterCode));
        m.apply(E::PairResult { ok: true, error: None }, t0);
        assert_eq!(m.screen, Screen::Onboarding(Step::EnterCode));
        m.apply(E::Paired { peer: peer(A, "회사 PC") }, t0);
        assert_eq!(m.screen, Screen::Onboarding(Step::Layout));
        assert_eq!(m.peer, Some(peer(A, "회사 PC")));
        assert_eq!(m.pairing, Pairing::Idle);
        assert_eq!(m.take_commands(), vec![C::PairingMode { on: false }]);
    }

    #[test]
    fn submit_once() {
        let t0 = Instant::now();
        let mut m = needs_code(t0);
        assert_eq!(m.act(Action::CodeChanged("481920".into()), t0), vec![C::EnterCode { code: "481920".into() }]);
        assert_eq!(m.act(Action::CodeChanged("481920".into()), t0), vec![]);
        m.apply(E::PairResult { ok: false, error: Some("wrong_code".into()) }, t0);
        assert_eq!(m.act(Action::CodeChanged("111111".into()), t0), vec![C::EnterCode { code: "111111".into() }]);
    }

    #[test]
    fn responder_flow() {
        let t0 = Instant::now();
        let mut m = running(None, t0);
        m.apply(E::PairCode { code: "012345".into(), peer_name: "맥북".into() }, t0);
        assert_eq!(m.screen, Screen::Onboarding(Step::ShowCode));
        assert_eq!(m.pairing, Pairing::ShowingCode { code: "012345".into(), name: "맥북".into(), notice: None });
        assert_eq!(m.take_commands(), vec![]);
        m.apply(E::Paired { peer: peer(B, "맥북") }, t0);
        assert_eq!(m.screen, Screen::Onboarding(Step::Layout));
        assert_eq!(m.take_commands(), vec![C::PairingMode { on: false }]);
    }

    /// I-2: a wrong code typed on the other computer is only a note on the responder: the
    /// same code stays up; too many attempts still end the screen.
    #[test]
    fn responder_wrong_code_keeps_code() {
        let t0 = Instant::now();
        let mut m = running(None, t0);
        m.apply(E::PairCode { code: "012345".into(), peer_name: "맥북".into() }, t0);
        m.apply(E::PairResult { ok: false, error: Some("wrong_code".into()) }, t0);
        assert_eq!(m.screen, Screen::Onboarding(Step::ShowCode));
        assert_eq!(
            m.pairing,
            Pairing::ShowingCode { code: "012345".into(), name: "맥북".into(), notice: Some(T::PeerWrongCode) }
        );
        assert_eq!(m.take_commands(), vec![]);
        m.apply(E::PairResult { ok: false, error: Some("too_many_attempts".into()) }, t0);
        assert_eq!(m.screen, Screen::Onboarding(Step::FindDevice));
        assert_eq!(m.pairing, Pairing::Failed { error: T::ErrTooMany, name: "맥북".into() });
    }

    #[test]
    fn pair_code_ignored_off_find_screen() {
        let t0 = Instant::now();
        let mut m = running(Some(peer(B, "맥북")), t0);
        m.apply(E::PairCode { code: "012345".into(), peer_name: "x".into() }, t0);
        assert_eq!(m.screen, Screen::Hidden);
        assert_eq!(m.pairing, Pairing::Idle);
    }

    #[test]
    fn too_many_attempts_back_to_list() {
        let t0 = Instant::now();
        let mut m = needs_code(t0);
        m.apply(E::PairResult { ok: false, error: Some("too_many_attempts".into()) }, t0);
        assert_eq!(m.pairing, Pairing::Failed { error: T::ErrTooMany, name: "회사 PC".into() });
        assert_eq!(m.screen, Screen::Onboarding(Step::FindDevice));
        assert_eq!(m.take_commands(), vec![]);

        let mut m = running(None, t0);
        m.apply(E::PairCode { code: "012345".into(), peer_name: "맥북".into() }, t0);
        m.apply(E::PairingModeOff { reason: "too_many_attempts".into() }, t0);
        assert!(matches!(m.pairing, Pairing::Failed { error: T::ErrTooMany, .. }));
        assert_eq!(m.screen, Screen::Onboarding(Step::FindDevice));
        assert_eq!(m.act(Action::RetryPairingMode, t0), vec![C::PairingMode { on: true }]);
        assert_eq!(m.pairing, Pairing::Idle);
    }

    #[test]
    fn failed_names_picked_device() {
        let t0 = Instant::now();
        for (e, t) in [("rejected", T::ErrRejected), ("unreachable", T::ErrUnreachable), ("version", T::ErrVersion)] {
            let mut m = running(None, t0);
            m.apply(found(A, "회사 PC", "10.0.0.2:24800"), t0);
            m.act(Action::PickDevice(A.into()), t0);
            m.apply(E::PairResult { ok: false, error: Some(e.into()) }, t0);
            assert_eq!(m.pairing, Pairing::Failed { error: t, name: "회사 PC".into() });
            assert_eq!(m.screen, Screen::Onboarding(Step::FindDevice));
        }
    }

    #[test]
    fn close_during_pairing_cancels() {
        let t0 = Instant::now();
        let mut m = needs_code(t0);
        assert_eq!(m.act(Action::CloseWindow, t0), vec![C::CancelPair, C::PairingMode { on: false }]);
        assert_eq!(m.pairing, Pairing::Idle);
        let mut m = running(None, t0);
        m.apply(E::PairCode { code: "012345".into(), peer_name: "맥북".into() }, t0);
        assert_eq!(m.act(Action::CloseWindow, t0), vec![C::PairingMode { on: false }]);
        assert_eq!(m.screen, Screen::Hidden);
    }

    #[test]
    fn cancel_button_stays_in_onboarding() {
        let t0 = Instant::now();
        let mut m = needs_code(t0);
        assert_eq!(m.act(Action::CancelPairing, t0), vec![C::CancelPair]);
        assert_eq!(m.screen, Screen::Onboarding(Step::FindDevice));
        assert_eq!(m.pairing, Pairing::Idle);

        let mut m = running(None, t0);
        m.apply(found(A, "회사 PC", "10.0.0.2:24800"), t0);
        m.act(Action::PickDevice(A.into()), t0);
        assert_eq!(m.act(Action::CancelPairing, t0), vec![C::CancelPair]);
        assert_eq!(m.pairing, Pairing::Idle);
        // The engine's "cancelled" result for our own cancel shows no error.
        m.apply(E::PairResult { ok: false, error: Some("cancelled".into()) }, t0);
        assert_eq!(m.pairing, Pairing::Idle);

        let mut m = running(None, t0);
        m.apply(E::PairCode { code: "012345".into(), peer_name: "맥북".into() }, t0);
        assert_eq!(m.act(Action::CancelPairing, t0), vec![C::PairingMode { on: false }, C::PairingMode { on: true }]);
        assert_eq!(m.screen, Screen::Onboarding(Step::FindDevice));
        assert_eq!(m.pairing, Pairing::Idle);
    }

    #[test]
    fn replace_requires_confirm() {
        let t0 = Instant::now();
        let mut m = running(Some(peer(B, "맥북")), t0);
        m.act(Action::NewDevice, t0);
        assert_eq!(m.confirm, Some(Confirm::Replace { new_id: None, new_addr: None }));
        assert_eq!(m.screen, Screen::Hidden);
        assert_eq!(m.act(Action::ConfirmYes, t0), vec![C::PairingMode { on: true }]);
        assert_eq!(m.screen, Screen::Onboarding(Step::FindDevice));
        assert_eq!(m.confirm, None);

        // On the list without that approval (the engine reported a stored peer while it was
        // open), picking another device asks first.
        let mut m = running(None, t0);
        m.apply(E::Ready { device_id: "me".into(), device_name: "맥북".into(), peer: Some(peer(B, "회사 PC")) }, t0);
        m.apply(found(A, "거실 PC", "10.0.0.2:24800"), t0);
        assert_eq!(m.act(Action::PickDevice(A.into()), t0), vec![]);
        assert_eq!(m.confirm, Some(Confirm::Replace { new_id: Some(A.into()), new_addr: None }));
        assert_eq!(m.act(Action::ConfirmYes, t0), vec![C::Pair { id: Some(A.into()), addr: None }]);
        assert_eq!(m.pairing, Pairing::Dialing { name: "거실 PC".into() });

        m.act(Action::CancelPairing, t0);
        assert_eq!(m.act(Action::ManualAddr("10.0.0.7".into()), t0), vec![]);
        assert!(matches!(m.confirm, Some(Confirm::Replace { new_id: None, new_addr: Some(_) })));
        assert_eq!(m.act(Action::ConfirmNo, t0), vec![]);
        assert_eq!(m.confirm, None);
        assert_eq!(m.pairing, Pairing::Idle);
        // The stored peer itself needs no confirmation.
        assert_eq!(m.act(Action::PickDevice(B.into()), t0), vec![C::Pair { id: Some(B.into()), addr: None }]);
    }

    #[test]
    fn new_device_confirms_once() {
        let t0 = Instant::now();
        let mut m = running(Some(peer(B, "맥북")), t0);
        m.act(Action::NewDevice, t0);
        m.act(Action::ConfirmYes, t0);
        m.apply(found(A, "회사 PC", "10.0.0.2:24800"), t0);
        assert_eq!(m.act(Action::PickDevice(A.into()), t0), vec![C::Pair { id: Some(A.into()), addr: None }]);
        assert_eq!(m.confirm, None);
        // Back to the list after a failure: still the same approved session.
        m.apply(E::PairResult { ok: false, error: Some("rejected".into()) }, t0);
        assert_eq!(
            m.act(Action::ManualAddr("10.0.0.7".into()), t0),
            vec![C::Pair { id: None, addr: Some("10.0.0.7:24800".into()) }]
        );
        // Leaving the list ends the approval.
        m.act(Action::CloseWindow, t0);
        m.act(Action::OpenSettings(Tab::Layout), t0);
        m.act(Action::NewDevice, t0);
        assert_eq!(m.confirm, Some(Confirm::Replace { new_id: None, new_addr: None }));
    }

    #[test]
    fn repair_does_not_ask_replace() {
        let t0 = Instant::now();
        let mut m = running(Some(peer(B, "맥북")), t0);
        m.apply(E::TrustBroken { peer_id: B.into() }, t0);
        m.act(Action::Repair, t0);
        m.apply(found(A, "맥북", "10.0.0.2:24800"), t0);
        assert_eq!(m.act(Action::PickDevice(A.into()), t0), vec![C::Pair { id: Some(A.into()), addr: None }]);
        assert_eq!(m.confirm, None);
    }

    #[test]
    fn actions_while_engine_stopped_change_nothing() {
        let t0 = Instant::now();
        // Dialing is not started.
        let mut m = running(None, t0);
        m.apply(found(A, "회사 PC", "10.0.0.2:24800"), t0);
        m.act(Action::EngineExited { permissions_ok: true }, t0);
        m.apply(found(A, "회사 PC", "10.0.0.2:24800"), t0);
        assert_eq!(m.act(Action::PickDevice(A.into()), t0), vec![]);
        assert_eq!(m.act(Action::ManualAddr("10.0.0.7".into()), t0), vec![]);
        assert_eq!(m.pairing, Pairing::Idle);

        // The edge stays as the engine knows it.
        let mut m = running(Some(peer(B, "맥북")), t0);
        m.act(Action::EngineExited { permissions_ok: true }, t0);
        assert_eq!(m.act(Action::SetEdge(Edge::Left), t0), vec![]);
        assert_eq!(m.peer.as_ref().unwrap().edge, Edge::Right);

        // A confirmed unpair is not consumed: the question stays pending until the engine is back.
        assert_eq!(m.act(Action::AskUnpair, t0), vec![]);
        assert_eq!(m.act(Action::ConfirmYes, t0), vec![]);
        assert_eq!(m.confirm, Some(Confirm::Unpair));
        m.act(Action::EngineStarted, t0);
        assert_eq!(m.act(Action::ConfirmYes, t0), vec![C::Unpair]);

        // An engine exit drops a pending question.
        m.act(Action::AskUnpair, t0);
        m.act(Action::EngineExited { permissions_ok: true }, t0);
        assert_eq!(m.confirm, None);

        // A code is not marked submitted.
        let mut m = needs_code(t0);
        m.engine_running = false; // the exit event itself resets pairing; test the gate alone
        assert_eq!(m.act(Action::CodeChanged("481920".into()), t0), vec![]);
        assert!(matches!(m.pairing, Pairing::NeedsCode { submitted: false, .. }));
    }

    #[test]
    fn manual_addr_action() {
        let t0 = Instant::now();
        let mut m = running(None, t0);
        assert_eq!(m.act(Action::ManualAddr("pc.local".into()), t0), vec![]);
        assert_eq!(
            m.act(Action::ManualAddr(" 10.0.0.9 ".into()), t0),
            vec![C::Pair { id: None, addr: Some("10.0.0.9:24800".into()) }]
        );
        assert_eq!(m.pairing, Pairing::Dialing { name: "10.0.0.9:24800".into() });
    }

    #[test]
    fn unpair_confirm() {
        let t0 = Instant::now();
        let mut m = running(Some(peer(B, "맥북")), t0);
        assert_eq!(m.act(Action::AskUnpair, t0), vec![]);
        assert_eq!(m.confirm, Some(Confirm::Unpair));
        assert_eq!(m.act(Action::ConfirmYes, t0), vec![C::Unpair]);
        assert_eq!(m.confirm, None);
    }

    #[test]
    fn repair_flow() {
        let t0 = Instant::now();
        let mut m = running(Some(peer(B, "맥북")), t0);
        assert!(!m.needs_repair());
        m.apply(E::TrustBroken { peer_id: B.into() }, t0);
        assert!(m.needs_repair());
        assert_eq!(m.act(Action::Repair, t0), vec![C::PairingMode { on: true }]);
        assert_eq!(m.screen, Screen::Onboarding(Step::FindDevice));
        m.apply(E::Paired { peer: peer(B, "맥북") }, t0);
        assert!(!m.needs_repair());

        let mut m = running(Some(peer(B, "맥북")), t0);
        m.apply(E::Status { state: State::NeedsRepair }, t0);
        assert!(m.needs_repair());
        m.apply(E::Unpaired, t0);
        assert!(!m.needs_repair());
    }

    #[test]
    fn layout_events() {
        let t0 = Instant::now();
        let mut m = running(Some(peer(B, "맥북")), t0);
        m.apply(E::LayoutChanged { edge: Edge::Top }, t0);
        assert_eq!(m.peer.as_ref().unwrap().edge, Edge::Top);
        assert_eq!(m.act(Action::SetEdge(Edge::Left), t0), vec![C::SetEdge { edge: Edge::Left }]);
        assert_eq!(m.peer.as_ref().unwrap().edge, Edge::Left);
    }

    #[test]
    fn unpaired_from_layout_returns_to_find() {
        let t0 = Instant::now();
        let mut m = running(None, t0);
        m.apply(E::Paired { peer: peer(B, "맥북") }, t0);
        assert_eq!(m.take_commands(), vec![C::PairingMode { on: false }]);
        m.apply(E::Unpaired, t0);
        assert_eq!(m.peer, None);
        assert_eq!(m.screen, Screen::Onboarding(Step::FindDevice));
        assert_eq!(m.take_commands(), vec![C::PairingMode { on: true }]);

        // Elsewhere the screen stays.
        let mut m = running(Some(peer(B, "맥북")), t0);
        m.act(Action::OpenSettings(Tab::Layout), t0);
        m.apply(E::Unpaired, t0);
        assert_eq!(m.screen, Screen::Settings(Tab::Layout));
    }

    #[test]
    fn finish_and_settings() {
        let t0 = Instant::now();
        let mut m = running(None, t0);
        assert_eq!(m.act(Action::OpenSettings(Tab::General), t0), vec![C::PairingMode { on: false }]);
        assert_eq!(m.screen, Screen::Settings(Tab::General));
        assert_eq!(m.act(Action::FinishOnboarding, t0), vec![]);
        assert_eq!(m.screen, Screen::Hidden);
    }

    #[test]
    fn found_list_dedup_sorted() {
        let t0 = Instant::now();
        let mut m = running(None, t0);
        m.apply(found(B, "B-PC", "10.0.0.2:24800"), t0);
        m.apply(found(A, "A-PC", "10.0.0.3:24800"), t0);
        m.apply(found(B, "B-PC", "10.0.0.9:24800"), t0);
        let names: Vec<_> = m.found.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["A-PC", "B-PC"]);
        assert_eq!(m.found[1].addr, "10.0.0.9:24800");
        m.apply(E::Lost { id: A.into() }, t0);
        assert_eq!(m.found.len(), 1);
        assert_eq!(m.found[0].id, B);
    }

    #[test]
    fn sharing_toggle() {
        let t0 = Instant::now();
        let mut m = running(Some(peer(B, "맥북")), t0);
        assert_eq!(m.act(Action::SetSharing(false), t0), vec![C::SetSharing { on: false }]);
        assert!(!m.sharing);
        // A restarted engine is told sharing is off.
        m.act(Action::EngineExited { permissions_ok: true }, t0);
        assert_eq!(m.act(Action::EngineStarted, t0), vec![C::SetSharing { on: false }]);
    }

    #[test]
    fn prefs_route_by_engine_state() {
        let t0 = Instant::now();
        let mut m = running(Some(peer(B, "맥북")), t0);
        let p2 = Prefs { device_name: "거실".into(), ..prefs() };
        assert_eq!(m.act(Action::SetPrefs(p2.clone()), t0), vec![C::UpdatePrefs { prefs: p2 }]);
        assert_eq!(m.act(Action::RecordHotkey(true), t0), vec![C::RecordingHotkey { on: true }]);
        assert_eq!(m.act(Action::RecordHotkey(false), t0), vec![C::RecordingHotkey { on: false }]);
        m.act(Action::EngineExited { permissions_ok: true }, t0);
        let p3 = Prefs { clipboard: false, ..prefs() };
        assert_eq!(m.act(Action::SetPrefs(p3.clone()), t0), vec![]);
        assert_eq!(m.prefs, p3);
    }

    #[test]
    fn engine_exit_resets_state() {
        let t0 = Instant::now();
        let mut m = needs_code(t0);
        m.apply(E::Ready { device_id: A.into(), device_name: "맥북".into(), peer: None }, t0);
        m.apply(E::Status { state: State::Connected }, t0);
        assert!(!m.found.is_empty());
        assert_eq!(m.act(Action::EngineExited { permissions_ok: false }, t0), vec![]);
        assert_eq!(m.state, None);
        assert!(m.found.is_empty());
        assert_eq!(m.pairing, Pairing::Idle);
        assert!(!m.engine_running);
        assert!(m.me.is_some());
        assert_eq!(m.screen, Screen::Onboarding(Step::Permissions));

        // Permissions fine: a code screen falls back to the list, which re-enables pairing mode on restart.
        let mut m = needs_code(t0);
        m.act(Action::EngineExited { permissions_ok: true }, t0);
        assert_eq!(m.screen, Screen::Onboarding(Step::FindDevice));
        assert_eq!(m.act(Action::EngineStarted, t0), vec![C::PairingMode { on: true }]);
    }

    /// I-6: the shell marks the model down as soon as the engine exits (before the
    /// permission probe returns), so prefs set meanwhile are saved directly; a failed
    /// probe then moves to the permissions step.
    #[test]
    fn engine_exit_then_probe() {
        let t0 = Instant::now();
        let mut m = running(Some(peer(B, "맥북")), t0);
        m.apply(E::Status { state: State::Connected }, t0);
        assert_eq!(m.act(Action::EngineExited { permissions_ok: true }, t0), vec![]);
        assert!(!m.engine_running);
        let mut p = prefs();
        p.clipboard = false;
        assert_eq!(m.act(Action::SetPrefs(p.clone()), t0), vec![], "no engine: the shell writes config.toml");
        assert_eq!(m.prefs, p);
        assert_eq!(m.act(Action::EngineExited { permissions_ok: false }, t0), vec![]);
        assert_eq!(m.screen, Screen::Onboarding(Step::Permissions));
    }

    /// M-2: a restarted engine reports its own state; an old repair flag does not survive it.
    #[test]
    fn repair_flag_reset_by_ready() {
        let t0 = Instant::now();
        let mut m = running(Some(peer(B, "맥북")), t0);
        m.apply(E::TrustBroken { peer_id: B.into() }, t0);
        assert!(m.needs_repair());
        m.act(Action::EngineExited { permissions_ok: true }, t0);
        m.act(Action::EngineStarted, t0);
        m.apply(E::Ready { device_id: A.into(), device_name: "맥북".into(), peer: Some(peer(B, "맥북")) }, t0);
        m.apply(E::Status { state: State::Connected }, t0);
        assert!(!m.needs_repair());
        // Still broken after the restart: the engine says so again.
        m.apply(E::Status { state: State::NeedsRepair }, t0);
        assert!(m.needs_repair());
    }

    #[test]
    fn permissions_ok_moves_on() {
        let t0 = Instant::now();
        let mut m = Model::new(prefs(), None, false);
        assert_eq!(m.act(Action::PermissionsOk, t0), vec![]);
        assert_eq!(m.screen, Screen::Onboarding(Step::FindDevice));
        let mut m = Model::new(prefs(), Some(peer(B, "맥북")), false);
        m.act(Action::PermissionsOk, t0);
        assert_eq!(m.screen, Screen::Hidden);
    }

    #[test]
    fn hints() {
        let t0 = Instant::now();
        let mut m = running(None, t0);
        assert_eq!(m.hint(secs(t0, 9)), None);
        assert_eq!(m.hint(secs(t0, 10)), Some(T::NoDevicesYet));
        m.apply(found(A, "회사 PC", "10.0.0.2:24800"), t0);
        assert_eq!(m.hint(secs(t0, 10)), None);

        let mut m = running(Some(peer(B, "맥북")), t0);
        m.apply(E::Status { state: State::Connecting }, t0);
        assert_eq!(m.hint(secs(t0, 29)), None);
        assert_eq!(m.hint(secs(t0, 30)), Some(T::SlowConnecting));
        // A repeated Connecting does not restart the clock.
        m.apply(E::Status { state: State::Connecting }, secs(t0, 20));
        assert_eq!(m.hint(secs(t0, 30)), Some(T::SlowConnecting));
        m.apply(E::Status { state: State::Connected }, secs(t0, 31));
        assert_eq!(m.hint(secs(t0, 40)), None);
    }

    #[test]
    fn code_input_filter_cases() {
        assert_eq!(code_input_filter("48 19-20"), "481920");
        assert_eq!(code_input_filter("４８１"), "");
        assert_eq!(code_input_filter("12345678"), "123456");
        assert_eq!(code_input_filter("a1b2"), "12");
    }

    #[test]
    fn manual_addr() {
        assert_eq!(parse_manual_addr("192.168.0.5").as_deref(), Some("192.168.0.5:24800"));
        assert_eq!(parse_manual_addr("192.168.0.5:25000").as_deref(), Some("192.168.0.5:25000"));
        assert_eq!(parse_manual_addr("[fe80::1]:24800").as_deref(), Some("[fe80::1]:24800"));
        assert_eq!(parse_manual_addr("fe80::1").as_deref(), Some("[fe80::1]:24800"));
        assert_eq!(parse_manual_addr("pc.local"), None);
        assert_eq!(parse_manual_addr(""), None);
    }

    #[test]
    fn short_id_cases() {
        assert_eq!(short_id("a1b2c3d4e5"), "a1b2c3");
        assert_eq!(short_id("abc"), "abc");
    }

    #[test]
    fn log_ring() {
        let mut m = Model::new(prefs(), None, true);
        for i in 0..600 {
            m.push_log(format!("line {i}"));
        }
        assert_eq!(m.log.len(), 500);
        assert_eq!(m.log.front().map(String::as_str), Some("line 100"));
        assert_eq!(m.log.back().map(String::as_str), Some("line 599"));
    }

    fn file_ev(dir: FileDir, name: &str, state: FileState) -> E {
        E::File { dir, name: name.into(), state, index: 1, count: 1 }
    }

    fn progress_at(dir: FileDir, name: &str, index: u32, count: u32, done: u64) -> E {
        E::File { dir, name: name.into(), state: FileState::Progress { done, total: 100 }, index, count }
    }

    fn batch_ev(dir: FileDir, name: &str, folder: bool, c: (u32, u32, u32), result: BatchResult) -> E {
        E::Batch { dir, name: name.into(), folder, count: c.0, ok: c.1, failed: c.2, result, clip: false, drag: false }
    }

    fn done_at(path: &str) -> BatchResult {
        BatchResult::Done { path: Some(path.into()) }
    }

    fn failed(reason: &str) -> BatchResult {
        BatchResult::Failed { reason: reason.into() }
    }

    #[test]
    fn file_events_update_the_status_and_clear_on_disconnect() {
        let t0 = Instant::now();
        let mut m = running(Some(peer(A, "회사 PC")), t0);
        m.apply(E::Status { state: State::Connected }, t0);
        m.apply(file_ev(FileDir::Send, "a.pdf", FileState::Progress { done: 1, total: 4 }), t0);
        m.apply(file_ev(FileDir::Recv, "b.pdf", FileState::Progress { done: 2, total: 4 }), t0);
        assert!(m.file_out.is_some() && m.file_in.is_some());
        m.apply(E::Status { state: State::Connecting }, t0);
        assert!(m.file_out.is_none() && m.file_in.is_none(), "progress of a lost connection is dropped");
        // A finished transfer stays shown even if the connection state changes.
        m.apply(E::Status { state: State::Connected }, t0);
        m.apply(batch_ev(FileDir::Send, "a.pdf", false, (1, 1, 0), BatchResult::Done { path: None }), t0);
        m.apply(E::Status { state: State::Connecting }, t0);
        assert!(m.file_out.is_some());
        m.apply(file_ev(FileDir::Recv, "b.pdf", FileState::Progress { done: 2, total: 4 }), t0);
        m.act(Action::EngineExited { permissions_ok: true }, t0);
        assert!(m.file_in.is_none(), "the engine is gone");
    }

    #[test]
    fn file_lines_show_progress_percent_and_expire_after_ten_seconds() {
        use super::super::i18n::Lang::Ko;
        let t0 = Instant::now();
        let mut m = running(Some(peer(A, "회사 PC")), t0);
        assert!(m.file_lines(Ko, t0).is_empty());
        m.apply(file_ev(FileDir::Recv, "문서.pdf", FileState::Progress { done: 42, total: 100 }), t0);
        assert_eq!(m.file_lines(Ko, secs(t0, 60)), ["받는 중: 문서.pdf · 42%"], "progress never expires by itself");
        m.apply(batch_ev(FileDir::Recv, "문서.pdf", false, (1, 1, 0), done_at("/d/문서.pdf")), t0);
        assert_eq!(m.file_lines(Ko, secs(t0, 9)), ["받았어요: 문서.pdf"]);
        assert!(m.file_lines(Ko, secs(t0, 11)).is_empty());
        m.apply(batch_ev(FileDir::Send, "a.pdf", false, (0, 0, 0), failed("too_large")), t0);
        assert_eq!(
            m.file_lines(Ko, t0),
            ["보내지 못함: a.pdf · 파일이 너무 커요 (최대 256MB)", "받았어요: 문서.pdf"],
            "sending first, then receiving"
        );
        m.apply(file_ev(FileDir::Send, "z", FileState::Progress { done: 0, total: 0 }), t0);
        assert_eq!(m.file_lines(Ko, t0)[0], "보내는 중: z · 0%", "an empty file does not divide by zero");
    }

    #[test]
    fn the_progress_line_shows_the_position_in_a_batch() {
        use super::super::i18n::Lang::{En, Ko};
        let t0 = Instant::now();
        let mut m = running(Some(peer(A, "회사 PC")), t0);
        m.apply(progress_at(FileDir::Recv, "a.jpg", 3, 12, 45), t0);
        assert_eq!(m.file_lines(Ko, t0), ["받는 중 3/12: a.jpg · 45%"]);
        m.apply(progress_at(FileDir::Send, "b.jpg", 1, 2, 0), t0);
        assert_eq!(m.file_lines(En, t0), ["Sending 1/2: b.jpg · 0%", "Receiving 3/12: a.jpg · 45%"]);
    }

    #[test]
    fn batch_titles_for_one_file_a_folder_and_many_files() {
        use super::super::i18n::Lang::{En, Ko};
        let b = |name: &str, folder, count, ok, failed| Batch { name: name.into(), folder, count, ok, failed };
        assert_eq!(b("a.jpg", false, 1, 1, 0).title(Ko), "a.jpg");
        assert_eq!(b("a.jpg", false, 12, 12, 0).title(Ko), "a.jpg 외 11개");
        assert_eq!(b("a.jpg", false, 12, 12, 0).title(En), "a.jpg and 11 more");
        assert_eq!(b("사진", true, 12, 12, 0).title(Ko), "사진 (12개)");
        assert_eq!(b("photos", true, 12, 12, 0).title(En), "photos (12 files)");
        assert_eq!(b("사진", true, 12, 11, 1).title(Ko), "사진 (11/12개, 1개 실패)");
        assert_eq!(b("photos", true, 12, 11, 1).title(En), "photos (11 of 12 files, 1 failed)");
        assert_eq!(b("빈 폴더", true, 0, 0, 0).title(Ko), "빈 폴더", "an empty folder is just its name");
    }

    #[test]
    fn can_send_file_needs_connection_no_pause_and_nothing_sending() {
        let t0 = Instant::now();
        let mut m = running(Some(peer(A, "회사 PC")), t0);
        assert!(!m.can_send_file(), "not connected yet");
        for ok in [State::Connected, State::Forwarding, State::Controlled] {
            m.apply(E::Status { state: ok }, t0);
            assert!(m.can_send_file(), "{ok:?}");
        }
        for no in [State::Searching, State::Connecting, State::Paused] {
            m.apply(E::Status { state: no }, t0);
            assert!(!m.can_send_file(), "{no:?}");
        }
        let mut broken = running(Some(peer(A, "회사 PC")), t0);
        broken.apply(E::Status { state: State::NeedsRepair }, t0);
        assert!(!broken.can_send_file());
        m.apply(E::Status { state: State::Connected }, t0);
        m.apply(file_ev(FileDir::Send, "a", FileState::Progress { done: 0, total: 9 }), t0);
        assert!(!m.can_send_file(), "one send at a time");
        m.apply(batch_ev(FileDir::Send, "a", false, (1, 1, 0), BatchResult::Done { path: None }), t0);
        assert!(m.can_send_file());
        m.act(Action::EngineExited { permissions_ok: true }, t0);
        assert!(!m.can_send_file());
    }

    #[test]
    fn cancelling_is_offered_only_while_something_moves() {
        let t0 = Instant::now();
        let mut m = running(Some(peer(A, "회사 PC")), t0);
        assert!(!m.can_cancel_files());
        m.apply(progress_at(FileDir::Recv, "a", 1, 2, 5), t0);
        assert!(m.can_cancel_files(), "the receiver can cancel too");
        m.apply(batch_ev(FileDir::Recv, "a", false, (2, 0, 0), BatchResult::Cancelled), t0);
        assert!(!m.can_cancel_files());
        m.apply(progress_at(FileDir::Send, "b", 1, 1, 5), t0);
        assert!(m.can_cancel_files());
        m.act(Action::EngineExited { permissions_ok: true }, t0);
        assert!(!m.can_cancel_files());
    }

    #[test]
    fn received_batch_is_remembered_for_the_tray() {
        let t0 = Instant::now();
        let mut m = running(Some(peer(A, "회사 PC")), t0);
        assert_eq!(m.last_received, None);
        m.apply(batch_ev(FileDir::Recv, "a.pdf", false, (1, 1, 0), done_at("/d/a.pdf")), t0);
        assert_eq!(m.last_received, Some(std::path::PathBuf::from("/d/a.pdf")));
        m.apply(batch_ev(FileDir::Send, "b.pdf", false, (1, 1, 0), BatchResult::Done { path: None }), t0);
        assert_eq!(m.last_received, Some(std::path::PathBuf::from("/d/a.pdf")), "sending does not replace it");
        m.apply(batch_ev(FileDir::Recv, "사진", true, (3, 3, 0), done_at("/d/사진")), t0);
        assert_eq!(m.last_received, Some(std::path::PathBuf::from("/d/사진")), "a folder: the folder itself");
        assert!(m.log.iter().any(|l| l.contains("a.pdf")), "the log notes the received file");
    }

    #[test]
    fn a_received_batch_raises_one_notice_and_progress_none() {
        let t0 = Instant::now();
        let mut m = running(Some(peer(A, "회사 PC")), t0);
        m.apply(progress_at(FileDir::Recv, "a.jpg", 1, 3, 10), t0);
        m.apply(progress_at(FileDir::Recv, "b.jpg", 2, 3, 10), t0);
        assert!(m.take_notices().is_empty(), "progress is not news, file after file");
        m.apply(batch_ev(FileDir::Recv, "사진", true, (3, 3, 0), done_at("/d/사진")), t0);
        let batch = Batch { name: "사진".into(), folder: true, count: 3, ok: 3, failed: 0 };
        assert_eq!(m.take_notices(), [Notice::Received { batch }]);
        assert!(m.take_notices().is_empty(), "taken once");
    }

    #[test]
    fn a_finished_send_cancel_and_pause_raise_no_notice() {
        let t0 = Instant::now();
        let mut m = running(Some(peer(A, "회사 PC")), t0);
        m.apply(batch_ev(FileDir::Send, "a.pdf", false, (1, 1, 0), BatchResult::Done { path: None }), t0);
        m.apply(batch_ev(FileDir::Recv, "a.pdf", false, (1, 0, 0), BatchResult::Cancelled), t0);
        m.apply(batch_ev(FileDir::Send, "a.pdf", false, (1, 0, 0), BatchResult::Cancelled), t0);
        m.apply(batch_ev(FileDir::Send, "a.pdf", false, (1, 0, 0), failed("paused")), t0);
        m.apply(batch_ev(FileDir::Recv, "a.pdf", false, (1, 0, 0), failed("paused")), t0);
        assert!(m.take_notices().is_empty());
        use super::super::i18n::Lang::Ko;
        m.apply(batch_ev(FileDir::Recv, "a.pdf", false, (1, 0, 0), BatchResult::Cancelled), t0);
        assert_eq!(
            m.file_lines(Ko, t0),
            ["보내지 못함: a.pdf · 일시 중지 중이에요", "받지 못함: a.pdf · 취소되었어요"],
            "the tray says so for a while"
        );
    }

    #[test]
    fn failures_raise_a_notice_with_the_reason() {
        let t0 = Instant::now();
        let mut m = running(Some(peer(A, "회사 PC")), t0);
        m.apply(batch_ev(FileDir::Send, "a.pdf", false, (0, 0, 0), failed("too_large")), t0);
        m.apply(batch_ev(FileDir::Recv, "사진", true, (12, 4, 0), failed("timeout")), t0);
        let a = Batch { name: "a.pdf".into(), folder: false, count: 0, ok: 0, failed: 0 };
        let b = Batch { name: "사진".into(), folder: true, count: 12, ok: 4, failed: 0 };
        assert_eq!(
            m.take_notices(),
            [
                Notice::Failed { dir: FileDir::Send, batch: a, reason: "too_large".into() },
                Notice::Failed { dir: FileDir::Recv, batch: b, reason: "timeout".into() },
            ]
        );
    }

    #[test]
    fn a_batch_where_nothing_arrived_is_a_failure_and_a_partial_one_says_how_many() {
        use super::super::i18n::Lang::Ko;
        let t0 = Instant::now();
        let mut m = running(Some(peer(A, "회사 PC")), t0);
        m.apply(batch_ev(FileDir::Recv, "a.jpg", false, (2, 0, 2), done_at("/d")), t0);
        let notes = m.take_notices();
        assert_eq!(notes.len(), 1);
        assert!(matches!(&notes[0], Notice::Failed { reason, .. } if reason == "failed"), "{notes:?}");
        m.apply(batch_ev(FileDir::Recv, "사진", true, (12, 11, 1), done_at("/d/사진")), t0);
        let notes = m.take_notices();
        assert_eq!(notes[0].text(Ko), "받지 못함: 사진 (11/12개, 1개 실패) · 일부 파일은 받지 못했어요");
        assert!(matches!(&notes[0], Notice::Failed { reason, .. } if reason == "partial"), "not worded as a success");
        assert_eq!(m.file_lines(Ko, t0), ["받았어요: 사진 (11/12개, 1개 실패)"], "the tray still shows what arrived");
    }

    fn drag_ev(dir: FileDir, c: (u32, u32, u32), result: BatchResult) -> E {
        let (count, ok, failed) = c;
        E::Batch { dir, name: "a.txt".into(), folder: false, count, ok, failed, result, clip: false, drag: true }
    }

    #[test]
    fn a_drag_batch_is_quiet_when_it_works() {
        let t0 = Instant::now();
        let mut m = running(Some(peer(A, "회사 PC")), t0);
        m.apply(drag_ev(FileDir::Recv, (1, 1, 0), BatchResult::Done { path: None }), t0);
        m.apply(drag_ev(FileDir::Recv, (1, 1, 0), done_at("/tmp/stage")), t0);
        assert!(m.take_notices().is_empty(), "the drop is the news");
        assert_eq!(m.last_received, None);
    }

    #[test]
    fn a_sent_drag_batch_is_quiet_when_it_works() {
        let t0 = Instant::now();
        let mut m = running(Some(peer(A, "회사 PC")), t0);
        m.apply(drag_ev(FileDir::Send, (1, 1, 0), BatchResult::Done { path: None }), t0);
        assert!(m.take_notices().is_empty());
        assert_eq!(m.last_received, None);
    }

    #[test]
    fn a_failed_drag_batch_notifies() {
        let t0 = Instant::now();
        let mut m = running(Some(peer(A, "회사 PC")), t0);
        m.apply(drag_ev(FileDir::Recv, (1, 0, 1), BatchResult::Done { path: None }), t0);
        m.apply(drag_ev(FileDir::Recv, (2, 1, 1), BatchResult::Done { path: None }), t0);
        m.apply(drag_ev(FileDir::Send, (1, 0, 0), failed("timeout")), t0);
        let reasons: Vec<String> = m
            .take_notices()
            .into_iter()
            .map(|n| match n {
                Notice::Failed { reason, .. } => reason,
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(reasons, ["failed", "partial", "timeout"]);
    }

    fn clip_ev(dir: FileDir, c: (u32, u32, u32), result: BatchResult) -> E {
        E::Batch {
            dir,
            name: "clip".into(),
            folder: true,
            count: c.0,
            ok: c.1,
            failed: c.2,
            result,
            clip: true,
            drag: false,
        }
    }

    #[test]
    fn a_copied_file_list_that_arrives_whole_makes_no_notice_and_leaves_no_tray_line() {
        use super::super::i18n::Lang::Ko;
        let t0 = Instant::now();
        let mut m = running(Some(peer(A, "회사 PC")), t0);
        m.apply(
            E::File {
                dir: FileDir::Recv,
                name: "a.txt".into(),
                state: FileState::Progress { done: 1, total: 2 },
                index: 1,
                count: 2,
            },
            t0,
        );
        m.apply(clip_ev(FileDir::Recv, (2, 2, 0), done_at("/tmp/clip")), t0);
        m.apply(clip_ev(FileDir::Send, (2, 2, 0), done_at("")), t0);
        assert!(m.take_notices().is_empty(), "pasting is the news");
        assert!(m.file_lines(Ko, t0).is_empty(), "no 'received clip' line");
    }

    #[test]
    fn a_copied_file_list_that_could_not_travel_raises_a_notice_with_the_reason() {
        use super::super::i18n::Lang::Ko;
        let t0 = Instant::now();
        let mut m = running(Some(peer(A, "회사 PC")), t0);
        m.apply(clip_ev(FileDir::Send, (0, 0, 0), failed("clip_too_large")), t0);
        let notes = m.take_notices();
        assert_eq!(notes.len(), 1);
        assert!(notes[0].text(Ko).contains("100MB"), "{}", notes[0].text(Ko));
        // A part of it arriving is not a copy.
        m.apply(clip_ev(FileDir::Recv, (3, 2, 1), done_at("/tmp/clip")), t0);
        let notes = m.take_notices();
        assert_eq!(notes.len(), 1);
        assert!(notes[0].text(Ko).contains("일부"), "{}", notes[0].text(Ko));
    }

    #[test]
    fn a_copied_file_list_held_back_for_now_is_silent() {
        let t0 = Instant::now();
        let mut m = running(Some(peer(A, "회사 PC")), t0);
        for reason in ["busy", "paused", "peer_paused", "not_connected", "timeout", "cancelled"] {
            m.apply(clip_ev(FileDir::Send, (0, 0, 0), failed(reason)), t0);
        }
        assert!(m.take_notices().is_empty(), "it is tried again at the next handover");
    }

    #[test]
    fn the_other_computer_pausing_raises_a_notice_but_our_own_pause_does_not() {
        let t0 = Instant::now();
        let mut m = running(Some(peer(A, "회사 PC")), t0);
        m.apply(batch_ev(FileDir::Send, "a.pdf", false, (1, 0, 0), failed("paused")), t0);
        assert!(m.take_notices().is_empty());
        m.apply(batch_ev(FileDir::Send, "a.pdf", false, (1, 0, 0), failed("peer_paused")), t0);
        assert_eq!(m.take_notices().len(), 1);
    }

    #[test]
    fn notice_texts_follow_the_language() {
        use super::super::i18n::Lang::{En, Ko};
        let one = |name: &str| Batch { name: name.into(), folder: false, count: 1, ok: 1, failed: 0 };
        let got = Notice::Received { batch: one("문서.pdf") };
        assert_eq!(got.text(Ko), "받았어요: 문서.pdf");
        assert_eq!(got.text(En), "Received: 문서.pdf");
        let folder =
            Notice::Received { batch: Batch { name: "사진".into(), folder: true, count: 12, ok: 12, failed: 0 } };
        assert_eq!(folder.text(Ko), "받았어요: 사진 (12개)");
        let many =
            Notice::Received { batch: Batch { name: "a.jpg".into(), folder: false, count: 12, ok: 12, failed: 0 } };
        assert_eq!(many.text(Ko), "받았어요: a.jpg 외 11개");
        let bad = Notice::Failed { dir: FileDir::Send, batch: one("a"), reason: "too_large".into() };
        assert_eq!(bad.text(Ko), "보내지 못함: a · 파일이 너무 커요 (최대 256MB)");
        assert_eq!(bad.text(En), "Not sent: a · The file is too large (256 MB at most)");
        let part = Notice::Failed {
            dir: FileDir::Recv,
            batch: Batch { name: "사진".into(), folder: true, count: 12, ok: 11, failed: 1 },
            reason: "timeout".into(),
        };
        assert_eq!(part.text(Ko), "받지 못함: 사진 (11/12개, 1개 실패) · 응답이 없어요");
    }
}

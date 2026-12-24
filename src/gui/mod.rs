//! The app shell: the window (onboarding guide, settings), the tray icon, and the
//! engine (see `engine`).

mod engine;
#[allow(dead_code)] // `T::ALL` is for tests; `StepOf` and `Back` are not used yet
mod i18n;
mod model;
mod onboarding;
mod settings;
mod sys;
mod theme;
mod tray;
mod update;
mod updater;
mod widgets;

use crate::config::{self, Prefs, Settings};
use crate::ipc::{Command, PeerSummary};
use crate::platform::PermissionStatus;
use anyhow::{anyhow, Result};
use eframe::egui;
use engine::{
    in_console_session, is_current, Abandoned, EngineProcess, Grace, Incoming, RestartPolicy, Started, Tagged,
};
use i18n::{fill, Lang, T};
use model::{Action, Confirm, Model, Screen};
use onboarding::OnboardingUi;
use settings::SettingsUi;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};
use tray::{tray_view, Tray, TrayItem};

const ONBOARDING_SIZE: [f32; 2] = [520.0, 460.0];
const SETTINGS_SIZE: [f32; 2] = [680.0, 480.0];
/// How often permissions are re-checked while they are missing and the window is shown.
const PROBE_EVERY: Duration = Duration::from_millis(1500);
/// The longest wait between re-checks while the window is hidden.
const PROBE_MAX: Duration = Duration::from_secs(30);
/// How often the service is asked again while it will not start an engine for this session.
const SERVICE_RETRY: Duration = Duration::from_secs(2);
/// How soon a given-up start is looked at again when an engine is to be started.
const ABANDONED_POLL: Duration = Duration::from_millis(100);

fn config_path() -> PathBuf {
    config::config_dir().join("config.toml")
}

fn perms_ok(p: PermissionStatus) -> bool {
    p.accessibility && p.input_monitoring
}

fn window_size(s: Screen) -> [f32; 2] {
    match s {
        Screen::Settings(_) => SETTINGS_SIZE,
        _ => ONBOARDING_SIZE,
    }
}

/// Permissions are re-checked (see `next_probe_interval`) while they are missing and no engine
/// runs, whether or not the guide is shown.
fn needs_reprobe(perms: PermissionStatus, engine_running: bool) -> bool {
    !perms_ok(perms) && !engine_running
}

/// The wait before the next re-probe, after one that waited `prev`: `PROBE_EVERY` while
/// the window is shown; while it is hidden, doubling up to `PROBE_MAX`.
fn next_probe_interval(prev: Duration, window_hidden: bool) -> Duration {
    if window_hidden {
        (prev * 2).clamp(PROBE_EVERY, PROBE_MAX)
    } else {
        PROBE_EVERY
    }
}

/// Sends `cmds` in order through `send`, stopping at the first failure. On failure returns
/// the error and whether prefs were among the commands not delivered (the failed one
/// included), so they can be written to config.toml instead.
fn send_all(
    cmds: Vec<Command>,
    mut send: impl FnMut(&Command) -> std::io::Result<()>,
) -> Result<(), (std::io::Error, bool)> {
    for (i, c) in cmds.iter().enumerate() {
        if let Err(e) = send(c) {
            let prefs = cmds[i..].iter().any(|c| matches!(c, Command::UpdatePrefs { .. }));
            return Err((e, prefs));
        }
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum AfterProbe {
    Nothing,
    /// Start the engine; `advance_guide`: also leave the permissions step.
    StartEngine {
        advance_guide: bool,
    },
}

/// What a finished re-probe (not one for an engine exit) leads to.
fn after_probe(perms: PermissionStatus, screen: Screen) -> AfterProbe {
    if !perms_ok(perms) {
        return AfterProbe::Nothing;
    }
    AfterProbe::StartEngine { advance_guide: screen == Screen::Onboarding(model::Step::Permissions) }
}

/// Writes `p` into the config file at `path`, keeping its peer record.
fn write_prefs(path: &Path, p: &Prefs) -> Result<()> {
    let mut s = Settings::load(path)?;
    p.apply(&mut s);
    s.save(path)
}

pub fn run() -> Result<()> {
    // `_lock` keeps the single-instance lock until the GUI exits.
    let (instance, _lock) = match sys::single_instance(&config::config_dir().join("gui.lock"), sys::INSTANCE_PORT) {
        sys::Instance::Primary { show, _lock } => (show, _lock),
        sys::Instance::Secondary => {
            log::info!("Local KVM is already running; asked it to show its window");
            return Ok(());
        }
    };

    let path = config_path();
    // Read-only here: the engine owns the file. A broken file is never overwritten.
    let (settings, load_error) = match Settings::load(&path) {
        Ok(s) => (s, None),
        Err(e) => {
            log::error!("{e:#}");
            (Settings::default(), Some(format!("{} ({e:#})", path.display())))
        }
    };
    // Only here does an unknown result (a slow or failed probe) fall back to a default.
    let perms = sys::probe_permissions().unwrap_or_else(sys::default_permissions);
    let peer =
        settings.peer.as_ref().map(|p| PeerSummary { id: p.id.clone(), name: p.name.clone(), os: p.os, edge: p.edge });
    let mut model = Model::new(Prefs::of(&settings), peer, perms_ok(perms));
    model.error = load_error.clone();

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Local KVM")
            .with_inner_size(window_size(model.screen))
            .with_resizable(false)
            .with_visible(model.screen != Screen::Hidden),
        ..Default::default()
    };
    eframe::run_native(
        "Local KVM",
        options,
        Box::new(move |cc| {
            theme::install(&cc.egui_ctx);
            Ok(Box::new(App::new(&cc.egui_ctx, model, path, load_error.is_none(), perms, instance)))
        }),
    )
    .map_err(|e| anyhow!("GUI failed: {e}"))
}

/// A finished package download: the release, the package and the verified file (or why not).
type Downloaded = (String, update::Package, Result<PathBuf, String>);

struct App {
    ctx: egui::Context,
    model: Model,
    path: PathBuf,
    /// config.toml was read; false means it is broken: no engine, and nothing is written.
    config_ok: bool,
    perms: PermissionStatus,
    /// A permission probe running on a background thread (`None` from it: unknown).
    probe: Option<Receiver<Option<PermissionStatus>>>,
    last_probe: Instant,
    /// The wait between re-probes; grows while the window is hidden.
    probe_every: Duration,
    /// When the app started (the first update check waits `update::FIRST_CHECK_AFTER`).
    started: Instant,
    /// When the last update check began.
    last_update_check: Option<Instant>,
    /// An update check running on a background thread.
    update_check: Option<Receiver<update::Outcome>>,
    /// [Check now] was clicked: check at once, and report the result in the settings window.
    manual_update_check: bool,
    /// The package being downloaded and verified: the release it belongs to, the package, the
    /// outcome.
    update_download: Option<Receiver<Downloaded>>,
    /// The verified package, ready to install: the release it belongs to, the package, its file.
    update_file: Option<(String, update::Package, PathBuf)>,
    /// The version whose download was tried this run: a failed one is not retried in a loop.
    update_tried: Option<String>,
    /// The installer being prepared on a background thread (`Err`: the reason it failed).
    update_install: Option<Receiver<Result<Option<Child>, String>>>,
    /// The update's setup, running while the app still does (Windows).
    update_setup: Option<Child>,
    /// The engine exited by itself; handled once the permission probe returns.
    exit_pending: bool,
    engine: Option<EngineProcess>,
    /// The generation of the last engine started; lines are tagged with theirs.
    engine_gen: u64,
    engine_tx: Sender<Tagged>,
    engine_rx: Receiver<Tagged>,
    restarts: RestartPolicy,
    /// When to ask the service again (another session has the console, for one).
    retry_at: Option<Instant>,
    /// How long the installed service has been unusable.
    grace: Grace,
    /// A start given up while under way: no other engine before it is over.
    abandoned: Option<Abandoned>,
    /// Prefs written to config.toml while an engine was starting, which may have read it before.
    unsent_prefs: bool,
    instance: Receiver<()>,
    tray: Option<Tray>,
    onboarding: OnboardingUi,
    settings: SettingsUi,
    /// The screen the window was last set up for (`None`: not yet).
    shown: Option<Screen>,
    /// Bring the window to the front on the next frame even if the screen is unchanged.
    raise: bool,
    quitting: bool,
}

impl App {
    fn new(
        ctx: &egui::Context,
        model: Model,
        path: PathBuf,
        config_ok: bool,
        perms: PermissionStatus,
        instance: Receiver<()>,
    ) -> App {
        let lang = i18n::current(model.prefs.language);
        let tray = match Tray::new(ctx, &tray_view(&model, lang, Instant::now()), lang) {
            Ok(t) => Some(t),
            Err(e) => {
                log::error!("tray icon: {e:#}");
                None
            }
        };
        // What an earlier run downloaded is no longer needed: this run is the installed version.
        updater::clean();
        let (engine_tx, engine_rx) = mpsc::channel();
        let mut app = App {
            ctx: ctx.clone(),
            shown: Some(model.screen), // the window was created for it
            model,
            path,
            config_ok,
            perms,
            probe: None,
            last_probe: Instant::now(),
            probe_every: PROBE_EVERY,
            started: Instant::now(),
            last_update_check: None,
            update_check: None,
            manual_update_check: false,
            update_download: None,
            update_file: None,
            update_tried: None,
            update_install: None,
            update_setup: None,
            exit_pending: false,
            engine: None,
            engine_gen: 0,
            engine_tx,
            engine_rx,
            restarts: RestartPolicy::default(),
            retry_at: None,
            grace: Grace::default(),
            abandoned: None,
            unsent_prefs: false,
            instance,
            tray,
            onboarding: OnboardingUi::default(),
            settings: SettingsUi::default(),
            raise: false,
            quitting: false,
        };
        app.start_engine();
        if app.tray.is_none() && app.model.screen == Screen::Hidden {
            app.show_window(); // no tray icon to open it from
        }
        app
    }

    fn lang(&self) -> Lang {
        i18n::current(self.model.prefs.language)
    }

    /// Starts the engine if it can run: config readable, permissions granted, not running.
    /// Through the service this only begins it: `poll_engine` goes on.
    fn start_engine(&mut self) {
        if !self.config_ok || !perms_ok(self.perms) || self.engine.is_some() {
            return;
        }
        if self.abandoned.as_mut().is_some_and(|a| !a.done()) {
            self.retry_at = Some(Instant::now() + ABANDONED_POLL);
            return;
        }
        self.abandoned = None;
        self.retry_at = None;
        self.unsent_prefs = false;
        let ctx = self.ctx.clone();
        self.engine_gen += 1;
        let wake = move || ctx.request_repaint();
        let service = self.model.prefs.service_mode;
        match EngineProcess::spawn(&self.path, self.engine_gen, self.engine_tx.clone(), wake, service) {
            Ok(e) => {
                let ready = e.is_ready();
                self.engine = Some(e);
                if ready {
                    self.engine_ready();
                }
            }
            Err(e) => self.engine_failed(format!("{e:#}")),
        }
    }

    fn engine_failed(&mut self, msg: String) {
        self.model.service_waiting = None;
        self.model.push_log(msg.clone());
        self.model.error = Some(msg);
    }

    fn engine_ready(&mut self) {
        self.model.error = None; // a fresh start clears an earlier spawn or restart failure
        self.model.service_waiting = None;
        let fallback = self.engine.as_ref().and_then(EngineProcess::fallback).map(str::to_string);
        if let Some(why) = &fallback {
            self.model.push_log(format!("running without the service: {why}"));
        }
        self.model.service_fallback = fallback;
        let mut cmds = self.model.act(Action::EngineStarted, Instant::now());
        if std::mem::take(&mut self.unsent_prefs) {
            cmds.push(Command::UpdatePrefs { prefs: self.model.prefs.clone() });
        }
        self.send(cmds);
    }

    fn send(&mut self, cmds: Vec<Command>) {
        let Some(engine) = &mut self.engine else {
            if !cmds.is_empty() {
                log::warn!("no engine running; dropped {cmds:?}");
            }
            return;
        };
        if let Err((e, prefs_unsent)) = send_all(cmds, |c| engine.send(c)) {
            // It died before `poll_engine` noticed: down at once, so nothing more is lost.
            log::warn!("sending to the engine: {e}");
            self.engine_down(format!("engine stopped taking commands ({e})"));
            if prefs_unsent {
                let p = self.model.prefs.clone();
                self.save_prefs(&p); // no engine now: written directly
            }
        }
    }

    /// Applies a user action and sends what it produces.
    fn act(&mut self, a: Action) {
        let prefs = match &a {
            Action::SetPrefs(p) => Some(p.clone()),
            _ => None,
        };
        if let Some(p) = &prefs {
            if cfg!(windows) && p.service_mode != self.model.prefs.service_mode {
                return self.switch_mode(p);
            }
        }
        let cmds = self.model.act(a, Instant::now());
        let ready = self.engine.as_ref().is_some_and(EngineProcess::is_ready);
        if let (Some(p), false) = (prefs, ready) {
            self.save_prefs(&p); // no engine to persist them
            self.unsent_prefs = self.engine.is_some();
        } else {
            self.send(cmds);
        }
    }

    /// The service toggle: the engine is stopped first, so that the new setting is written
    /// while none runs, and one of the other kind is started.
    fn switch_mode(&mut self, p: &Prefs) {
        self.stop_engine();
        self.grace = Grace::default();
        self.model.act(Action::SetPrefs(p.clone()), Instant::now()); // no engine: nothing to send
        self.save_prefs(p);
        self.restarts = RestartPolicy::default();
        self.start_engine();
    }

    /// Writes `p` into config.toml directly (the engine is not running), keeping the peer record.
    fn save_prefs(&mut self, p: &Prefs) {
        if !self.config_ok {
            return; // never overwrite a file we could not read
        }
        if let Err(e) = write_prefs(&self.path, p) {
            let msg = format!("{e:#}");
            self.model.push_log(msg.clone());
            self.model.error = Some(msg);
        }
    }

    fn start_probe(&mut self) {
        if self.probe.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(sys::probe_permissions());
            ctx.request_repaint();
        });
        self.probe = Some(rx);
        self.last_probe = Instant::now();
    }

    fn poll_probe(&mut self) {
        let Some(rx) = &self.probe else { return };
        let result = match rx.try_recv() {
            Ok(p) => p,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                // The probe thread died without an answer: try again (an engine exit
                // would otherwise never be handled).
                log::warn!("permission probe ended without a result; probing again");
                self.probe = None;
                self.start_probe();
                return;
            }
        };
        self.probe = None;
        let Some(result) = result else {
            // Unknown (slow or failed probe): keep the current state and screen; the next
            // re-probe tries again (also for a pending engine exit).
            return;
        };
        self.perms = result;
        let ok = perms_ok(result);
        if self.exit_pending {
            self.exit_pending = false;
            // The model is already marked down (`poll_engine`); this only decides between
            // the permissions step and a restart.
            if !ok {
                self.model.act(Action::EngineExited { permissions_ok: false }, Instant::now());
            } else if self.model.prefs.service_mode && !in_console_session() {
                // The service ended it with the session: not a failure of the engine.
                self.wait_for_service("another session has the console");
            } else if self.restarts.on_exit(Instant::now()) {
                self.start_engine();
            } else {
                self.model.error = Some(T::EngineFailed.s(self.lang()).to_string());
            }
        } else if let AfterProbe::StartEngine { advance_guide } = after_probe(result, self.model.screen) {
            // Granted while the guide was closed too: the engine starts either way.
            if advance_guide {
                self.act(Action::PermissionsOk);
            }
            self.start_engine();
        }
    }

    /// Starts an update check when one is due, and takes the result of a finished one.
    /// Checks off: no requests, and an update found earlier is no longer shown.
    fn poll_update(&mut self, now: Instant) {
        if !self.model.prefs.check_updates {
            self.update_check = None;
            self.manual_update_check = false;
            self.model.update = None;
            self.model.update_check = update::CheckState::Idle;
            self.update_download = None;
            self.update_tried = None; // a download dropped here is tried again once checks are on
            self.update_file = None;
            self.model.update_pkg = update::PkgState::None;
            return;
        }
        if let Some(rx) = &self.update_check {
            match rx.try_recv() {
                Ok(outcome) => {
                    self.update_check = None;
                    let manual = std::mem::take(&mut self.manual_update_check);
                    match outcome {
                        update::Outcome::Newer(r) => {
                            self.model.update = Some(r);
                            self.model.update_check = update::CheckState::Idle;
                            self.start_download();
                        }
                        update::Outcome::Current if manual => self.model.update_check = update::CheckState::Current,
                        update::Outcome::Failed if manual => self.model.update_check = update::CheckState::Failed,
                        _ => {}
                    }
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.update_check = None;
                    if std::mem::take(&mut self.manual_update_check) {
                        self.model.update_check = update::CheckState::Failed;
                    }
                }
            }
            return;
        }
        let due = update::check_due(self.model.prefs.check_updates, self.started, self.last_update_check, now);
        if due || self.manual_update_check {
            self.last_update_check = Some(now);
            let (tx, rx) = mpsc::channel();
            let ctx = self.ctx.clone();
            std::thread::spawn(move || {
                let _ = tx.send(update::check());
                ctx.request_repaint();
            });
            self.update_check = Some(rx);
        }
    }

    /// Starts downloading the newer release's package, when this build can install it: a
    /// public key is built in, the release has a signed package for this system, and this
    /// version was not tried yet.
    fn start_download(&mut self) {
        let (Some(key), Some(r)) = (updater::public_key(), self.model.update.clone()) else { return };
        let Some(pkg) = r.package else { return };
        if self.update_download.is_some()
            || self.update_file.as_ref().is_some_and(|(v, ..)| *v == r.version)
            || self.update_tried.as_ref() == Some(&r.version)
            || self.model.update_pkg == update::PkgState::Installing
            // A download would empty the folder setup runs from.
            || self.update_setup.is_some()
        {
            return;
        }
        self.update_tried = Some(r.version.clone());
        self.model.update_pkg = update::PkgState::Downloading;
        let (tx, rx) = mpsc::channel();
        let ctx = self.ctx.clone();
        let version = r.version.clone();
        std::thread::spawn(move || {
            let result = updater::fetch(&pkg, key, &updater::update_dir());
            let _ = tx.send((version, pkg, result));
            ctx.request_repaint();
        });
        self.update_download = Some(rx);
    }

    /// Takes the result of a finished download or installer preparation.
    fn poll_update_work(&mut self) {
        if let Some(rx) = &self.update_download {
            match rx.try_recv() {
                Ok((version, pkg, result)) => {
                    self.update_download = None;
                    match result {
                        Ok(file) => {
                            self.model.push_log(format!("update {version} downloaded and verified"));
                            let shown = self.model.update.as_ref().map(|r| r.version.as_str());
                            self.model.update_pkg = update::ready_state(shown, &version);
                            self.update_file = Some((version, pkg, file));
                        }
                        Err(e) => {
                            self.model.push_log(format!("update {version} download failed: {e}"));
                            self.model.update_pkg = update::PkgState::None;
                        }
                    }
                    // A newer release may have been found while this one downloaded.
                    self.start_download();
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.update_download = None;
                    self.model.update_pkg = update::PkgState::None;
                }
            }
        }
        if let Some(rx) = &self.update_install {
            match rx.try_recv() {
                // The swap script waits for this app to be gone.
                Ok(Ok(None)) => {
                    self.update_install = None;
                    self.quit();
                }
                // Setup ends this app itself, once it has been allowed to run.
                Ok(Ok(Some(setup))) => {
                    self.update_install = None;
                    self.update_setup = Some(setup);
                    self.model.push_log("update setup started; allow it in the Windows prompt".to_string());
                }
                Ok(Err(e)) => {
                    self.update_install = None;
                    self.model.push_log(format!("update install failed: {e}; opening the release page"));
                    self.model.update_pkg = update::PkgState::None;
                    self.update_file = None;
                    if let Some(r) = &self.model.update {
                        sys::open_url(&r.url);
                    }
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.update_install = None;
                    self.model.update_pkg = update::PkgState::None;
                }
            }
        }
        self.poll_setup();
    }

    /// Offers the update again when its setup ended and left this app running: the elevation
    /// was declined, or it failed.
    fn poll_setup(&mut self) {
        let Some(setup) = &mut self.update_setup else { return };
        let Some(why) = updater::setup_over(setup.try_wait()) else { return };
        self.update_setup = None;
        self.model.push_log(why);
        let shown = self.model.update.as_ref().map(|r| r.version.as_str());
        self.model.update_pkg =
            self.update_file.as_ref().map_or(update::PkgState::None, |(v, ..)| update::ready_state(shown, v));
        // A newer release may have been found while setup ran.
        self.start_download();
    }

    /// [Update now] / the tray's "Update and restart": installs the verified package (on a
    /// background thread: the macOS copy takes seconds). On macOS the app then quits; on
    /// Windows setup ends it (see `updater::install`).
    fn install_update(&mut self) {
        if self.update_install.is_some() || self.update_setup.is_some() {
            return;
        }
        let (Some(key), Some(r), Some((v, pkg, file))) =
            (updater::public_key(), self.model.update.clone(), self.update_file.clone())
        else {
            return;
        };
        if v != r.version {
            return;
        }
        // Setup ends the app without asking it: what is still being edited is saved now.
        if let Some(a) = self.settings.commit_pending(&self.model) {
            self.act(a);
        }
        self.model.update_pkg = update::PkgState::Installing;
        let (tx, rx) = mpsc::channel();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(updater::install(&file, &pkg, key));
            ctx.request_repaint();
        });
        self.update_install = Some(rx);
    }

    /// [Check now]: check at once instead of waiting for the daily check; a check already
    /// running is reported to the window when it ends.
    fn check_updates_now(&mut self) {
        self.manual_update_check = true;
        self.model.update_check = update::CheckState::Checking;
    }

    /// Second launch or tray "Settings…": show the window, reopening it on the unfinished
    /// guide or the settings when it was hidden.
    fn show_window(&mut self) {
        let permissions_ok = perms_ok(self.perms) || self.engine.is_some();
        let was_hidden = self.model.screen == Screen::Hidden;
        self.act(Action::Reopen { permissions_ok });
        if was_hidden && matches!(self.model.screen, Screen::Settings(_)) {
            self.act(Action::OpenSettings(settings::tab_for_open(&self.model)));
        }
        self.raise = true;
    }

    /// [Restart engine]: stop the engine (if running) and start a fresh one with a clean
    /// restart budget.
    fn restart_engine(&mut self) {
        if self.stop_engine() {
            self.model.push_log("engine stopped for restart".to_string());
        }
        self.restarts = RestartPolicy::default();
        self.grace = Grace::default();
        self.start_engine();
    }

    /// Stops the engine, if any (true then), and marks it down.
    fn stop_engine(&mut self) -> bool {
        let engine = self.engine.take();
        let stopped = engine.is_some();
        if let Some(abandoned) = engine.and_then(EngineProcess::stop) {
            self.abandoned = Some(abandoned);
        }
        self.model.service_fallback = None;
        self.model.service_waiting = None;
        // Also covers an exit still being handled, which the caller supersedes.
        if self.model.engine_running {
            self.model.act(Action::EngineExited { permissions_ok: true }, Instant::now());
        }
        self.exit_pending = false;
        self.retry_at = None;
        stopped
    }

    /// A start that has ended, or an engine that exited by itself: re-check permissions, then
    /// restart it or ask for them.
    fn poll_engine(&mut self) {
        match self.engine.as_mut().and_then(|e| e.poll_start(&mut self.grace)) {
            Some(Started::Ready) => self.engine_ready(),
            Some(Started::Wait(why)) => {
                self.engine = None;
                self.wait_for_service(&why);
            }
            Some(Started::Failed(msg)) => {
                self.engine = None;
                self.engine_failed(msg);
            }
            None => {}
        }
        let Some(why) = self.engine.as_mut().and_then(EngineProcess::exited) else { return };
        self.engine_down(why);
    }

    /// No engine for now, and none of the restarts used up: ask again in a while.
    fn wait_for_service(&mut self, why: &str) {
        if self.model.service_waiting.as_deref() != Some(why) {
            self.model.push_log(format!("no engine yet ({why}); trying again until there is one"));
            self.model.service_waiting = Some(why.to_string());
        }
        self.retry_at = Some(Instant::now() + SERVICE_RETRY);
    }

    fn retry_engine(&mut self, now: Instant) {
        if !self.retry_at.is_some_and(|at| now >= at) {
            return;
        }
        // While another session has the console there is nothing to ask for.
        if self.model.service_waiting.is_some() && !in_console_session() {
            self.retry_at = Some(now + SERVICE_RETRY);
        } else {
            self.start_engine();
        }
    }

    /// The engine is gone (it exited, or its stdin broke): re-check permissions, then
    /// restart it or ask for them.
    fn engine_down(&mut self, why: String) {
        if let Some(e) = self.engine.take() {
            e.stop(); // returns at once when it has exited
        }
        self.model.service_fallback = None;
        self.model.push_log(why);
        // Down at once: nothing is shown as connected, its late events are dropped, and
        // prefs set before the probe returns are written directly.
        self.model.act(Action::EngineExited { permissions_ok: true }, Instant::now());
        self.exit_pending = true;
        self.probe = None; // a probe started before the exit may be stale
        self.start_probe();
    }

    fn handle_tray(&mut self) {
        let Some(tray) = &mut self.tray else { return };
        for item in tray.events() {
            match item {
                TrayItem::Repair => self.act(Action::Repair),
                TrayItem::Sharing(on) => self.act(Action::SetSharing(on)),
                TrayItem::Clipboard(on) => {
                    let mut p = self.model.prefs.clone();
                    p.clipboard = on;
                    self.act(Action::SetPrefs(p));
                }
                TrayItem::Update(_) => {
                    if let Some(u) = &self.model.update {
                        sys::open_url(&u.url);
                    }
                }
                TrayItem::Install(_) => self.install_update(),
                TrayItem::SendFile(_) => self.pick_and_send_file(false),
                TrayItem::SendFolder(_) => self.pick_and_send_file(true),
                TrayItem::SecureAttention => self.send(vec![Command::SecureAttention]),
                TrayItem::CancelTransfer => self.send(vec![Command::CancelFiles]),
                TrayItem::ShowReceived => {
                    if let Some(p) = &self.model.last_received {
                        sys::reveal_in_file_manager(p);
                    }
                }
                TrayItem::Settings => self.show_window(),
                TrayItem::Quit => self.quit(),
                TrayItem::Header(_) | TrayItem::Transfer(_) | TrayItem::Separator => {}
            }
        }
    }

    /// Asks for files (or, with `folder`, a folder) and has the engine send them. The dialog is
    /// modal and runs here, on the UI thread (macOS needs that); the engine is another process
    /// and keeps running, and it is the one that walks a folder.
    fn pick_and_send_file(&mut self, folder: bool) {
        if !self.model.can_send_file() {
            return;
        }
        let dialog = rfd::FileDialog::new().set_title("Local KVM");
        let picked = if folder { dialog.pick_folder().map(|p| vec![p]) } else { dialog.pick_files() };
        let Some(paths) = picked else { return };
        let paths = paths.iter().map(|p| p.to_string_lossy().into_owned()).collect();
        self.send(vec![Command::SendFiles { paths, folder }]);
    }

    fn quit(&mut self) {
        self.shut_down();
        self.ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    /// Before quitting: stops the engine, then writes edits still pending in the settings
    /// (a name being typed, an edge margin being dragged) to config.toml directly, since
    /// the stopped engine can no longer persist them.
    fn shut_down(&mut self) {
        self.quitting = true;
        let pending = self.settings.commit_pending(&self.model);
        if let Some(e) = self.engine.take() {
            e.stop();
        }
        if let Some(a) = pending {
            self.act(a); // no engine: `save_prefs`
        }
    }

    /// Shows, hides and sizes the window to match the model's screen.
    fn sync_window(&mut self) {
        let screen = self.model.screen;
        if self.shown == Some(screen) && !self.raise {
            return;
        }
        if matches!(screen, Screen::Settings(_)) && !matches!(self.shown, Some(Screen::Settings(_))) {
            self.settings.reset(); // just opened: re-read cached state
        }
        if screen == Screen::Hidden {
            self.ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        } else {
            let [w, h] = window_size(screen);
            self.ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(w, h)));
            self.ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            self.ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            self.ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        self.shown = Some(screen);
        self.raise = false;
    }

    fn confirm_dialog(&mut self, ui: &mut egui::Ui, lang: Lang) -> Option<Action> {
        let confirm = self.model.confirm.clone()?;
        let name = self.model.peer.as_ref().map_or(String::new(), |p| p.name.clone());
        let (text, yes) = match confirm {
            Confirm::Replace { .. } => (fill(T::ConfirmReplace.s(lang), &name), T::Connect),
            Confirm::Unpair => (fill(T::ConfirmUnpair.s(lang), &name), T::Unpair),
        };
        let mut picked = None;
        let modal = egui::Modal::new(egui::Id::unique("confirm")).show(ui.ctx(), |ui| {
            ui.set_max_width(360.0);
            ui.label(text);
            ui.add_space(8.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let clicked = if confirm == Confirm::Unpair {
                    widgets::danger(ui, yes.s(lang)).clicked()
                } else {
                    widgets::primary(ui, yes.s(lang)).clicked()
                };
                if clicked {
                    picked = Some(Action::ConfirmYes);
                }
                if widgets::secondary(ui, T::Cancel.s(lang)).clicked() {
                    picked = Some(Action::ConfirmNo);
                }
            });
        });
        if picked.is_none() && modal.should_close() {
            picked = Some(Action::ConfirmNo);
        }
        picked
    }
}

impl eframe::App for App {
    /// Runs every frame, also while the window is hidden, so tray clicks and engine
    /// events are handled.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let now = Instant::now();
        let live = self.engine.as_ref().map(EngineProcess::generation);
        while let Ok((gen, msg)) = self.engine_rx.try_recv() {
            if !is_current(live, gen, &msg) {
                log::debug!("dropped an event from an earlier engine: {msg:?}");
                continue;
            }
            match msg {
                Incoming::Event(ev) => self.model.apply(ev, now),
                Incoming::Line(line) => self.model.push_log(line),
            }
        }
        let lang = self.lang();
        for notice in self.model.take_notices() {
            sys::notify("Local KVM", &notice.text(lang));
        }
        let cmds = self.model.take_commands();
        self.send(cmds);

        while self.instance.try_recv().is_ok() {
            self.show_window();
        }

        self.handle_tray();
        if self.quitting {
            return;
        }
        self.poll_engine();
        self.retry_engine(now);
        self.poll_probe();
        self.poll_update(now);
        self.poll_update_work();
        let hidden = self.model.screen == Screen::Hidden;
        if !hidden {
            self.probe_every = PROBE_EVERY;
        }
        if (self.exit_pending || needs_reprobe(self.perms, self.engine.is_some()))
            && self.probe.is_none()
            && self.last_probe.elapsed() >= self.probe_every
        {
            self.probe_every = next_probe_interval(self.probe_every, hidden);
            self.start_probe();
        }

        // Red X: hide to the tray; quitting happens only from the tray menu. Without a
        // tray icon there is nothing to quit (or reopen) from, so closing quits.
        if ctx.input(|i| i.viewport().close_requested()) {
            if self.tray.is_none() {
                self.shut_down();
                return;
            }
            if let Some(a) = self.settings.commit_pending(&self.model) {
                self.act(a); // a device name still being typed
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.act(Action::CloseWindow);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            self.shown = Some(Screen::Hidden);
        }
        self.sync_window();

        let lang = self.lang();
        if let Some(tray) = &mut self.tray {
            tray.update(&tray_view(&self.model, lang, now), lang);
        }
        ctx.request_repaint_after(Duration::from_millis(250));
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let lang = self.lang();
        let mut actions = Vec::new();
        // In the settings the error is shown on the troubleshooting tab instead.
        let settings_open = matches!(self.model.screen, Screen::Settings(_));
        if let (Some(err), false) = (&self.model.error, settings_open) {
            let c = theme::palette(ui.visuals().dark_mode);
            egui::Panel::bottom("error").show(ui, |ui| {
                ui.label(egui::RichText::new(err).small().color(c.warn));
            });
        }
        egui::CentralPanel::default().show(ui, |ui| match self.model.screen {
            Screen::Onboarding(_) => {
                actions = onboarding::show(ui, &self.model, lang, self.perms, &mut self.onboarding);
            }
            Screen::Settings(_) => {
                actions = settings::show(ui, &self.model, lang, &mut self.settings);
            }
            Screen::Hidden => {}
        });
        if let Some(a) = self.confirm_dialog(ui, lang) {
            actions.push(a);
        }
        for a in actions {
            self.act(a);
        }
        if self.settings.take_check_now() {
            self.check_updates_now();
        }
        if self.settings.take_install_now() {
            self.install_update();
        }
        if self.settings.take_restart() {
            self.restart_engine();
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.quitting = true;
        if let Some(e) = self.engine.take() {
            e.stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use model::{Step, Tab};

    const NONE: PermissionStatus = PermissionStatus { accessibility: false, input_monitoring: false };
    const PART: PermissionStatus = PermissionStatus { accessibility: true, input_monitoring: false };
    const ALL: PermissionStatus = PermissionStatus { accessibility: true, input_monitoring: true };

    #[test]
    fn reprobe_while_missing_and_stopped() {
        assert!(needs_reprobe(NONE, false));
        assert!(needs_reprobe(PART, false));
        assert!(!needs_reprobe(ALL, false));
        assert!(!needs_reprobe(PART, true));
    }

    /// M-4: re-probes back off toward 30 s while the window is hidden, and are every
    /// 1.5 s again once it is shown.
    #[test]
    fn probe_interval_backs_off_while_hidden() {
        let mut d = PROBE_EVERY;
        let mut seen = Vec::new();
        for _ in 0..8 {
            d = next_probe_interval(d, true);
            seen.push(d.as_millis());
        }
        assert_eq!(seen, [3000, 6000, 12000, 24000, 30000, 30000, 30000, 30000]);
        assert_eq!(next_probe_interval(PROBE_MAX, false), PROBE_EVERY);
        assert_eq!(next_probe_interval(PROBE_EVERY, false), PROBE_EVERY);
    }

    /// A write to a dead engine stops at once and reports prefs that did not get through.
    #[test]
    fn send_all_reports_unsent_prefs() {
        let prefs = Command::UpdatePrefs { prefs: Prefs::of(&Settings::default()) };
        let broken = || std::io::Error::from(std::io::ErrorKind::BrokenPipe);
        let mut sent = 0;
        let r = send_all(vec![Command::CancelPair, prefs.clone()], |_| {
            sent += 1;
            Err(broken())
        });
        assert!(matches!(r, Err((_, true))));
        assert_eq!(sent, 1, "nothing more is written after a failure");
        let mut n = 0;
        let r = send_all(vec![prefs.clone(), Command::CancelPair], |_| {
            n += 1;
            if n == 2 {
                Err(broken())
            } else {
                Ok(())
            }
        });
        assert!(matches!(r, Err((_, false))), "the prefs got through");
        assert!(send_all(vec![prefs], |_| Ok(())).is_ok());
    }

    #[test]
    fn permissions_granted_while_hidden_starts_engine() {
        assert_eq!(after_probe(ALL, Screen::Hidden), AfterProbe::StartEngine { advance_guide: false });
        assert_eq!(after_probe(ALL, Screen::Settings(Tab::Layout)), AfterProbe::StartEngine { advance_guide: false });
        assert_eq!(
            after_probe(ALL, Screen::Onboarding(Step::Permissions)),
            AfterProbe::StartEngine { advance_guide: true }
        );
        assert_eq!(after_probe(PART, Screen::Hidden), AfterProbe::Nothing);
    }
}

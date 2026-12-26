#![cfg_attr(windows, windows_subsystem = "windows")]

mod blob;
mod clipboard;
mod clipbundle;
mod clipimg;
mod cliprtf;
mod config;
mod conn;
mod discovery;
mod dragstage;
mod dragstate;
mod dragui;
mod filexfer;
mod gui;
#[cfg_attr(not(windows), allow(dead_code))] // only the Windows service mode uses it
mod helper;
mod identity;
mod input;
mod ipc;
mod keymap;
#[cfg_attr(not(windows), allow(dead_code))] // only the Windows service mode uses it
mod logfile;
mod net;
mod pairing;
mod peer;
mod platform;
mod protocol;
mod secure;
mod share;
mod status;
#[cfg_attr(not(windows), allow(dead_code))] // only the Windows service mode uses it
mod svcpolicy;
mod udpcrypt;
mod update_sig;
mod win;
mod xfile;
mod xscan;

use anyhow::{Context, Result};
use clap::Parser;
use config::{Cli, Settings};
use ipc::Command;
use share::{Share, ShareOut};
use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};

/// TCP and UDP port, the same on both machines.
const PORT: u16 = 24800;

fn main() -> Result<()> {
    // The processes of the service mode, before anything else: the engine logs elsewhere.
    #[cfg(windows)]
    if let Some(mode) = svcpolicy::parse_mode(&std::env::args_os().skip(1).collect::<Vec<_>>()) {
        return service_mode::run(mode);
    }
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    // `--check-permissions` alone: report the OS input permissions as JSON (for the GUI).
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.len() == 1 && args[0] == "--check-permissions" {
        println!("{}", serde_json::to_string(&platform::permission_status())?);
        return Ok(());
    }
    // No arguments: open the settings window (the GUI launches this same binary as the engine).
    if std::env::args_os().len() == 1 {
        return gui::run();
    }

    let cli = Cli::parse();
    // EOF on stdin (GUI stopped or died) runs the shutdown path.
    run_engine(&cli.config, ipc::commands, local_share, || {})
}

/// Clipboard and files in this process. Only for `run_engine`: on macOS the drag window needs
/// the application that `platform::run_hook` runs.
fn local_share(clipboard_on: bool, out: Sender<ShareOut>) -> Arc<dyn Share> {
    #[cfg(target_os = "macos")]
    let ui = dragui::MacUi::new();
    #[cfg(windows)]
    let ui = dragui::WinUi::new();
    Arc::new(share::LocalShare::new(clipboard_on, out, Arc::new(ui)))
}

/// The engine, until it exits. `commands` is called once the settings and the key are in,
/// `share` gets the clipboard preference and where to send, and `last` runs at the very end of
/// a shutdown.
fn run_engine(
    config: &Path,
    commands: impl FnOnce() -> Receiver<Command>,
    share: impl FnOnce(bool, Sender<ShareOut>) -> Arc<dyn Share>,
    last: impl Fn() + Send + 'static,
) -> Result<()> {
    let settings = Settings::load(config)?;
    let dir = config.parent().map(|d| d.to_path_buf()).unwrap_or_else(config::config_dir);
    let id = match identity::Identity::load_or_create(&dir) {
        Ok(id) => id,
        Err(e) => {
            // Tell the GUI, not only stderr: a corrupt key file needs the user's decision.
            ipc::emit(&ipc::Event::Log {
                line: format!(
                    "error: the device key (identity.key) cannot be used: {e:#}. Remove it to create a new one; this computer must then be paired again."
                ),
            });
            return Err(e);
        }
    };
    let commands = commands();
    status::handle_termination_signals();

    if !platform::check_permissions() {
        anyhow::bail!("required OS permission is missing (see message above)");
    }
    platform::init();

    let (events, event_rx) = mpsc::channel::<ipc::Event>();
    std::thread::Builder::new().name("ipc-events".into()).spawn(move || {
        for ev in event_rx {
            ipc::emit(&ev);
        }
    })?;

    let settings = Arc::new(Mutex::new(settings));
    let (share_tx, share_rx) = mpsc::channel();
    let clipboard_on = settings.lock().unwrap().clipboard;
    let share = share(clipboard_on, share_tx);
    let peer = peer::Peer::new(settings.clone(), events.clone(), share).context("starting the engine")?;
    let p = peer.clone();
    std::thread::Builder::new().name("share-out".into()).spawn(move || {
        for out in share_rx {
            p.share_out(out);
        }
    })?;
    let p = peer.clone();
    status::on_exit(move || p.disconnect());
    status::on_exit(last);

    let link: Arc<dyn conn::EngineLink> = Arc::new(peer::PeerLink(peer.clone()));
    let env = conn::Env { config_path: Some(config.to_path_buf()), discovery: true, bind_ip: [0, 0, 0, 0].into() };
    std::thread::Builder::new().name("conn".into()).spawn(move || {
        if let Err(e) = conn::run(link, id, settings, commands, PORT, events, env) {
            log::error!("network failed: {e:#}");
            status::shutdown(1);
        }
    })?;

    // Blocks: the OS event loop must live on this thread.
    platform::run_hook(peer)
}

/// The service and what it and the GUI start: the engine as SYSTEM, the helper as the user.
#[cfg(windows)]
mod service_mode {
    use super::*;
    use crate::helper::{run_helper, RemoteShare};
    use crate::logfile::{LogFile, Tee};
    use crate::share::ShareCmd;
    use crate::svcpolicy::{engine_pipe, helper_pipe, Mode};
    use crate::win::pipe::{self, Duplex, Listener};
    use std::io::{BufReader, Write};
    use std::os::windows::io::OwnedHandle;
    use std::time::Duration;

    /// How long the GUI has to connect to the engine it asked for.
    const GUI_WAIT: Duration = Duration::from_secs(10);
    const HELPER_WAIT: Duration = Duration::from_secs(10);
    /// How long the last events and log lines get to reach the GUI.
    const DRAIN_WAIT: Duration = Duration::from_secs(1);
    /// Size of a log file before it is rotated.
    const LOG_CAP: u64 = 1024 * 1024;

    pub fn run(mode: Mode) -> Result<()> {
        match mode {
            Mode::Service => {
                start_log("service", None);
                win::service::run().inspect_err(|e| log::error!("{e:#}"))
            }
            Mode::Engine { session, config } => {
                start_log("engine", Some(ipc::LogWriter::default()));
                engine(session, &config)
            }
            Mode::Helper { session } => helper(session),
        }
    }

    /// What the engine needs before the GUI can hear of it.
    struct Ready {
        gui: Duplex,
        /// Holds the GUI pipe's name for as long as the engine runs.
        _gui_name: Arc<Listener>,
        helpers: Listener,
    }

    fn prepare(session: u32) -> Result<Ready> {
        // Before any file is touched: without the user's token `as_user` would run as SYSTEM.
        win::user::impersonate_session(session).context("impersonating the user of the session")?;
        win::service::on_stop_signal(|| status::shutdown(0)).context("waiting for the service's stop signal")?;
        let sid = win::user::session_sid(session)?;
        let name = Arc::new(Listener::bind(&engine_pipe(session), &sid).context("binding the engine pipe")?);
        let helpers = Listener::bind(&helper_pipe(session), &sid).context("binding the helper pipe")?;
        let gui = accept_gui(name.clone())?;
        Ok(Ready { gui, _gui_name: name, helpers })
    }

    fn engine(session: u32, config: &Path) -> Result<()> {
        // Up to here only the log file can tell what went wrong.
        let ready = prepare(session).inspect_err(|e| log::error!("the engine could not start: {e:#}"))?;
        let Ready { gui: Duplex { r, w }, _gui_name, helpers } = ready;
        let (out, drain) = ipc::queued(w).inspect_err(|e| log::error!("the engine could not start: {e}"))?;
        ipc::set_output(Box::new(out));
        win::desktop::follow(true);
        let commands = move || ipc::commands_from(BufReader::new(r));
        let drain = Arc::new(drain);
        let last = drain.clone();
        let result = run_engine(
            config,
            commands,
            |clipboard_on, out| remote_share(helpers, clipboard_on, out),
            move || {
                last.wait(DRAIN_WAIT);
            },
        );
        if let Err(e) = &result {
            log::error!("the engine stopped: {e:#}");
        }
        drain.wait(DRAIN_WAIT);
        result
    }

    /// The GUI's connection, or an error when it does not come: an engine without one must not
    /// stay around.
    fn accept_gui(listener: Arc<Listener>) -> Result<Duplex> {
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new().name("gui-accept".into()).spawn(move || {
            let _ = tx.send(listener.accept());
        })?;
        Ok(rx.recv_timeout(GUI_WAIT).context("the GUI did not connect")??)
    }

    /// Logs to `local-kvm-<name>.log` beside the executable and, for the engine, to the GUI
    /// with the events; a panic is logged and ends the process, so that it is noticed.
    fn start_log(name: &str, gui: Option<ipc::LogWriter>) {
        let file = log_file(name);
        let gui: Box<dyn Write + Send> = match gui {
            Some(gui) => Box::new(gui),
            None => Box::new(std::io::sink()),
        };
        // Not from the environment: debug records can quote what was typed, such as a code.
        env_logger::Builder::new()
            .filter_level(log::LevelFilter::Info)
            .target(env_logger::Target::Pipe(Box::new(Tee(file, gui))))
            .format(|f, record| {
                let line = ipc::log_line(f.timestamp(), record.level(), record.target(), record.args());
                f.write_all(line.as_bytes())
            })
            .init();
        std::panic::set_hook(Box::new(|info| {
            log::error!("{info}");
            std::process::exit(101);
        }));
    }

    /// Only under Program Files, where only administrators write: a SYSTEM process must not
    /// write where a user could have put a link. Without a file the process carries on.
    fn log_file(name: &str) -> Option<LogFile> {
        let exe = std::env::current_exe().ok()?;
        let program_files = std::env::var("ProgramFiles").ok()?;
        if !svcpolicy::in_folder(exe.to_str()?, &program_files) {
            return None;
        }
        LogFile::open(exe.with_file_name(format!("local-kvm-{name}.log")), LOG_CAP).ok()
    }

    /// Clipboard and files in the helper, which may come, go and come again.
    fn remote_share(listener: Listener, clipboard_on: bool, out: Sender<ShareOut>) -> Arc<dyn Share> {
        let remote = RemoteShare::new(out);
        // Remembered and replayed: the engine says it only when it changes.
        remote.send(ShareCmd::Enabled(clipboard_on));
        let attached = remote.clone();
        let spawned = std::thread::Builder::new().name("helper-accept".into()).spawn(move || {
            let mut current: Option<(u32, OwnedHandle)> = None;
            loop {
                match listener.accept() {
                    Ok(conn) => {
                        let next = pipe::client_process(&conn.r);
                        // A hung helper would keep its connection and our writer to it.
                        if let Some((pid, old)) = current.take() {
                            if next.as_ref().map_or(true, |(new, _)| *new != pid) {
                                pipe::terminate(&old);
                            }
                        }
                        current = next.ok();
                        attached.attach(conn.r, conn.w);
                    }
                    Err(e) => {
                        log::warn!("helper pipe: {e}");
                        std::thread::sleep(Duration::from_secs(1));
                    }
                }
            }
        });
        if let Err(e) = spawned {
            log::warn!("clipboard and file sharing disabled: {e}");
        }
        remote
    }

    fn helper(session: u32) -> Result<()> {
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
        let conn = pipe::connect(&helper_pipe(session), HELPER_WAIT).context("connecting to the engine")?;
        // Off until the engine says otherwise, which it does first.
        let ui = Arc::new(dragui::WinUi::new());
        run_helper(conn.r, conn.w, false, ui).context("sharing for the engine")
    }
}

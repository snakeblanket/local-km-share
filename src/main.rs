#![cfg_attr(windows, windows_subsystem = "windows")]

mod blob;
mod clipboard;
mod clipbundle;
mod clipimg;
mod cliprtf;
mod config;
mod conn;
mod discovery;
mod filexfer;
mod gui;
// The `--helper` and `--engine` modes (Task 6 of the service mode) are its only users.
#[allow(dead_code)]
mod helper;
mod identity;
mod input;
mod ipc;
mod keymap;
mod net;
mod pairing;
mod peer;
mod platform;
mod protocol;
mod secure;
mod share;
mod status;
mod udpcrypt;
mod update_sig;
#[cfg(windows)]
mod win;
mod xfile;
mod xscan;

use anyhow::{Context, Result};
use clap::Parser;
use config::{Cli, Settings};
use std::sync::{mpsc, Arc, Mutex};

/// TCP and UDP port, the same on both machines.
const PORT: u16 = 24800;

fn main() -> Result<()> {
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
    let settings = Settings::load(&cli.config)?;
    let dir = cli.config.parent().map(|d| d.to_path_buf()).unwrap_or_else(config::config_dir);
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
    // EOF on stdin (GUI stopped or died) runs the shutdown path.
    let commands = ipc::commands();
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
    let share = Arc::new(share::LocalShare::new(clipboard_on, share_tx));
    let peer = peer::Peer::new(settings.clone(), events.clone(), share).context("starting the engine")?;
    let p = peer.clone();
    std::thread::Builder::new().name("share-out".into()).spawn(move || {
        for out in share_rx {
            p.share_out(out);
        }
    })?;
    let p = peer.clone();
    status::on_exit(move || p.disconnect());

    let link: Arc<dyn conn::EngineLink> = Arc::new(peer::PeerLink(peer.clone()));
    let env = conn::Env { config_path: Some(cli.config.clone()), discovery: true, bind_ip: [0, 0, 0, 0].into() };
    std::thread::Builder::new().name("conn".into()).spawn(move || {
        if let Err(e) = conn::run(link, id, settings, commands, PORT, events, env) {
            log::error!("network failed: {e:#}");
            status::shutdown(1);
        }
    })?;

    // Blocks: the hook (and its event loop) must live on this thread.
    platform::run_hook(peer)
}

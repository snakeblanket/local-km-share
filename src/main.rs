mod clipboard;
mod config;
mod gui;
mod identity;
mod input;
mod keymap;
mod net;
mod pairing;
mod peer;
mod platform;
mod protocol;
mod secure;
mod status;
mod udpcrypt;

use anyhow::Result;
use clap::Parser;
use config::{Cli, Settings};

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    // No arguments: open the settings window (the GUI launches this same binary as the engine).
    if std::env::args_os().len() == 1 {
        return gui::run();
    }

    let cli = Cli::parse();
    let supervised = cli.supervised;
    let cfg = Settings::load(&cli.config)?;
    if supervised {
        status::watch_stdin_for_shutdown();
    }
    status::handle_termination_signals();

    if !platform::check_permissions() {
        anyhow::bail!("required OS permission is missing (see message above)");
    }
    platform::init();

    peer::run(cfg)
}

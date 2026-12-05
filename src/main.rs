mod clipboard;
#[cfg(feature = "gui")]
mod gui;
mod config;
mod input;
mod keymap;
mod net;
mod peer;
mod platform;
mod protocol;
mod status;

use anyhow::Result;
use clap::Parser;
use config::{Cli, Config};

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    // No arguments: open the settings window (the GUI launches this same binary as the engine).
    #[cfg(feature = "gui")]
    if std::env::args_os().len() == 1 {
        return gui::run();
    }

    let cli = Cli::parse();
    let supervised = cli.supervised;
    let cfg = Config::load(cli)?;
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

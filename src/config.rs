use crate::input::Edge;
use crate::keymap::ModMap;
use anyhow::{bail, Context, Result};
use clap::{Parser, ValueEnum};
use serde::Deserialize;
use std::net::SocketAddr;
use std::path::PathBuf;

#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
#[serde(rename_all = "lowercase")]
#[value(rename_all = "lower")]
pub enum Role {
    Master,
    Client,
}

#[derive(Parser, Debug)]
#[command(name = "local-kvm", version, about = "Share mouse and keyboard between Windows and macOS over LAN")]
pub struct Cli {
    #[arg(long, value_enum)]
    pub role: Option<Role>,
    /// master (waits): TCP+UDP listen address. client (dials): local UDP receive address.
    #[arg(long)]
    pub bind: Option<SocketAddr>,
    /// client: the other machine's address. master: only accept this IP (optional).
    #[arg(long)]
    pub peer: Option<SocketAddr>,
    /// Edge of this screen the other machine is on.
    #[arg(long, value_enum)]
    pub edge: Option<Edge>,
    /// Config file (default: ./config.toml if it exists).
    #[arg(long)]
    pub config: Option<PathBuf>,
    /// Used by the GUI: print `@status:` lines and exit when stdin closes.
    #[arg(long, hide = true)]
    pub supervised: bool,
}

#[derive(Deserialize, Debug, Default)]
#[serde(default)]
pub struct FileConfig {
    pub role: Option<Role>,
    pub bind: Option<SocketAddr>,
    pub peer: Option<SocketAddr>,
    pub edge: Option<Edge>,
    pub edge_inset: Option<i32>,
    pub invert_scroll_x: bool,
    pub invert_scroll_y: bool,
    /// Share clipboard text (default on).
    pub clipboard: Option<bool>,
    pub keymap: ModMap,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub role: Role,
    pub bind: SocketAddr,
    pub peer: Option<SocketAddr>,
    /// Edge of this screen the other machine is on (crossing it moves control there).
    pub edge: Edge,
    /// Pixels the cursor is placed inside the edge after a switch, to avoid ping-pong.
    pub edge_inset: i32,
    pub invert_scroll_x: bool,
    pub invert_scroll_y: bool,
    pub clipboard: bool,
    pub keymap: ModMap,
}

pub const DEFAULT_MASTER_BIND: &str = "0.0.0.0:24800";
pub const DEFAULT_CLIENT_BIND: &str = "0.0.0.0:24801";

impl Config {
    pub fn load(cli: Cli) -> Result<Config> {
        let file = match &cli.config {
            Some(p) => read_file(p)?,
            None => {
                let p = PathBuf::from("config.toml");
                if p.exists() {
                    read_file(&p)?
                } else {
                    FileConfig::default()
                }
            }
        };

        let Some(role) = cli.role.or(file.role) else {
            bail!("role is required: pass --role master|client or set `role` in config.toml");
        };
        let bind = cli.bind.or(file.bind).unwrap_or_else(|| {
            match role {
                Role::Master => DEFAULT_MASTER_BIND,
                Role::Client => DEFAULT_CLIENT_BIND,
            }
            .parse()
            .expect("valid default address")
        });
        let peer = cli.peer.or(file.peer);
        if role == Role::Client && peer.is_none() {
            bail!("role client needs the other machine's address: --peer <ip>:<port>");
        }
        Ok(Config {
            role,
            bind,
            peer,
            edge: cli.edge.or(file.edge).unwrap_or(Edge::Right),
            edge_inset: file.edge_inset.unwrap_or(16).max(2),
            invert_scroll_x: file.invert_scroll_x,
            invert_scroll_y: file.invert_scroll_y,
            clipboard: file.clipboard.unwrap_or(true),
            keymap: file.keymap,
        })
    }
}

pub fn read_file(p: &PathBuf) -> Result<FileConfig> {
    let text = std::fs::read_to_string(p).with_context(|| format!("reading {}", p.display()))?;
    toml::from_str(&text).with_context(|| format!("parsing {}", p.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sample() {
        let f: FileConfig = toml::from_str(
            r#"
            role = "client"
            peer = "192.168.0.10:24800"
            edge = "left"
            [keymap]
            lctrl = "control"
            lwin = "command"
            "#,
        )
        .unwrap();
        assert_eq!(f.role, Some(Role::Client));
        assert_eq!(f.edge, Some(Edge::Left));
        assert_eq!(f.keymap.lctrl, crate::keymap::MacMod::Control);
    }
}

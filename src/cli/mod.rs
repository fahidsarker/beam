//! The `ipclip` command.

mod background;
mod config;
mod doctor;
mod pair;
mod peers;
pub(crate) mod receive;
pub(crate) mod send;
mod setup;
mod syncs;
mod uninstall;

use std::io::{stdin, stdout};
use std::path::PathBuf;

use anyhow::Result;
use clap::{CommandFactory, Parser, Subcommand};
use clap_complete::Shell;
use serde::Serialize;

use crate::config::Home;
use crate::util::now_ms;
use crate::{daemon, service};

/// Copy on one device, paste on your others.
#[derive(Parser)]
#[command(version, arg_required_else_help = true)]
struct Cli {
    /// Keep settings and data in this folder instead of ~/.config/ipclip
    #[arg(long, env = "IPCLIP_HOME", global = true, value_name = "FOLDER")]
    home: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Set up this device step by step
    Setup,
    /// Start ipclip in the background, now and at every login
    Start,
    /// Stop ipclip, and don't start it at login
    Stop,
    /// Stop and start ipclip, for example after changing a setting
    Restart,
    /// Show whether ipclip is running, and its peers
    Status {
        /// Print as JSON. Times are in milliseconds since 1970
        #[arg(long)]
        json: bool,
    },
    /// Find out why something doesn't work, and how to fix it
    Doctor {
        /// Print as JSON
        #[arg(long)]
        json: bool,
    },
    /// Show what ipclip has been doing
    Logs {
        /// Keep showing new lines until Ctrl+C
        #[arg(short, long)]
        follow: bool,
        /// How many lines to show
        #[arg(short = 'n', long, default_value_t = 50)]
        lines: u32,
    },
    /// Pair with another device. Run it without arguments on one, then as shown on the other
    Pair {
        /// The other device's address
        #[arg(requires = "code")]
        address: Option<String>,
        /// The code shown on the other device
        code: Option<String>,
        /// What to call the other device here
        #[arg(long)]
        name: Option<String>,
    },
    /// List and change your paired devices
    #[command(args_conflicts_with_subcommands = true)]
    Peers {
        #[command(subcommand)]
        action: Option<peers::Action>,
        /// Print the list as JSON. Times are in milliseconds since 1970
        #[arg(long)]
        json: bool,
    },
    /// Send files, folders, text or the clipboard to a peer that runs `ipclip receive`
    Send(send::Send),
    /// Accept what your peers send with `ipclip send`, until Ctrl+C
    Receive(receive::Receive),
    /// List what was sent and received, and what is still waiting
    Syncs(syncs::Syncs),
    /// Contact a peer now and send what it missed
    Sync {
        /// The peer's name
        #[arg(required_unless_present = "all", conflicts_with = "all")]
        peer: Option<String>,
        /// Contact every peer
        #[arg(long)]
        all: bool,
    },
    /// Stop sending and receiving for now. Items wait until `ipclip resume`
    Pause,
    /// Continue after `ipclip pause`
    Resume,
    /// Remove old entries and unneeded files now. This also happens every day
    Cleanup,
    /// List and change settings
    #[command(args_conflicts_with_subcommands = true)]
    Config {
        #[command(subcommand)]
        action: Option<config::Action>,
        /// Print the list as JSON
        #[arg(long)]
        json: bool,
    },
    /// Print a script that completes ipclip commands in your shell when you press Tab
    Completions { shell: Shell },
    /// Stop ipclip and delete its settings, paired devices and history
    Uninstall {
        /// Don't ask
        #[arg(long)]
        yes: bool,
    },
    /// The background program itself. `ipclip start` runs this
    #[command(hide = true)]
    Daemon,
}

pub fn run() -> Result<()> {
    let cli = Cli::parse();
    if let Command::Completions { shell } = cli.command {
        clap_complete::generate(shell, &mut Cli::command(), "ipclip", &mut stdout());
        return Ok(());
    }
    let home = Home::open(cli.home)?;
    let runtime = tokio::runtime::Runtime::new()?;
    runtime.block_on(async {
        match cli.command {
            Command::Start => background::start(&home, &service::for_home(&home)?).await,
            Command::Stop => background::stop(&home, &service::for_home(&home)?).await,
            Command::Restart => background::restart(&home, &service::for_home(&home)?).await,
            Command::Setup => {
                let read = || {
                    let mut line = String::new();
                    stdin().read_line(&mut line).map(|_| line)
                };
                setup::run(&home, &service::for_home(&home)?, read).await
            }
            Command::Status { json } => background::status(&home, json).await,
            Command::Doctor { json } => doctor::run(&home, json).await,
            Command::Logs { follow, lines } => background::logs(&home, follow, lines),
            Command::Pair {
                address,
                code,
                name,
            } => match address.zip(code) {
                Some((address, code)) => pair::join(&home, &address, &code, name).await,
                None => pair::host(&home, name).await,
            },
            Command::Peers { action, json } => peers::run(&home, action, json),
            Command::Send(send) => send::run(&home, send).await,
            Command::Receive(receive) => receive::run(&home, receive).await,
            Command::Syncs(syncs) => syncs::run(&home, syncs),
            Command::Sync { peer, .. } => syncs::sync(&home, peer).await,
            Command::Pause => syncs::pause(&home),
            Command::Resume => syncs::resume(&home).await,
            Command::Cleanup => syncs::cleanup(&home),
            Command::Config { action, json } => config::run(&home, action, json).await,
            Command::Completions { .. } => unreachable!("handled above"),
            Command::Uninstall { yes } => {
                uninstall::run(&home, &service::for_home(&home)?, yes).await
            }
            Command::Daemon => daemon::run(&home).await,
        }
    })
}

/// How long ago something happened, like `5 minutes ago`.
fn ago(time: Option<i64>) -> String {
    let Some(time) = time else {
        return "never".into();
    };
    let minutes = now_ms().saturating_sub(time) / 60_000;
    let (count, unit) = match minutes {
        ..1 => return "just now".into(),
        1..60 => (minutes, "minute"),
        60..1440 => (minutes / 60, "hour"),
        _ => (minutes / 1440, "day"),
    };
    format!("{count} {unit}{} ago", if count == 1 { "" } else { "s" })
}

fn print_json(value: &impl Serialize) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

/// Like `1 entry` or `2 entries`.
fn count(number: usize, one: &str, many: &str) -> String {
    format!("{number} {}", if number == 1 { one } else { many })
}

/// A rounded size, like `1.2MB`.
fn readable_size(bytes: u64) -> String {
    let size = bytes as f64;
    match bytes {
        ..1_000 => format!("{bytes}B"),
        1_000..1_000_000 => format!("{:.1}KB", size / 1e3),
        1_000_000..1_000_000_000 => format!("{:.1}MB", size / 1e6),
        _ => format!("{:.1}GB", size / 1e9),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_are_defined_correctly() {
        Cli::command().debug_assert();
        assert!(Cli::try_parse_from(["ipclip", "pair", "10.0.0.1"]).is_err());
        assert!(Cli::try_parse_from(["ipclip", "pair", "10.0.0.1", "1234-5678"]).is_ok());
    }

    #[test]
    fn times_read_naturally() {
        let minutes = |n: i64| ago(Some(now_ms() - n * 60_000 - 1));
        assert_eq!(ago(None), "never");
        assert_eq!(minutes(0), "just now");
        assert_eq!(minutes(1), "1 minute ago");
        assert_eq!(minutes(150), "2 hours ago");
        assert_eq!(minutes(3 * 1440), "3 days ago");
    }
}

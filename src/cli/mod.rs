//! The `beam` command.

mod background;
pub(crate) mod browse;
pub(crate) mod clipboard;
mod config;
mod doctor;
pub(crate) mod fetch;
pub(crate) mod history;
pub(crate) mod inbox;
mod ls;
mod moved;
mod pair;
mod peers;
pub(crate) mod receive;
mod screen;
pub(crate) mod send;
mod setup;
pub(crate) mod share;
mod uninstall;

use std::env::args_os;
use std::ffi::OsString;
use std::io::{IsTerminal, Write, stdin, stdout};
use std::path::PathBuf;

use anyhow::{Result, anyhow, bail, ensure};
use clap::error::{ContextKind, ContextValue, ErrorKind};
use clap::{ArgAction, Args, CommandFactory, Parser, Subcommand};
use clap_complete::Shell;
use serde::Serialize;

use self::screen::clean;
use crate::config::Home;
use crate::db::Db;
use crate::util::now_ms;
use crate::{daemon, service};

/// Beam any files anywhere
#[derive(Parser)]
#[command(
    version,
    disable_version_flag = true,
    arg_required_else_help = true,
    help_template = help_template()
)]
struct Cli {
    /// Keep settings and data in this folder instead of ~/.config/beam
    #[arg(long, env = "BEAM_HOME", global = true, value_name = "FOLDER")]
    home: Option<PathBuf>,
    /// Use this settings file instead of config.toml in that folder
    #[arg(long, env = "BEAM_CONFIG", global = true, value_name = "FILE")]
    config: Option<PathBuf>,
    /// Print version
    // The one that clap adds only has -V, which still works.
    #[arg(short = 'v', short_alias = 'V', long, action = ArgAction::Version)]
    version: (),
    #[command(subcommand)]
    command: Command,
}

/// In the order of [`GROUPS`].
#[derive(Subcommand)]
enum Command {
    /// Send files, folders, text or the clipboard to a peer, or into one of its shared folders
    Send(send::Send),
    /// Accept what peers send, until Ctrl+C
    Receive(receive::Receive),
    /// Download a file or folder that a peer shares
    Fetch(fetch::Fetch),
    /// List what is in a shared folder of a peer, or which ones it shares
    Ls(ls::Ls),
    /// Look around and move files both ways. `beam <peer>` does the same
    Browse(browse::Browse),
    /// Show a pairing code, or use the code that the other device shows
    Pair {
        /// What to call the other device here
        name: Option<String>,
        /// The other device's address, or a URL that leads to it
        #[arg(requires = "code")]
        address: Option<String>,
        /// The code shown on the other device
        code: Option<String>,
    },
    /// List your devices, rename or unpair them, and set where to reach them
    #[command(args_conflicts_with_subcommands = true)]
    Peers {
        #[command(subcommand)]
        action: Option<peers::Action>,
        /// Print the list as JSON. Times are in milliseconds since 1970
        #[arg(long)]
        json: bool,
    },
    /// Show who may always send here, and where it goes. Turn that on or off
    #[command(args_conflicts_with_subcommands = true)]
    Inbox {
        #[command(subcommand)]
        action: Option<inbox::Action>,
        /// Print the list as JSON
        #[arg(long)]
        json: bool,
    },
    /// List shared folders, and who can use them. Share more, or stop that
    #[command(args_conflicts_with_subcommands = true)]
    Share {
        #[command(subcommand)]
        action: Option<share::Action>,
        /// Like images:/path/to/folder. Add :ro to let peers only read it
        #[arg(value_name = "NAME:FOLDER")]
        folders: Vec<String>,
        #[command(flatten)]
        to: share::To,
    },
    /// Show whether the clipboard is synced. Turn that on or off, and use the history
    Clip {
        #[command(subcommand)]
        action: Option<clipboard::Action>,
    },
    /// Set up this device step by step
    Setup(Port),
    /// Run beam in the background, now and at every login
    Start(Port),
    /// Stop beam, and don't start it at login
    Stop,
    /// Stop and start beam, for example after changing a setting
    Restart(Port),
    /// Show what is running and turned on
    Status {
        /// Print as JSON. Times are in milliseconds since 1970
        #[arg(long)]
        json: bool,
    },
    /// Find problems and how to fix them
    Doctor {
        /// Print as JSON
        #[arg(long)]
        json: bool,
    },
    /// Show what beam has been doing
    Logs {
        /// Keep showing new lines until Ctrl+C
        #[arg(short, long)]
        follow: bool,
        /// How many lines to show
        #[arg(short = 'n', long, default_value_t = 50)]
        lines: u32,
    },
    /// List settings, and show or change one
    #[command(args_conflicts_with_subcommands = true)]
    Config {
        #[command(subcommand)]
        action: Option<config::Action>,
        /// Print the list as JSON
        #[arg(long)]
        json: bool,
    },
    /// Remove expired items now. This also happens every day
    Cleanup,
    /// Complete commands with Tab. Prints the script for your shell
    Completions { shell: Shell },
    /// Stop beam and delete its data: settings, paired devices and history
    Uninstall {
        /// Don't ask
        #[arg(long)]
        yes: bool,
    },
    /// The background program itself. `beam start` runs this
    #[command(hide = true)]
    Daemon,
    /// The name of a peer, to browse it.
    #[command(external_subcommand)]
    Peer(Vec<OsString>),
}

/// How `beam --help` lists the commands.
const GROUPS: &[(&str, &[&str])] = &[
    ("Move files", &["send", "receive", "fetch", "ls", "browse"]),
    ("Devices", &["pair", "peers"]),
    ("Always on", &["inbox", "share", "clip"]),
    (
        "This device",
        &[
            "setup",
            "start",
            "stop",
            "restart",
            "status",
            "doctor",
            "logs",
            "config",
            "cleanup",
            "completions",
            "uninstall",
        ],
    ),
];

/// The help of `beam`. clap itself can only put options in groups, but not commands.
fn help_template() -> String {
    let known = Command::augment_subcommands(clap::Command::new("beam"));
    let (header, literal) = (
        known.get_styles().get_header(),
        known.get_styles().get_literal(),
    );
    let names = GROUPS.iter().flat_map(|(_, names)| *names);
    let width = names.map(|name| name.len()).max().unwrap_or(0);
    let mut text = "{about-with-newline}\n{usage-heading} {usage}\n".to_owned();
    for (group, names) in GROUPS {
        text += &format!("\n{header}{group}:{header:#}\n");
        for name in *names {
            let command = known.find_subcommand(name);
            let about = command.and_then(clap::Command::get_about);
            let about = about.map(ToString::to_string).unwrap_or_default();
            text += &format!("  {literal}{name:<width$}{literal:#}  {about}\n");
        }
    }
    text + &format!("\n{header}Options:{header:#}\n{{options}}")
}

#[derive(Args)]
struct Port {
    /// Listen on this port from now on. It is saved in the settings
    #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
    port: Option<u16>,
}

pub fn run() -> Result<()> {
    let arguments: Vec<_> = args_os().collect();
    let mut cli = match Cli::try_parse_from(&arguments) {
        Ok(cli) => cli,
        Err(error) => match moved::argument(&error, &arguments) {
            Some(answer) => bail!(answer),
            None => error.exit(),
        },
    };
    if let Command::Peer(words) = &cli.command {
        // Also if a peer has this name: whoever types an old command doesn't mean to browse it.
        if let Some(answer) = moved::command(words) {
            bail!(answer);
        }
        cli = as_browse(&arguments, words, &cli)?;
    }
    if let Command::Completions { shell } = cli.command {
        clap_complete::generate(shell, &mut Cli::command(), "beam", &mut stdout());
        return Ok(());
    }
    let mut home = Home::open(cli.home)?;
    let chosen = cli.config.is_some();
    if let Some(file) = &cli.config {
        home = home.with_config(file)?;
    }
    let runtime = tokio::runtime::Runtime::new()?;
    runtime.block_on(async {
        if cli.command.uses_settings() {
            config::note_other_file(&home).await;
        }
        match cli.command {
            Command::Start(Port { port }) => {
                background::start(&home, &service::for_home(&home)?, port).await
            }
            Command::Stop => background::stop(&home, &service::for_home(&home)?).await,
            Command::Restart(Port { port }) => {
                background::restart(&home, &service::for_home(&home)?, port, chosen).await
            }
            Command::Setup(Port { port }) => {
                config::refuse_other_file(&home, chosen).await?;
                let read = || {
                    let mut line = String::new();
                    stdin().read_line(&mut line).map(|_| line)
                };
                setup::run(&home, &service::for_home(&home)?, port, read).await
            }
            Command::Status { json } => background::status(&home, json).await,
            Command::Doctor { json } => doctor::run(&home, json).await,
            Command::Logs { follow, lines } => background::logs(&home, follow, lines),
            Command::Pair {
                name,
                address,
                code,
            } => match address.zip(code) {
                Some((address, code)) => pair::join(&home, &address, &code, name, chosen).await,
                None => pair::host(&home, name, chosen).await,
            },
            Command::Peers { action, json } => peers::run(&home, action, json, chosen).await,
            Command::Send(send) => send::run(&home, send).await,
            Command::Receive(receive) => receive::run(&home, receive).await,
            Command::Fetch(fetch) => fetch::run(&home, fetch).await,
            Command::Ls(ls) => ls::run(&home, ls).await,
            Command::Inbox { action, json } => inbox::run(&home, action, json).await,
            Command::Share {
                action,
                folders,
                to,
            } => share::run(&home, action, &folders, to, chosen).await,
            Command::Browse(browse) => browse::run(&home, browse).await,
            Command::Clip { action } => clipboard::run(&home, action).await,
            Command::Cleanup => history::cleanup(&home),
            Command::Config { action, json } => config::run(&home, action, json, chosen).await,
            Command::Completions { .. } | Command::Peer(_) => unreachable!("handled above"),
            Command::Uninstall { yes } => {
                uninstall::run(&home, &service::for_home(&home)?, yes).await
            }
            Command::Daemon => daemon::run(&home).await,
        }
    })
}

/// Reads `beam <peer>` as `beam browse <peer>`, if there is such a peer. `words` is the unknown
/// command with everything after it.
fn as_browse(arguments: &[OsString], words: &[OsString], cli: &Cli) -> Result<Cli> {
    let mut longer = arguments.to_vec();
    longer.insert(arguments.len() - words.len(), "browse".into());
    let browse = Cli::try_parse_from(longer);
    if let Err(error) = &browse
        && error.kind() == ErrorKind::DisplayHelp
    {
        error.exit();
    }
    // The option can also be after the name.
    let home = Home::at(browse.as_ref().unwrap_or(cli).home.clone())?;
    let word = words[0].to_string_lossy();
    let name = word.split(':').next().unwrap_or_default();
    // A typo must not set anything up.
    if home.database().exists() && Db::open(&home)?.peer_named(name).is_ok() {
        return browse.or_else(|error| error.exit());
    }
    Err(anyhow!(
        "there is no command or peer called \"{}\".{} See your peers with `beam peers`, and all \
         commands with `beam --help`",
        clean(name),
        similar(name).map_or_else(String::new, |command| format!(
            " Did you mean `beam {command}`?"
        ))
    ))
}

/// The command that this was probably meant to be.
fn similar(word: &str) -> Option<String> {
    let known = Cli::command();
    let known = known
        .get_subcommands()
        .filter(|command| !command.is_hide_set());
    // Without the one for peers, which takes every word.
    let commands = clap::Command::new("beam").subcommands(known.cloned());
    let error = commands.try_get_matches_from(["beam", word]).err()?;
    match error.get(ContextKind::SuggestedSubcommand)? {
        // The best one is the last. With another first letter, it is rarely what was meant.
        ContextValue::Strings(similar) => {
            let first = word.chars().next()?.to_ascii_lowercase();
            let mut best_first = similar.iter().rev();
            best_first
                .find(|command| command.starts_with(first))
                .cloned()
        }
        _ => None,
    }
}

impl Command {
    /// Whether it reads settings that the running program should use too. The others deal with
    /// that themselves.
    fn uses_settings(&self) -> bool {
        match self {
            Self::Config { action, .. } => !matches!(action, Some(config::Action::Set { .. })),
            Self::Share {
                action, folders, ..
            } => match action {
                None => folders.is_empty(),
                Some(share::Action::Remove { .. }) => false,
                Some(share::Action::Pause { .. } | share::Action::Resume { .. }) => true,
            },
            Self::Pair { name, .. } => name.is_none(),
            Self::Peers { action, .. } => !matches!(
                action,
                Some(peers::Action::Rename { .. } | peers::Action::Remove { .. })
            ),
            Self::Status { .. }
            | Self::Fetch(_)
            | Self::Ls(_)
            | Self::Browse(_)
            | Self::Send(_)
            | Self::Receive(_) => true,
            _ => false,
        }
    }
}

/// Asks before deleting something. Without a terminal, `--yes` is needed.
fn confirm() -> Result<bool> {
    ensure!(
        stdin().is_terminal(),
        "add --yes to do this without being asked"
    );
    print!("Continue? [y/N]: ");
    stdout().flush()?;
    let mut answer = String::new();
    stdin().read_line(&mut answer)?;
    let yes = matches!(answer.trim(), "y" | "Y" | "yes");
    if !yes {
        println!("Nothing was changed.");
    }
    Ok(yes)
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
        let pair = |arguments: &[&str]| {
            Cli::try_parse_from([&["beam", "pair"], arguments].concat()).is_ok()
        };
        assert!(pair(&[]) && pair(&["mac"]));
        assert!(!pair(&["mac", "10.0.0.1"]));
        assert!(pair(&["mac", "10.0.0.1", "1234-5678"]));
        for command in ["start", "restart", "setup"] {
            let port = |port| Cli::try_parse_from(["beam", command, "--port", port]).is_ok();
            assert!(port("1") && port("65535"));
            assert!(!port("0") && !port("65536") && !port("x"));
        }
    }

    #[test]
    fn what_to_send_and_where_to_can_be_combined() {
        let send = |arguments: &str| {
            let arguments = arguments.split(' ');
            Cli::try_parse_from(["beam", "send"].into_iter().chain(arguments)).is_ok()
        };
        for arguments in [
            "x --to a",
            "x y --to a:b --force",
            "x --to a: --force",
            "--to a --text hi",
            "--to a --clipboard",
            "--to a -- --text",
            "x",
            "x y --force",
            "--text hi",
            "--clipboard",
        ] {
            assert!(send(arguments), "{arguments}");
        }
        for arguments in [
            "x --to",
            "x --to a --to b",
            "x --to a --inbox",
            "x --to a --text hi",
            "x --to a --clipboard",
            "--to a --text hi --force",
            "--to a --clipboard --force",
            "--to a --clipboard --text hi",
        ] {
            assert!(!send(arguments), "{arguments}");
        }
    }

    #[test]
    fn every_command_is_in_one_group_of_the_help() {
        let cli = Cli::command();
        let visible = cli
            .get_subcommands()
            .filter(|command| !command.is_hide_set());
        let visible: Vec<_> = visible.map(clap::Command::get_name).collect();
        let grouped: Vec<_> = GROUPS.iter().flat_map(|(_, names)| *names).collect();
        assert_eq!(visible.iter().collect::<Vec<_>>(), grouped);
        let help = Cli::command().render_help().to_string();
        for (group, names) in GROUPS {
            let (_, after) = help.split_once(&format!("\n{group}:\n")).unwrap();
            let lines: Vec<_> = after.lines().take(names.len()).collect();
            for (line, name) in lines.iter().zip(*names) {
                let (first, about) = line.trim().split_once("  ").unwrap();
                assert!(first == *name && !about.trim().is_empty(), "{line}");
            }
        }
        assert!(help.contains("`beam <peer>`") && help.contains("--home <FOLDER>"));
        for hidden in ["peers", "config"] {
            let mut cli = Cli::command();
            let help = cli.find_subcommand_mut(hidden).unwrap().render_help();
            assert!(!help.to_string().contains("\n  list "), "{help}");
            assert!(Cli::try_parse_from(["beam", hidden, "list"]).is_ok());
        }
    }

    #[test]
    fn a_typo_gets_a_suggestion() {
        assert_eq!(similar("fetc").as_deref(), Some("fetch"));
        assert_eq!(similar("brows").as_deref(), Some("browse"));
        assert_eq!(similar("Statsu").as_deref(), Some("status"));
        assert_eq!(similar("clipboard").as_deref(), Some("clip"));
        // `stop` has many of the letters of `history`.
        for word in ["xyz", "upload", "history", ""] {
            assert_eq!(similar(word), None, "{word}");
        }
    }

    #[test]
    fn no_command_or_setting_mentions_a_cache() {
        fn check(command: &mut clap::Command) {
            let help = command.render_long_help().to_string().to_lowercase();
            assert!(!help.contains("cache"), "{help}");
            command.get_subcommands_mut().for_each(check);
        }
        check(&mut Cli::command());
        let settings = crate::config::Config::default().entries().unwrap();
        assert!(settings.iter().all(|(name, _)| !name.contains("cache")));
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

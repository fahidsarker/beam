//! `share`: the folders that peers can use, and who has access to them now. The folders are in the
//! settings, and the background program is told about every change. The access is in the database, so
//! it applies at once.

use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Subcommand};
use serde_json::json;

use super::config::{refuse_other_file, unused};
use crate::client::ENCRYPTION_OFF;
use crate::config::{Config, Home, Mount, user_folder};
use crate::control::{self, Ask, Connection};
use crate::db::Db;
use crate::health::Access;
use crate::words;

#[derive(Subcommand)]
pub enum Action {
    /// Stop sharing folders with peers. The folders themselves stay as they are
    Remove {
        /// The names of the shared folders
        #[arg(required = true, value_name = "NAME")]
        names: Vec<String>,
        #[command(flatten)]
        from: From,
    },
    /// No access for now. The folders stay set up
    Pause {
        /// The names of the peers. Without any, it is for everyone
        #[arg(value_name = "PEER")]
        peers: Vec<String>,
    },
    /// Give access again
    Resume {
        /// The names of the peers
        #[arg(value_name = "PEER")]
        peers: Vec<String>,
    },
}

#[derive(Args)]
pub struct To {
    /// The peers that get the folders. This comes after the folders
    #[arg(long, value_name = "PEER", num_args = 0..)]
    pub to: Option<Vec<String>>,
    /// Share with every peer that is paired now. Devices that you pair later get nothing
    #[arg(long)]
    pub all_peers: bool,
}

#[derive(Args)]
pub struct From {
    /// The peers that can't use them any more. This comes after the names
    #[arg(long, value_name = "PEER", num_args = 0..)]
    pub from: Option<Vec<String>>,
    /// Stop sharing them with every peer
    #[arg(long)]
    pub all_peers: bool,
}

/// `chosen` is set if the user named the settings file.
pub async fn run(
    home: &Home,
    action: Option<Action>,
    folders: &[String],
    to: To,
    chosen: bool,
) -> Result<()> {
    match action {
        None => add(home, folders, to, chosen).await,
        Some(Action::Remove { names, from }) => remove(home, &names, from, chosen).await,
        Some(Action::Pause { peers }) => pause(home, &peers),
        Some(Action::Resume { peers }) => resume(home, &peers).await,
    }
}

/// Without any folder, lists the shared ones.
pub async fn add(home: &Home, mounts: &[String], to: To, chosen: bool) -> Result<()> {
    if to.to.iter().flatten().any(|peer| peer.contains(':')) {
        bail!("name the folders before --to, like: beam share images:/path/to/folder --to laptop");
    }
    if mounts.is_empty() {
        ensure!(
            to.to.is_none() && !to.all_peers,
            "name a folder to share too, like: beam share images:/path/to/folder --to laptop"
        );
        return list(home);
    }
    refuse_other_file(home, chosen).await?;
    let db = Db::open(home)?;
    let known = known_peers(&db)?;
    let peers = match chosen_peers("--to", to.to, to.all_peers)? {
        Chosen::All => known,
        Chosen::Named(peers) => {
            for peer in &peers {
                db.peer_named(peer)?;
            }
            peers
        }
        Chosen::Nobody => bail!(
            "say which peers may use it, like: {}\nOr use --all-peers for all that are paired now. \
             Your peers: {}",
            example(&known[0]),
            known.join(", ")
        ),
    };
    let mut folders: Vec<Mount> = Vec::new();
    for text in mounts {
        let mount = find_folder(home, Mount::parse(&peers[0], text)?)?;
        ensure!(
            folders.iter().all(|other| other.name != mount.name),
            "{} is there twice",
            mount.name
        );
        folders.push(mount);
    }
    let for_peer = |mount: &Mount, peer: &String| Mount {
        peer: peer.clone(),
        ..mount.clone()
    };
    let new = folders.iter();
    let new = new.flat_map(|mount| peers.iter().map(|peer| for_peer(mount, peer)));
    let new: Vec<_> = new.collect();
    let before = Config::load(home)?.mounts;
    Config::add_mounts(home, &new)?;
    let config = Config::load(home)?;
    for mount in &folders {
        println!("Shared {}", describe(mount, &peers));
        let is_replaced = |old: &&Mount| {
            old.name == mount.name
                && peers.contains(&old.peer)
                && **old != for_peer(mount, &old.peer)
        };
        for (old, peers) in by_folder(before.iter().filter(is_replaced)) {
            println!("Before, it was {}", describe(old, &peers));
        }
        let theirs = config.mounts.iter();
        let theirs = theirs.filter(|other| peers.contains(&other.peer));
        for warning in warnings(mount, theirs)? {
            println!("Warning: {warning}");
        }
    }
    let note = unused(home).await?;
    let is_used = note.is_none() && reload(home).await.context("nobody got access")?;
    if is_used && config.encryption {
        // The others may have been paused, which must not end by itself.
        let mut first = peers.clone();
        first.retain(|peer| before.iter().all(|mount| mount.peer != *peer));
        db.serve_to(&first)?;
    }
    let served = db.served()?;
    let (with, without): (Vec<_>, Vec<_>) = peers
        .iter()
        .cloned()
        .partition(|peer| served.contains(peer));
    if !config.encryption {
        println!("Nobody has access. {}", encryption_off());
    } else if is_used && !with.is_empty() {
        println!("{}", what_they_can_do(&with, &folders));
    }
    if let Some(note) = &note {
        println!("{note}");
    } else if !is_used {
        println!("beam isn't running, so nobody can use it yet. Start it with: beam start");
    }
    if !without.is_empty() {
        println!(
            "{} can't use your shared folders{}. To allow that, run: beam share resume {}",
            without.join(", "),
            if is_used && config.encryption {
                ""
            } else {
                " after that either"
            },
            without.join(" ")
        );
    }
    if is_used {
        println!("{}", words::TRYING_MOUNT);
        for mount in &folders {
            try_out(home, mount, &peers).await?;
        }
    }
    Ok(())
}

/// Like `laptop can use images, videos now. That includes changing and deleting files in videos.`
fn what_they_can_do(peers: &[String], folders: &[Mount]) -> String {
    let names = |folders: &mut dyn Iterator<Item = &Mount>| {
        let names: Vec<_> = folders.map(|mount| &*mount.name).collect();
        names.join(", ")
    };
    let peers = peers.join(", ");
    let mut text = format!("{peers} can use {} now.", names(&mut folders.iter()));
    let writable = names(&mut folders.iter().filter(|mount| mount.writable));
    if !writable.is_empty() {
        text += &format!(
            " That includes changing and deleting files in {writable}. Add :ro to the folder if \
             reading is enough."
        );
    }
    text
}

pub async fn remove(home: &Home, names: &[String], from: From, chosen: bool) -> Result<()> {
    refuse_other_file(home, chosen).await?;
    let mounts = Config::load(home)?.mounts;
    let holders = |name: &String| {
        let holders = mounts.iter().filter(|mount| mount.name == *name);
        holders.map(|mount| mount.peer.clone()).collect::<Vec<_>>()
    };
    for name in names {
        ensure!(
            !holders(name).is_empty(),
            "there is no shared folder called {name}. See: beam share"
        );
    }
    let peers = match chosen_peers("--from", from.from, from.all_peers)? {
        Chosen::All => None,
        Chosen::Named(peers) => Some(peers),
        Chosen::Nobody => {
            let holders = unique(names.iter().flat_map(holders));
            bail!(
                "say which peers should lose it, like: beam share remove {} --from {}\nOr use \
                 --all-peers. It is shared with: {}",
                names.join(" "),
                holders[0],
                holders.join(", ")
            )
        }
    };
    let db = Db::open(home)?;
    for peer in peers.iter().flatten() {
        // It can also be one that is only left in the settings.
        if mounts.iter().all(|mount| mount.peer != *peer) {
            db.peer_named(peer)?;
        }
        for name in names {
            ensure!(
                mounts.iter().any(|mount| mount.is(peer, name)),
                "{peer} has no shared folder called {name}. Nothing was changed. See: beam share"
            );
        }
    }
    Config::remove_mounts(home, |mount| {
        let is_from = peers
            .as_ref()
            .is_none_or(|peers| peers.contains(&mount.peer));
        is_from && names.contains(&mount.name)
    })?;
    for name in unique(names.iter().cloned()) {
        let peers = peers.clone().unwrap_or_else(|| holders(&name));
        println!("{} can't use {name} any more.", peers.join(", "));
    }
    apply(home).await
}

/// Who was named with `--to` or `--from`, each one once.
enum Chosen {
    Named(Vec<String>),
    All,
    Nobody,
}

fn chosen_peers(option: &str, named: Option<Vec<String>>, all: bool) -> Result<Chosen> {
    let named = unique(named.into_iter().flatten());
    ensure!(
        named.is_empty() || !all,
        "name the peers after {option}, or use --all-peers, but not both"
    );
    Ok(match (named.is_empty(), all) {
        (_, true) => Chosen::All,
        (true, false) => Chosen::Nobody,
        (false, false) => Chosen::Named(named),
    })
}

pub fn unique(names: impl Iterator<Item = String>) -> Vec<String> {
    let mut unique = Vec::new();
    for name in names {
        if !unique.contains(&name) {
            unique.push(name);
        }
    }
    unique
}

/// Ends the access of these peers, or of everyone.
fn pause(home: &Home, peers: &[String]) -> Result<()> {
    let db = Db::open(home)?;
    let ended = db.stop_serving(peers)?;
    if ended.is_empty() {
        println!("Nothing changed, because they had no access.");
    } else {
        println!(
            "{} can't use your shared folders any more. To allow it again, run: beam share resume {}",
            ended.join(", "),
            ended.join(" ")
        );
    }
    println!("Access: {}", access(&Config::load(home)?, &db)?);
    Ok(())
}

async fn resume(home: &Home, peers: &[String]) -> Result<()> {
    let config = Config::load(home)?;
    let db = Db::open(home)?;
    if peers.is_empty() {
        let known = known_peers(&db)?;
        bail!(
            "say which peers may use your shared folders, like: beam share resume {}\nYour peers: {}",
            known[0],
            known.join(", ")
        );
    }
    ensure!(config.encryption, ENCRYPTION_OFF);
    db.serve_to(peers)?;
    show(&config, &db)?;
    if control::status(home).await?.is_none() {
        println!("beam isn't running. Start it with: beam start");
    }
    Ok(())
}

/// The names of all peers. Without any, it says how to get one.
pub fn known_peers(db: &Db) -> Result<Vec<String>> {
    let known: Vec<_> = db.peers()?.into_iter().map(|peer| peer.name).collect();
    ensure!(
        !known.is_empty(),
        "you have no peers yet. Pair a device with: beam pair"
    );
    Ok(known)
}

fn list(home: &Home) -> Result<()> {
    show(&Config::load(home)?, &Db::open(home)?)
}

/// Prints the shared folders, and who can use them now.
fn show(config: &Config, db: &Db) -> Result<()> {
    for (mount, peers) in by_folder(&config.mounts) {
        println!("{}", describe(mount, &peers));
    }
    if config.mounts.is_empty() {
        println!(
            "Nothing is shared yet. Share a folder with: {}",
            example("<peer>")
        );
    }
    println!("\nAccess: {}", access(config, db)?);
    let mut without = db.served()?;
    without.retain(|peer| config.mounts.iter().all(|mount| mount.peer != *peer));
    if !without.is_empty() {
        println!(
            "Nothing is shared with {} yet. Share a folder with: {}",
            without.join(", "),
            example(&without.join(" "))
        );
    }
    Ok(())
}

/// Who can use the shared folders right now, and what to do about the others.
pub fn access(config: &Config, db: &Db) -> Result<String> {
    if !config.encryption {
        return Ok(format!("nobody. {}", encryption_off()));
    }
    let served = db.served()?;
    let mut without: Vec<_> = db.peers()?.into_iter().map(|peer| peer.name).collect();
    without.retain(|peer| {
        !served.contains(peer) && config.mounts.iter().any(|mount| mount.peer == *peer)
    });
    let mut text = if served.is_empty() {
        "nobody".into()
    } else {
        served.join(", ")
    };
    if !without.is_empty() {
        text += &format!(
            ". {} can't use the folders now. To allow that, run: beam share resume {}",
            without.join(", "),
            without.join(" ")
        );
    }
    Ok(text)
}

/// As a sentence of its own.
fn encryption_off() -> String {
    format!(
        "{}{}",
        ENCRYPTION_OFF[..1].to_uppercase(),
        &ENCRYPTION_OFF[1..]
    )
}

/// The command that shares a folder with these peers.
pub fn example(peers: &str) -> String {
    format!("beam share <name>:<folder> --to {peers}")
}

/// Puts mounts together that only differ in their peer. Returns each one with its peers, by name.
pub fn by_folder<'a>(mounts: impl IntoIterator<Item = &'a Mount>) -> Vec<(&'a Mount, Vec<String>)> {
    let mut folders: Vec<(&Mount, Vec<String>)> = Vec::new();
    for mount in mounts {
        let is_same = |known: &Mount| {
            (&known.name, &known.folder, known.writable)
                == (&mount.name, &mount.folder, mount.writable)
        };
        match folders.iter_mut().find(|(known, _)| is_same(known)) {
            Some((_, peers)) => peers.push(mount.peer.clone()),
            None => folders.push((mount, vec![mount.peer.clone()])),
        }
    }
    folders.iter_mut().for_each(|(_, peers)| peers.sort());
    folders
}

/// Like `images: /Users/me/Pictures (read-only), for laptop, phone`.
pub fn describe(mount: &Mount, peers: &[String]) -> String {
    let access = if mount.writable { "" } else { " (read-only)" };
    let folder = mount.folder.display();
    format!("{}: {folder}{access}, for {}", mount.name, peers.join(", "))
}

pub fn as_json(mount: &Mount) -> serde_json::Value {
    json!({
        "peer": mount.peer,
        "name": mount.name,
        "folder": mount.folder,
        "read_only": !mount.writable,
    })
}

/// Turns the folder that the user typed into its whole path.
fn find_folder(home: &Home, mount: Mount) -> Result<Mount> {
    let typed = mount.folder.display();
    let folder = fs::canonicalize(&mount.folder)
        .with_context(|| format!("can't share {typed}. The folder has to exist"))?;
    ensure!(folder.is_dir(), "{typed} is not a folder");
    ensure!(
        !folder.starts_with(fs::canonicalize(home.dir())?),
        "{typed} belongs to beam itself, so it can't be shared"
    );
    ensure!(
        folder.to_str().is_some(),
        "{typed} can't be shared, because its path is not valid text"
    );
    Ok(Mount { folder, ..mount })
}

/// `theirs` are all mounts of the peers that this one is for.
fn warnings<'a>(mount: &Mount, theirs: impl Iterator<Item = &'a Mount>) -> Result<Vec<String>> {
    let mut warnings = Vec::new();
    // Some computers have none, or a wrong one.
    let user = user_folder().and_then(|user| Ok(fs::canonicalize(user)?));
    if user.is_ok_and(|user| user.starts_with(&mount.folder)) {
        let mut warning = "this shares your whole home folder, also hidden files with keys and \
                           passwords."
            .to_owned();
        if mount.writable {
            warning += " Peers can even change it, which lets them run programs as you, for \
                        example through .zshrc. Add :ro if they only need to read";
        } else {
            warning += " Better share only the folders that you need elsewhere";
        }
        warnings.push(warning);
    }
    let is_around = |a: &Path, b: &Path| b.starts_with(a);
    let overlaps = |other: &&Mount| {
        let is_other = other.name != mount.name && other.writable != mount.writable;
        is_other
            && (is_around(&mount.folder, &other.folder) || is_around(&other.folder, &mount.folder))
    };
    for (other, peers) in by_folder(theirs.filter(overlaps)) {
        let (open, closed) = if mount.writable {
            (mount, other)
        } else {
            (other, mount)
        };
        warnings.push(format!(
            "{} and {} have files in common. {} can change those through {}, although {} is \
             read-only",
            mount.name,
            other.name,
            peers.join(", "),
            open.name,
            closed.name
        ));
    }
    Ok(warnings)
}

/// Makes the running beam use mounts that were removed or renamed, or says why it doesn't.
pub async fn apply(home: &Home) -> Result<()> {
    match unused(home).await? {
        Some(note) => println!("{note}"),
        None => drop(reload(home).await?),
    }
    Ok(())
}

/// Makes the background program use the changed mounts. Returns whether it is running.
async fn reload(home: &Home) -> Result<bool> {
    let Some(mut connection) = Connection::open(home).await? else {
        return Ok(false);
    };
    connection.send(&Ask::Reload).await?;
    let reloaded: Result<(), String> = connection.receive().await?;
    if let Err(reason) = reloaded {
        bail!("it is saved, but the running beam can't use it: {reason}");
    }
    Ok(true)
}

/// Finds out whether the background program can use the folder. It may need other permissions than
/// this command.
async fn try_out(home: &Home, mount: &Mount, peers: &[String]) -> Result<()> {
    let Some(mut connection) = Connection::open(home).await? else {
        return Ok(());
    };
    connection.send(&Ask::TryMount(mount.clone())).await?;
    let name = &mount.name;
    match connection.receive().await? {
        Access::Allowed => println!("It can use {name}."),
        Access::Waiting => println!("{}. {}", words::FOLDER_WAITING, words::ANSWER_FOLDER),
        Access::Missing => bail!("the folder of {name} is gone"),
        Access::Denied => bail!(
            "beam may not use {}, so peers can't do that yet either. {}",
            mount.folder.display(),
            how_to_allow(mount, peers)
        ),
    }
    Ok(())
}

pub fn how_to_allow(mount: &Mount, peers: &[String]) -> String {
    let Mount { name, folder, .. } = mount;
    let allow = words::ALLOW_FOLDER;
    if !mount.writable {
        return allow.into();
    }
    format!(
        "{allow}. If peers only need to read it, run: beam share \"{name}:{}:ro\" --to {}",
        folder.display(),
        peers.join(" ")
    )
}

//! `mount` and `unmount`: the folders that peers can use. They are in the settings, and the background
//! program is told about every change.

use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use clap::Args;
use serde_json::json;

use super::config::{refuse_other_file, unused};
use super::serve;
use crate::config::{Config, Home, Mount, user_folder};
use crate::control::{Ask, Connection};
use crate::db::Db;
use crate::health::Access;
use crate::words;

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
pub async fn add(home: &Home, mounts: &[String], to: To, chosen: bool) -> Result<()> {
    if to.to.iter().flatten().any(|peer| peer.contains(':')) {
        bail!("name the folders before --to, like: beam mount images:/path/to/folder --to laptop");
    }
    if mounts.is_empty() {
        ensure!(
            to.to.is_none() && !to.all_peers,
            "name a folder to share too, like: beam mount images:/path/to/folder --to laptop"
        );
        return list(home);
    }
    refuse_other_file(home, chosen).await?;
    let db = Db::open(home)?;
    let known = serve::known_peers(&db)?;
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
        println!("Mounted {}", describe(mount, &peers));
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
    let served = db.served()?;
    let mut unserved = peers.clone();
    unserved.retain(|peer| !served.contains(peer));
    if unserved.is_empty() || !config.encryption {
        println!("Serving: {}", serve::state(&config, &served));
    } else {
        println!(
            "{} can't use your mounts yet. To allow that, run: beam serve on {}",
            unserved.join(", "),
            unserved.join(" ")
        );
    }
    if let Some(note) = unused(home).await? {
        println!("{note}");
        return Ok(());
    }
    if !reload(home).await? {
        println!("beam isn't running. Start it with: beam start");
        return Ok(());
    }
    println!("{}", words::TRYING_MOUNT);
    for mount in &folders {
        try_out(home, mount, &peers).await?;
    }
    Ok(())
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
            "there is no mount called {name}. See: beam mount"
        );
    }
    let peers = match chosen_peers("--from", from.from, from.all_peers)? {
        Chosen::All => None,
        Chosen::Named(peers) => Some(peers),
        Chosen::Nobody => {
            let holders = unique(names.iter().flat_map(holders));
            bail!(
                "say which peers should lose it, like: beam unmount {} --from {}\nOr use \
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
                "{peer} has no mount called {name}. Nothing was changed. See: beam mount"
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

fn unique(names: impl Iterator<Item = String>) -> Vec<String> {
    let mut unique = Vec::new();
    for name in names {
        if !unique.contains(&name) {
            unique.push(name);
        }
    }
    unique
}

fn list(home: &Home) -> Result<()> {
    let config = Config::load(home)?;
    if config.mounts.is_empty() {
        println!(
            "Nothing is shared yet. Share a folder with: {}",
            example("<peer>")
        );
    }
    for (mount, peers) in by_folder(&config.mounts) {
        println!("{}", describe(mount, &peers));
    }
    let served = Db::open(home)?.served()?;
    println!("\nServing: {}", serve::state(&config, &served));
    Ok(())
}

/// The command that shares a folder with these peers.
pub fn example(peers: &str) -> String {
    format!("beam mount <name>:<folder> --to {peers}")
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
        "{allow}. If peers only need to read it, run: beam mount \"{name}:{}:ro\" --to {}",
        folder.display(),
        peers.join(" ")
    )
}

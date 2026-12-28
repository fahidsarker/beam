//! `mount` and `unmount`: the folders that peers can use. They are in the settings, and the background
//! program is told about every change.

use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use serde_json::json;

use super::config::{refuse_other_file, unused};
use super::serve;
use crate::config::{Config, Home, Mount, user_folder};
use crate::control::{Ask, Connection};
use crate::db::Db;
use crate::health::Access;
use crate::words;

/// `chosen` is set if the user named the settings file.
pub async fn add(home: &Home, mounts: &[String], chosen: bool) -> Result<()> {
    if mounts.is_empty() {
        return list(home);
    }
    refuse_other_file(home, chosen).await?;
    let mut new: Vec<Mount> = Vec::new();
    for text in mounts {
        let mount = find_folder(home, text.parse()?)?;
        ensure!(
            new.iter().all(|other| other.name != mount.name),
            "{} is there twice",
            mount.name
        );
        new.push(mount);
    }
    let before = Config::load(home)?.mounts;
    Config::add_mounts(home, &new)?;
    let config = Config::load(home)?;
    for mount in &new {
        println!("Mounted {}", describe(mount));
        let old = before.iter().find(|old| old.name == mount.name);
        if let Some(old) = old.filter(|old| *old != mount) {
            println!("Before, it was {}", describe(old));
        }
        for warning in warnings(mount, &config.mounts)? {
            println!("Warning: {warning}");
        }
    }
    let served = Db::open(home)?.served()?;
    println!("Serving: {}", serve::state(&config, &served));
    if let Some(note) = unused(home).await? {
        println!("{note}");
        return Ok(());
    }
    if !reload(home).await? {
        println!("beam isn't running. Start it with: beam start");
        return Ok(());
    }
    println!("{}", words::TRYING_MOUNT);
    for mount in new {
        try_out(home, mount).await?;
    }
    Ok(())
}

pub async fn remove(home: &Home, names: &[String], chosen: bool) -> Result<()> {
    refuse_other_file(home, chosen).await?;
    let mounts = Config::load(home)?.mounts;
    for name in names {
        ensure!(
            mounts.iter().any(|mount| mount.name == *name),
            "there is no mount called {name}. See: beam mount"
        );
    }
    Config::remove_mounts(home, names)?;
    println!("Peers can't use {} any more.", names.join(", "));
    match unused(home).await? {
        Some(note) => println!("{note}"),
        None => drop(reload(home).await?),
    }
    Ok(())
}

fn list(home: &Home) -> Result<()> {
    let config = Config::load(home)?;
    if config.mounts.is_empty() {
        println!("Nothing is shared yet. Share a folder with: beam mount <name>:<folder>");
    }
    for mount in &config.mounts {
        println!("{}", describe(mount));
    }
    let served = Db::open(home)?.served()?;
    println!("\nServing: {}", serve::state(&config, &served));
    Ok(())
}

/// Like `images: /Users/me/Pictures (read-only)`.
pub fn describe(mount: &Mount) -> String {
    let access = if mount.writable { "" } else { " (read-only)" };
    format!("{}: {}{access}", mount.name, mount.folder.display())
}

pub fn as_json(mount: &Mount) -> serde_json::Value {
    json!({ "name": mount.name, "folder": mount.folder, "read_only": !mount.writable })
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

fn warnings(mount: &Mount, all: &[Mount]) -> Result<Vec<String>> {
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
    for other in all.iter().filter(|other| other.name != mount.name) {
        let overlap =
            is_around(&mount.folder, &other.folder) || is_around(&other.folder, &mount.folder);
        if overlap && mount.writable != other.writable {
            let (open, closed) = if mount.writable {
                (mount, other)
            } else {
                (other, mount)
            };
            warnings.push(format!(
                "{} and {} have files in common. Peers can change those through {}, although {} \
                 is read-only",
                mount.name, other.name, open.name, closed.name
            ));
        }
    }
    Ok(warnings)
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
async fn try_out(home: &Home, mount: Mount) -> Result<()> {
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
            how_to_allow(&mount)
        ),
    }
    Ok(())
}

pub fn how_to_allow(mount: &Mount) -> String {
    let Mount { name, folder, .. } = mount;
    let allow = words::ALLOW_FOLDER;
    if !mount.writable {
        return allow.into();
    }
    format!(
        "{allow}. If peers only need to read it, run: beam mount \"{name}:{}:ro\"",
        folder.display()
    )
}

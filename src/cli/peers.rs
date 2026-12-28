//! `peers`. Works directly on the database, which the background program reads for every item, and on
//! the settings, which have the shared folders of each peer.

use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use serde_json::json;

use super::config::{other_file, refuse_other_file};
use super::{ago, print_json, share};
use crate::client::Client;
use crate::config::{Config, Home, Mount, Size};
use crate::db::{Db, Peer};
use crate::net;
use crate::node::Node;

#[derive(Subcommand)]
pub enum Action {
    /// List your paired devices
    #[command(hide = true)]
    List,
    /// Change what a peer is called on this device
    Rename { name: String, new_name: String },
    /// Unpair a device
    Remove { name: String },
    /// Set the addresses to try for a peer, in order
    Addresses {
        name: String,
        /// Like 192.168.1.20, 192.168.1.20:7568 or https://beam.example.com
        #[arg(required_unless_present = "auto", conflicts_with = "auto")]
        addresses: Vec<String>,
        /// Use the addresses the peer announces
        #[arg(long)]
        auto: bool,
        /// Add these to the addresses it has. It has to answer at each one, but no code is needed
        #[arg(long, conflicts_with = "auto")]
        add: bool,
    },
}

/// `chosen` is set if the user named the settings file.
pub async fn run(home: &Home, action: Option<Action>, json: bool, chosen: bool) -> Result<()> {
    let db = Db::open(home)?;
    match action.unwrap_or(Action::List) {
        Action::List if json => {
            let peers = db.peers()?;
            let peers: Result<Vec<_>> = peers.iter().map(|peer| as_json(&db, peer)).collect();
            print_json(&peers?)?;
        }
        Action::List => list(&db)?,
        Action::Rename { name, new_name } => {
            refuse_other_file(home, chosen).await?;
            rename(home, &db, &name, &new_name).await?;
            println!("{name} is now called {new_name} on this device.");
        }
        Action::Remove { name } => {
            db.remove_peer(&name)?;
            println!("Removed {name}. To stop it from trying to reach this device, remove this");
            println!("device there too.");
            forget_mounts(home, &name, chosen).await?;
        }
        Action::Addresses {
            name, auto: true, ..
        } => {
            db.follow_announcements(&name)?;
            println!("{name} will be reached at the addresses it announces.");
        }
        Action::Addresses {
            name,
            addresses,
            add: true,
            ..
        } => {
            let node = Arc::new(Node::open(home)?);
            let peer = node.db.peer_named(&name)?;
            let addresses = normalize_all(&addresses, node.config.port)?;
            Client::new(node)?.add_mirrors(&peer, &addresses).await?;
            println!(
                "{name} can now also be reached at: {}",
                addresses.join(", ")
            );
        }
        Action::Addresses {
            name, addresses, ..
        } => {
            let addresses = normalize_all(&addresses, Config::load(home)?.port)?;
            ensure!(!addresses.is_empty(), "add at least one address");
            db.set_addresses(&name, &addresses)?;
            println!("{name} will be tried at: {}", addresses.join(", "));
        }
    }
    Ok(())
}

/// Renames a peer, and its shared folders with it.
pub async fn rename(home: &Home, db: &Db, name: &str, new_name: &str) -> Result<()> {
    if db.peer_named(new_name).is_err() {
        // Before the peer has the name, and could use them.
        Config::check_no_mounts_left(home, new_name)?;
    }
    db.rename_peer(name, new_name)?;
    if let Err(error) = Config::rename_mounts(home, name, new_name) {
        db.rename_peer(new_name, name).with_context(|| {
            format!("{name} is called {new_name} now, but its shared folders are not")
        })?;
        return Err(error);
    }
    // The name is changed either way.
    if Config::load(home)?
        .mounts
        .iter()
        .any(|mount| mount.peer == new_name)
        && let Err(error) = share::apply(home).await
    {
        println!("Warning: {error:#}");
    }
    Ok(())
}

/// Removes the mounts of a peer that was just unpaired, so that no later device with this name gets
/// them.
async fn forget_mounts(home: &Home, name: &str, chosen: bool) -> Result<()> {
    let is_theirs = |mount: &Mount| mount.peer == name;
    let used = other_file(home)
        .await
        .with_context(|| format!("{name} is unpaired, but it may still have shared folders"))?;
    // The running beam may use another file. Neither is changed then, unless it was named.
    let mut unchanged = Vec::new();
    let mut problems = Vec::new();
    let may_be_left = |home: &Home, error| {
        let file = home.config().display();
        format!("There may still be shared folders for it in {file}: {error:#}")
    };
    if used.is_none() || chosen {
        let forgotten = async {
            if Config::load(home)?.mounts.iter().any(is_theirs) {
                Config::remove_mounts(home, is_theirs)?;
                share::apply(home).await?;
            }
            anyhow::Ok(())
        };
        problems.extend(forgotten.await.err().map(|error| may_be_left(home, error)));
    } else {
        unchanged.push(home.clone());
    }
    if let Some(used) = used {
        unchanged.push(home.clone().with_config(&used)?);
    }
    for home in &unchanged {
        let mounts = match Config::load(home) {
            Ok(config) => config.mounts,
            Err(error) => {
                problems.push(may_be_left(home, error));
                continue;
            }
        };
        let left = mounts.iter().filter(|mount| is_theirs(mount));
        let left: Vec<_> = left.map(|mount| &*mount.name).collect();
        if !left.is_empty() {
            let file = home.config().display();
            problems.push(format!(
                "There are still shared folders for it in {file}. Remove them with: \
                 beam --config {file} share remove {} --from {name}",
                left.join(" ")
            ));
        }
    }
    ensure!(
        problems.is_empty(),
        "{name} is unpaired, but not everything is removed.\n{}",
        problems.join("\n")
    );
    Ok(())
}

fn normalize_all(addresses: &[String], port: u16) -> Result<Vec<String>> {
    let addresses = addresses.iter();
    addresses
        .map(|address| net::normalize(address, port))
        .collect()
}

pub fn as_json(db: &Db, peer: &Peer) -> Result<serde_json::Value> {
    Ok(json!({
        "name": peer.name,
        "addresses": peer.addresses,
        "automatic_addresses": peer.auto_addresses,
        "encryption": peer.encryption,
        "clipboard": peer.clipboard,
        "max_item_size": Size(peer.max_item_size),
        "last_seen": peer.last_seen,
        "clock_offset_ms": peer.clock_offset_ms,
        "unsent": db.unsent(peer.id)?,
    }))
}

fn list(db: &Db) -> Result<()> {
    let peers = db.peers()?;
    if peers.is_empty() {
        println!("You have no peers yet. Pair a device with: beam pair");
        return Ok(());
    }
    let width = peers
        .iter()
        .map(|peer| peer.name.len())
        .max()
        .unwrap_or(0)
        .max(4);
    println!(
        "{:<width$}  {:<15}  {:<10}  {:<9}  {:<8}  ADDRESSES",
        "NAME", "SEEN", "ENCRYPTION", "CLIPBOARD", "MAX ITEM"
    );
    let on = |on| if on { "on" } else { "off" };
    for peer in peers {
        println!(
            "{:<width$}  {:<15}  {:<10}  {:<9}  {:<8}  {}{}",
            peer.name,
            ago(peer.last_seen),
            on(peer.encryption),
            on(peer.clipboard),
            Size(peer.max_item_size).to_string(),
            peer.addresses.join(", "),
            if peer.auto_addresses {
                ""
            } else {
                " (set by you)"
            },
        );
    }
    Ok(())
}

//! `peers`. Works directly on the database, which the background program reads for every item.

use std::sync::Arc;

use anyhow::{Result, ensure};
use clap::Subcommand;
use serde_json::json;

use super::{ago, print_json};
use crate::client::Client;
use crate::config::{Config, Home, Size};
use crate::db::{Db, Peer};
use crate::net;
use crate::node::Node;

#[derive(Subcommand)]
pub enum Action {
    /// List your paired devices
    List,
    /// Change what a peer is called on this device
    Rename { name: String, new_name: String },
    /// Unpair a device
    Remove { name: String },
    /// Add more addresses that lead to a peer. It has to answer there, but no code is needed
    AddMirror {
        name: String,
        /// Like https://beam.example.com or 192.168.1.20:7568
        #[arg(required = true)]
        addresses: Vec<String>,
    },
    /// Set the addresses to try for a peer, in order
    Addresses {
        name: String,
        /// Like 192.168.1.20, 192.168.1.20:7568 or https://beam.example.com
        #[arg(required_unless_present = "auto", conflicts_with = "auto")]
        addresses: Vec<String>,
        /// Use the addresses the peer announces
        #[arg(long)]
        auto: bool,
    },
}

pub async fn run(home: &Home, action: Option<Action>, json: bool) -> Result<()> {
    let db = Db::open(home)?;
    match action.unwrap_or(Action::List) {
        Action::List if json => {
            let peers = db.peers()?;
            let peers: Result<Vec<_>> = peers.iter().map(|peer| as_json(&db, peer)).collect();
            print_json(&peers?)?;
        }
        Action::List => list(&db)?,
        Action::Rename { name, new_name } => {
            db.rename_peer(&name, &new_name)?;
            println!("{name} is now called {new_name} on this device.");
        }
        Action::Remove { name } => {
            db.remove_peer(&name)?;
            println!("Removed {name}. To stop it from trying to reach this device, remove this");
            println!("device there too.");
        }
        Action::AddMirror { name, addresses } => {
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
            name, auto: true, ..
        } => {
            db.follow_announcements(&name)?;
            println!("{name} will be reached at the addresses it announces.");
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

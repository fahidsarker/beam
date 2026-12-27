//! `peers`. Works directly on the database, which the background program reads for every item.

use anyhow::{Result, ensure};
use clap::Subcommand;

use super::ago;
use crate::config::{Config, Home, Size};
use crate::db::Db;
use crate::net;

#[derive(Subcommand)]
pub enum Action {
    /// List your paired devices
    List,
    /// Change what a peer is called on this device
    Rename { name: String, new_name: String },
    /// Unpair a device
    Remove { name: String },
    /// Set the addresses to try for a peer, in order
    Addresses {
        name: String,
        /// Like 192.168.1.20 or 192.168.1.20:7568
        #[arg(required_unless_present = "auto", conflicts_with = "auto")]
        addresses: Vec<String>,
        /// Use the addresses the peer announces
        #[arg(long)]
        auto: bool,
    },
}

pub fn run(home: &Home, action: Option<Action>) -> Result<()> {
    let db = Db::open(home)?;
    match action.unwrap_or(Action::List) {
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
        Action::Addresses {
            name, auto: true, ..
        } => {
            db.follow_announcements(&name)?;
            println!("{name} will be reached at the addresses it announces.");
        }
        Action::Addresses {
            name, addresses, ..
        } => {
            let port = Config::load(home)?.port;
            let addresses = addresses
                .iter()
                .map(|address| net::normalize(address, port))
                .collect::<Result<Vec<_>>>()?;
            ensure!(!addresses.is_empty(), "add at least one address");
            db.set_addresses(&name, &addresses)?;
            println!("{name} will be tried at: {}", addresses.join(", "));
        }
    }
    Ok(())
}

fn list(db: &Db) -> Result<()> {
    let peers = db.peers()?;
    if peers.is_empty() {
        println!("You have no peers yet. Pair a device with: ipclip pair");
        return Ok(());
    }
    let width = peers
        .iter()
        .map(|peer| peer.name.len())
        .max()
        .unwrap_or(0)
        .max(4);
    println!(
        "{:<width$}  {:<15}  {:<10}  {:<8}  ADDRESSES",
        "NAME", "SEEN", "ENCRYPTION", "MAX ITEM"
    );
    for peer in peers {
        println!(
            "{:<width$}  {:<15}  {:<10}  {:<8}  {}{}",
            peer.name,
            ago(peer.last_seen),
            if peer.encryption { "on" } else { "off" },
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

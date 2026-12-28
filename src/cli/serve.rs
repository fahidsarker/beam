//! `serve`: who may use the mounts. That is in the database, so it applies at once.

use anyhow::{Result, bail, ensure};
use clap::Subcommand;

use super::mount::{by_folder, describe, example};
use crate::client::ENCRYPTION_OFF;
use crate::config::{Config, Home};
use crate::control;
use crate::db::Db;

#[derive(Subcommand)]
pub enum Action {
    /// Let these peers use the mounts that are for them, until you turn it off
    On {
        /// The names of the peers
        #[arg(value_name = "PEER")]
        peers: Vec<String>,
    },
    /// Stop that for these peers, or for all
    Off {
        /// The names of the peers
        #[arg(value_name = "PEER")]
        peers: Vec<String>,
    },
}

pub async fn run(home: &Home, action: Option<Action>) -> Result<()> {
    let config = Config::load(home)?;
    let db = Db::open(home)?;
    match action {
        None => {
            println!("Serving: {}", state(&config, &db.served()?));
            show_mounts(&config, &db.served()?);
        }
        Some(Action::On { peers }) => {
            if peers.is_empty() {
                let known = known_peers(&db)?;
                bail!(
                    "say which peers may use your mounts, like: beam serve on {}\nYour peers: {}",
                    known[0],
                    known.join(", ")
                );
            }
            ensure!(config.encryption, ENCRYPTION_OFF);
            db.serve_to(&peers)?;
            println!("Serving: {}", state(&config, &db.served()?));
            show_mounts(&config, &db.served()?);
            if control::status(home).await?.is_none() {
                println!("beam isn't running. Start it with: beam start");
            }
        }
        Some(Action::Off { peers }) => {
            let ended = db.stop_serving(&peers)?;
            if ended.is_empty() {
                println!("Nothing changed, because they had no access.");
            } else {
                println!("{} can't use your mounts any more.", ended.join(", "));
            }
            println!("Serving: {}", state(&config, &db.served()?));
        }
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

fn show_mounts(config: &Config, served: &[String]) {
    for (mount, peers) in by_folder(&config.mounts) {
        println!("  {}", describe(mount, &peers));
    }
    let has_mounts = |peer: &&String| config.mounts.iter().any(|mount| mount.peer == **peer);
    let without: Vec<_> = served.iter().filter(|peer| !has_mounts(peer)).collect();
    let without: Vec<_> = without.into_iter().map(String::as_str).collect();
    if !without.is_empty() {
        println!(
            "There are no mounts for {} yet. Share a folder with: {}",
            without.join(", "),
            example(&without.join(" "))
        );
    } else if config.mounts.is_empty() {
        println!(
            "There are no mounts yet. Share a folder with: {}",
            example("<peer>")
        );
    }
}

/// Who can use the mounts right now, and else what to do about it.
pub fn state(config: &Config, served: &[String]) -> String {
    if !config.encryption {
        format!(
            "off. {}{}",
            ENCRYPTION_OFF[..1].to_uppercase(),
            &ENCRYPTION_OFF[1..]
        )
    } else if served.is_empty() {
        "off. Choose who may use your mounts with: beam serve on <peer>".into()
    } else {
        format!("to {}", served.join(", "))
    }
}

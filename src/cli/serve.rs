//! `serve`: who may use the mounts. That is in the database, so it applies at once.

use anyhow::{Result, bail, ensure};
use clap::Subcommand;

use super::mount::describe;
use crate::client::ENCRYPTION_OFF;
use crate::config::{Config, Home};
use crate::control;
use crate::db::Db;

#[derive(Subcommand)]
pub enum Action {
    /// Let these peers use your mounts, until you turn it off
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
            show_mounts(&config);
        }
        Some(Action::On { peers }) => {
            if peers.is_empty() {
                let known: Vec<_> = db.peers()?.into_iter().map(|peer| peer.name).collect();
                ensure!(
                    !known.is_empty(),
                    "you have no peers yet. Pair a device with: beam pair"
                );
                bail!(
                    "say which peers may use your mounts, like: beam serve on {}\nYour peers: {}",
                    known[0],
                    known.join(", ")
                );
            }
            ensure!(config.encryption, ENCRYPTION_OFF);
            db.serve_to(&peers)?;
            println!("Serving: {}", state(&config, &db.served()?));
            show_mounts(&config);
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

fn show_mounts(config: &Config) {
    if config.mounts.is_empty() {
        println!("There are no mounts yet. Share a folder with: beam mount <name>:<folder>");
    }
    for mount in &config.mounts {
        println!("  {}", describe(mount));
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

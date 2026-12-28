//! `inbox`: the peers whose items are always accepted. The background program saves those itself.
//! That is in the database, so it applies at once.

use std::path::PathBuf;

use anyhow::{Result, bail, ensure};
use clap::Subcommand;

use super::clipboard::ensure_available;
use super::print_json;
use super::receive::open_folder;
use super::share::{known_peers, unique};
use crate::config::Home;
use crate::control::{Ask, Connection};
use crate::db::{Approval, Db};
use crate::health::Access;
use crate::words;

#[derive(Subcommand)]
pub enum Action {
    /// Always accept what these peers send, without a command that stays open
    On {
        /// Where to save what arrives. Existing files are never replaced
        folder: Option<PathBuf>,
        /// Put what arrives on the clipboard, instead of in a folder or next to it. Without a
        /// folder, the limit for copied items applies
        #[arg(long)]
        clipboard: bool,
        /// The peers. This comes after the folder
        #[arg(long, value_name = "PEER", num_args = 0..)]
        from: Vec<String>,
    },
    /// End that for a peer
    Off {
        /// The name of the peer
        peer: String,
    },
}

pub async fn run(home: &Home, action: Option<Action>, json: bool) -> Result<()> {
    match action {
        None => list(home, json),
        Some(Action::On {
            folder,
            clipboard,
            from,
        }) => on(home, folder, clipboard, from).await,
        Some(Action::Off { peer }) => off(home, &peer),
    }
}

/// Lets the background program accept items from these peers from now on.
pub async fn on(
    home: &Home,
    folder: Option<PathBuf>,
    clipboard: bool,
    from: Vec<String>,
) -> Result<()> {
    let db = Db::open(home)?;
    let peers = unique(from.into_iter());
    if peers.is_empty() {
        let known = known_peers(&db)?;
        bail!(
            "say which peers may always send here, like: beam inbox on <folder> --from {}\nYour \
             peers: {}",
            known[0],
            known.join(", ")
        );
    }
    // Nothing is changed if one of the names is wrong.
    for peer in &peers {
        db.peer_named(peer)?;
    }
    let names = peers.join(" ");
    ensure!(
        folder.is_some() || clipboard,
        "say where to put what arrives, in a folder or on the clipboard:\n  \
         beam inbox on <folder> --from {names}\n  beam inbox on --clipboard --from {names}"
    );
    if clipboard {
        ensure_available(home).await?;
    }
    let folder = folder.as_deref().map(open_folder).transpose()?;
    for peer in peers {
        let approval = Approval {
            peer,
            folder: folder.clone(),
            clipboard,
        };
        let mut before = db.approvals()?.into_iter();
        let before = before.find(|old| old.peer == approval.peer);
        db.approve(&approval)?;
        println!("Always receiving {}", describe(&approval));
        if let Some(before) = before.filter(|before| *before != approval) {
            println!("Before, it was {}", describe(&before));
        }
    }
    println!("See this again with `beam inbox`, and end it with `beam inbox off <peer>`.");
    let Some(mut connection) = Connection::open(home).await? else {
        println!("beam isn't running. Start it with: beam start");
        return Ok(());
    };
    let Some(folder) = folder else { return Ok(()) };
    println!("{}", words::TRYING_FOLDER);
    connection.send(&Ask::TryFolder(folder.clone())).await?;
    let folder = folder.display();
    match connection.receive().await? {
        Access::Allowed => println!("It can."),
        Access::Waiting => println!("{}. {}", words::FOLDER_WAITING, words::ANSWER_FOLDER),
        Access::Missing => bail!("{folder} is gone"),
        Access::Denied => bail!(
            "beam may not save files in {folder}, so nothing will arrive there yet. {}, or choose \
             another folder",
            words::ALLOW_FOLDER
        ),
    }
    Ok(())
}

fn list(home: &Home, json: bool) -> Result<()> {
    let approvals = Db::open(home)?.approvals()?;
    if json {
        return print_json(&approvals);
    }
    if approvals.is_empty() {
        println!("No peer can send here all the time. Allow it with:");
        println!("  beam inbox on <folder> --from <peer>");
    }
    for approval in &approvals {
        println!("{}", describe(approval));
    }
    Ok(())
}

fn off(home: &Home, peer: &str) -> Result<()> {
    if Db::open(home)?.stop_approving(peer)? {
        println!("Items from {peer} are only accepted while `beam receive` is open.");
    } else {
        println!("Items from {peer} were not accepted all the time.");
    }
    Ok(())
}

/// Like `from laptop into /Users/me/inbox`.
pub fn describe(approval: &Approval) -> String {
    let place = match (&approval.folder, approval.clipboard) {
        (Some(folder), false) => format!("into {}", folder.display()),
        (Some(folder), true) => format!("to the clipboard, files into {}", folder.display()),
        (None, _) => "to the clipboard".into(),
    };
    format!("from {} {place}", approval.peer)
}

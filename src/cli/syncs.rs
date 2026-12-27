//! `syncs`, `sync`, `pause`, `resume` and `cleanup`.

use anyhow::{Context, Result, ensure};
use clap::{Args, Subcommand};

use super::ago;
use crate::config::Home;
use crate::control::{Ask, Connection, Contacted};
use crate::db::{Db, Status};
use crate::node::Node;
use crate::{cleanup, util};

#[derive(Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct Syncs {
    #[command(subcommand)]
    action: Option<Action>,
    /// Only show items sent to or received from this peer
    #[arg(long, value_name = "NAME")]
    peer: Option<String>,
    /// Only show items with this status
    #[arg(long)]
    status: Option<Status>,
    /// How many items to show
    #[arg(short = 'n', long, default_value_t = 20)]
    lines: u32,
}

#[derive(Subcommand)]
enum Action {
    /// Delete the list. Items that are still to be sent are kept
    Clear {
        /// Also delete items that are still to be sent, so they never arrive
        #[arg(long)]
        pending: bool,
    },
}

pub fn run(home: &Home, syncs: Syncs) -> Result<()> {
    match syncs.action {
        None => list(home, &syncs),
        Some(Action::Clear { pending }) => {
            let node = Node::open(home)?;
            let cleared = node.cache.clear(pending)?;
            node.db.shrink()?;
            println!("Deleted {}.", count(cleared, "entry", "entries"));
            Ok(())
        }
    }
}

fn list(home: &Home, syncs: &Syncs) -> Result<()> {
    let found = Db::open(home)?.syncs(syncs.peer.as_deref(), syncs.status, syncs.lines)?;
    if found.is_empty() {
        println!("Nothing to show yet.");
        return Ok(());
    }
    let mut rows = Vec::new();
    for sync in found {
        let peer = sync.peer.as_deref().unwrap_or("a removed peer");
        rows.push((
            ago(Some(sync.copied_at)),
            format!("{} {peer}", if sync.sent { "to" } else { "from" }),
            sync.kind,
            readable_size(sync.size),
            match sync.reason {
                Some(reason) => format!("{}: {reason}", sync.status),
                None => sync.status,
            },
        ));
    }
    let width = rows.iter().map(|row| row.1.len()).max().unwrap_or(0).max(4);
    println!(
        "{:<15}  {:<width$}  {:<5}  {:<8}  STATUS",
        "COPIED", "PEER", "KIND", "SIZE"
    );
    for (copied, peer, kind, size, status) in rows {
        println!("{copied:<15}  {peer:<width$}  {kind:<5}  {size:<8}  {status}");
    }
    Ok(())
}

/// Sends what one peer or all of them missed, without waiting for them to announce themselves.
pub async fn sync(home: &Home, peer: Option<String>) -> Result<()> {
    let db = Db::open(home)?;
    if let Some(name) = &peer {
        db.peer_named(name)?;
    }
    ensure!(
        !db.paused()?,
        "syncing is paused. Continue with: ipclip resume"
    );
    let contacted = contact(home, peer)
        .await?
        .context("ipclip isn't running. Start it with: ipclip start")?;
    if contacted.is_empty() {
        println!("You have no peers yet. Pair a device with: ipclip pair");
    }
    for Contacted { name, problem } in contacted {
        match problem {
            None => println!("{name} is online. Items it missed are on their way."),
            Some(problem) => println!("{name}: {problem}"),
        }
    }
    Ok(())
}

pub fn pause(home: &Home) -> Result<()> {
    Db::open(home)?.set_paused(true)?;
    println!("Paused. Nothing is sent or received until you run: ipclip resume");
    println!("What you copy until then is sent afterwards.");
    Ok(())
}

pub async fn resume(home: &Home) -> Result<()> {
    let db = Db::open(home)?;
    ensure!(db.paused()?, "syncing isn't paused");
    db.set_paused(false)?;
    println!("Syncing again.");
    if contact(home, None).await?.is_none() {
        println!("ipclip isn't running. Start it with: ipclip start");
    }
    Ok(())
}

/// Makes the background program contact peers. Returns `None` if it isn't running.
async fn contact(home: &Home, peer: Option<String>) -> Result<Option<Vec<Contacted>>> {
    let Some(mut connection) = Connection::open(home).await? else {
        return Ok(None);
    };
    connection.send(&Ask::Sync { peer }).await?;
    connection.receive().await.map(Some)
}

pub fn cleanup(home: &Home) -> Result<()> {
    let node = Node::open(home)?;
    let before = util::file_size(&home.database());
    let tidied = cleanup::run(&node)?;
    let freed = before.saturating_sub(util::file_size(&home.database()));
    println!(
        "Removed {} and {}, gave up on {}. The database is {} smaller.",
        count(tidied.forgotten, "old entry", "old entries"),
        count(tidied.stray_files, "stray file", "stray files"),
        count(tidied.expired, "unsent item", "unsent items"),
        readable_size(freed)
    );
    Ok(())
}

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

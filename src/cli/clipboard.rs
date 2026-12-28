//! `clip`: syncing what is copied, which is off until the user turns it on.

use anyhow::{Context, Result, bail, ensure};
use clap::Subcommand;

use super::history::{self, History};
use crate::clipboard::{Clipboard, SystemClipboard};
use crate::config::Home;
use crate::control::{Ask, Connection, Contacted};
use crate::db::{Peer, Switches};
use crate::node::Node;

#[derive(Subcommand)]
pub enum Action {
    /// Sync what you copy from now on, with every peer that has this on too
    On,
    /// Stop syncing what you copy
    Off,
    /// Contact a peer now, or all of them, and send what they missed
    Sync {
        /// The peer's name
        peer: Option<String>,
    },
    /// Stop syncing for now
    Pause,
    /// Continue after `beam clip pause`
    Resume,
    /// Choose something from the history to copy it again
    History(History),
}

const NOT_RUNNING: &str = "beam isn't running. Start it with: beam start";

pub async fn run(home: &Home, action: Option<Action>) -> Result<()> {
    let node = Node::open(home)?;
    match action {
        None => show(&node),
        Some(Action::On) => turn(home, &node, true).await,
        Some(Action::Off) => turn(home, &node, false).await,
        Some(Action::Sync { peer }) => sync(home, &node, peer).await,
        Some(Action::Pause) => pause(&node),
        Some(Action::Resume) => resume(home, &node).await,
        Some(Action::History(history)) => history::run(home, &node, history).await,
    }
}

pub fn state(switches: &Switches) -> &'static str {
    match (switches.clipboard, switches.paused) {
        (false, _) => "not synced. Turn that on with: beam clip on",
        (true, false) => "synced",
        (true, true) => "sync is paused. Continue with: beam clip resume",
    }
}

fn show(node: &Node) -> Result<()> {
    let switches = node.db.switches()?;
    println!("Clipboard:  {}", state(&switches));
    if switches.clipboard {
        show_peers(&node.db.peers()?);
    }
    Ok(())
}

fn show_peers(peers: &[Peer]) {
    if peers.is_empty() {
        println!("You have no peers yet. Pair a device with: beam pair");
    }
    let named = |on| {
        let peers = peers.iter().filter(move |peer| peer.clipboard == on);
        let names: Vec<_> = peers.map(|peer| peer.name.as_str()).collect();
        names.join(", ")
    };
    let (on, off) = (named(true), named(false));
    if !on.is_empty() {
        println!("With:       {on}");
    }
    if !off.is_empty() {
        println!("Not with:   {off}. To change that, run there: beam clip on");
    }
}

/// Fails if there is no clipboard, and says why. The background program knows best, because this
/// command can be running outside of the desktop session.
pub async fn ensure_available(home: &Home) -> Result<()> {
    let reason = match Connection::open(home).await? {
        Some(mut connection) => {
            connection.send(&Ask::Clipboard).await?;
            connection.receive::<Option<String>>().await?
        }
        None => SystemClipboard::default()
            .unavailable()
            .map(|reason| format!("there is no clipboard: {reason}")),
    };
    reason.map_or(Ok(()), |reason| bail!(reason))
}

/// Turns syncing on or off, here and in the background program. Returns whether that is running.
pub async fn switch(home: &Home, node: &Node, on: bool) -> Result<bool> {
    node.store.set_clipboard(on)?;
    let Some(mut connection) = Connection::open(home).await? else {
        return Ok(false);
    };
    connection.send(&Ask::Switched).await?;
    connection.receive::<()>().await?;
    Ok(true)
}

async fn turn(home: &Home, node: &Node, on: bool) -> Result<()> {
    if on {
        ensure_available(home).await?;
    }
    let is_running = switch(home, node, on).await?;
    if !on {
        println!("What you copy isn't synced any more. Files you send by hand still arrive.");
        return Ok(());
    }
    println!("What you copy from now on is synced.");
    show_peers(&node.db.peers()?);
    if node.db.switches()?.paused {
        println!("It is paused though. Continue with: beam clip resume");
    }
    if !is_running {
        println!("{NOT_RUNNING}");
    }
    Ok(())
}

fn ensure_on(switches: &Switches) -> Result<()> {
    ensure!(
        switches.clipboard,
        "the clipboard isn't synced. Turn that on with: beam clip on"
    );
    Ok(())
}

/// Sends what one peer or all of them missed, without waiting for them to announce themselves.
async fn sync(home: &Home, node: &Node, peer: Option<String>) -> Result<()> {
    if let Some(name) = &peer {
        node.db.peer_named(name)?;
    }
    let switches = node.db.switches()?;
    ensure_on(&switches)?;
    ensure!(
        !switches.paused,
        "syncing is paused. Continue with: beam clip resume"
    );
    let contacted = contact(home, peer).await?.context(NOT_RUNNING)?;
    if contacted.is_empty() {
        println!("You have no peers yet. Pair a device with: beam pair");
    }
    for Contacted { name, problem } in contacted {
        match problem {
            None => println!("{name} is online. What it missed is on its way."),
            Some(problem) => println!("{name}: {problem}"),
        }
    }
    Ok(())
}

fn pause(node: &Node) -> Result<()> {
    let switches = node.db.switches()?;
    ensure_on(&switches)?;
    node.db.set_paused(true)?;
    println!("Paused. Nothing you copy is synced until you run: beam clip resume");
    if switches.history {
        println!("What you copy until then is sent afterwards.");
    } else {
        println!("What you copy until then is not sent later either, because the history is off.");
    }
    Ok(())
}

async fn resume(home: &Home, node: &Node) -> Result<()> {
    ensure!(node.db.switches()?.paused, "syncing isn't paused");
    node.db.set_paused(false)?;
    println!("Syncing again.");
    if contact(home, None).await?.is_none() {
        println!("{NOT_RUNNING}");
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

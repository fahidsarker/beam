//! `ls`. Talks to the peer directly, without the background program.

use std::sync::Arc;

use anyhow::Result;
use clap::Args;

use super::fetch::{explain, plain};
use super::screen::clean;
use super::share::example;
use super::{ago, readable_size};
use crate::client::{Client, Folder};
use crate::config::Home;
use crate::node::Node;
use crate::protocol::EntryKind;

#[derive(Args)]
pub struct Ls {
    /// The peer and a folder, like laptop:images/2026. Only laptop lists its shared folders
    #[arg(value_name = "PEER[:FOLDER]")]
    place: String,
}

pub async fn run(home: &Home, Ls { place }: Ls) -> Result<()> {
    let (name, path) = place.split_once(':').unwrap_or((&place, ""));
    let node = Arc::new(Node::open(home)?);
    let peer = node.db.peer_named(name)?;
    let path = plain(path)?;
    let listed = Client::new(node.clone())?.list_folder(&peer, &path).await;
    let listed = listed.map_err(|error| explain(&node, &peer, error))?;
    if path.is_empty() && listed.entries.is_empty() {
        println!(
            "{name} shares no folders with this device. Share one on it with:\n  {}",
            example(&node.config.name)
        );
        return Ok(());
    }
    print_folder(&place, path.is_empty(), listed);
    Ok(())
}

/// `is_top` is set for the shared folders themselves.
fn print_folder(place: &str, is_top: bool, listed: Folder) {
    let Folder {
        mut entries, cut, ..
    } = listed;
    if entries.is_empty() {
        println!("There is nothing in {place}");
        return;
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    for entry in entries {
        let (size, mark) = match entry.kind {
            EntryKind::Folder => (String::new(), "/"),
            EntryKind::File => (readable_size(entry.size), ""),
            EntryKind::Link => ("link".into(), ""),
            EntryKind::Other => (String::new(), ""),
        };
        let note = match (entry.can_open, entry.read_only) {
            (false, _) if is_top => " (unavailable, because its folder is gone)",
            (false, _) => " (can't be opened)",
            (true, true) => " (read-only)",
            (true, false) => "",
        };
        let modified = match entry.modified {
            0 => String::new(),
            time => ago(Some(time)),
        };
        println!(
            "{size:>8}  {modified:<16}  {}{mark}{note}",
            clean(&entry.name)
        );
    }
    if cut {
        println!("There is more, but it is too much to list.");
    }
}

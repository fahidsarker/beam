//! `fetch`. Talks to the peer directly, without the background program.

use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use anyhow::{Context, Result, anyhow, ensure};
use clap::Args;

use super::mount::example;
use super::receive::describe;
use super::screen::clean;
use super::send::{Progress, show_until_stopped};
use super::{ago, count, readable_size};
use crate::client::{CallError, Client, Folder, TOO_OLD};
use crate::config::Home;
use crate::content::files::{ADD_FORCE, check_name_is_free, save_as};
use crate::content::pipe::pipe;
use crate::db::Peer;
use crate::node::Node;
use crate::protocol::{EntryKind, FileProblem};

#[derive(Args)]
pub struct Fetch {
    /// The peer and what to download, like laptop:images/2026/photo.jpg. With a / at the end, or
    /// only laptop: it lists what is there
    #[arg(value_name = "PEER:PATH")]
    from: String,
    /// Where to save it, instead of the current folder. It is created if it is missing
    folder: Option<PathBuf>,
    /// Replace a file that is already there, and merge folders
    #[arg(long)]
    force: bool,
}

pub async fn run(home: &Home, fetch: Fetch) -> Result<()> {
    let Fetch {
        from,
        folder,
        force,
    } = fetch;
    let (name, path) = split(&from, "laptop:images/photo.jpg")?;
    let node = Arc::new(Node::open(home)?);
    let peer = node.db.peer_named(name)?;
    let client = Client::new(node.clone())?;
    let plain = plain(path)?;
    if plain.is_empty() || path.ends_with('/') {
        ensure!(
            folder.is_none() && !force,
            "with a / at the end or without a path, fetch only lists what is there. To download \
             a folder, leave out the / at the end"
        );
        let listed = client.list_folder(&peer, &plain).await;
        let listed = listed.map_err(|error| explain(&node, &peer, error))?;
        if plain.is_empty() && listed.entries.is_empty() {
            println!(
                "{name} has no mounts for this device. Share a folder on it with:\n  {}",
                example(&node.config.name)
            );
            return Ok(());
        }
        return print_folder(&from, plain.is_empty(), listed);
    }
    let folder = std::path::absolute(folder.unwrap_or(".".into()))?;
    let progress = Progress::default();
    let stop = show_until_stopped(&progress);
    let saved = download(&client, &peer, &plain, &folder, force, &progress, stop);
    let saved = saved.await.map_err(|error| explain(&node, &peer, error))?;
    println!("Fetched {} from {name}:", saved.what);
    for path in saved.paths {
        println!("  {}", path.display());
    }
    if saved.left_out > 0 {
        println!(
            "Left out {} that can't be fetched, like links that lead out of the folder.",
            count(saved.left_out as usize, "item", "items")
        );
    }
    Ok(())
}

/// Splits `peer:path`.
pub fn split<'a>(place: &'a str, example: &str) -> Result<(&'a str, &'a str)> {
    place
        .split_once(':')
        .with_context(|| format!("\"{place}\" has no peer in it. Write it like {example}"))
}

/// Leaves out what doesn't change where a path leads, like a second `/`.
pub fn plain(path: &str) -> Result<String> {
    let parts = path.split('/').filter(|part| !matches!(*part, "" | "."));
    let parts: Vec<_> = parts.collect();
    ensure!(!parts.contains(&".."), "the path can't have .. in it");
    Ok(parts.join("/"))
}

pub struct Saved {
    /// Like `report.pdf (1.2MB)`.
    pub what: String,
    pub paths: Vec<PathBuf>,
    /// How much of a folder could not be downloaded.
    pub left_out: u64,
}

/// Downloads a file or folder into a folder of this device, unless `stop` ends first.
pub async fn download(
    client: &Client,
    peer: &Peer,
    path: &str,
    folder: &Path,
    force: bool,
    progress: &Progress,
    stop: impl Future<Output = Result<()>>,
) -> Result<Saved> {
    let name = path.rsplit('/').next().unwrap_or(path);
    let place = folder.join(name);
    if !force {
        // Before anything is asked, because it doesn't matter what it is.
        check_name_is_free(&place, false, false)?;
    }
    let stopped = |result: Result<()>| match result {
        Ok(()) => anyhow!("stopped. Nothing was saved"),
        Err(error) => error,
    };
    let mut stop = pin!(stop);
    let download = tokio::select! {
        download = client.open_file(peer, path) => download?,
        result = &mut stop => return Err(stopped(result)),
    };
    let opened = download.opened.clone();
    check_name_is_free(&place, opened.is_folder, force)?;
    let (writer, reader) = pipe();
    let (part, target) = (opened.part.clone(), folder.to_owned());
    let names = [name.into()];
    let saving = move || save_as(reader, &part, &names, &target, force);
    let saving = tokio::task::spawn_blocking(saving);
    progress.total.store(opened.length, Ordering::Relaxed);
    // Dropping the writer before the end removes what arrived so far.
    let received = tokio::select! {
        result = client.download(&download, writer, &progress.done) => result.map_err(Into::into),
        result = &mut stop => Err(stopped(result)),
    };
    let saved = saving.await?;
    // If saving failed, the connection was only closed because of that.
    received?;
    let mut part = opened.part;
    part.name = part.name.map(|name| clean(&name));
    Ok(Saved {
        what: describe(&[part]),
        paths: saved?,
        left_out: opened.left_out,
    })
}

fn print_folder(place: &str, has_mounts: bool, listed: Folder) -> Result<()> {
    let Folder {
        mut entries, cut, ..
    } = listed;
    if entries.is_empty() {
        println!("There is nothing in {place}");
        return Ok(());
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
            (false, _) if has_mounts => " (unavailable, because its folder is gone)",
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
    Ok(())
}

/// Says what to do if a peer didn't do what was asked.
pub fn explain(node: &Node, peer: &Peer, error: impl Into<anyhow::Error>) -> anyhow::Error {
    let error = match error.into().downcast() {
        Ok(error) => error,
        Err(error) => return error,
    };
    let name = &peer.name;
    match error {
        CallError::Files(FileProblem::NotServed) => anyhow!(
            "{name} doesn't give this device access to its files. Run this on it, then try \
             again:\n  beam serve on {}",
            node.config.name
        ),
        CallError::Files(FileProblem::NoMount) => {
            anyhow!(
                "{name} has no such mount for this device. See what it has with: beam fetch {name}:"
            )
        }
        CallError::Files(problem @ FileProblem::Exists(_)) => {
            anyhow!("{name}: {}. {ADD_FORCE}", clean(&problem.to_string()))
        }
        CallError::Files(problem) => anyhow!("{name}: {}", clean(&problem.to_string())),
        CallError::Unreachable(tried) if tried.contains(TOO_OLD) => anyhow!("{name}: {tried}"),
        CallError::Unreachable(tried) => anyhow!(
            "can't reach {name}, or the connection broke off ({tried}). Is it awake, and is beam \
             running on it?"
        ),
        CallError::Local(error) => error,
        error @ CallError::Refused(_) => anyhow!("{name}: {error}"),
    }
}

//! `fetch`. Talks to the peer directly, without the background program.

use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use anyhow::{Result, anyhow, bail, ensure};
use clap::Args;

use super::count;
use super::receive::describe;
use super::screen::clean;
use super::send::{Progress, show_until_stopped};
use super::share::example;
use crate::client::{CallError, Client, TOO_OLD};
use crate::config::Home;
use crate::content::files::{ADD_FORCE, check_name_is_free, save_as};
use crate::content::pipe::pipe;
use crate::db::Peer;
use crate::node::Node;
use crate::protocol::FileProblem;

#[derive(Args)]
pub struct Fetch {
    /// The peer and the file or folder, like laptop:images/2026/photo.jpg. `beam ls` lists what is
    /// there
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
    let node = Arc::new(Node::open(home)?);
    let (name, path) = from.split_once(':').unwrap_or((&from, ""));
    let peer = match node.db.peer_named(name) {
        Err(_) if !from.contains(':') => {
            bail!("\"{from}\" has no peer in it. Write it like laptop:images/photo.jpg")
        }
        peer => peer?,
    };
    let plain = plain(path)?;
    if plain.is_empty() {
        bail!(
            "say what to download, like {name}:images/photo.jpg. To list what {name} shares, run: \
             beam ls {name}"
        );
    }
    ensure!(
        !path.ends_with('/'),
        "leave out the / at the end to download the folder: beam fetch {name}:{plain}\nTo list \
         what is in it, run: beam ls {name}:{plain}"
    );
    let client = Client::new(node.clone())?;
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

/// Says what to do if a peer didn't do what was asked.
pub fn explain(node: &Node, peer: &Peer, error: impl Into<anyhow::Error>) -> anyhow::Error {
    let error = match error.into().downcast() {
        Ok(error) => error,
        Err(error) => return error,
    };
    let name = &peer.name;
    match error {
        CallError::Files(FileProblem::NotServed) => {
            let own = &node.config.name;
            anyhow!(
                "{name} doesn't give this device access to its files. Run this on it, then try \
                 again:\n  beam share resume {own}\nOr this, if it shares no folder with this \
                 device yet:\n  {}",
                example(own)
            )
        }
        CallError::Files(FileProblem::NoMount) => anyhow!(
            "{name} has no such shared folder for this device. See what it has with: beam ls {name}"
        ),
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

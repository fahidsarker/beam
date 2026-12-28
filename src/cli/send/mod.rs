//! `send`. Talks to the peer directly, without the background program.

pub(crate) mod folder;
pub(crate) mod inbox;
mod peer;

use std::fs;
use std::io::{ErrorKind, IsTerminal, Write, stderr, stdin, stdout};
use std::path::PathBuf;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use clap::Args;
use tokio::sync::oneshot;

use super::count;
use super::fetch::plain;
use super::receive::interrupted;
use crate::clipboard::{Content, SystemClipboard};
use crate::config::Home;
use crate::content::archive::Archive;
use crate::db::Peer;
use crate::node::Node;

#[derive(Args)]
pub struct Send {
    /// The files and folders to send
    #[arg(value_name = "PATH")]
    paths: Vec<PathBuf>,
    /// The peer, like laptop. It decides where they are saved. Or one of its shared folders, like
    /// laptop:videos/2026, which is created if it is missing. With laptop: you choose the folder in
    /// the terminal. Without this option, you choose the peer, unless there is only one
    #[arg(long, value_name = "PEER[:FOLDER]")]
    to: Option<String>,
    /// Send this text instead of files
    #[arg(long, conflicts_with_all = ["paths", "clipboard", "force"])]
    text: Option<String>,
    /// Send what is on the clipboard instead of files
    #[arg(long, conflicts_with_all = ["paths", "force"])]
    clipboard: bool,
    /// Replace files that are already in the shared folder, and merge folders. Without it, nothing
    /// is replaced
    #[arg(long)]
    force: bool,
}

/// Where something goes on the peer.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Place {
    /// The peer decides that, with `beam receive` or `beam inbox`.
    Device,
    /// A folder in its shared ones.
    Folder(String),
    /// The user chooses one of those.
    Choose,
}

impl Place {
    /// Reads `laptop`, `laptop:` or `laptop:videos/2026`. Returns the name of the peer too.
    fn parse(to: &str) -> Result<(&str, Self)> {
        let Some((name, folder)) = to.split_once(':') else {
            return Ok((to, Self::Device));
        };
        let folder = plain(folder)?;
        let place = if folder.is_empty() {
            Self::Choose
        } else {
            Self::Folder(folder)
        };
        Ok((name, place))
    }
}

pub async fn run(home: &Home, send: Send) -> Result<()> {
    let to = send.to.as_deref().map(Place::parse).transpose()?;
    check(&send, to.as_ref())?;
    let node = Arc::new(Node::open(home)?);
    if let Some((name, place)) = to {
        let peer = node.db.peer_named(name)?;
        let content = content(&send)?;
        return send_to(node, peer, place, content, send.force).await;
    }
    check_files(&node, &send.paths)?;
    let mut peers = node.db.peers()?;
    ensure!(
        !peers.is_empty(),
        "you have no peers yet. Pair a device with: beam pair"
    );
    // Before the list is shown, because there may be nothing on the clipboard.
    let content = content(&send)?;
    if peers.len() == 1 {
        let place = if send.force {
            Place::Choose
        } else {
            Place::Device
        };
        return send_to(node, peers.remove(0), place, content, send.force).await;
    }
    if !stdin().is_terminal() || !stdout().is_terminal() {
        let names: Vec<_> = peers.iter().map(|peer| &*peer.name).collect();
        bail!(
            "choosing a peer needs a terminal. Name it, like --to {}{}\nYour peers: {}",
            names[0],
            if send.force { ":" } else { "" },
            names.join(", ")
        );
    }
    let what = match (&send.text, send.clipboard) {
        (Some(_), _) => "the text".into(),
        (None, true) => "the clipboard".into(),
        (None, false) => title(&send.paths),
    };
    let places = match (send.paths.is_empty(), send.force) {
        (true, _) => peer::Places::Device,
        (false, false) => peer::Places::Both,
        (false, true) => peer::Places::Folders,
    };
    // Once the list was shown, Ctrl+C doesn't end the program by itself any more.
    let mut stop = pin!(interrupted());
    let picked = peer::pick(peers, what, places, &mut stop).await?;
    let (peer, place) = picked.context("no peer was chosen, so nothing was sent")?;
    tokio::select! {
        // It can say better what became of the files, if it notices Ctrl+C too.
        biased;
        result = send_to(node, peer, place, content, send.force) => result,
        result = &mut stop => {
            result?;
            bail!("stopped. Nothing was saved, unless all of it had arrived already");
        }
    }
}

/// Finds what doesn't go together, before anything is read or asked.
fn check(send: &Send, to: Option<&(&str, Place)>) -> Result<()> {
    let has_files = !send.paths.is_empty();
    // Not even with a single peer: a command that is only half typed must not send anything.
    if !has_files && !send.clipboard && send.text.is_none() {
        let to = to.map_or_else(String::new, |(name, _)| format!(" --to {name}"));
        bail!(
            "there is nothing to send. Name the files, or send what is on the clipboard with: beam \
             send --clipboard{to}"
        );
    }
    let Some((name, place)) = to else {
        return Ok(());
    };
    ensure!(
        has_files || *place == Place::Device,
        "{} to the device, and not into a folder. Write only --to {name}, or name files to send",
        if send.clipboard {
            "the clipboard goes"
        } else {
            "text goes"
        }
    );
    ensure!(
        !send.force || *place != Place::Device,
        "--force only works in shared folders. To choose one, write --to {name}:"
    );
    Ok(())
}

/// What to send. Files are only read later.
fn content(send: &Send) -> Result<Content> {
    match &send.text {
        Some(text) => Ok(Content::text(text)),
        None if send.clipboard => inbox::on_clipboard(&SystemClipboard::default()),
        None => Ok(Content::Files(send.paths.clone())),
    }
}

async fn send_to(
    node: Arc<Node>,
    peer: Peer,
    place: Place,
    content: Content,
    force: bool,
) -> Result<()> {
    let folder = match place {
        Place::Device => return inbox::run(node, peer, content).await,
        Place::Folder(folder) => Some(folder),
        Place::Choose => None,
    };
    let Content::Files(paths) = content else {
        bail!("only files can be sent into a folder");
    };
    folder::run(node, peer, folder, paths, force).await
}

/// Fails if one of the files is missing. It may be the name of a peer.
fn check_files(node: &Node, paths: &[PathBuf]) -> Result<()> {
    for path in paths {
        let Err(error) = fs::metadata(path) else {
            continue;
        };
        let place = path.to_string_lossy();
        let name = place.split(':').next().unwrap_or_default();
        ensure!(
            error.kind() != ErrorKind::NotFound || node.db.peer_named(name).is_err(),
            "there is no file called {place}, but a peer called {name}. Write it after --to, like \
             --to {place}"
        );
        return Err(error).with_context(|| format!("can't read {}", path.display()));
    }
    Ok(())
}

/// What is sent, for the title of a view.
fn title(paths: &[PathBuf]) -> String {
    let [path] = paths else {
        return count(paths.len(), "item", "items");
    };
    // `.` and `..` have no name of their own.
    let full = fs::canonicalize(path).unwrap_or_default();
    let name = path.file_name().or(full.file_name());
    name.unwrap_or(path.as_os_str()).to_string_lossy().into()
}

/// Does something that takes a while in a thread of its own. The command would wait for one of
/// tokio's, also after it was stopped.
async fn in_thread<T: std::marker::Send + 'static>(
    work: impl FnOnce() -> T + std::marker::Send + 'static,
) -> Result<T> {
    let (sender, done) = oneshot::channel();
    thread::spawn(move || sender.send(work()));
    Ok(done.await?)
}

/// Lists what to send, and says what can't be sent.
pub fn pack(paths: &[PathBuf]) -> Result<Archive> {
    let archive = Archive::of(paths)?;
    for path in &archive.left_out {
        eprintln!(
            "Left out {}: it is not a file, folder or link",
            path.display()
        );
    }
    ensure!(!archive.is_empty(), "there is nothing to send");
    Ok(archive)
}

/// How much was sent or received, in bytes.
#[derive(Default)]
pub struct Progress {
    pub done: Arc<AtomicU64>,
    /// 0 until it is known.
    pub total: AtomicU64,
}

impl Progress {
    /// Like `45% of 1.2GB`.
    pub fn text(&self) -> Option<String> {
        let total = self.total.load(Ordering::Relaxed);
        let percent = (self.done.load(Ordering::Relaxed) * 100).checked_div(total)?;
        Some(format!("{percent}% of {}", super::readable_size(total)))
    }
}

/// Shows the progress on the terminal until it is dropped.
async fn show(progress: &Progress) {
    let mut line = None;
    loop {
        tokio::time::sleep(Duration::from_millis(200)).await;
        if let Some(text) = progress.text().filter(|_| stderr().is_terminal()) {
            line.get_or_insert(Line);
            eprint!("\r\x1b[K{text}");
            let _ = stderr().flush();
        }
    }
}

/// Shows the progress on the terminal until the user stops the command.
pub async fn show_until_stopped(progress: &Progress) -> Result<()> {
    tokio::select! {
        () = show(progress) => unreachable!("progress is shown until the end"),
        result = interrupted() => result,
    }
}

/// The line on the terminal that shows the progress. Dropping it empties the line.
struct Line;

impl Drop for Line {
    fn drop(&mut self) {
        eprint!("\r\x1b[K");
    }
}

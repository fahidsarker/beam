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
use super::receive::interrupted;
use crate::config::Home;
use crate::content::archive::Archive;
use crate::node::Node;

#[derive(Args)]
pub struct Send {
    /// The files and folders to send. Without any, sends what is on the clipboard to `beam receive`
    /// on the peer, which needs --to
    #[arg(value_name = "PATH")]
    paths: Vec<PathBuf>,
    /// The peer, and the folder in one of its mounts to save them in, like laptop:videos/2026. The
    /// folder is created if it is missing. With only laptop, you choose it in the terminal. Without
    /// this option, you choose the peer too, unless there is only one
    #[arg(long, value_name = "PEER[:FOLDER]")]
    to: Option<String>,
    /// Send to `beam receive` instead of into a folder. The peer has to run that, or always accept
    /// items from this device. Text and the clipboard go there without this option too
    #[arg(long, conflicts_with = "force")]
    inbox: bool,
    /// Send this text instead of files, to `beam receive` on the peer
    #[arg(long, conflicts_with_all = ["paths", "force"])]
    text: Option<String>,
    /// Replace files that are already in the folder, and merge folders. Without it, nothing is
    /// replaced
    #[arg(long)]
    force: bool,
}

impl Send {
    /// Whether it goes to `beam receive`, and not into a folder.
    fn to_inbox(&self) -> bool {
        self.inbox || self.paths.is_empty()
    }
}

pub async fn run(home: &Home, send: Send) -> Result<()> {
    let to_inbox = send.to_inbox();
    let to = send.to.clone();
    if to_inbox && let Some((name, _)) = to.as_deref().and_then(|to| to.split_once(':')) {
        let (what, instead) = match (&send.text, send.paths.is_empty()) {
            (Some(_), _) => ("text goes", "send a file instead"),
            (None, true) => ("the clipboard goes", "name the files to send"),
            (None, false) => ("with --inbox, files go", "leave out --inbox"),
        };
        bail!(
            "{what} to `beam receive` on the peer, and not into a folder. Write only --to {name}, \
             or {instead}"
        );
    }
    ensure!(
        !(to_inbox && send.force),
        "--force only works for files that are sent into a folder. Name the files, or leave it out"
    );
    // Not even with a single peer: a command that is only half typed must not send anything.
    ensure!(
        to.is_some() || send.text.is_some() || !send.paths.is_empty(),
        "there is nothing to send. Name the files, or add --to <peer> to send what is on the \
         clipboard"
    );
    let node = Arc::new(Node::open(home)?);
    if let Some(to) = &to {
        let (name, folder) = to.split_once(':').unwrap_or((to, ""));
        return send_to(node, name, folder, send).await;
    }
    check_files(&node, &send.paths)?;
    let mut peers = node.db.peers()?;
    ensure!(
        !peers.is_empty(),
        "you have no peers yet. Pair a device with: beam pair"
    );
    if peers.len() == 1 {
        return send_to(node, &peers.remove(0).name, "", send).await;
    }
    if !stdin().is_terminal() || !stdout().is_terminal() {
        let names: Vec<_> = peers.iter().map(|peer| &*peer.name).collect();
        bail!(
            "choosing a peer needs a terminal. Name it, like --to {}\nYour peers: {}",
            names[0],
            names.join(", ")
        );
    }
    let what = match send.text {
        Some(_) => "the text".into(),
        None => title(&send.paths),
    };
    // Once the list was shown, Ctrl+C doesn't end the program by itself any more.
    let mut stop = pin!(interrupted());
    let picked = peer::pick(peers, what, &mut stop).await?;
    let name = picked.context("no peer was chosen, so nothing was sent")?;
    tokio::select! {
        // It can say better what became of the files, if it notices Ctrl+C too.
        biased;
        result = send_to(node, &name, "", send) => result,
        result = &mut stop => {
            result?;
            bail!("stopped. Nothing was saved, unless all of it had arrived already");
        }
    }
}

/// Sends to the peer with this name. With an empty `folder`, the user chooses it.
async fn send_to(node: Arc<Node>, name: &str, folder: &str, send: Send) -> Result<()> {
    let peer = node.db.peer_named(name)?;
    if send.to_inbox() {
        inbox::run(node, peer, send.paths, send.text).await
    } else {
        folder::run(node, peer, folder, send.paths, send.force).await
    }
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

//! `send`. Talks to the peer directly, without the background program.

pub(crate) mod folder;
pub(crate) mod inbox;

use std::io::{IsTerminal, Write, stderr};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Result, bail, ensure};
use clap::Args;

use super::receive::interrupted;
use crate::config::Home;
use crate::content::archive::Archive;
use crate::node::Node;

#[derive(Args)]
pub struct Send {
    /// The files and folders to send. Without any, sends what is on the clipboard to `beam receive`
    /// on the peer
    #[arg(value_name = "PATH")]
    paths: Vec<PathBuf>,
    /// The peer, and the folder in one of its mounts to save them in, like laptop:videos/2026. The
    /// folder is created if it is missing. With only laptop, you choose it in the terminal
    #[arg(long, value_name = "PEER[:FOLDER]")]
    to: String,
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

pub async fn run(home: &Home, send: Send) -> Result<()> {
    let Send {
        paths,
        to,
        inbox,
        text,
        force,
    } = send;
    let (name, folder) = match to.split_once(':') {
        Some((name, folder)) => (name, Some(folder)),
        None => (&*to, None),
    };
    let to_inbox = inbox || paths.is_empty();
    if to_inbox && folder.is_some() {
        let (what, instead) = match (&text, paths.is_empty()) {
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
        !(to_inbox && force),
        "--force only works for files that are sent into a folder. Name the files, or leave it out"
    );
    let node = Arc::new(Node::open(home)?);
    let peer = node.db.peer_named(name)?;
    if to_inbox {
        inbox::run(node, peer, paths, text).await
    } else {
        folder::run(node, peer, folder.unwrap_or_default(), paths, force).await
    }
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

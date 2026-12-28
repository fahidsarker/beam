//! `send`. Talks to the peer directly, without the background program.

use std::io::{IsTerminal, Write, stderr};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use bytes::Bytes;
use clap::Args;

use super::receive::{describe, interrupted};
use crate::client::{CallError, Client, Payload};
use crate::clipboard::{Clipboard, Content, Found, SystemClipboard};
use crate::config::{Home, Size};
use crate::content::archive::Archive;
use crate::db::items::Origin;
use crate::node::Node;
use crate::protocol::{Answer, NOT_RECEIVING, Offer, Part, Refusal};
use crate::store::Keep;
use crate::util::now_ms;

#[derive(Args)]
pub struct Send {
    /// The peer's name. It has to run `beam receive`, or always accept items from this device
    peer: String,
    /// The files and folders to send. Without any, sends what is on the clipboard
    paths: Vec<PathBuf>,
    /// Send this text instead
    #[arg(long, conflicts_with = "paths")]
    text: Option<String>,
}

pub async fn run(home: &Home, send: Send) -> Result<()> {
    let node = Arc::new(Node::open(home)?);
    // Before looking for files, because a missing name makes the first path the peer.
    node.db.peer_named(&send.peer)?;
    let content = match send.text {
        Some(text) => Content::text(&text),
        None if send.paths.is_empty() => on_clipboard(&SystemClipboard::default())?,
        None => Content::Files(send.paths),
    };
    let sent = deliver(node, &send.peer, content, true).await?;
    println!("Sent {} to {}.", describe(&sent), send.peer);
    Ok(())
}

fn on_clipboard(clipboard: &impl Clipboard) -> Result<Content> {
    if let Some(reason) = clipboard.unavailable() {
        bail!("there is no clipboard to send: {reason}");
    }
    match clipboard.read()? {
        Found::Content { content, .. } => Ok(content),
        Found::Nothing => bail!("there is nothing on the clipboard that was copied on this device"),
        Found::Skipped(reason) => bail!("what is on the clipboard can't be sent: {reason}"),
    }
}

/// Sends something to a peer that is receiving. Returns what was sent.
pub async fn deliver(
    node: Arc<Node>,
    name: &str,
    content: Content,
    show_progress: bool,
) -> Result<Vec<Part>> {
    let peer = node.db.peer_named(name)?;
    let Prepared {
        parts,
        payload,
        paths,
    } = tokio::task::spawn_blocking(move || prepare(content)).await??;
    let offer = Offer::new(now_ms(), parts, true);
    let client = Client::new(node.clone())?;
    let progress = match &payload {
        Payload::Files { sent, .. } if show_progress => Progress {
            done: sent.clone(),
            total: payload.length().into(),
        },
        _ => Progress::default(),
    };
    let kept = payload.clone();
    let mut accepted = false;
    let answer = {
        let sending = client.send_by_hand(&peer, &offer, payload, || accepted = true);
        tokio::select! {
            answer = sending => answer,
            () = show(&progress) => unreachable!("progress is shown until the end"),
        }
    };
    let content = match &kept {
        Payload::Data(data) => Keep::Data(data),
        Payload::Files { .. } => Keep::Elsewhere(paths),
    };
    let problem = problem(&answer);
    let recorded = node.store.record(
        Origin::SentByHand,
        &offer,
        content,
        Some(peer.id),
        problem.as_deref(),
    );
    let result = explain(name, &node, answer, accepted).map(|()| offer.parts);
    if result.is_ok() {
        recorded.context("it was sent, but the history could not be updated")?;
    }
    result
}

/// Why something was not sent, in short.
fn problem(answer: &Result<Answer, CallError>) -> Option<String> {
    Some(match answer {
        Ok(Answer::Accept | Answer::AlreadyHave) => return None,
        Ok(Answer::Deny { reason }) => reason.clone(),
        Ok(Answer::TooLarge { limit }) => format!("over its size limit ({})", Size(*limit)),
        Ok(Answer::Unsupported | Answer::ClipboardOff) => "it can't use this kind of item".into(),
        Err(CallError::Refused(refusal)) => refusal.to_string(),
        Err(error) => error.to_string(),
    })
}

/// Says what to do if something was not sent.
fn explain(
    name: &str,
    node: &Node,
    answer: Result<Answer, CallError>,
    accepted: bool,
) -> Result<()> {
    match answer {
        Ok(Answer::Accept | Answer::AlreadyHave) => Ok(()),
        Ok(Answer::Deny { reason }) if reason == NOT_RECEIVING => Err(anyhow!(
            "{name} isn't receiving. Run this on it, then try again:\n  \
             beam receive <folder>\nOr this, to always accept what you send from here:\n  \
             beam receive <folder> --auto-approve-from {}",
            node.config.name
        )),
        Ok(Answer::Deny { reason }) => bail!("{name} declined it: {reason}"),
        Ok(Answer::TooLarge { limit }) => bail!(
            "{name} only takes up to {} to its clipboard. Run `beam receive <folder>` on it for \
             more",
            Size(limit)
        ),
        Ok(Answer::Unsupported | Answer::ClipboardOff) => {
            bail!("{name} can't use this kind of item. Update beam on it")
        }
        Err(CallError::Refused(Refusal::Declined(reason))) => bail!("{name} {reason}"),
        Err(CallError::Unreachable(tried)) if accepted => {
            bail!("the connection to {name} broke off ({tried}). Try again")
        }
        Err(CallError::Unreachable(tried)) => {
            bail!("can't reach {name} ({tried}). Is it awake, and is beam running on it?")
        }
        Err(error) => bail!("{name}: {error}"),
    }
}

struct Prepared {
    parts: Vec<Part>,
    payload: Payload,
    /// Where the files are, for the history.
    paths: Vec<PathBuf>,
}

fn prepare(content: Content) -> Result<Prepared> {
    match content {
        Content::Data(formats) => {
            let parts = formats.parts();
            ensure!(parts.iter().any(|part| part.size > 0), "the text is empty");
            Ok(Prepared {
                parts,
                payload: Bytes::from(formats.into_bytes()).into(),
                paths: Vec::new(),
            })
        }
        Content::Files(paths) => {
            let archive = pack(&paths)?;
            let paths = paths.iter().map(std::path::absolute);
            Ok(Prepared {
                parts: vec![archive.part()],
                payload: archive.into(),
                paths: paths.collect::<Result<_, _>>()?,
            })
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clipboard::fake::FakeClipboard;

    #[test]
    fn private_items_are_not_sent_by_hand_either() {
        let clipboard = FakeClipboard::default();
        assert!(on_clipboard(&clipboard).is_err());
        clipboard.copy("hi");
        assert_eq!(on_clipboard(&clipboard).unwrap(), Content::text("hi"));
        clipboard.copy_concealed("hunter2");
        assert!(on_clipboard(&clipboard).is_err());
    }
}

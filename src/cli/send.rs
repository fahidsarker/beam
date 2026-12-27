//! `send`. Talks to the peer directly, without the background program.

use std::io::{IsTerminal, Write, stderr};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Result, bail, ensure};
use bytes::Bytes;
use clap::Args;

use super::receive::describe;
use crate::client::{CallError, Client, Payload};
use crate::clipboard::{Clipboard, Content, Found, macos::MacClipboard};
use crate::config::{Home, Size};
use crate::content::archive::Archive;
use crate::node::Node;
use crate::protocol::{Answer, NOT_RECEIVING, Offer, Part, Refusal};
use crate::util::now_ms;

#[derive(Args)]
pub struct Send {
    /// The peer's name. It has to run `ipclip receive`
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
        None if send.paths.is_empty() => on_clipboard(&MacClipboard::default())?,
        None => Content::Files(send.paths),
    };
    let sent = deliver(node, &send.peer, content, true).await?;
    println!("Sent {} to {}.", describe(&sent), send.peer);
    Ok(())
}

fn on_clipboard(clipboard: &impl Clipboard) -> Result<Content> {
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
    let (parts, payload) = tokio::task::spawn_blocking(move || prepare(content)).await??;
    let offer = Offer::new(now_ms(), parts, true);
    let client = Client::new(node.clone())?;
    let progress = match &payload {
        Payload::Files { sent, .. } if show_progress && stderr().is_terminal() => {
            Some((sent.clone(), offer.size()))
        }
        _ => None,
    };
    let mut accepted = false;
    let answer = {
        let sending = client.send_by_hand(&peer, &offer, payload, || accepted = true);
        tokio::select! {
            answer = sending => answer,
            () = show(progress) => unreachable!("progress is shown until the end"),
        }
    };
    if accepted {
        let problem = answer.as_ref().err().map(|error| match error {
            CallError::Refused(refusal) => refusal.to_string(),
            error => error.to_string(),
        });
        node.db
            .add_transfer(peer.id, true, &offer.parts, problem.as_deref())?;
    }
    match answer {
        Ok(Answer::Accept | Answer::AlreadyHave) => Ok(offer.parts),
        Ok(Answer::Deny { reason }) if reason == NOT_RECEIVING => bail!(
            "{name} isn't receiving. Run this on it, then try again:\n  ipclip receive <folder>"
        ),
        Ok(Answer::Deny { reason }) => bail!("{name} declined it: {reason}"),
        Ok(Answer::TooLarge { limit }) => bail!(
            "{name} only takes up to {} to its clipboard. Run `ipclip receive <folder>` on it for \
             more",
            Size(limit)
        ),
        Ok(Answer::Unsupported) => bail!("{name} can't use this kind of item. Update ipclip on it"),
        Err(CallError::Refused(Refusal::Declined(reason))) => bail!("{name} {reason}"),
        Err(CallError::Unreachable(tried)) if accepted => {
            bail!("the connection to {name} broke off ({tried}). Try again")
        }
        Err(CallError::Unreachable(tried)) => {
            bail!("can't reach {name} ({tried}). Is it awake, and is ipclip running on it?")
        }
        Err(error) => bail!("{name}: {error}"),
    }
}

fn prepare(content: Content) -> Result<(Vec<Part>, Payload)> {
    match content {
        Content::Data(formats) => {
            let parts = formats.parts();
            ensure!(parts.iter().any(|part| part.size > 0), "the text is empty");
            Ok((parts, Bytes::from(formats.into_bytes()).into()))
        }
        Content::Files(paths) => {
            let archive = Archive::of(&paths)?;
            for path in &archive.left_out {
                eprintln!(
                    "Left out {}: it is not a file, folder or link",
                    path.display()
                );
            }
            ensure!(!archive.is_empty(), "there is nothing to send");
            Ok((vec![archive.part()], archive.into()))
        }
    }
}

/// Shows how much was sent until it is dropped.
async fn show(progress: Option<(Arc<AtomicU64>, u64)>) {
    let Some((sent, total)) = progress else {
        return std::future::pending().await;
    };
    let _line = Line;
    loop {
        tokio::time::sleep(Duration::from_millis(200)).await;
        let sent = sent.load(Ordering::Relaxed);
        let percent = (sent * 100).checked_div(total).unwrap_or(100);
        eprint!("\r\x1b[K{percent}% of {}", super::readable_size(total));
        let _ = stderr().flush();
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

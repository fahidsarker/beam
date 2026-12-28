//! Sends to a peer that is receiving, with `beam receive` or `beam inbox`.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail, ensure};
use bytes::Bytes;

use super::{Progress, in_thread, pack, show};
use crate::cli::receive::describe;
use crate::client::{CallError, Client, Payload};
use crate::clipboard::{Clipboard, Content, Found};
use crate::config::Size;
use crate::db::Peer;
use crate::db::items::Origin;
use crate::node::Node;
use crate::protocol::{Answer, NOT_RECEIVING, Offer, Part, Refusal};
use crate::store::Keep;
use crate::util::now_ms;

pub async fn run(node: Arc<Node>, peer: Peer, content: Content) -> Result<()> {
    let sent = deliver(node, &peer.name, content, true).await?;
    println!("Sent {} to {}.", describe(&sent), peer.name);
    Ok(())
}

pub fn on_clipboard(clipboard: &impl Clipboard) -> Result<Content> {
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
    } = in_thread(move || prepare(content)).await??;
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
    let has_files = matches!(kept, Payload::Files { .. });
    let result = explain(name, &node, answer, accepted, has_files).map(|()| offer.parts);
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
    has_files: bool,
) -> Result<()> {
    match answer {
        Ok(Answer::Accept | Answer::AlreadyHave) => Ok(()),
        Ok(Answer::Deny { reason }) if reason == NOT_RECEIVING => Err(anyhow!(
            "{name} isn't receiving. Run this on it, then try again:\n  \
             beam receive <folder>\nOr this, to always accept what you send from here:\n  \
             beam inbox on <folder> --from {}{}",
            node.config.name,
            if has_files {
                format!(
                    "\nFiles can also go into a folder that it shares with you. To choose one, \
                     write --to {name}:"
                )
            } else {
                String::new()
            }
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

//! Sends into a folder in a mount of a peer.

use std::fs;
use std::io::{IsTerminal, stdin, stdout};
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;

use anyhow::{Context, Result, anyhow, bail, ensure};
use tokio::sync::oneshot;

use super::{Progress, pack, show_until_stopped};
use crate::cli::fetch::{self, plain};
use crate::cli::receive::describe;
use crate::cli::screen::clean;
use crate::cli::{browse, count};
use crate::client::{CallError, Client, Payload};
use crate::content::archive::Archive;
use crate::db::Peer;
use crate::node::Node;
use crate::protocol::{FileProblem, MAX_UPLOADS, Part, UploadItem, UploadOffer};
use crate::util::random;

/// With an empty `path`, the user chooses the folder in the terminal.
pub async fn run(
    node: Arc<Node>,
    peer: Peer,
    path: &str,
    paths: Vec<PathBuf>,
    force: bool,
) -> Result<()> {
    let mut folder = plain(path)?;
    let client = Arc::new(Client::new(node.clone())?);
    let is_picked = folder.is_empty();
    if is_picked {
        folder = pick(&node, &client, &peer, &paths).await?;
    }
    let progress = Progress::default();
    let mut stop = pin!(show_until_stopped(&progress));
    // Only now, because files that change after this are refused. In a thread of its own, because the
    // command would wait for one of tokio's, also after it was stopped.
    let (sender, packed) = oneshot::channel();
    thread::spawn(move || sender.send(pack(&paths)));
    let archive = tokio::select! {
        archive = packed => archive??,
        // Until the view was shown, Ctrl+C ends the program by itself.
        result = &mut stop, if is_picked => {
            result?;
            bail!("stopped. Nothing was sent");
        }
    };
    let sent = send(&client, &peer, archive, &folder, force, &progress, stop).await;
    let sent = sent.map_err(|error| explain(&node, &peer, error))?;
    println!("Sent {} to {}:", sent.what, peer.name);
    for path in sent.paths {
        println!("  {path}");
    }
    Ok(())
}

/// Lets the user choose the folder of the peer, after everything that can be checked before that.
async fn pick(
    node: &Arc<Node>,
    client: &Arc<Client>,
    peer: &Peer,
    paths: &[PathBuf],
) -> Result<String> {
    for path in paths {
        fs::metadata(path).with_context(|| format!("can't read {}", path.display()))?;
    }
    let name = &peer.name;
    ensure!(
        stdin().is_terminal() && stdout().is_terminal(),
        "choosing a folder needs a terminal. Name the folder too, like --to {name}:videos. See \
         what {name} has with: beam fetch {name}:"
    );
    let mounts = client.list_folder(peer, "").await;
    let mounts = mounts.map_err(|error| explain(node, peer, error))?;
    ensure!(
        !mounts.entries.is_empty(),
        "{name} has no mounts to send into. Add one on it, like this:\n  beam mount \
         videos:~/Movies\n{}",
        or_inbox(name)
    );
    let what = match paths {
        [path] => {
            // `.` and `..` have no name of their own.
            let full = fs::canonicalize(path).unwrap_or_default();
            let name = path.file_name().or(full.file_name());
            name.unwrap_or(path.as_os_str()).to_string_lossy().into()
        }
        _ => count(paths.len(), "item", "items"),
    };
    let picked = browse::pick(node.clone(), client.clone(), peer.clone(), what).await?;
    picked.context("no folder was chosen, so nothing was sent")
}

/// Says what to do if the peer didn't take it.
fn explain(node: &Node, peer: &Peer, error: impl Into<anyhow::Error>) -> anyhow::Error {
    let error = error.into();
    let is_not_served = matches!(
        error.downcast_ref(),
        Some(CallError::Files(FileProblem::NotServed))
    );
    let error = fetch::explain(node, peer, error);
    if is_not_served {
        return anyhow!("{error}\n{}", or_inbox(&peer.name));
    }
    error
}

/// What works without any mount.
fn or_inbox(name: &str) -> String {
    format!("Or use --to {name} --inbox, which works while {name} runs `beam receive <folder>`")
}

pub struct Uploaded {
    /// Like `report.pdf (1.2MB)`.
    pub what: String,
    /// Where everything is on the other device.
    pub paths: Vec<String>,
}

/// Uploads files and folders into a folder of a peer, unless `stop` ends first.
pub async fn send(
    client: &Client,
    peer: &Peer,
    archive: Archive,
    folder: &str,
    force: bool,
    progress: &Progress,
    stop: impl Future<Output = Result<()>>,
) -> Result<Uploaded> {
    let items = archive.top_level().map(|(name, is_folder)| {
        let text = name.to_str().map(str::to_owned);
        let name = text.with_context(|| {
            let name = name.display();
            format!("{name} can't be sent by itself, because its name is not valid text")
        })?;
        Ok(UploadItem { name, is_folder })
    });
    let items: Vec<_> = items.collect::<Result<_>>()?;
    ensure!(
        items.len() <= MAX_UPLOADS,
        "only {MAX_UPLOADS} files and folders can be sent at once. Send the folder around them \
         instead"
    );
    let offer = UploadOffer {
        id: hex::encode(random::<16>()),
        folder: folder.into(),
        part: archive.part(),
        items,
        force,
    };
    let what = describe(&[Part {
        name: offer.part.name.as_deref().map(clean),
        ..offer.part.clone()
    }]);
    let names: Vec<_> = offer.items.iter().map(|item| item.name.clone()).collect();
    progress.total.store(archive.length(), Ordering::Relaxed);
    let content = Payload::Files {
        archive: Arc::new(archive),
        sent: progress.done.clone(),
    };
    let folder = tokio::select! {
        folder = client.upload(peer, offer, &content) => folder?,
        result = stop => {
            result?;
            bail!("stopped. Nothing was saved, unless all of it had arrived already");
        }
    };
    let paths = names.iter().map(|name| Path::new(&folder).join(name));
    Ok(Uploaded {
        what,
        paths: paths.map(|path| clean(&path.to_string_lossy())).collect(),
    })
}

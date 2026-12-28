//! Sends into a shared folder of a peer.

use std::fs;
use std::io::{IsTerminal, stdin, stdout};
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use anyhow::{Context, Result, anyhow, bail, ensure};

use super::{Progress, in_thread, pack, show_until_stopped, title};
use crate::cli::browse;
use crate::cli::fetch;
use crate::cli::receive::describe;
use crate::cli::screen::clean;
use crate::client::{CallError, Client, Payload};
use crate::content::archive::Archive;
use crate::db::Peer;
use crate::node::Node;
use crate::protocol::{FileProblem, MAX_UPLOADS, Part, UploadItem, UploadOffer};
use crate::util::random;

/// Without a folder, the user chooses it in the terminal.
pub async fn run(
    node: Arc<Node>,
    peer: Peer,
    folder: Option<String>,
    paths: Vec<PathBuf>,
    force: bool,
) -> Result<()> {
    let client = Arc::new(Client::new(node.clone())?);
    let is_picked = folder.is_none();
    let folder = match folder {
        Some(folder) => folder,
        None => pick(&node, &client, &peer, &paths).await?,
    };
    let progress = Progress::default();
    let mut stop = pin!(show_until_stopped(&progress));
    // Only now, because files that change after this are refused.
    let packed = in_thread(move || pack(&paths));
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
         what {name} has with: beam ls {name}"
    );
    let shared = client.list_folder(peer, "").await;
    let shared = shared.map_err(|error| explain(node, peer, error))?;
    ensure!(
        !shared.entries.is_empty(),
        "{name} shares no folders with this device. Share one on it, like this:\n  beam share \
         videos:~/Movies --to {}\n{}",
        node.config.name,
        or_device(name)
    );
    let picked = browse::pick(node.clone(), client.clone(), peer.clone(), title(paths)).await?;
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
        return anyhow!("{error}\n{}", or_device(&peer.name));
    }
    error
}

/// What works without any shared folder.
fn or_device(name: &str) -> String {
    format!(
        "Or send to {name} itself, with only --to {name}. That works while it runs `beam receive \
         <folder>`"
    )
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

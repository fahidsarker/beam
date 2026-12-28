//! `upload`. Talks to the peer directly, without the background program.

use std::fs;
use std::io::{IsTerminal, stdin, stdout};
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;

use anyhow::{Context, Result, bail, ensure};
use clap::Args;
use tokio::sync::oneshot;

use super::fetch::{explain, plain};
use super::receive::describe;
use super::screen::clean;
use super::send::{Progress, pack, show_until_stopped};
use super::{browse, count};
use crate::client::{Client, Payload};
use crate::config::Home;
use crate::content::archive::Archive;
use crate::db::Peer;
use crate::node::Node;
use crate::protocol::{MAX_UPLOADS, Part, UploadItem, UploadOffer};
use crate::util::random;

#[derive(Args)]
pub struct Upload {
    /// The files and folders to upload
    #[arg(required = true, value_name = "PATH")]
    paths: Vec<PathBuf>,
    /// The peer and the folder to save them in, like laptop:videos/2026. The folder is created if it
    /// is missing. With only laptop, you choose the folder in the terminal
    #[arg(value_name = "PEER[:FOLDER]")]
    to: String,
    /// Replace files that are already there, and merge folders
    #[arg(long)]
    force: bool,
}

pub async fn run(home: &Home, upload: Upload) -> Result<()> {
    let Upload { paths, to, force } = upload;
    let (name, path) = to.split_once(':').unwrap_or((&to, ""));
    let node = Arc::new(Node::open(home)?);
    let peer = node.db.peer_named(name)?;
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
            bail!("stopped. Nothing was uploaded");
        }
    };
    let uploaded = send(&client, &peer, archive, &folder, force, &progress, stop).await;
    let uploaded = uploaded.map_err(|error| explain(&node, &peer, error))?;
    println!("Uploaded {} to {name}:", uploaded.what);
    for path in uploaded.paths {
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
        "choosing a folder needs a terminal. Name the folder too, like {name}:videos. See what \
         {name} has with: beam fetch {name}:"
    );
    let mounts = client.list_folder(peer, "").await;
    let mounts = mounts.map_err(|error| explain(node, peer, error))?;
    ensure!(
        !mounts.entries.is_empty(),
        "{name} has no mounts to upload into. Add one on it, like this:\n  beam mount \
         videos:~/Movies"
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
    picked.context("no folder was chosen, so nothing was uploaded")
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
            format!("{name} can't be uploaded by itself, because its name is not valid text")
        })?;
        Ok(UploadItem { name, is_folder })
    });
    let items: Vec<_> = items.collect::<Result<_>>()?;
    ensure!(
        items.len() <= MAX_UPLOADS,
        "only {MAX_UPLOADS} files and folders can be uploaded at once. Upload the folder around \
         them instead"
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

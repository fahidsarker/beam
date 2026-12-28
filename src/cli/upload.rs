//! `upload`. Talks to the peer directly, without the background program.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use anyhow::{Context, Result, bail, ensure};
use clap::Args;

use super::fetch::{explain, plain, split};
use super::receive::describe;
use super::screen::clean;
use super::send::{Progress, pack, show_until_stopped};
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
    /// is missing
    #[arg(value_name = "PEER:FOLDER")]
    to: String,
    /// Replace files that are already there, and merge folders
    #[arg(long)]
    force: bool,
}

pub async fn run(home: &Home, upload: Upload) -> Result<()> {
    let Upload { paths, to, force } = upload;
    let (name, path) = split(&to, "laptop:videos/2026")?;
    let node = Arc::new(Node::open(home)?);
    let peer = node.db.peer_named(name)?;
    let folder = plain(path)?;
    ensure!(
        !folder.is_empty(),
        "name one of its mounts too, like {name}:videos. See what it has with: beam fetch {name}:"
    );
    let archive = tokio::task::spawn_blocking(move || pack(&paths)).await??;
    let client = Client::new(node.clone())?;
    let progress = Progress::default();
    let stop = show_until_stopped(&progress);
    let uploaded = send(&client, &peer, archive, &folder, force, &progress, stop).await;
    let uploaded = uploaded.map_err(|error| explain(&node, &peer, error))?;
    println!("Uploaded {} to {name}:", uploaded.what);
    for path in uploaded.paths {
        println!("  {path}");
    }
    Ok(())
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

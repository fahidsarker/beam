//! Requests about the mounts of a peer.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{anyhow, ensure};
use serde::de::DeserializeOwned;
use tokio::time::sleep;

use super::{CallError, Client, Content, Payload, SILENCE, describe};
use crate::content::pipe::PipeWriter;
use crate::db::Peer;
use crate::protocol::*;
use crate::serving::{MAX_LISTING, START, is_plain};

/// How long a peer may take to list, or change, everything in a folder.
const PREPARING: Duration = Duration::from_secs(5 * 60);
/// How often to try again without getting any further.
const TRIES: u32 = 3;
const PAUSE: Duration = Duration::from_secs(1);

pub const ENCRYPTION_OFF: &str = "file access needs encryption, which is off on this device. Turn it \
                                  on with `beam config set encryption on`, then `beam restart`";

/// What a peer has in one of its folders.
pub struct Folder {
    pub entries: Vec<Entry>,
    /// Whether there is more.
    pub cut: bool,
    pub read_only: bool,
}

/// What [`Client::open_file`] prepared.
pub struct Download {
    /// With the address where it answered first.
    peer: Peer,
    pub opened: Opened,
}

impl Client {
    /// Everything about mounts is encrypted, whatever the settings of the two devices are.
    async fn ask_files<T: DeserializeOwned>(
        &self,
        peer: &Peer,
        request: &FileRequest,
        patience: Duration,
    ) -> Result<(T, Content, String), CallError> {
        if !self.node.config.encryption {
            return Err(anyhow!(ENCRYPTION_OFF).into());
        }
        let (answer, content, address): (Result<T, FileProblem>, _, _) =
            self.ask(peer, FILES, request, Some(patience)).await?;
        Ok((answer.map_err(CallError::Files)?, content, address))
    }

    /// Lists a folder of a peer, or its mounts if the path is empty.
    pub async fn list_folder(&self, peer: &Peer, path: &str) -> Result<Folder, CallError> {
        let request = FileRequest::List { path: path.into() };
        let (listing, mut content, address) =
            self.ask_files::<Listing>(peer, &request, SILENCE).await?;
        let read = async {
            let lines = read_all(&mut content, MAX_LISTING).await?;
            let lines = lines.split(|byte| *byte == b'\n');
            let lines = lines.filter(|line| !line.is_empty());
            Ok(lines
                .map(serde_json::from_slice)
                .collect::<Result<Vec<Entry>, _>>()?)
        };
        let mut entries = read.await.map_err(|error| broken(&address, &error))?;
        // Otherwise the peer could choose where a download goes.
        entries.retain(|entry| is_plain(&entry.name));
        Ok(Folder {
            entries,
            cut: listing.cut,
            read_only: listing.read_only,
        })
    }

    /// Counts what is in a file or folder of a peer.
    pub async fn count_files(&self, peer: &Peer, path: &str) -> Result<Counted, CallError> {
        let request = FileRequest::Count { path: path.into() };
        let (counted, _, _) = self.ask_files(peer, &request, SILENCE).await?;
        Ok(counted)
    }

    /// The start of a file of a peer, if it is text.
    pub async fn read_start(&self, peer: &Peer, path: &str) -> Result<Option<String>, CallError> {
        let request = FileRequest::Start { path: path.into() };
        let (is_text, mut content, address) =
            self.ask_files::<bool>(peer, &request, SILENCE).await?;
        let text = read_all(&mut content, START).await;
        let text = text.map_err(|error| broken(&address, &error))?;
        Ok(is_text.then(|| String::from_utf8_lossy(&text).into_owned()))
    }

    /// Moves, creates or deletes something in a mount.
    pub async fn change_files(&self, peer: &Peer, change: &FileRequest) -> Result<(), CallError> {
        let ((), _, _) = self.ask_files(peer, change, PREPARING).await?;
        Ok(())
    }

    /// Prepares the download of a file or folder.
    pub async fn open_file(&self, peer: &Peer, path: &str) -> Result<Download, CallError> {
        let request = FileRequest::Open { path: path.into() };
        let (opened, _, address) = self.ask_files(peer, &request, PREPARING).await?;
        let mut peer = peer.clone();
        // Stable, so the others keep their order.
        peer.addresses.sort_by_key(|other| *other != address);
        Ok(Download { peer, opened })
    }

    /// Passes a download on to `to`, unless that stops reading. `received` follows the position. If
    /// the connection breaks off, it goes on from there.
    pub async fn download(
        &self,
        download: &Download,
        to: PipeWriter,
        received: &AtomicU64,
    ) -> Result<(), CallError> {
        let mut failures = 0;
        while !to.is_closed() {
            let before = received.load(Ordering::Relaxed);
            if before == download.opened.length {
                let _ = to.finish().await;
                return Ok(());
            }
            match self.next_piece(download, &to, received).await {
                Err(CallError::Unreachable(problem)) => {
                    let is_further = received.load(Ordering::Relaxed) > before;
                    failures = if is_further { 0 } else { failures + 1 };
                    if failures == TRIES {
                        return Err(CallError::Unreachable(problem));
                    }
                    sleep(PAUSE).await;
                }
                result => result?,
            }
        }
        Ok(())
    }

    async fn next_piece(
        &self,
        Download { peer, opened }: &Download,
        to: &PipeWriter,
        received: &AtomicU64,
    ) -> Result<(), CallError> {
        let mut position = received.load(Ordering::Relaxed);
        let end = opened.length.min(position.saturating_add(PIECE));
        let request = FileRequest::Read {
            id: opened.id.clone(),
            position,
        };
        let ((), mut content, address) = self.ask_files(peer, &request, SILENCE).await?;
        let failed = |error| broken(&address, &error);
        while let Some(data) = content.next().await.map_err(failed)? {
            position += data.len() as u64;
            if position > end {
                return Err(anyhow!("{} sent more than it announced", peer.name).into());
            }
            if to.send(data.into()).await.is_err() {
                return Ok(());
            }
            received.store(position, Ordering::Relaxed);
        }
        if position < end {
            return Err(failed(anyhow!("it sent less than it announced")));
        }
        Ok(())
    }

    /// Uploads something, if the peer lets this device do that. Returns the folder where it is there.
    pub async fn upload(
        &self,
        peer: &Peer,
        offer: UploadOffer,
        content: &Payload,
    ) -> Result<String, CallError> {
        let id = offer.id.clone();
        let request = FileRequest::Upload(offer);
        let (accepted, _, address): (UploadAccepted, _, _) =
            self.ask_files(peer, &request, SILENCE).await?;
        self.send_pieces(peer, &address, &id, content, None, true)
            .await?;
        Ok(accepted.folder)
    }
}

async fn read_all(content: &mut Content, limit: usize) -> anyhow::Result<Vec<u8>> {
    let mut all = Vec::new();
    while let Some(data) = content.next().await? {
        all.extend(data);
        ensure!(all.len() <= limit, "its answer is too long");
    }
    Ok(all)
}

/// The connection broke off while the content of a reply was on its way.
fn broken(address: &str, error: &anyhow::Error) -> CallError {
    CallError::Unreachable(format!("{address}: {}", describe(error)))
}

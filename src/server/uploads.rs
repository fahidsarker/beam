//! Content that arrives in pieces, each in its own request. The pieces are joined again on the way to
//! where the content goes.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use ring::digest;
use tokio::sync::{Mutex as AsyncMutex, oneshot};
use tokio::task::JoinHandle;
use tokio::time::sleep;

use super::{Goal, ItemKey, OFFER_LIFETIME, Server, Verified, failed};
use crate::clipboard::Formats;
use crate::config::Size;
use crate::content::archive::{Problem, unpack};
use crate::content::files::save;
use crate::content::pipe::{PipeReader, PipeWriter, pipe};
use crate::db::Peer;
use crate::db::items::Origin;
use crate::protocol::*;
use crate::receiving::{Arrived, Incoming, Place, Transfer, Turn, stopped};
use crate::serving;
use crate::store::{Added, Keep};

/// How long the sender may take to start with the next piece.
const QUIET: Duration = Duration::from_secs(if cfg!(test) { 5 } else { 60 });

pub type SharedUpload = Arc<AsyncMutex<Upload>>;

/// The content of one item on its way here. It is kept for a while after the end, for a sender that
/// did not get the last reply.
pub struct Upload {
    /// The number of the next piece.
    next: u64,
    /// What the piece before that was, and whether it was the last one.
    previous: Option<(digest::Digest, bool)>,
    /// How many more bytes may arrive.
    left: u64,
    /// `None` once everything arrived, or once it failed.
    writer: Option<PipeWriter>,
    /// Uses the content. Ends early if it can't.
    using: Option<JoinHandle<Result<(), Refusal>>>,
    /// Tells `using` why there won't be more content.
    broken: Arc<OnceLock<Refusal>>,
    /// How it ended.
    result: Option<Result<(), Refusal>>,
    /// What is uploaded, if it goes into a mount.
    mount: Option<Arc<serving::Upload>>,
}

/// Handles one piece.
pub async fn receive(
    server: &Arc<Server>,
    request: &mut Verified,
    id: &str,
    number: u64,
    last: bool,
) -> Result<(), Refusal> {
    let key = (request.peer.id, id.to_owned());
    let Some(upload) = server.upload(&request.peer, &key, number)? else {
        return Ok(());
    };
    let mut state = upload.clone().lock_owned().await;
    let result = state.take(server, request, number, last).await;
    let next = state.next;
    drop(state);
    let server = server.clone();
    tokio::spawn(async move {
        sleep(QUIET).await;
        // If it is in use, it is checked again after that.
        if let Ok(mut state) = upload.try_lock()
            && state.next == next
        {
            if state.result.is_none() {
                state.fail(Refusal::Interrupted);
            }
            let uploads = &mut server.items().uploads;
            if uploads
                .get(&key)
                .is_some_and(|this| Arc::ptr_eq(this, &upload))
            {
                uploads.remove(&key);
            }
        }
    });
    result
}

impl Server {
    /// Finds the upload that a piece belongs to, or starts it. Returns `None` if the item is here
    /// already.
    fn upload(
        self: &Arc<Self>,
        peer: &Peer,
        key: &ItemKey,
        number: u64,
    ) -> Result<Option<SharedUpload>, Refusal> {
        let mut items = self.items();
        if let Some(upload) = items.uploads.get(key) {
            return Ok(Some(upload.clone()));
        }
        let accepted = items.offers.remove(key);
        let Some(accepted) = accepted.filter(|accepted| accepted.at.elapsed() < OFFER_LIFETIME)
        else {
            // The reply to an earlier attempt may have been lost.
            return if self.node.db.has_seen(&key.1).map_err(failed)? {
                Ok(None)
            } else if number > 0 {
                Err(Refusal::Interrupted)
            } else {
                Err(Refusal::NotOffered)
            };
        };
        let goal = match accepted.goal {
            Goal::ByHand(place) => Goal::ByHand(self.begin(peer, &accepted.offer, place)?),
            Goal::Clipboard => Goal::Clipboard,
            Goal::Mount(upload) => Goal::Mount(upload),
        };
        let upload = Upload::start(self.clone(), peer.clone(), accepted.offer, goal);
        let upload = Arc::new(AsyncMutex::new(upload));
        items.uploads.insert(key.clone(), upload.clone());
        Ok(Some(upload))
    }

    /// Reserves the place that was chosen when the item was accepted.
    fn begin(&self, peer: &Peer, offer: &Offer, place: Place) -> Result<Turn, Refusal> {
        self.check_approval(peer, &place)?;
        let was_open = matches!(place, Place::Open(_));
        let begun = self.inbox.begin(peer, place);
        // Another item may have been faster, or `beam receive` was closed. Then an approval will do.
        if begun.is_ok() || !was_open {
            return begun;
        }
        let reason = match self.choose_place(peer, offer)? {
            Ok(place) => return self.inbox.begin(peer, place),
            Err(Answer::Deny { reason }) => format!("declined it: {reason}"),
            Err(Answer::TooLarge { limit }) => {
                format!("only takes up to {} to its clipboard", Size(limit))
            }
            Err(_) => return begun,
        };
        Err(Refusal::Declined(reason))
    }

    /// The approval may be gone since the item was accepted.
    fn check_approval(&self, peer: &Peer, place: &Place) -> Result<(), Refusal> {
        if let Place::Approved(approval) = place {
            let current = self.node.db.approval_of(peer.id).map_err(failed)?;
            if current.as_ref() != Some(approval) {
                return Err(Refusal::Declined(format!("is {NOT_RECEIVING}")));
            }
        }
        Ok(())
    }

    /// Keeps a complete item until it is its turn on the clipboard.
    fn store(&self, peer: &Peer, offer: &Offer, content: Keep) -> Result<(), Refusal> {
        if let Keep::Data(data) = content {
            Formats::from_parts(&offer.parts, data)
                .map_err(|error| Refusal::Invalid(error.to_string()))?;
        }
        let store = &self.node.store;
        match store
            .add_received(peer.id, offer, content)
            .map_err(failed)?
        {
            Added::New => {
                tracing::debug!("received {} from {}", offer.id, peer.name);
                self.replay.wake();
                Ok(())
            }
            Added::Before => Ok(()),
            // It is told so again when it offers the item once more.
            Added::ClipboardOff => Err(Refusal::Declined("turned clipboard sync off".into())),
        }
    }
}

impl Upload {
    fn start(server: Arc<Server>, peer: Peer, offer: Offer, goal: Goal<Turn>) -> Self {
        let (writer, content) = pipe();
        let broken = Arc::new(OnceLock::new());
        let left = offer.max_length();
        let why = broken.clone();
        let mut mount = None;
        let using = match goal {
            Goal::Clipboard => {
                tokio::spawn(async move { receive_to_store(&server, peer, offer, content).await })
            }
            Goal::ByHand(turn) => tokio::spawn(async move {
                receive_by_hand(&server, peer, offer, turn, content, &why).await
            }),
            Goal::Mount(upload) => {
                mount = Some(upload.clone());
                // Not the server itself: it holds the other end of `content`, so neither would end when
                // beam stops.
                let serving = server.serving.clone();
                let save = move || serving.save(&upload, content);
                tokio::spawn(blocking(move || save().map_err(Refusal::Files)))
            }
        };
        Self {
            next: 0,
            previous: None,
            left,
            writer: Some(writer),
            using: Some(using),
            broken,
            result: None,
            mount,
        }
    }

    async fn take(
        &mut self,
        server: &Server,
        request: &mut Verified,
        number: u64,
        last: bool,
    ) -> Result<(), Refusal> {
        if self.mount.is_some() && !request.is_private() {
            return Err(Refusal::EncryptionRequired);
        }
        if let Some(previous) = self.previous
            && number + 1 == self.next
        {
            // The sender did not get the reply.
            let received = self.pass_on(request, None).await;
            let (_, digest) = received.map_err(|refusal| self.fail(refusal))?;
            if (digest.as_ref(), last) == (previous.0.as_ref(), previous.1) {
                return self.result.clone().unwrap_or(Ok(()));
            }
            return Err(self.fail(invalid("a piece arrived twice, with different content")));
        }
        match &self.result {
            Some(Ok(())) => return Err(invalid("there is another piece after the last one")),
            Some(Err(refusal)) => return Err(refusal.clone()),
            None => {}
        }
        if number != self.next {
            return Err(self.fail(invalid("a piece is missing")));
        }
        if let Some(upload) = &self.mount
            && let Err(problem) = server.serving.check_upload(upload)
        {
            return Err(self.fail(Refusal::Files(problem)));
        }
        let Some(writer) = self.writer.take() else {
            return Err(Refusal::Interrupted);
        };
        let (size, digest) = match self.pass_on(request, Some(&writer)).await {
            // It knows better what went wrong.
            _ if writer.is_closed() => return self.end().await,
            Ok((0, _)) if !last => return Err(self.fail(invalid("a piece is empty"))),
            Ok(received) => received,
            Err(refusal) => {
                let refusal = self.fail(refusal);
                drop(writer);
                return Err(refusal);
            }
        };
        self.left -= size;
        self.next += 1;
        self.previous = Some((digest, last));
        if last {
            let _ = writer.finish().await;
            return self.end().await;
        }
        self.writer = Some(writer);
        Ok(())
    }

    /// Reads a whole piece. Returns early if the other end of the pipe stops reading.
    async fn pass_on(
        &self,
        request: &mut Verified,
        to: Option<&PipeWriter>,
    ) -> Result<(u64, digest::Digest), Refusal> {
        let mut hash = digest::Context::new(&digest::SHA256);
        let mut size = 0;
        // A piece that is sent again was counted already.
        let limit = to.map_or(PIECE, |_| self.left.min(PIECE));
        loop {
            let data = match to {
                None => request.next(limit).await?,
                Some(to) => tokio::select! {
                    data = request.next(limit) => data?,
                    () = to.closed() => break,
                },
            };
            let Some(data) = data else { break };
            hash.update(&data);
            size += data.len() as u64;
            if let Some(to) = to
                && to.send(data.into()).await.is_err()
            {
                break;
            }
        }
        Ok((size, hash.finish()))
    }

    /// Waits until the content was used, or could not be.
    async fn end(&mut self) -> Result<(), Refusal> {
        let result = match self.using.take() {
            Some(using) => using
                .await
                .unwrap_or_else(|error| Err(failed(error.into()))),
            None => Err(Refusal::Interrupted),
        };
        self.result = Some(result.clone());
        result
    }

    /// Ends it, unless it has ended already. What arrived so far is removed.
    fn fail(&mut self, refusal: Refusal) -> Refusal {
        let _ = self.broken.set(refusal.clone());
        self.writer = None;
        self.result.get_or_insert(Err(refusal.clone()));
        refusal
    }
}

fn invalid(reason: &str) -> Refusal {
    Refusal::Invalid(reason.into())
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, Refusal> + Send + 'static,
) -> Result<T, Refusal> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| failed(error.into()))?
}

async fn receive_to_store(
    server: &Arc<Server>,
    peer: Peer,
    offer: Offer,
    content: PipeReader,
) -> Result<(), Refusal> {
    let server = server.clone();
    let Some(part) = files(&offer.parts).cloned() else {
        let data = content.read_all().await.map_err(|_| Refusal::Interrupted)?;
        return blocking(move || server.store(&peer, &offer, Keep::Data(&data))).await;
    };
    blocking(move || {
        let draft = server.node.store.draft().map_err(failed)?;
        let unpacked = match unpack(content, draft.path(), &part) {
            Ok(unpacked) => unpacked,
            Err(Problem::Invalid(reason)) => return Err(Refusal::Invalid(reason)),
            Err(Problem::Local(error)) => return Err(failed(error.into())),
        };
        for name in &unpacked.names {
            let finished = unpacked.finish(name, &draft.path().join(name));
            finished.map_err(|error| failed(error.into()))?;
        }
        server.store(&peer, &offer, Keep::Files(draft))
    })
    .await
}

/// Saves something sent by hand, or puts it on the clipboard.
async fn receive_by_hand(
    server: &Arc<Server>,
    peer: Peer,
    offer: Offer,
    turn: Turn,
    content: PipeReader,
    broken: &OnceLock<Refusal>,
) -> Result<(), Refusal> {
    let place = &turn.place;
    let is_saved = place.folder_for(&offer).is_some();
    let received = if is_saved {
        save_by_hand(server, &peer, place, &offer, content).await
    } else {
        let storing = receive_to_store(server, peer.clone(), offer.clone(), content);
        match place {
            // Closing `beam receive` stops it right away.
            Place::Open(session) => tokio::select! {
                result = storing => result,
                () = session.incoming.closed() => Err(stopped()),
            },
            Place::Approved(_) => storing.await,
        }
        .map(|()| None)
    };
    let received = match broken.get() {
        Some(refusal) => Err(refusal.clone()),
        None => received,
    };
    let problem = received.as_ref().err().map(Refusal::to_string);
    if let Place::Open(session) = place
        && !is_saved
    {
        let arrived = Arrived {
            from: peer.name.clone(),
            parts: offer.parts.clone(),
            problem: problem.clone(),
        };
        let _ = session.incoming.send(Incoming::Handled(arrived)).await;
    }
    let result = received.as_ref().map(drop).map_err(Clone::clone);
    let content = match received {
        // What went to the clipboard is in the history as an item.
        Ok(None) => return Ok(()),
        Ok(Some(saved)) => Some(saved),
        Err(_) => None,
    };
    let server = server.clone();
    let recorded = blocking(move || {
        let content = match &content {
            Some(Saved::Files(paths)) => Keep::Elsewhere(paths.clone()),
            Some(Saved::Data(Some(data))) => Keep::Data(data),
            Some(Saved::Data(None)) | None => Keep::Nothing,
        };
        let origin = Origin::SavedByHand(peer.id);
        let store = &server.node.store;
        store
            .record(origin, &offer, content, None, problem.as_deref())
            .map_err(failed)
    });
    // The item itself is safe, whether or not this works.
    let _ = recorded.await;
    result
}

/// What the history needs to know about something that was saved in a folder.
enum Saved {
    Files(Vec<PathBuf>),
    /// `None` if the history can't keep it.
    Data(Option<Vec<u8>>),
}

/// Saves something in a folder. Returns `None` if it also went to the clipboard.
async fn save_by_hand(
    server: &Arc<Server>,
    peer: &Peer,
    place: &Place,
    offer: &Offer,
    mut content: PipeReader,
) -> Result<Option<Saved>, Refusal> {
    let mut copy = None;
    // The history has no use for the location of a text or image, so it needs a copy.
    if files(&offer.parts).is_none() && server.wants_copy(offer).map_err(failed)? {
        let data = content.read_all().await.map_err(|_| Refusal::Interrupted)?;
        content = data.clone().into();
        copy = Some(data);
    }
    let could_not_save = |reason| Refusal::Declined(format!("could not save it: {reason}"));
    let paths = match place {
        Place::Open(session) => {
            let (done, saved) = oneshot::channel();
            let transfer = Incoming::ToSave(Transfer {
                from: peer.name.clone(),
                parts: offer.parts.clone(),
                data: content,
                done,
            });
            let sent = session.incoming.send(transfer).await;
            sent.map_err(|_| stopped())?;
            let saved = saved.await.map_err(|_| stopped())?;
            saved.map_err(could_not_save)?
        }
        Place::Approved(approval) => {
            let (folder, parts) = (approval.folder.clone(), offer.parts.clone());
            blocking(move || {
                save(content, &parts, &folder.unwrap_or_default())
                    .map_err(|error| could_not_save(format!("{error:#}")))
            })
            .await?
        }
    };
    tracing::debug!("received {} from {} by hand", offer.id, peer.name);
    if files(&offer.parts).is_none() {
        return Ok(Some(Saved::Data(copy)));
    }
    if !place.clipboard() {
        return Ok(Some(Saved::Files(paths)));
    }
    let (server, peer, offer) = (server.clone(), peer.clone(), offer.clone());
    blocking(move || server.store(&peer, &offer, Keep::Elsewhere(paths))).await?;
    Ok(None)
}

impl Server {
    /// Whether the history keeps the content of an item of this size.
    fn wants_copy(&self, offer: &Offer) -> anyhow::Result<bool> {
        let switches = self.node.db.switches()?;
        Ok(switches.history && offer.size() <= switches.history_size)
    }
}

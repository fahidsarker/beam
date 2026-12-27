//! Answers requests from other devices.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use axum::Router;
use axum::body::{BodyDataStream, Bytes};
use axum::extract::{DefaultBodyLimit, Json, Path, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{post, put};
use futures_util::StreamExt;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::sync::oneshot;
use tokio::time::timeout;

use crate::cache::{Added, Keep};
use crate::clipboard::Formats;
use crate::clipboard::replay::Replay;
use crate::content::archive::{Problem, unpack};
use crate::content::pipe::{PipeWriter, pipe};
use crate::crypto::pairing::{Host, Refused};
use crate::crypto::stream::{Mode, Opener, seal};
use crate::crypto::{Channel, Head, Nonce, Purpose, parse_key};
use crate::db::{Peer, Saved};
use crate::delivery::{Delivery, Event};
use crate::health::{Health, LOW_SPACE};
use crate::node::Node;
use crate::protocol::*;
use crate::receiving::{Arrived, Inbox, Incoming, Session, Transfer, stopped};
use crate::util::now_ms;

const MAX_MESSAGE: u64 = 64 * 1024;
/// How long a sender may go quiet in the middle of a body.
const STALLED: Duration = Duration::from_secs(30);
/// How long an accepted offer waits for its content.
const OFFER_LIFETIME: Duration = Duration::from_secs(10 * 60);
const MAX_OFFERS: usize = 1000;

const NOT_PAIRED: &str = "it isn't paired with this device, or one of them has a new key. Run \
                          `ipclip pair` to pair them again";
const NO_CODE: &str = "there's no active pairing code there. Run `ipclip pair` on that device to \
                       get a new one";

pub struct Server {
    node: Arc<Node>,
    health: Arc<Health>,
    delivery: Arc<Delivery>,
    replay: Arc<Replay>,
    inbox: Arc<Inbox>,
    pairing: Mutex<Option<Pairing>>,
    offers: Mutex<HashMap<(i64, String), Accepted>>,
}

struct Pairing {
    host: Host,
    done: oneshot::Sender<Result<Saved, String>>,
}

struct Accepted {
    offer: Offer,
    at: Instant,
}

impl Server {
    pub fn new(
        node: Arc<Node>,
        health: Arc<Health>,
        delivery: Arc<Delivery>,
        replay: Arc<Replay>,
        inbox: Arc<Inbox>,
    ) -> Self {
        Self {
            node,
            health,
            delivery,
            replay,
            inbox,
            pairing: Mutex::default(),
            offers: Mutex::default(),
        }
    }

    pub fn router(self: Arc<Self>) -> Router {
        Router::new()
            .route(
                PAIR,
                post(pair).layer(DefaultBodyLimit::max(MAX_MESSAGE as usize)),
            )
            .route(HELLO, post(hello))
            .route(CLIPS, post(clips))
            .route(&content_path("{id}"), put(content))
            .with_state(self)
    }

    /// Starts accepting a new pairing code, replacing any earlier one. The result arrives on the
    /// returned channel.
    pub fn open_pairing(
        &self,
        lifetime: Duration,
    ) -> (String, oneshot::Receiver<Result<Saved, String>>) {
        let host = Host::new(lifetime);
        let code = host.code();
        let (done, result) = oneshot::channel();
        *self.pairing() = Some(Pairing { host, done });
        (code, result)
    }

    /// Stops accepting `code`, if it is still the active one.
    pub fn close_pairing(&self, code: &str) {
        self.pairing()
            .take_if(|pairing| pairing.host.code() == code);
    }

    fn pairing(&self) -> MutexGuard<'_, Option<Pairing>> {
        self.pairing.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn offers(&self) -> MutexGuard<'_, HashMap<(i64, String), Accepted>> {
        self.offers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Decides about an offer. May block.
    fn consider(&self, peer: &Peer, mut offer: Offer) -> Result<Answer, Refusal> {
        let valid_id = (1..=64).contains(&offer.id.len())
            // The ID can become a file name, where macOS doesn't tell "a" from "A".
            && offer
                .id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
        if !valid_id {
            return Err(Refusal::Invalid("the item has no usable ID".into()));
        }
        offer.clean_names();
        if offer.manual {
            return self.consider_by_hand(peer, offer);
        }
        if self.node.db.has_item(&offer.id).map_err(failed)? {
            return Ok(Answer::AlreadyHave);
        }
        let limit = self.node.config.max_item_size.0;
        if offer.size() > limit {
            return Ok(Answer::TooLarge { limit });
        }
        if !offer.is_usable() {
            return Ok(Answer::Unsupported);
        }
        if let Some(reason) = self.health.decline(offer.size()).map_err(failed)? {
            let reason = reason.into();
            return Ok(Answer::Deny { reason });
        }
        // With a clock that is ahead, it would count as the newest item for too long.
        offer.copied_at = offer.copied_at.min(now_ms());
        self.accept(peer, offer)
    }

    fn accept(&self, peer: &Peer, offer: Offer) -> Result<Answer, Refusal> {
        let mut offers = self.offers();
        offers.retain(|_, accepted| accepted.at.elapsed() < OFFER_LIFETIME);
        if offers.len() >= MAX_OFFERS {
            return Err(failed(anyhow!("too many items were offered but not sent")));
        }
        let at = Instant::now();
        offers.insert((peer.id, offer.id.clone()), Accepted { offer, at });
        Ok(Answer::Accept)
    }

    /// Decides about something sent by hand. The user is waiting for it, so the battery and
    /// `ipclip pause` don't matter.
    fn consider_by_hand(&self, peer: &Peer, mut offer: Offer) -> Result<Answer, Refusal> {
        let deny = |reason: &str| {
            Ok(Answer::Deny {
                reason: reason.into(),
            })
        };
        let session = match self.inbox.session_for(peer) {
            Ok(session) => session,
            Err(reason) => return deny(reason),
        };
        if !offer.is_usable() {
            return Ok(Answer::Unsupported);
        }
        let size = offer.size();
        if let Some(folder) = session.folder_for(&offer) {
            if self.health.is_low_on_space(folder, size).map_err(failed)? {
                return deny(LOW_SPACE);
            }
        } else {
            let limit = self.node.config.max_item_size.0;
            if size > limit {
                return Ok(Answer::TooLarge { limit });
            }
            if let Some(reason) = self.health.space_problem(size).map_err(failed)? {
                return deny(reason);
            }
        }
        // It counts as copied when it arrives, whatever the clocks say.
        offer.copied_at = now_ms();
        self.accept(peer, offer)
    }

    /// Keeps a complete item until it is its turn on the clipboard.
    fn store(&self, peer: &Peer, offer: &Offer, content: Keep) -> Result<(), Refusal> {
        if let Keep::Data(data) = content {
            Formats::from_parts(&offer.parts, data)
                .map_err(|error| Refusal::Invalid(error.to_string()))?;
        }
        let added = self
            .node
            .cache
            .add_received(peer.id, offer, content)
            .map_err(failed)?;
        self.offers().remove(&(peer.id, offer.id.clone()));
        match added {
            Added::New => {
                tracing::info!("received {} from {}", offer.id, peer.name);
                self.replay.wake();
            }
            Added::Known => {}
            // Something else took the space after the offer was accepted. The sender offers it
            // again and is told to wait.
            Added::Full => return Err(Refusal::Interrupted),
        }
        Ok(())
    }
}

fn failed(error: anyhow::Error) -> Refusal {
    tracing::error!("can't handle a request: {error:#}");
    Refusal::Failed
}

/// A request that was proven to come from a paired device.
struct Verified {
    peer: Peer,
    channel: Channel,
    nonce: Nonce,
    mode: Mode,
    reply_mode: Mode,
    body: BodyDataStream,
    opener: Opener,
    /// How much was read so far.
    length: u64,
}

impl Verified {
    /// Checks who sent a request and that it is new. The error is a complete response.
    fn check(node: &Node, request: Request) -> Result<Self, Response> {
        let (parts, body) = request.into_parts();
        let not_paired = || (StatusCode::UNAUTHORIZED, NOT_PAIRED).into_response();
        let headers = SignedHeaders::read(&parts.headers).ok_or_else(not_paired)?;
        let peer = match node.db.peer_by_key(&headers.device) {
            Ok(Some(peer)) => peer,
            Ok(None) => return Err(not_paired()),
            Err(error) => {
                failed(error);
                return Err(StatusCode::INTERNAL_SERVER_ERROR.into_response());
            }
        };
        let channel = node.device.channel(&peer.key).map_err(|_| not_paired())?;
        let head = Head {
            method: parts.method.as_str(),
            path: parts.uri.path(),
            time: headers.time,
            nonce: headers.nonce,
            mode: headers.mode,
            reply_mode: headers.reply_mode,
        };
        if !channel.verify(&head, &headers.signature) {
            return Err(not_paired());
        }
        let key = channel.receiving_key(Purpose::Request, &headers.nonce);
        let verified = Self {
            peer,
            channel,
            nonce: headers.nonce,
            mode: headers.mode,
            reply_mode: headers.reply_mode,
            body: body.into_data_stream(),
            opener: Opener::new(&key, headers.mode),
            length: 0,
        };
        match verified.accept(node, headers.time) {
            Ok(()) => Ok(verified),
            Err(refusal) => Err(verified.reply_to::<()>(node, Err(refusal))),
        }
    }

    fn accept(&self, node: &Node, time: i64) -> Result<(), Refusal> {
        let now = now_ms();
        let offset = time.saturating_sub(now);
        if offset.saturating_abs() > MAX_CLOCK_DIFFERENCE_MS {
            return Err(Refusal::ClocksDiffer);
        }
        let expires = time + MAX_CLOCK_DIFFERENCE_MS;
        let nonce = hex::encode(self.nonce);
        if !node.db.first_use(&nonce, expires, now).map_err(failed)? {
            return Err(Refusal::Replayed);
        }
        node.db
            .seen(
                self.peer.id,
                self.reply_mode == Mode::Encrypted,
                offset,
                now,
            )
            .map_err(failed)?;
        if self.mode == Mode::Signed && node.config.encryption {
            return Err(Refusal::EncryptionRequired);
        }
        Ok(())
    }

    /// The next part of the body, which was checked, or `None` once all of it arrived. Gives up as
    /// soon as the body is longer than `limit`.
    async fn next(&mut self, limit: u64) -> Result<Option<Vec<u8>>, Refusal> {
        let invalid = |error: anyhow::Error| Refusal::Invalid(error.to_string());
        let received = timeout(STALLED, self.body.next())
            .await
            .map_err(|_| Refusal::Interrupted)?;
        let Some(received) = received else {
            self.opener.finish().map_err(invalid)?;
            return Ok(None);
        };
        let received = received.map_err(|_| Refusal::Interrupted)?;
        let mut data = Vec::new();
        self.opener.push(&received, &mut data).map_err(invalid)?;
        self.length += data.len() as u64;
        if self.length > limit {
            let reason = "there is more data than announced";
            return Err(Refusal::Invalid(reason.into()));
        }
        Ok(Some(data))
    }

    async fn read(&mut self, limit: u64) -> Result<Vec<u8>, Refusal> {
        let mut all = Vec::new();
        while let Some(data) = self.next(limit).await? {
            all.extend(data);
        }
        Ok(all)
    }

    /// Passes the body on as it arrives. Also returns, without an error, if the other end of the
    /// pipe stops reading: it knows better what went wrong.
    async fn pass_on(&mut self, limit: u64, to: PipeWriter) -> Result<(), Refusal> {
        while let Some(data) = self.next(limit).await? {
            if to.send(data.into()).await.is_err() {
                return Ok(());
            }
        }
        let _ = to.finish().await;
        Ok(())
    }

    /// Keeps reading for a while, so that a sender that is still busy gets to see the reply.
    fn discard(mut self) {
        tokio::spawn(timeout(STALLED, async move {
            while let Some(Ok(_)) = self.body.next().await {}
        }));
    }

    async fn message<T: DeserializeOwned>(&mut self) -> Result<T, Refusal> {
        let body = self.read(MAX_MESSAGE).await?;
        serde_json::from_slice(&body).map_err(|error| Refusal::Invalid(error.to_string()))
    }

    fn reply_to<T: Serialize>(&self, node: &Node, result: Result<T, Refusal>) -> Response {
        if let Err(refusal) = &result {
            tracing::warn!("refused a request from {}: {refusal:?}", self.peer.name);
        }
        let reply = Reply {
            encryption: node.config.encryption,
            time: now_ms(),
            result,
        };
        let reply = serde_json::to_vec(&reply).expect("replies can always be written as JSON");
        let key = self.channel.sending_key(Purpose::Reply, &self.nonce);
        Bytes::from(seal(&key, self.reply_mode, &reply)).into_response()
    }
}

struct SignedHeaders {
    device: [u8; 32],
    time: i64,
    nonce: Nonce,
    mode: Mode,
    reply_mode: Mode,
    signature: String,
}

impl SignedHeaders {
    fn read(headers: &HeaderMap) -> Option<Self> {
        let get = |name| headers.get(name)?.to_str().ok();
        let mut nonce = [0; 16];
        hex::decode_to_slice(get(NONCE_HEADER)?, &mut nonce).ok()?;
        Some(Self {
            device: parse_key(get(DEVICE_HEADER)?).ok()?,
            time: get(TIME_HEADER)?.parse().ok()?,
            nonce,
            mode: Mode::parse(get(MODE_HEADER)?)?,
            reply_mode: Mode::parse(get(REPLY_MODE_HEADER)?)?,
            signature: get(SIGNATURE_HEADER)?.to_owned(),
        })
    }
}

async fn hello(State(server): State<Arc<Server>>, request: Request) -> Response {
    let node = &server.node;
    let mut request = match Verified::check(node, request) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let result = async {
        let theirs: Hello = request.message().await?;
        node.heard_hello(&request.peer, &theirs).map_err(failed)?;
        server.delivery.tell(request.peer.id, Event::Online);
        tracing::info!("{} is online", request.peer.name);
        node.hello_for(&request.peer).map_err(failed)
    }
    .await;
    request.reply_to(node, result)
}

async fn clips(State(server): State<Arc<Server>>, request: Request) -> Response {
    let mut request = match Verified::check(&server.node, request) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let result = match request.message().await {
        Ok(offer) => {
            let (server, peer) = (server.clone(), request.peer.clone());
            tokio::task::spawn_blocking(move || server.consider(&peer, offer))
                .await
                .unwrap_or_else(|error| Err(failed(error.into())))
        }
        Err(refusal) => Err(refusal),
    };
    request.reply_to(&server.node, result)
}

async fn content(
    State(server): State<Arc<Server>>,
    Path(id): Path<String>,
    request: Request,
) -> Response {
    let mut request = match Verified::check(&server.node, request) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let result = receive(&server, &mut request, id).await;
    let failed = result.is_err();
    let reply = request.reply_to(&server.node, result);
    if failed {
        request.discard();
    }
    reply
}

async fn receive(server: &Arc<Server>, request: &mut Verified, id: String) -> Result<(), Refusal> {
    let peer = request.peer.clone();
    let offer = server
        .offers()
        .get(&(peer.id, id.clone()))
        .filter(|accepted| accepted.at.elapsed() < OFFER_LIFETIME)
        .map(|accepted| accepted.offer.clone());
    let Some(offer) = offer else {
        // It may be here already, if the reply to an earlier attempt was lost.
        let known = server.node.db.has_item(&id).map_err(failed)?;
        return if known {
            Ok(())
        } else {
            Err(Refusal::NotOffered)
        };
    };
    if offer.manual {
        receive_by_hand(server, request, offer).await
    } else {
        receive_to_cache(server, request, offer).await
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, Refusal> + Send + 'static,
) -> Result<T, Refusal> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| failed(error.into()))?
}

async fn receive_to_cache(
    server: &Arc<Server>,
    request: &mut Verified,
    offer: Offer,
) -> Result<(), Refusal> {
    let (peer, server) = (request.peer.clone(), server.clone());
    let Some(part) = files(&offer.parts).cloned() else {
        let data = request.read(offer.size()).await?;
        return blocking(move || server.store(&peer, &offer, Keep::Data(&data))).await;
    };
    let node = server.node.clone();
    let size = part.size;
    // Like in `store`: something else took the space in the meantime.
    let draft = blocking(move || {
        node.cache
            .draft(size)
            .map_err(failed)?
            .ok_or(Refusal::Interrupted)
    });
    let draft = draft.await?;
    let (writer, reader) = pipe();
    let unpacking = blocking(move || {
        let unpacked = match unpack(reader, draft.path(), &part) {
            Ok(unpacked) => unpacked,
            Err(Problem::Invalid(reason)) => return Err(Refusal::Invalid(reason)),
            Err(Problem::Local(error)) => return Err(failed(error.into())),
        };
        for name in &unpacked.names {
            let finished = unpacked.finish(name, &draft.path().join(name));
            finished.map_err(|error| failed(error.into()))?;
        }
        Ok(draft)
    });
    let unpacking = tokio::spawn(unpacking);
    request.pass_on(offer.max_length(), writer).await?;
    let draft = unpacking.await.map_err(|error| failed(error.into()))??;
    blocking(move || server.store(&peer, &offer, Keep::Files(draft))).await
}

/// Passes something sent by hand on to `ipclip receive`, or puts it on the clipboard.
async fn receive_by_hand(
    server: &Arc<Server>,
    request: &mut Verified,
    offer: Offer,
) -> Result<(), Refusal> {
    let peer = request.peer.clone();
    server.offers().remove(&(peer.id, offer.id.clone()));
    let session = server.inbox.begin(&peer)?;
    let parts = offer.parts.clone();
    let is_saved = session.folder_for(&offer).is_some();
    let result = if is_saved {
        save_by_hand(server, request, &session, offer).await
    } else {
        // Closing `ipclip receive` stops it right away.
        tokio::select! {
            result = receive_to_cache(server, request, offer) => result,
            () = session.incoming.closed() => Err(stopped()),
        }
    };
    let problem = result.as_ref().err().map(Refusal::to_string);
    // What went to the clipboard is in the history as an item.
    if problem.is_some() || (is_saved && !session.options.clipboard) {
        server
            .node
            .db
            .add_transfer(peer.id, false, &parts, problem.as_deref())
            .map_err(failed)?;
    }
    if !is_saved {
        let arrived = Arrived {
            from: peer.name,
            parts,
            problem,
        };
        let _ = session.incoming.send(Incoming::Handled(arrived)).await;
    }
    result
}

async fn save_by_hand(
    server: &Arc<Server>,
    request: &mut Verified,
    session: &Session,
    offer: Offer,
) -> Result<(), Refusal> {
    let peer = request.peer.clone();
    let (writer, data) = pipe();
    let (done, saved) = oneshot::channel();
    let transfer = Transfer {
        from: peer.name.clone(),
        parts: offer.parts.clone(),
        data,
        done,
    };
    let incoming = Incoming::ToSave(transfer);
    session
        .incoming
        .send(incoming)
        .await
        .map_err(|_| stopped())?;
    request.pass_on(offer.max_length(), writer).await?;
    let paths = saved
        .await
        .map_err(|_| stopped())?
        .map_err(|reason| Refusal::Declined(format!("could not save it: {reason}")))?;
    tracing::info!("received {} from {} by hand", offer.id, peer.name);
    if session.options.clipboard {
        let server = server.clone();
        blocking(move || server.store(&peer, &offer, Keep::Elsewhere(paths))).await?;
    }
    Ok(())
}

async fn pair(State(server): State<Arc<Server>>, Json(request): Json<PairRequest>) -> Response {
    let answer = match request {
        PairRequest::Start { message } => server
            .start_pairing(&message)
            .map(IntoResponse::into_response),
        PairRequest::Finish { session, details } => server
            .finish_pairing(&session, &details)
            .map(IntoResponse::into_response),
    };
    answer.unwrap_or_else(|reason| (StatusCode::FORBIDDEN, reason).into_response())
}

impl Server {
    fn start_pairing(&self, message: &str) -> Result<Json<PairStarted>, String> {
        let message = hex::decode(message).map_err(|error| error.to_string())?;
        let mut active = self.pairing();
        let pairing = active.as_mut().ok_or(NO_CODE)?;
        let (session, message) = pairing.host.start(&message).map_err(explain)?;
        let message = hex::encode(message);
        Ok(Json(PairStarted { session, message }))
    }

    fn finish_pairing(&self, session: &str, details: &str) -> Result<Json<PairFinished>, String> {
        let details = hex::decode(details).map_err(|error| error.to_string())?;
        let mut active = self.pairing();
        let pairing = active.as_mut().ok_or(NO_CODE)?;
        let (keys, details) = match pairing.host.finish(session, &details) {
            Ok(result) => result,
            Err(refused) => {
                if refused == (Refused::WrongCode { tries_left: 0 })
                    && let Some(pairing) = active.take()
                {
                    let reason = "the code was cancelled after 3 wrong tries";
                    let _ = pairing.done.send(Err(reason.into()));
                }
                return Err(explain(refused));
            }
        };
        let finish = || {
            let details: Details = serde_json::from_slice(&details)?;
            let own = serde_json::to_vec(&self.node.details()?)?;
            Ok((self.node.add_peer(&details, None)?, own))
        };
        let (saved, own) = finish().map_err(|error: anyhow::Error| format!("{error:#}"))?;
        tracing::info!("paired with {}", saved.name);
        if let Some(pairing) = active.take() {
            let _ = pairing.done.send(Ok(saved));
        }
        let details = hex::encode(keys.seal_as_host(&own));
        Ok(Json(PairFinished { details }))
    }
}

fn explain(refused: Refused) -> String {
    match refused {
        Refused::Expired => NO_CODE.into(),
        Refused::WrongCode { tries_left: 0 } => {
            format!("the code is wrong, and was cancelled after 3 wrong tries. {NO_CODE}")
        }
        Refused::WrongCode { tries_left } => {
            format!("the code is wrong. Tries left: {tries_left}")
        }
        Refused::UnknownSession => "the pairing was interrupted. Try again".into(),
        Refused::Invalid => "the pairing message is not valid".into(),
    }
}

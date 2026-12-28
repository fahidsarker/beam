//! Answers requests from other devices.

mod files;
mod uploads;

use std::collections::HashMap;
use std::io::Write;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use axum::Router;
use axum::body::{Body, BodyDataStream, Bytes};
use axum::extract::{DefaultBodyLimit, FromRequest, Json, Path, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{post, put};
use futures_util::StreamExt;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::sync::oneshot;
use tokio::time::timeout;

use crate::clipboard::replay::Replay;
use crate::crypto::pairing::{Host, Refused};
use crate::crypto::stream::{Mode, Opener, Sealer, seal, sealed_body};
use crate::crypto::{Channel, Head, Nonce, Purpose, parse_key};
use crate::db::{Peer, Saved};
use crate::delivery::{Delivery, Event};
use crate::health::{Health, LOW_SPACE};
use crate::node::Node;
use crate::protocol::*;
use crate::receiving::{Inbox, Place};
use crate::serving::{self, Serving};
use crate::util::now_ms;
use uploads::SharedUpload;

const MAX_MESSAGE: u64 = 64 * 1024;
/// Has room for the names of many files.
const MAX_FILE_REQUEST: u64 = 1024 * 1024;
/// How long a sender may go quiet in the middle of a body.
const STALLED: Duration = Duration::from_secs(30);
/// How long an accepted offer waits for its content.
const OFFER_LIFETIME: Duration = Duration::from_secs(10 * 60);
const MAX_OFFERS: usize = 1000;

const FOLDER_GONE: &str = "its folder is gone";
const NO_CODE: &str = "there's no active pairing code there. Run `beam pair` on that device to \
                       get a new one";

pub struct Server {
    node: Arc<Node>,
    health: Arc<Health>,
    delivery: Arc<Delivery>,
    replay: Arc<Replay>,
    inbox: Arc<Inbox>,
    serving: Arc<Serving>,
    pairing: Mutex<Option<Pairing>>,
    items: Mutex<Items>,
}

/// The peer that an item comes from, and the item's ID.
type ItemKey = (i64, String);

/// The items on their way here.
#[derive(Default)]
struct Items {
    /// Those that were accepted, but whose content did not start to arrive.
    offers: HashMap<ItemKey, Accepted>,
    uploads: HashMap<ItemKey, SharedUpload>,
}

struct Pairing {
    host: Host,
    done: oneshot::Sender<Result<Saved, String>>,
}

struct Accepted {
    offer: Offer,
    goal: Goal<Place>,
    at: Instant,
}

/// Where the content of an item goes.
enum Goal<T> {
    /// To the clipboard, when it is its turn.
    Clipboard,
    /// To what takes things that are sent by hand.
    ByHand(T),
    Mount(Arc<serving::Upload>),
}

impl Server {
    pub fn new(
        node: Arc<Node>,
        health: Arc<Health>,
        delivery: Arc<Delivery>,
        replay: Arc<Replay>,
        inbox: Arc<Inbox>,
        serving: Arc<Serving>,
    ) -> Self {
        Self {
            node,
            health,
            delivery,
            replay,
            inbox,
            serving,
            pairing: Mutex::default(),
            items: Mutex::default(),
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
            .route(FILES, post(files::handle))
            .route(&format!("{CLIPS}/{{id}}/{{number}}/{{mark}}"), put(content))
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

    fn items(&self) -> MutexGuard<'_, Items> {
        self.items.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Decides about an offer. May block.
    fn consider(&self, peer: &Peer, mut offer: Offer) -> Result<Answer, Refusal> {
        check_id(&offer.id)?;
        offer.clean_names();
        if offer.manual {
            return self.consider_by_hand(peer, offer);
        }
        if !self.node.db.switches().map_err(failed)?.clipboard {
            return Ok(Answer::ClipboardOff);
        }
        if self.node.db.has_seen(&offer.id).map_err(failed)? {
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
        self.accept(peer, offer, Goal::Clipboard)
    }

    fn accept(&self, peer: &Peer, offer: Offer, goal: Goal<Place>) -> Result<Answer, Refusal> {
        let mut items = self.items();
        let Items { offers, uploads } = &mut *items;
        offers.retain(|_, accepted| accepted.at.elapsed() < OFFER_LIFETIME);
        if offers.len() >= MAX_OFFERS {
            return Err(failed(anyhow!("too many items were offered but not sent")));
        }
        let key = (peer.id, offer.id.clone());
        // Left over from an earlier attempt.
        uploads.remove(&key);
        let at = Instant::now();
        offers.insert(key, Accepted { offer, goal, at });
        Ok(Answer::Accept)
    }

    fn consider_by_hand(&self, peer: &Peer, mut offer: Offer) -> Result<Answer, Refusal> {
        match self.choose_place(peer, &offer)? {
            Ok(place) => {
                // It counts as copied when it arrives, whatever the clocks say.
                offer.copied_at = now_ms();
                self.accept(peer, offer, Goal::ByHand(place))
            }
            Err(answer) => Ok(answer),
        }
    }

    /// Finds out what can take something sent by hand, or else what to answer. The user is waiting
    /// for it, so the battery and `beam clip pause` don't matter.
    fn choose_place(&self, peer: &Peer, offer: &Offer) -> Result<Result<Place, Answer>, Refusal> {
        let deny = |reason: &str| {
            Ok(Err(Answer::Deny {
                reason: reason.into(),
            }))
        };
        let approval = self.node.db.approval_of(peer.id).map_err(failed)?;
        let place = match self.inbox.place_for(peer, approval) {
            Ok(place) => place,
            Err(reason) => return deny(reason),
        };
        if !offer.is_usable() {
            return Ok(Err(Answer::Unsupported));
        }
        let size = offer.size();
        if let Some(folder) = place.folder_for(offer) {
            // It isn't created again, because it may be on a disk that is unplugged.
            if !folder.is_dir() {
                return deny(FOLDER_GONE);
            }
            if self.health.is_low_on_space(folder, size).map_err(failed)? {
                return deny(LOW_SPACE);
            }
        } else {
            if let Some(reason) = self.replay.unavailable() {
                return deny(&format!("it has no clipboard right now: {reason}"));
            }
            let limit = self.node.config.max_item_size.0;
            if size > limit {
                return Ok(Err(Answer::TooLarge { limit }));
            }
            if let Some(reason) = self.health.space_problem(size).map_err(failed)? {
                return deny(reason);
            }
        }
        Ok(Ok(place))
    }
}

fn check_id(id: &str) -> Result<(), Refusal> {
    // The ID can become a file name, where macOS doesn't tell "a" from "A".
    let is_valid = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    if (1..=64).contains(&id.len()) && id.bytes().all(is_valid) {
        return Ok(());
    }
    Err(Refusal::Invalid("the item has no usable ID".into()))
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
        node.db.seen(self.peer.id, offset, now).map_err(failed)?;
        if self.mode == Mode::Signed && node.config.encryption {
            return Err(Refusal::EncryptionRequired);
        }
        Ok(())
    }

    /// Whether nobody else can read the request and the reply. That is needed for everything about
    /// mounts, whatever the settings say.
    fn is_private(&self) -> bool {
        [self.mode, self.reply_mode] == [Mode::Encrypted; 2]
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

    /// Keeps reading for a while, so that a sender that is still busy gets to see the reply.
    fn discard(mut self) {
        tokio::spawn(timeout(STALLED, async move {
            while let Some(Ok(_)) = self.body.next().await {}
        }));
    }

    async fn message<T: DeserializeOwned>(&mut self, limit: u64) -> Result<T, Refusal> {
        let body = self.read(limit).await?;
        serde_json::from_slice(&body).map_err(|error| Refusal::Invalid(error.to_string()))
    }

    fn reply_to<T: Serialize>(&self, node: &Node, result: Result<T, Refusal>) -> Response {
        if let Err(refusal) = &result {
            tracing::warn!(
                "refused a request from {}: {}",
                self.peer.name,
                refusal.for_log()
            );
        }
        let key = self.channel.sending_key(Purpose::Reply, &self.nonce);
        Bytes::from(seal(&key, self.reply_mode, &reply(node, result))).into_response()
    }

    /// Replies with content, which blocking code writes while it is sent.
    fn reply_with<T: Serialize>(
        &self,
        node: &Node,
        result: T,
        write: impl FnOnce(&mut dyn Write) -> Result<()> + Send + 'static,
    ) -> Response {
        let mut head = reply(node, Ok(result));
        // JSON has no line breaks inside of texts, so this is the first one.
        head.push(b'\n');
        let key = self.channel.sending_key(Purpose::Reply, &self.nonce);
        let body = sealed_body(Sealer::new(&key, self.reply_mode), move |out| {
            out.write_all(&head)?;
            write(out)
        });
        Body::from_stream(body).into_response()
    }
}

fn reply<T: Serialize>(node: &Node, result: Result<T, Refusal>) -> Vec<u8> {
    let reply = Reply {
        encryption: node.config.encryption,
        time: now_ms(),
        result,
    };
    serde_json::to_vec(&reply).expect("replies can always be written as JSON")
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
        let theirs: Hello = request.message(MAX_MESSAGE).await?;
        node.heard_hello(&request.peer, &theirs).map_err(failed)?;
        server.delivery.tell(request.peer.id, Event::Online);
        tracing::info!("{} is online", request.peer.name);
        node.hello().map_err(failed)
    }
    .await;
    request.reply_to(node, result)
}

async fn clips(State(server): State<Arc<Server>>, request: Request) -> Response {
    let mut request = match Verified::check(&server.node, request) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let result = match request.message(MAX_MESSAGE).await {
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
    Path((id, number, mark)): Path<(String, u64, String)>,
    request: Request,
) -> Response {
    let mut request = match Verified::check(&server.node, request) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let node = server.node.clone();
    let last = mark == LAST;
    // On its own, so that it is finished even if the sender hangs up. Otherwise a piece that is
    // sent again could be used twice.
    let handling = tokio::spawn(async move {
        let result = uploads::receive(&server, &mut request, &id, number, last).await;
        (request, result)
    });
    let (request, result) = match handling.await {
        Ok(handled) => handled,
        Err(error) => {
            failed(error.into());
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let failed = result.is_err();
    let reply = request.reply_to(&node, result);
    if failed {
        request.discard();
    }
    reply
}

async fn pair(State(server): State<Arc<Server>>, request: Request) -> Response {
    // Anyone can send this, so nothing is read unless a code is shown.
    let is_open = server
        .pairing()
        .as_ref()
        .is_some_and(|pairing| pairing.host.usable());
    if !is_open {
        return (StatusCode::FORBIDDEN, NO_CODE).into_response();
    }
    let request = match timeout(STALLED, Json::<PairRequest>::from_request(request, &())).await {
        Ok(Ok(Json(request))) => request,
        Ok(Err(rejection)) => return rejection.into_response(),
        Err(_) => return StatusCode::REQUEST_TIMEOUT.into_response(),
    };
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
            let mounts = self.serving.mounts();
            Ok((self.node.add_peer(&details, None, &mounts)?, own))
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

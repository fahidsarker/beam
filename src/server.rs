//! Answers requests from other devices.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Json, Path, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{post, put};
use futures_util::StreamExt;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::sync::oneshot;
use tokio::time::timeout;

use crate::cache::Added;
use crate::clipboard::Content;
use crate::clipboard::replay::Replay;
use crate::crypto::pairing::{Host, Refused};
use crate::crypto::stream::{Mode, Opener, seal};
use crate::crypto::{Channel, Head, Nonce, Purpose, parse_key};
use crate::db::{Peer, Saved};
use crate::delivery::{Delivery, Event};
use crate::health::Health;
use crate::node::Node;
use crate::protocol::*;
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
    ) -> Self {
        Self {
            node,
            health,
            delivery,
            replay,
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
        if offer.manual {
            return Ok(Answer::Deny {
                reason: "not receiving".into(),
            });
        }
        if self.node.db.has_item(&offer.id).map_err(failed)? {
            return Ok(Answer::AlreadyHave);
        }
        let limit = self.node.config.max_item_size.0;
        if offer.size() > limit {
            return Ok(Answer::TooLarge { limit });
        }
        let usable = |part: &Part| part.format == Format::Text && part.size > 0;
        if !offer.parts.iter().any(usable) {
            return Ok(Answer::Unsupported);
        }
        if let Some(reason) = self.health.decline(offer.size()).map_err(failed)? {
            let reason = reason.into();
            return Ok(Answer::Deny { reason });
        }
        // With a clock that is ahead, it would count as the newest item for too long.
        offer.copied_at = offer.copied_at.min(now_ms());
        let mut offers = self.offers();
        offers.retain(|_, accepted| accepted.at.elapsed() < OFFER_LIFETIME);
        if offers.len() >= MAX_OFFERS {
            return Err(failed(anyhow!("too many items were offered but not sent")));
        }
        let at = Instant::now();
        offers.insert((peer.id, offer.id.clone()), Accepted { offer, at });
        Ok(Answer::Accept)
    }

    /// Keeps a complete item until it is its turn on the clipboard.
    fn store(&self, peer: &Peer, offer: &Offer, data: &[u8]) -> Result<(), Refusal> {
        let content = Content::from_parts(&offer.parts, data)
            .map_err(|error| Refusal::Invalid(error.to_string()))?;
        let added = self
            .node
            .cache
            .add_received(peer.id, offer, content.kind(), data)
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
    body: Body,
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
        let verified = Self {
            peer,
            channel,
            nonce: headers.nonce,
            mode: headers.mode,
            reply_mode: headers.reply_mode,
            body,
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

    /// Reads the body, giving up as soon as it is longer than `limit`.
    async fn read(&mut self, limit: u64) -> Result<Vec<u8>, Refusal> {
        let invalid = |reason: &str| Refusal::Invalid(reason.to_owned());
        let key = self.channel.receiving_key(Purpose::Request, &self.nonce);
        let mut opener = Opener::new(&key, self.mode);
        let mut data = Vec::new();
        let mut body = std::mem::take(&mut self.body).into_data_stream();
        while let Some(received) = timeout(STALLED, body.next())
            .await
            .map_err(|_| Refusal::Interrupted)?
        {
            let received = received.map_err(|_| Refusal::Interrupted)?;
            opener
                .push(&received, &mut data)
                .map_err(|error| invalid(&error.to_string()))?;
            if data.len() as u64 > limit {
                return Err(invalid("there is more data than announced"));
            }
        }
        opener
            .finish()
            .map_err(|error| invalid(&error.to_string()))?;
        Ok(data)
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
    request.reply_to(&server.node, result)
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
    let data = request.read(offer.size()).await?;
    let server = server.clone();
    tokio::task::spawn_blocking(move || server.store(&peer, &offer, &data))
        .await
        .map_err(|error| failed(error.into()))?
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

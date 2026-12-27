//! Requests to peers.

use std::convert::Infallible;
use std::error::Error;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use bytes::Bytes;
use futures_util::stream;
use reqwest::{Body, Method, Response, StatusCode, redirect};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::crypto::pairing::Join;
use crate::crypto::stream::{Mode, Sealer, open};
use crate::crypto::{Channel, Head, Purpose};
use crate::db::{Peer, Saved};
use crate::node::Node;
use crate::protocol::{self as api, *};
use crate::util::{now_ms, random};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);
/// The slowest connection worth waiting for while sending content, in bytes per second.
const SLOWEST: u64 = 250_000;
const MAX_REPLY: usize = 64 * 1024;

/// The requests that deliver items. A fake one lets tests control the clock.
pub trait Link: Send + Sync + 'static {
    /// Tells a peer this device is online, and stores what it says about itself.
    fn hello(&self, peer: &Peer) -> impl Future<Output = Result<(), CallError>> + Send;
    fn offer(
        &self,
        peer: &Peer,
        offer: &Offer,
    ) -> impl Future<Output = Result<Answer, CallError>> + Send;
    /// Sends the content of an item that the peer accepted.
    fn send_content(
        &self,
        peer: &Peer,
        id: &str,
        content: Bytes,
    ) -> impl Future<Output = Result<(), CallError>> + Send;
}

/// Why a peer could not be asked, or did not do what was asked.
#[derive(Debug)]
pub enum CallError {
    /// None of its addresses worked. Says what happened at each one.
    Unreachable(String),
    Refused(Refusal),
    /// Something went wrong on this device.
    Local(anyhow::Error),
}

impl fmt::Display for CallError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Unreachable(tried) => write!(f, "can't reach it ({tried})"),
            Self::Refused(refusal) => write!(f, "it refused: {refusal}"),
            Self::Local(error) => write!(f, "{error:#}"),
        }
    }
}

impl From<anyhow::Error> for CallError {
    fn from(error: anyhow::Error) -> Self {
        Self::Local(error)
    }
}

pub struct Client {
    node: Arc<Node>,
    http: reqwest::Client,
}

struct Call<'a> {
    method: Method,
    path: &'a str,
    body: Bytes,
    timeout: Duration,
}

impl Client {
    pub fn new(node: Arc<Node>) -> Result<Self> {
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            // A kept connection hangs if the peer slept or changed networks in the meantime.
            .pool_max_idle_per_host(0)
            .build()?;
        Ok(Self { node, http })
    }

    async fn post<T: DeserializeOwned>(
        &self,
        peer: &Peer,
        path: &str,
        message: &impl Serialize,
    ) -> Result<T, CallError> {
        let body = serde_json::to_vec(message).map_err(anyhow::Error::from)?;
        let call = Call {
            method: Method::POST,
            path,
            body: body.into(),
            timeout: REPLY_TIMEOUT,
        };
        self.call(peer, call).await
    }

    /// Tries the peer's addresses in order until the peer itself answers at one of them.
    async fn call<T: DeserializeOwned>(&self, peer: &Peer, call: Call<'_>) -> Result<T, CallError> {
        let channel = self.node.device.channel(&peer.key)?;
        // The peer may have turned encryption on since `peer` was read, even a moment ago in its
        // answer to an offer. When in doubt, encrypt.
        let known = self.node.db.peer(peer.id)?;
        let wanted = Mode::wanted_by(known.is_none_or(|peer| peer.encryption));
        let mut tried = Vec::new();
        for address in &peer.addresses {
            let mut mode = wanted;
            loop {
                match self.attempt(&channel, address, &call, mode).await {
                    Ok(reply) => {
                        let now = now_ms();
                        let offset = reply.time.saturating_sub(now);
                        self.node.db.seen(peer.id, reply.encryption, offset, now)?;
                        match reply.result {
                            // The peer turned encryption on since it was last heard from.
                            Err(Refusal::EncryptionRequired) if mode == Mode::Signed => {
                                mode = Mode::Encrypted;
                            }
                            result => return result.map_err(CallError::Refused),
                        }
                    }
                    Err(error) => {
                        tried.push(format!("{address}: {}", describe(&error)));
                        break;
                    }
                }
            }
        }
        if tried.is_empty() {
            tried.push("it has no addresses".into());
        }
        Err(CallError::Unreachable(tried.join("; ")))
    }

    /// Fails unless the reply proves that the peer sent it.
    async fn attempt<T: DeserializeOwned>(
        &self,
        channel: &Channel,
        address: &str,
        call: &Call<'_>,
        mode: Mode,
    ) -> Result<Reply<T>> {
        let nonce = random();
        let reply_mode = self.node.wanted_mode();
        let time = now_ms();
        let signature = channel.sign(&Head {
            method: call.method.as_str(),
            path: call.path,
            time,
            nonce,
            mode,
            reply_mode,
        });
        let frames = Sealer::new(&channel.sending_key(Purpose::Request, &nonce), mode)
            .frames(call.body.clone())
            .map(Ok::<_, Infallible>);
        let response = self
            .http
            .request(
                call.method.clone(),
                format!("http://{address}{}", call.path),
            )
            .timeout(call.timeout)
            .header(DEVICE_HEADER, hex::encode(self.node.device.public))
            .header(TIME_HEADER, time)
            .header(NONCE_HEADER, hex::encode(nonce))
            .header(MODE_HEADER, mode.name())
            .header(REPLY_MODE_HEADER, reply_mode.name())
            .header(SIGNATURE_HEADER, signature)
            .body(Body::wrap_stream(stream::iter(frames)))
            .send()
            .await?;
        let sealed = success(response).await?;
        let key = channel.receiving_key(Purpose::Reply, &nonce);
        let reply = open(&key, reply_mode, &sealed).context("another device is using it")?;
        Ok(serde_json::from_slice(&reply)?)
    }

    /// Pairs with the device at `address`, which is showing `code`.
    pub async fn pair(&self, address: &str, code: &str) -> Result<Saved> {
        let (join, message) = Join::start(code);
        let start = PairRequest::Start {
            message: hex::encode(message),
        };
        let started: PairStarted = self.pair_step(address, &start).await?;
        let keys = join.finish(&hex::decode(started.message)?)?;
        let details = serde_json::to_vec(&self.node.details()?)?;
        let finish = PairRequest::Finish {
            session: started.session,
            details: hex::encode(keys.seal_as_joiner(&details)),
        };
        let finished: PairFinished = self.pair_step(address, &finish).await?;
        let details = keys
            .open_from_host(&hex::decode(finished.details)?)
            .context("the other device did not prove that it knows the code")?;
        let details: Details = serde_json::from_slice(&details)?;
        self.node.add_peer(&details, Some(address))
    }

    async fn pair_step<T: DeserializeOwned>(
        &self,
        address: &str,
        request: &PairRequest,
    ) -> Result<T> {
        let response = self
            .http
            .post(format!("http://{address}{}", api::PAIR))
            .timeout(REPLY_TIMEOUT)
            .json(request)
            .send()
            .await
            .map_err(|error| {
                anyhow!(
                    "can't reach {address} ({}). Check the address, that both devices are on the \
                     same network, and that `ipclip pair` is still open on the other one",
                    describe(&error.into())
                )
            })?;
        serde_json::from_slice(&success(response).await?)
            .with_context(|| format!("{address} did not answer like ipclip does"))
    }
}

impl Link for Client {
    async fn hello(&self, peer: &Peer) -> Result<(), CallError> {
        let hello = self.node.hello_for(peer)?;
        let theirs: Hello = self.post(peer, HELLO, &hello).await?;
        Ok(self.node.heard_hello(peer, &theirs)?)
    }

    async fn offer(&self, peer: &Peer, offer: &Offer) -> Result<Answer, CallError> {
        self.post(peer, CLIPS, offer).await
    }

    async fn send_content(&self, peer: &Peer, id: &str, content: Bytes) -> Result<(), CallError> {
        let seconds = content.len() as u64 / SLOWEST;
        let call = Call {
            method: Method::PUT,
            path: &content_path(id),
            body: content,
            timeout: REPLY_TIMEOUT + Duration::from_secs(seconds),
        };
        self.call(peer, call).await
    }
}

/// The body of a successful response, or the reason it failed. Nothing here is proven to come
/// from the peer yet.
async fn success(mut response: Response) -> Result<Vec<u8>> {
    let status = response.status();
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        body.extend_from_slice(&chunk);
        ensure!(body.len() <= MAX_REPLY, "its reply is too long");
    }
    if status != StatusCode::OK {
        let text: String = String::from_utf8_lossy(&body)
            .chars()
            .filter(|c| !c.is_control())
            .take(300)
            .collect();
        if text.is_empty() {
            bail!("it answered with {status}");
        }
        bail!(text);
    }
    Ok(body)
}

/// `reqwest` hides the useful part of an error in its cause.
fn describe(error: &anyhow::Error) -> String {
    match error.downcast_ref::<reqwest::Error>() {
        Some(error) if error.is_timeout() => "no answer in time".into(),
        Some(error) => {
            let mut cause: &dyn Error = error;
            while let Some(next) = cause.source() {
                cause = next;
            }
            cause.to_string()
        }
        None => format!("{error:#}"),
    }
}

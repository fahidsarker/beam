//! Requests to peers.
//!
//! An address is `host:port` or a URL. What goes to a URL passes through a proxy or tunnel that beam
//! doesn't know, so it is always encrypted.

mod files;

use std::convert::Infallible;
use std::error::Error;
use std::fmt;
use std::io::Write;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use bytes::Bytes;
use futures_util::{TryStreamExt, stream};
use reqwest::header::CONTENT_TYPE;
use reqwest::{Body, ClientBuilder, Method, Response, StatusCode, redirect};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::time::timeout;

use crate::content::archive::Archive;
use crate::crypto::pairing::Join;
use crate::crypto::stream::{Mode, Opener, Sealer, sealed_body};
use crate::crypto::{Channel, Head, Purpose};
use crate::db::{Peer, Saved};
use crate::net::{base_url, is_url};
use crate::node::Node;
use crate::protocol::*;
use crate::util::{now_ms, random};

pub use files::{ENCRYPTION_OFF, Folder};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);
/// The slowest connection worth waiting for while sending content, in bytes per second.
const SLOWEST: u64 = 250_000;
const KEEPALIVE: Duration = Duration::from_secs(20);
/// How long the content of a reply may pause.
const SILENCE: Duration = Duration::from_secs(30);
/// Without its content.
const MAX_REPLY: usize = 64 * 1024;

/// The requests that deliver items. A fake one lets tests control the clock.
pub trait Link: Send + Sync + 'static {
    /// Tells a peer this device is online, and stores what it says about itself.
    fn hello(&self, peer: &Peer) -> impl Future<Output = Result<(), CallError>> + Send;
    /// Also returns the address where the peer answered.
    fn offer(
        &self,
        peer: &Peer,
        offer: &Offer,
    ) -> impl Future<Output = Result<(Answer, String), CallError>> + Send;
    /// Sends the content of an item to the address where the peer accepted it.
    fn send_content(
        &self,
        peer: &Peer,
        address: &str,
        id: &str,
        content: Payload,
    ) -> impl Future<Output = Result<(), CallError>> + Send;
}

/// The content of an item. It can be sent in parts, and more than once.
#[derive(Clone)]
pub enum Payload {
    Data(Bytes),
    /// Read from disk while it is sent.
    Files {
        archive: Arc<Archive>,
        /// How much was sent so far.
        sent: Arc<AtomicU64>,
    },
}

impl From<Bytes> for Payload {
    fn from(data: Bytes) -> Self {
        Self::Data(data)
    }
}

impl From<Archive> for Payload {
    fn from(archive: Archive) -> Self {
        Self::Files {
            archive: Arc::new(archive),
            sent: Arc::default(),
        }
    }
}

impl Payload {
    /// How many bytes it takes on the way.
    pub fn length(&self) -> u64 {
        match self {
            Self::Data(data) => data.len() as u64,
            Self::Files { archive, .. } => archive.length(),
        }
    }

    fn body(&self, range: Range<u64>, sealer: Sealer) -> Body {
        match self {
            Self::Data(data) => {
                let data = data.slice(range.start as usize..range.end as usize);
                let frames = sealer.frames(data).map(Ok::<_, Infallible>);
                Body::wrap_stream(stream::iter(frames))
            }
            Self::Files { archive, sent } => {
                let (archive, sent) = (archive.clone(), sent.clone());
                let write = move |out: &mut dyn Write| archive.write(range, out, &sent);
                // An error ends the request early, so the peer drops what it got.
                let body = sealed_body(sealer, write);
                Body::wrap_stream(body.map_err(|error| Unreadable(format!("{error:#}"))))
            }
        }
    }
}

/// A file could not be read while it was being sent.
#[derive(Debug)]
struct Unreadable(String);

impl fmt::Display for Unreadable {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for Unreadable {}

/// Why a peer could not be asked, or did not do what was asked.
#[derive(Debug)]
pub enum CallError {
    /// None of its addresses worked. Says what happened at each one.
    Unreachable(String),
    Refused(Refusal),
    /// It can't do what was asked with one of its mounts.
    Files(FileProblem),
    /// Something went wrong on this device.
    Local(anyhow::Error),
}

impl fmt::Display for CallError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Unreachable(tried) => write!(f, "can't reach it ({tried})"),
            Self::Refused(refusal) => write!(f, "it refused: {refusal}"),
            Self::Files(problem) => problem.fmt(f),
            Self::Local(error) => write!(f, "{error:#}"),
        }
    }
}

impl CallError {
    /// What to write in the log. The other reasons can contain file names, which don't belong
    /// there.
    pub fn for_log(&self) -> String {
        match self {
            Self::Unreachable(_) => self.to_string(),
            Self::Refused(refusal) => format!("it refused: {}", refusal.for_log()),
            Self::Files(problem) => problem.for_log().into(),
            Self::Local(_) => "its content could not be read".into(),
        }
    }
}

impl Error for CallError {}

impl From<Refusal> for CallError {
    fn from(refusal: Refusal) -> Self {
        match refusal {
            Refusal::Files(problem) => Self::Files(problem),
            refusal => Self::Refused(refusal),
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
    body: &'a Payload,
    /// The part of the body to send.
    range: Range<u64>,
    /// `None` if only a broken connection ends it.
    timeout: Option<Duration>,
    /// How long the start of the reply may take, if its content can take longer.
    patience: Option<Duration>,
    /// Set for everything about mounts, which is encrypted in both directions, whatever the settings
    /// and the address are.
    private: bool,
}

/// What comes after a reply, still on its way.
struct Content {
    response: Response,
    opener: Opener,
    /// Arrived together with the reply.
    first: Vec<u8>,
    /// Whether anything proved that the peer sends this.
    is_proven: bool,
}

impl Content {
    /// The next part, which was checked, or `None` once all of it arrived.
    async fn next(&mut self) -> Result<Option<Vec<u8>>> {
        let mut data = std::mem::take(&mut self.first);
        while data.is_empty() {
            let received = timeout(SILENCE, self.response.chunk()).await;
            let received = received.map_err(|_| anyhow!(NO_ANSWER))??;
            let opened = match &received {
                Some(received) => self.opener.push(received, &mut data),
                None => self.opener.finish(),
            };
            if !self.is_proven {
                opened.context("another device is using it")?;
            } else {
                opened?;
            }
            if received.is_none() {
                return Ok(None);
            }
            self.is_proven |= !data.is_empty();
        }
        Ok(Some(data))
    }

    /// Reads the reply itself, which ends with the first line break or with the body.
    async fn reply<T: DeserializeOwned>(&mut self) -> Result<Reply<T>> {
        let mut head = Vec::new();
        while let Some(data) = self.next().await? {
            let end = data.iter().position(|byte| *byte == b'\n');
            head.extend_from_slice(&data[..end.unwrap_or(data.len())]);
            ensure!(head.len() <= MAX_REPLY, TOO_LONG);
            if let Some(end) = end {
                self.first = data[end + 1..].to_vec();
                break;
            }
        }
        Ok(serde_json::from_slice(&head)?)
    }
}

impl Client {
    pub fn new(node: Arc<Node>) -> Result<Self> {
        Self::build(node, |http| http)
    }

    /// Also trusts the servers with this certificate.
    #[cfg(test)]
    pub fn trusting(node: Arc<Node>, certificate: reqwest::Certificate) -> Result<Self> {
        Self::build(node, |http| http.tls_certs_merge([certificate]))
    }

    fn build(node: Arc<Node>, change: impl FnOnce(ClientBuilder) -> ClientBuilder) -> Result<Self> {
        // Deprecated because it has no post-quantum algorithms. Beam uses ring for everything else
        // too, and encrypts what it sends through a URL once more. Fails if an earlier client did
        // this already.
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let http = change(reqwest::Client::builder())
            // Some proxies block requests that don't say what they come from.
            .user_agent(concat!("beam/", env!("CARGO_PKG_VERSION")))
            .http1_only()
            .no_proxy()
            .redirect(redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            // Notices a peer that went away while nothing is sent.
            .tcp_keepalive(KEEPALIVE)
            // A kept connection hangs if the peer slept or changed networks in the meantime.
            .pool_max_idle_per_host(0)
            .build()?;
        Ok(Self { node, http })
    }

    /// Tries the peer's addresses in order until the peer itself answers at one of them. Also
    /// returns that address.
    async fn post<T: DeserializeOwned>(
        &self,
        peer: &Peer,
        path: &str,
        message: &impl Serialize,
    ) -> Result<(T, String), CallError> {
        let (reply, _, address) = self.ask(peer, path, message, None).await?;
        Ok((reply, address))
    }

    /// Like `post`, but the reply can have content. `patience` is only set for requests about mounts,
    /// and is explained at [`Call`].
    async fn ask<T: DeserializeOwned>(
        &self,
        peer: &Peer,
        path: &str,
        message: &impl Serialize,
        patience: Option<Duration>,
    ) -> Result<(T, Content, String), CallError> {
        let body = serde_json::to_vec(message).map_err(anyhow::Error::from)?;
        let body = Payload::from(Bytes::from(body));
        let mut unreachable = Vec::new();
        for address in &peer.addresses {
            let call = Call {
                method: Method::POST,
                path,
                range: 0..body.length(),
                body: &body,
                // Long content takes its time, but it may not pause.
                timeout: patience.is_none().then_some(REPLY_TIMEOUT),
                patience,
                private: patience.is_some(),
            };
            match self.call(peer, address, call).await {
                Err(CallError::Unreachable(tried)) => unreachable.push(tried),
                reply => {
                    let (reply, content) = reply?;
                    return Ok((reply, content, address.clone()));
                }
            }
        }
        Err(CallError::Unreachable(if unreachable.is_empty() {
            "it has no addresses".into()
        } else {
            unreachable.join("; ")
        }))
    }

    /// Fails unless the peer itself answers at this address.
    async fn call<T: DeserializeOwned>(
        &self,
        peer: &Peer,
        address: &str,
        call: Call<'_>,
    ) -> Result<(T, Content), CallError> {
        let channel = self.node.device.channel(&peer.key)?;
        // The peer may have turned encryption on since `peer` was read, even a moment ago in its
        // answer to an offer. When in doubt, encrypt.
        let known = self.node.db.peer(peer.id)?;
        let encrypt = call.private || is_url(address) || known.is_none_or(|peer| peer.encryption);
        let mut mode = Mode::wanted_by(encrypt);
        loop {
            match self.attempt(&channel, address, &call, mode).await {
                Ok((reply, content)) => {
                    let now = now_ms();
                    let offset = reply.time.saturating_sub(now);
                    self.node.db.seen(peer.id, offset, now)?;
                    self.node.db.set_encryption(peer.id, reply.encryption)?;
                    match reply.result {
                        // The peer turned encryption on since it was last heard from.
                        Err(Refusal::EncryptionRequired) if mode == Mode::Signed => {
                            mode = Mode::Encrypted;
                        }
                        result => {
                            let reply = result?;
                            return Ok((reply, content));
                        }
                    }
                }
                Err(error) => {
                    if let Some(Unreadable(reason)) = cause(&error) {
                        return Err(CallError::Local(anyhow!(reason.clone())));
                    }
                    let problem = format!("{address}: {}", describe(&error));
                    return Err(CallError::Unreachable(problem));
                }
            }
        }
    }

    /// Fails unless the reply proves that the peer sent it.
    async fn attempt<T: DeserializeOwned>(
        &self,
        channel: &Channel,
        address: &str,
        call: &Call<'_>,
        mode: Mode,
    ) -> Result<(Reply<T>, Content)> {
        let nonce = random();
        let reply_mode = if call.private || is_url(address) {
            Mode::Encrypted
        } else {
            self.node.wanted_mode()
        };
        let time = now_ms();
        let signature = channel.sign(&Head {
            method: call.method.as_str(),
            path: call.path,
            time,
            nonce,
            mode,
            reply_mode,
        });
        let sealer = Sealer::new(&channel.sending_key(Purpose::Request, &nonce), mode);
        let mut request = self
            .http
            .request(
                call.method.clone(),
                format!("{}{}", base_url(address), call.path),
            )
            .header(DEVICE_HEADER, hex::encode(self.node.device.public))
            .header(TIME_HEADER, time)
            .header(NONCE_HEADER, hex::encode(nonce))
            .header(MODE_HEADER, mode.name())
            .header(REPLY_MODE_HEADER, reply_mode.name())
            .header(SIGNATURE_HEADER, signature)
            .body(call.body.body(call.range.clone(), sealer));
        if let Some(timeout) = call.timeout {
            request = request.timeout(timeout);
        }
        let key = channel.receiving_key(Purpose::Reply, &nonce);
        let reply = async {
            let mut content = Content {
                response: accepted(request.send().await?).await?,
                opener: Opener::new(&key, reply_mode),
                first: Vec::new(),
                is_proven: false,
            };
            Ok((content.reply().await?, content))
        };
        match call.patience {
            Some(patience) => timeout(patience, reply)
                .await
                .map_err(|_| anyhow!(NO_ANSWER))?,
            None => reply.await,
        }
    }

    /// Sends content in pieces, one after another. `slowest` is the slowest connection worth waiting
    /// for, in bytes per second. Without it, only a broken connection ends the transfer. `private` is
    /// explained at [`Call`].
    async fn send_pieces(
        &self,
        peer: &Peer,
        address: &str,
        id: &str,
        content: &Payload,
        slowest: Option<u64>,
        private: bool,
    ) -> Result<(), CallError> {
        let length = content.length();
        let count = length.div_ceil(PIECE).max(1);
        for number in 0..count {
            let path = piece_path(id, number, number + 1 == count);
            let range = number * PIECE..length.min((number + 1) * PIECE);
            let send = || {
                let size = range.end - range.start;
                let call = Call {
                    method: Method::PUT,
                    path: &path,
                    body: content,
                    range: range.clone(),
                    timeout: slowest
                        .map(|slowest| REPLY_TIMEOUT + Duration::from_secs(size / slowest)),
                    patience: None,
                    private,
                };
                self.call::<()>(peer, address, call)
            };
            match send().await {
                // Maybe only the reply was lost. Then the peer knows that it has this piece.
                Err(CallError::Unreachable(problem)) => match send().await {
                    Err(
                        error @ (CallError::Files(_)
                        | CallError::Refused(Refusal::Declined(_) | Refusal::Invalid(_))),
                    ) => return Err(error),
                    again => again.map_err(|_| CallError::Unreachable(problem))?,
                },
                result => result?,
            };
        }
        Ok(())
    }

    /// Offers something by hand, and sends it if the peer accepts. `accepted` is called in
    /// between. A transfer that breaks off is not started again.
    pub async fn send_by_hand(
        &self,
        peer: &Peer,
        offer: &Offer,
        content: Payload,
        accepted: impl FnOnce(),
    ) -> Result<Answer, CallError> {
        let (answer, address) = self.offer(peer, offer).await?;
        if answer == Answer::Accept {
            accepted();
            self.send_pieces(peer, &address, &offer.id, &content, None, false)
                .await?;
        }
        Ok(answer)
    }

    /// Finds out whether beam answers at a URL, on any device.
    pub async fn probe(&self, url: &str) -> Result<()> {
        let request = self.http.post(format!("{}{HELLO}", base_url(url)));
        let answer = async { success(request.timeout(REPLY_TIMEOUT).send().await?).await };
        match answer.await {
            // Beam's answer to a request that isn't signed.
            Err(error) if error.to_string() == NOT_PAIRED => Ok(()),
            Err(error) => bail!(describe(&error)),
            Ok(_) => bail!(NOT_BEAM),
        }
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
        let mounts = &self.node.config.mounts;
        self.node.add_peer(&details, Some(address), mounts)
    }

    /// Adds addresses that lead to a paired device too. It proves with its key that it is the one
    /// that answers there, so no code is needed. If it doesn't at one of them, none is added.
    pub async fn add_mirrors(&self, peer: &Peer, addresses: &[String]) -> Result<()> {
        let hello = self.node.hello()?;
        for address in addresses {
            let mirror = Peer {
                addresses: vec![address.clone()],
                ..peer.clone()
            };
            // What it says about itself isn't stored, so that a failure changes nothing.
            let answer: Result<(Hello, _), _> = self.post(&mirror, HELLO, &hello).await;
            answer.map_err(|error| {
                anyhow!(
                    "nothing was added, because {} has to answer at each address: {error}",
                    peer.name
                )
            })?;
        }
        self.node.db.add_addresses(&peer.name, addresses)
    }

    async fn pair_step<T: DeserializeOwned>(
        &self,
        address: &str,
        request: &PairRequest,
    ) -> Result<T> {
        let response = self
            .http
            .post(format!("{}{PAIR}", base_url(address)))
            .timeout(REPLY_TIMEOUT)
            .json(request)
            .send()
            .await
            .map_err(|error| {
                anyhow!(
                    "can't reach {address} ({}). Check the address, that both devices are on the \
                     same network or that it is a URL that works from here, and that `beam pair` \
                     is still open on the other one",
                    describe(&error.into())
                )
            })?;
        serde_json::from_slice(&success(response).await?)
            .with_context(|| format!("{address} did not answer like beam does"))
    }
}

impl Link for Client {
    async fn hello(&self, peer: &Peer) -> Result<(), CallError> {
        let hello = self.node.hello()?;
        let (theirs, _): (Hello, _) = self.post(peer, HELLO, &hello).await?;
        Ok(self.node.heard_hello(peer, &theirs)?)
    }

    async fn offer(&self, peer: &Peer, offer: &Offer) -> Result<(Answer, String), CallError> {
        self.post(peer, CLIPS, offer).await
    }

    async fn send_content(
        &self,
        peer: &Peer,
        address: &str,
        id: &str,
        content: Payload,
    ) -> Result<(), CallError> {
        self.send_pieces(peer, address, id, &content, Some(SLOWEST), false)
            .await
    }
}

/// The deepest error that explains what went wrong, if it is of this type.
fn cause<T: Error + 'static>(error: &anyhow::Error) -> Option<&T> {
    error.chain().find_map(|cause| cause.downcast_ref())
}

/// The body of a successful response, or the reason it failed.
async fn success(response: Response) -> Result<Vec<u8>> {
    read(&mut accepted(response).await?).await
}

async fn read(response: &mut Response) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        body.extend_from_slice(&chunk);
        ensure!(body.len() <= MAX_REPLY, TOO_LONG);
    }
    Ok(body)
}

/// Fails unless the response is a successful one. Nothing here is proven to come from the peer yet.
async fn accepted(mut response: Response) -> Result<Response> {
    let status = response.status();
    if let Some(problem) = proxy_problem(status) {
        bail!(problem);
    }
    let kind = response.headers().get(CONTENT_TYPE);
    if kind.is_some_and(|kind| kind.as_bytes().starts_with(b"text/html")) {
        ensure!(
            !status.is_server_error(),
            "the tunnel or proxy in between answered with error {}. Look up what it means there",
            status.as_u16()
        );
        bail!(NOT_BEAM);
    }
    if status != StatusCode::OK {
        ensure!(
            status != StatusCode::NOT_FOUND || response.url().path() != FILES,
            TOO_OLD
        );
        let text: String = String::from_utf8_lossy(&read(&mut response).await?)
            .chars()
            .filter(|c| !c.is_control())
            .take(300)
            .collect();
        if text.is_empty() {
            bail!("it answered with {status}");
        }
        bail!(text);
    }
    Ok(response)
}

const TOO_LONG: &str = "its reply is too long";
const NO_ANSWER: &str = "no answer in time";
/// What it means if a device knows nothing about mounts.
pub const TOO_OLD: &str = "the beam there is too old for this. Update it on that device";

const NOT_BEAM: &str = "a web page answered instead of beam, like a login page or a check for bots. \
                        Let requests to this address through without one";

/// What the answers of proxies and tunnels mean. Beam itself doesn't use these.
fn proxy_problem(status: StatusCode) -> Option<&'static str> {
    match status.as_u16() {
        300..400 => Some("it redirects to another address. Use the https:// URL"),
        413 => Some(
            "the proxy in between doesn't let it through, because it is too large. Raise its limit \
             for uploads to at least 33MB",
        ),
        502..=504 | 530 => Some(
            "the tunnel or proxy is there, but it can't reach beam behind it. Check that beam is \
             running there, and that the tunnel points to its port",
        ),
        _ => None,
    }
}

/// `reqwest` hides the useful part of an error in its cause.
fn describe(error: &anyhow::Error) -> String {
    match error.downcast_ref::<reqwest::Error>() {
        Some(error) if error.is_timeout() => NO_ANSWER.into(),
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

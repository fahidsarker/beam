//! Requests a well-behaved client would never send.

use bytes::Bytes;
use reqwest::{Client, Method, StatusCode};

use super::TestDevice;
use crate::client::{CallError, Link};
use crate::crypto::stream::{Mode, open, seal};
use crate::crypto::{Head, Nonce, Purpose};
use crate::protocol::*;
use crate::util::{now_ms, random};

/// For requests without TLS. Doesn't read the certificates, which takes a while on Linux.
pub fn plain_http() -> Client {
    Client::builder().tls_certs_only([]).build().unwrap()
}

/// A request that can be changed after it was signed.
pub struct Forged {
    method: Method,
    time: i64,
    nonce: Nonce,
    signed_path: String,
    pub path: String,
    pub mode: Mode,
    pub reply_mode: Mode,
    body: Vec<u8>,
}

impl Forged {
    pub fn new(path: &str) -> Self {
        Self {
            method: Method::POST,
            time: now_ms(),
            nonce: random(),
            signed_path: path.into(),
            path: path.into(),
            mode: Mode::Encrypted,
            reply_mode: Mode::Encrypted,
            body: Vec::new(),
        }
    }

    /// A piece of the content of an item.
    pub fn piece(id: &str, number: u64, last: bool) -> Self {
        Self {
            method: Method::PUT,
            ..Self::new(&piece_path(id, number, last))
        }
    }

    pub fn sealed(mut self, from: &TestDevice, to: &TestDevice, body: &[u8]) -> Self {
        let channel = from
            .node()
            .device
            .channel(&to.node().device.public)
            .unwrap();
        let key = channel.sending_key(Purpose::Request, &self.nonce);
        self.body = seal(&key, self.mode, body);
        self
    }

    /// Returns the refusal in the signed reply, or the status of an unsigned one.
    async fn send(&self, from: &TestDevice, to: &TestDevice) -> Result<Refusal, StatusCode> {
        let result = self.ask(from, to).await?;
        Ok(result.err().unwrap_or(Refusal::Failed))
    }

    /// Returns the result in the signed reply, or the status of an unsigned one.
    pub async fn ask(
        &self,
        from: &TestDevice,
        to: &TestDevice,
    ) -> Result<Result<serde_json::Value, Refusal>, StatusCode> {
        let channel = from
            .node()
            .device
            .channel(&to.node().device.public)
            .unwrap();
        let signature = channel.sign(&Head {
            method: self.method.as_str(),
            path: &self.signed_path,
            time: self.time,
            nonce: self.nonce,
            mode: self.mode,
            reply_mode: self.reply_mode,
        });
        let response = plain_http()
            .request(
                self.method.clone(),
                format!("http://{}{}", to.address(), self.path),
            )
            .header(DEVICE_HEADER, hex::encode(from.node().device.public))
            .header(TIME_HEADER, self.time)
            .header(NONCE_HEADER, hex::encode(self.nonce))
            .header(MODE_HEADER, self.mode.name())
            .header(REPLY_MODE_HEADER, self.reply_mode.name())
            .header(SIGNATURE_HEADER, signature)
            .body(self.body.clone())
            .send()
            .await
            .unwrap();
        if response.status() != StatusCode::OK {
            return Err(response.status());
        }
        let key = channel.receiving_key(Purpose::Reply, &self.nonce);
        let reply = open(&key, self.reply_mode, &response.bytes().await.unwrap()).unwrap();
        let reply: Reply<serde_json::Value> = serde_json::from_slice(&reply).unwrap();
        Ok(reply.result)
    }
}

fn hello() -> Vec<u8> {
    serde_json::to_vec(&Hello {
        addresses: vec!["10.9.9.9".into(), "not an address!".into()],
        max_item_size: 123,
        encryption: true,
        clipboard: true,
    })
    .unwrap()
}

fn offer(id: &str, size: u64) -> Offer {
    Offer {
        id: id.into(),
        copied_at: now_ms(),
        parts: vec![Part::data(Format::Text, size)],
        manual: false,
    }
}

async fn pair() -> (TestDevice, TestDevice) {
    let a = TestDevice::start("a", &[]).await;
    let b = TestDevice::start("b", &[]).await;
    a.pair_with(&b).await;
    (a, b)
}

#[tokio::test]
async fn a_replayed_request_is_rejected_even_after_a_restart() {
    let (a, mut b) = pair().await;
    let request = Forged::new(HELLO).sealed(&a, &b, &hello());
    request.send(&a, &b).await.unwrap();
    // It was accepted: valid addresses were stored, others ignored.
    assert_eq!(b.peer("a").max_item_size, 123);
    assert_eq!(b.peer("a").addresses, ["10.9.9.9:7568"]);
    assert_eq!(request.send(&a, &b).await, Ok(Refusal::Replayed));
    b.restart(&[]).await;
    assert_eq!(request.send(&a, &b).await, Ok(Refusal::Replayed));
}

#[tokio::test]
async fn requests_far_from_our_clock_are_rejected() {
    let (a, b) = pair().await;
    for minutes in [-11, 11] {
        let mut request = Forged::new(HELLO).sealed(&a, &b, &hello());
        request.time += minutes * 60_000;
        assert_eq!(request.send(&a, &b).await, Ok(Refusal::ClocksDiffer));
    }
    assert_ne!(b.peer("a").max_item_size, 123);
    let mut request = Forged::new(HELLO).sealed(&a, &b, &hello());
    request.time += 9 * 60_000;
    request.send(&a, &b).await.unwrap();
    assert_eq!(b.peer("a").max_item_size, 123);
    assert!(b.peer("a").clock_offset_ms > 8 * 60_000);
}

#[tokio::test]
async fn unsigned_changed_and_unknown_requests_are_rejected() {
    let (a, b) = pair().await;
    let denied = Err(StatusCode::UNAUTHORIZED);
    let stranger = TestDevice::start("stranger", &[]).await;
    let request = Forged::new(HELLO).sealed(&stranger, &b, &hello());
    assert_eq!(request.send(&stranger, &b).await, denied);

    let mut request = Forged::new(HELLO).sealed(&a, &b, &hello());
    request.path = CLIPS.into();
    assert_eq!(request.send(&a, &b).await, denied);

    let response = plain_http()
        .post(format!("http://{}{HELLO}", b.address()))
        .body(hello())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    // Signed correctly, but with another body.
    let mut request = Forged::new(HELLO).sealed(&a, &b, &hello());
    *request.body.last_mut().unwrap() ^= 1;
    let refusal = request.send(&a, &b).await.unwrap();
    assert!(matches!(refusal, Refusal::Invalid(_)), "{refusal:?}");
    assert_ne!(b.peer("a").max_item_size, 123);
}

#[tokio::test]
async fn content_must_be_offered_and_match_the_offer() {
    let (a, b) = pair().await;
    let (client, peer) = (a.client(), a.peer("b"));
    let refused = |result: Result<(), CallError>| match result {
        Err(CallError::Refused(refusal)) => refusal,
        other => panic!("{other:?}"),
    };
    let address = b.address();
    let send = |id: &'static str, text: &'static str| {
        client.send_content(&peer, &address, id, Bytes::from(text).into())
    };

    assert_eq!(refused(send("new", "hi").await), Refusal::NotOffered);
    for wrong in ["h", "hi!"] {
        client.offer(&peer, &offer("x", 2)).await.unwrap();
        assert!(matches!(
            refused(send("x", wrong).await),
            Refusal::Invalid(_)
        ));
    }
    assert!(b.clipboard.written().is_empty());

    client.offer(&peer, &offer("x", 2)).await.unwrap();
    // Sending again is harmless, whether or not the first reply got through.
    send("x", "hi").await.unwrap();
    send("x", "hi").await.unwrap();
    assert_eq!(b.clipboard.written(), ["hi"]);
    let answer = client.offer(&peer, &offer("x", 2)).await.unwrap();
    assert_eq!(answer, (Answer::AlreadyHave, address.clone()));
}

#[tokio::test]
async fn offers_get_a_clear_answer() {
    let (a, b) = pair().await;
    let (client, peer) = (a.client(), a.peer("b"));
    let limit = b.node().config.max_item_size.0;
    let unknown = Part::data(Format::Unknown, 5);
    let manual = Offer {
        manual: true,
        ..offer("m", 1)
    };
    let new_format = Offer {
        parts: vec![unknown],
        ..offer("n", 1)
    };
    let overflowing = Offer {
        parts: vec![
            offer("o", u64::MAX).parts[0].clone(),
            offer("o", 5).parts[0].clone(),
        ],
        ..offer("o", 1)
    };
    let denied = Answer::Deny {
        reason: "not receiving".into(),
    };
    for (offer, expected) in [
        (offer("a", limit), Answer::Accept),
        (offer("b", limit + 1), Answer::TooLarge { limit }),
        (overflowing, Answer::TooLarge { limit }),
        (offer("c", 0), Answer::Unsupported),
        (new_format, Answer::Unsupported),
        (manual, denied),
    ] {
        assert_eq!(client.offer(&peer, &offer).await.unwrap().0, expected);
    }
    assert!(client.offer(&peer, &offer("../x", 1)).await.is_err());
}

//! Devices that are reached through a tunnel or proxy.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Redirect, Response};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};

use super::TestDevice;
use super::proxy::{contains, forward, record_traffic};
use crate::client::{Client, Link};
use crate::clipboard::Content;

type Traffic = Arc<Mutex<Vec<u8>>>;

async fn pair(settings: &[(&str, &str)]) -> (TestDevice, TestDevice) {
    let a = TestDevice::start("a", settings).await;
    let b = TestDevice::start("b", settings).await;
    a.pair_with(&b).await;
    (a, b)
}

/// Checks that nothing in the traffic can be read, even though it was recorded.
fn is_private(traffic: &Traffic, text: &str) -> bool {
    let traffic = traffic.lock().unwrap();
    assert!(contains(&traffic, "HTTP/1.1"));
    // Part of every reply.
    !contains(&traffic, text) && !contains(&traffic, "encryption")
}

#[tokio::test]
async fn a_url_is_used_after_a_dead_address_and_is_always_encrypted() {
    // Both would accept data that isn't encrypted.
    let (a, b) = pair(&[("encryption", "off")]).await;
    let (address, traffic) = record_traffic(b.address()).await;
    a.set_addresses("b", &["127.0.0.1:1", &format!("http://{address}")]);
    a.clipboard.copy("through a tunnel");
    b.receives("through a tunnel").await;
    let _receiving = b.receive(super::transfers::to_clipboard()).await;
    a.send("b", Content::text("by hand too")).await.unwrap();
    b.receives("by hand too").await;
    assert!(is_private(&traffic, "through a tunnel"));
    assert!(is_private(&traffic, "by hand too"));
    // Some proxies block requests without this.
    let agent = concat!("user-agent: beam/", env!("CARGO_PKG_VERSION"));
    assert!(contains(&traffic.lock().unwrap(), agent));

    // The same without a URL can be read, so the check above means something.
    let (address, traffic) = record_traffic(b.address()).await;
    a.set_addresses("b", &[&address]);
    a.clipboard.copy("on the local network");
    b.receives("on the local network").await;
    assert!(!is_private(&traffic, "on the local network"));
}

#[tokio::test]
async fn public_urls_are_announced_after_the_other_addresses() {
    let a = TestDevice::start("a", &[]).await;
    let urls = "https://beam.example.com/ http://10.0.0.1:80";
    let mut b = TestDevice::start("b", &[("public_urls", urls)]).await;
    a.pair_with(&b).await;
    let old = b.address();
    let urls = ["https://beam.example.com", "http://10.0.0.1"];
    assert_eq!(a.peer("b").addresses, [&[&old[..]], &urls[..]].concat());
    // Still last when there is a new local address. The one that was typed stays.
    b.restart(&[]).await;
    super::eventually("learning the new address", || {
        a.peer("b").addresses.contains(&b.address())
    })
    .await;
    let new = b.address();
    let expected = [&[&old[..], &new], &urls[..]].concat();
    assert_eq!(a.peer("b").addresses, expected);
}

/// A proxy that adds HTTPS, with its own certificate for `localhost`.
async fn add_https(target: String) -> (String, reqwest::Certificate, Traffic) {
    let made = rcgen::generate_simple_self_signed(["localhost".into()]).unwrap();
    let key = PrivatePkcs8KeyDer::from(made.signing_key.serialize_der());
    let certificate = made.cert.der().clone();
    let trusted = reqwest::Certificate::from_der(&certificate).unwrap();
    #[allow(deprecated)]
    let provider = tokio_rustls::rustls::crypto::ring::default_provider();
    let config = ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![certificate], PrivateKeyDer::Pkcs8(key))
        .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let traffic = Traffic::default();
    let recorded = traffic.clone();
    tokio::spawn(async move {
        while let Ok((from, _)) = listener.accept().await {
            // Fails if the other side doesn't like the certificate.
            let Ok(from) = acceptor.accept(from).await else {
                continue;
            };
            let to = TcpStream::connect(&target).await.unwrap();
            tokio::spawn(forward(from, to, recorded.clone()));
        }
    });
    (format!("https://localhost:{port}"), trusted, traffic)
}

#[tokio::test]
async fn https_works_from_pairing_to_sending() {
    let a = TestDevice::start("a", &[]).await;
    let b = TestDevice::start("b", &[]).await;
    let (url, certificate, traffic) = add_https(b.address()).await;
    let client = Client::trusting(a.node().clone(), certificate).unwrap();
    client.probe(&url).await.unwrap();
    let (_connection, code) = b.show_code().await;
    client.pair(&url, &code).await.unwrap();
    assert_eq!(a.peer("b").addresses, [b.address(), url.clone()]);

    a.set_addresses("b", &[&url]);
    traffic.lock().unwrap().clear();
    client.hello(&a.peer("b")).await.unwrap();
    // Even whoever runs the proxy can't read it.
    assert!(is_private(&traffic, "max_item_size"));

    // This client only trusts real certificates.
    let error = a.client().hello(&a.peer("b")).await.unwrap_err();
    let error = error.to_string();
    assert!(error.contains("certificate"), "{error}");
}

async fn answers(answer: impl IntoResponse + Clone + Send + Sync + 'static) -> String {
    let answer = move || std::future::ready(answer.clone().into_response());
    let router = Router::new().fallback(answer);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await });
    format!("http://{address}")
}

#[tokio::test]
async fn answers_of_proxies_are_explained() {
    let (a, b) = pair(&[]).await;
    let status = |code| StatusCode::from_u16(code).unwrap();
    let redirect = |_: ()| -> Response { Redirect::permanent("https://x").into_response() };
    let mut cases = vec![
        (answers(status(502)).await, "can't reach beam behind it"),
        (answers(status(530)).await, "can't reach beam behind it"),
        (
            answers((status(524), Html("<h1>Timeout</h1>"))).await,
            "answered with error 524",
        ),
        (answers(status(413)).await, "33MB"),
        (
            answers(Html("<h1>Log in</h1>")).await,
            "a web page answered",
        ),
        (answers("hi").await, "another device"),
    ];
    let location = redirect(()).headers()["location"].clone();
    let redirect = (status(308), [("location", location)]);
    cases.push((answers(redirect).await, "Use the https:// URL"));
    for (url, expected) in cases {
        a.set_addresses("b", &[&url]);
        let error = a.client().hello(&a.peer("b")).await.unwrap_err();
        let error = error.to_string();
        assert!(error.contains(&url) && error.contains(expected), "{error}");
        assert!(a.client().probe(&url).await.is_err(), "{url}");
        // Nothing is wrong with the peer, so the next address still works.
        a.set_addresses("b", &[&url, &b.address()]);
        a.client().hello(&a.peer("b")).await.unwrap();
    }
}

#[tokio::test]
async fn bodies_from_strangers_are_not_read() {
    let b = TestDevice::start("b", &[]).await;
    for (path, expected) in [
        ("/v1/pair", "403"),
        ("/v1/hello", "401"),
        ("/v1/clips", "401"),
    ] {
        let mut stream = TcpStream::connect(b.address()).await.unwrap();
        // Announces a body that never comes.
        let head = format!(
            "POST {path} HTTP/1.1\r\nhost: b\r\ncontent-type: application/json\r\n\
             content-length: 1000\r\n\r\n"
        );
        stream.write_all(head.as_bytes()).await.unwrap();
        let mut answer = [0; 12];
        let reading = stream.read_exact(&mut answer);
        let read = tokio::time::timeout(Duration::from_secs(5), reading).await;
        read.expect("an answer").unwrap();
        assert_eq!(answer, format!("HTTP/1.1 {expected}").as_bytes(), "{path}");
    }
}

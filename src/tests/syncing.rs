use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::sleep;

use super::{QUIET, TestDevice, eventually};
use crate::client::Link;

/// Nothing listens here: port 1 is reserved.
const DEAD: &str = "127.0.0.1:1";

#[tokio::test]
async fn text_arrives_once_and_does_not_bounce_back() {
    let a = TestDevice::start("a", &[]).await;
    let b = TestDevice::start("b", &[]).await;
    let c = TestDevice::start("c", &[]).await;
    a.pair_with(&b).await;
    b.pair_with(&c).await;

    a.clipboard.copy("one");
    b.receives("one").await;
    a.clipboard.copy("two, with ünïcödé 🎉");
    b.receives("two, with ünïcödé 🎉").await;
    b.clipboard.copy("three");
    a.receives("three").await;
    c.receives("three").await;

    sleep(QUIET).await;
    assert_eq!(b.clipboard.written(), ["one", "two, with ünïcödé 🎉"]);
    assert_eq!(a.clipboard.written(), ["three"]);
    // Nothing is passed on: c only knows b, and only got what was copied there.
    assert_eq!(c.clipboard.written(), ["three"]);
}

#[tokio::test]
async fn private_items_stay_on_the_device() {
    let a = TestDevice::start("a", &[]).await;
    let b = TestDevice::start("b", &[]).await;
    a.pair_with(&b).await;
    a.clipboard.copy_concealed("hunter2");
    sleep(QUIET).await;
    a.clipboard.copy("public");
    b.receives("public").await;
    assert_eq!(b.clipboard.written(), ["public"]);
}

#[tokio::test]
async fn a_dead_address_falls_through_to_the_next() {
    let a = TestDevice::start("a", &[]).await;
    let b = TestDevice::start("b", &[]).await;
    a.pair_with(&b).await;
    a.set_addresses("b", &[DEAD, &b.address()]);
    a.clipboard.copy("hello");
    b.receives("hello").await;
}

#[tokio::test]
async fn another_device_at_a_known_address_is_rejected() {
    let a = TestDevice::start("a", &[]).await;
    let b = TestDevice::start("b", &[]).await;
    let stranger = TestDevice::start("stranger", &[]).await;
    let friend = TestDevice::start("friend", &[]).await;
    a.pair_with(&b).await;
    a.pair_with(&friend).await;
    for other in [&stranger, &friend] {
        a.set_addresses("b", &[&other.address()]);
        let error = a
            .client()
            .hello(&a.peer("b"))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("isn't paired"), "{error}");
        a.set_addresses("b", &[&other.address(), &b.address()]);
        a.client().hello(&a.peer("b")).await.unwrap();
    }
    a.clipboard.copy("for b and friend");
    b.receives("for b and friend").await;
    friend.receives("for b and friend").await;
    sleep(QUIET).await;
    assert!(stranger.clipboard.written().is_empty());
    assert_eq!(friend.clipboard.written().len(), 1);
}

#[tokio::test]
async fn a_renamed_peer_still_syncs_and_a_removed_one_does_not() {
    let a = TestDevice::start("a", &[]).await;
    let b = TestDevice::start("b", &[]).await;
    a.pair_with(&b).await;
    a.node().db.rename_peer("b", "laptop").unwrap();
    a.clipboard.copy("one");
    b.receives("one").await;
    b.clipboard.copy("two");
    a.receives("two").await;

    a.node().db.remove_peer("laptop").unwrap();
    a.clipboard.copy("three");
    b.clipboard.copy("four");
    sleep(QUIET).await;
    assert_eq!(b.clipboard.written(), ["one"]);
    assert_eq!(a.clipboard.written(), ["two"]);
}

#[tokio::test]
async fn the_receiver_decides_about_encryption() {
    for (sender, receiver) in [("on", "on"), ("on", "off"), ("off", "on"), ("off", "off")] {
        let a = TestDevice::start("a", &[("encryption", sender)]).await;
        let b = TestDevice::start("b", &[("encryption", receiver)]).await;
        a.pair_with(&b).await;
        let (address, traffic) = record_traffic(b.address()).await;
        a.set_addresses("b", &[&address]);
        let text = "easy to find in the traffic";
        a.clipboard.copy(text);
        b.receives(text).await;
        let readable = contains(&traffic.lock().unwrap(), text);
        assert_eq!(readable, receiver == "off", "from {sender} to {receiver}");
    }
}

#[tokio::test]
async fn a_peer_that_turned_encryption_on_gets_encrypted_data() {
    let a = TestDevice::start("a", &[]).await;
    let b = TestDevice::start("b", &[]).await;
    a.pair_with(&b).await;
    // What a would remember if b had encryption off until now.
    a.node().db.seen(a.peer("b").id, false, 0, 0).unwrap();
    let (address, traffic) = record_traffic(b.address()).await;
    a.set_addresses("b", &[&address]);
    a.clipboard.copy("still private");
    b.receives("still private").await;
    assert!(!contains(&traffic.lock().unwrap(), "still private"));
    assert!(a.peer("b").encryption);
}

#[tokio::test]
async fn size_limits_apply_to_each_peer() {
    let a = TestDevice::start("a", &[("max_item_size", "2MB")]).await;
    let small = TestDevice::start("small", &[("max_item_size", "10B")]).await;
    let large = TestDevice::start("large", &[]).await;
    a.pair_with(&small).await;
    a.pair_with(&large).await;
    // Over a's own limit, so nobody gets it.
    a.clipboard.copy(&"x".repeat(2_000_001));
    sleep(QUIET).await;
    // Several chunks long.
    let long = "0123456789".repeat(150_000);
    a.clipboard.copy(&long);
    large.receives(&long).await;
    a.clipboard.copy("short");
    small.receives("short").await;
    large.receives("short").await;
    assert_eq!(small.clipboard.written(), ["short"]);
    assert_eq!(large.clipboard.written().len(), 2);
}

#[tokio::test]
async fn coming_online_announces_new_settings_and_addresses() {
    let a = TestDevice::start("a", &[]).await;
    let mut b = TestDevice::start("b", &[]).await;
    a.pair_with(&b).await;
    b.restart(&[("encryption", "off"), ("max_item_size", "5MB")])
        .await;
    eventually("hearing from b", || !a.peer("b").encryption).await;
    eventually("learning b's new address", || {
        let peer = a.peer("b");
        peer.max_item_size == 5_000_000 && peer.addresses.contains(&b.address())
    })
    .await;
    a.clipboard.copy("to the new address");
    b.receives("to the new address").await;
}

#[tokio::test]
async fn a_second_copy_with_the_same_home_does_not_start() {
    let a = TestDevice::start("a", &[]).await;
    let error = crate::control::listen(&a.home).await.unwrap_err();
    assert!(error.to_string().contains("already running"));
    let status = crate::control::status(&a.home).await.unwrap().unwrap();
    assert_eq!(status.addresses, [a.address()]);
}

fn contains(traffic: &[u8], text: &str) -> bool {
    traffic
        .windows(text.len())
        .any(|part| part == text.as_bytes())
}

/// Forwards connections to `target`, keeping a copy of everything sent there.
async fn record_traffic(target: String) -> (String, Arc<Mutex<Vec<u8>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let traffic = Arc::new(Mutex::new(Vec::new()));
    let recorded = traffic.clone();
    tokio::spawn(async move {
        while let Ok((from, _)) = listener.accept().await {
            let to = TcpStream::connect(&target).await.unwrap();
            let (mut from_read, mut from_write) = from.into_split();
            let (mut to_read, mut to_write) = to.into_split();
            tokio::spawn(async move { tokio::io::copy(&mut to_read, &mut from_write).await });
            let recorded = recorded.clone();
            tokio::spawn(async move {
                let mut buffer = vec![0; 64 * 1024];
                while let Ok(count @ 1..) = from_read.read(&mut buffer).await {
                    recorded.lock().unwrap().extend(&buffer[..count]);
                    to_write.write_all(&buffer[..count]).await.unwrap();
                }
            });
        }
    });
    (address, traffic)
}

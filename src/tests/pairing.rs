use std::sync::Arc;
use std::time::Duration;

use super::TestDevice;
use crate::client::Link;
use crate::clipboard::Board;
use crate::clipboard::replay::Replay;
use crate::db::Saved;
use crate::delivery::Delivery;
use crate::health::Health;
use crate::server::Server;
use crate::serving::Serving;

fn wrong(code: &str) -> String {
    let first = if code.starts_with('1') { "2" } else { "1" };
    format!("{first}{}", &code[1..])
}

async fn fails(joiner: &TestDevice, host: &TestDevice, code: &str) -> String {
    let result = joiner.client().pair(&host.address(), code).await;
    format!("{:#}", result.unwrap_err())
}

#[tokio::test]
async fn both_devices_learn_about_each_other() {
    let a = TestDevice::start("a", &[("encryption", "off")]).await;
    let b = TestDevice::start("b", &[("max_item_size", "7MB")]).await;
    let (at_a, at_b) = a.pair_with(&b).await;
    assert_eq!((at_a.name.as_str(), at_a.name_taken), ("b", false));
    assert_eq!((at_b.name.as_str(), at_b.name_taken), ("a", false));
    let (a_sees, b_sees) = (a.peer("b"), b.peer("a"));
    assert_eq!(a_sees.max_item_size, 7_000_000);
    assert_eq!(a_sees.addresses, [b.address()]);
    assert_eq!(b_sees.addresses, [a.address()]);
    assert!(a_sees.encryption && !b_sees.encryption);
}

#[tokio::test]
async fn a_code_works_only_once() {
    let a = TestDevice::start("a", &[]).await;
    let b = TestDevice::start("b", &[]).await;
    let (_connection, code) = b.show_code().await;
    a.client().pair(&b.address(), &code).await.unwrap();
    let c = TestDevice::start("c", &[]).await;
    assert!(
        fails(&c, &b, &code)
            .await
            .contains("no active pairing code")
    );
    assert!(c.node().db.peers().unwrap().is_empty());
    assert_eq!(b.node().db.peers().unwrap().len(), 1);
}

#[tokio::test]
async fn three_wrong_codes_cancel_pairing_on_both_sides() {
    let a = TestDevice::start("a", &[]).await;
    let b = TestDevice::start("b", &[]).await;
    let (mut connection, code) = b.show_code().await;
    let wrong = wrong(&code);
    assert!(fails(&a, &b, &wrong).await.contains("Tries left: 2"));
    assert!(fails(&a, &b, &wrong).await.contains("Tries left: 1"));
    assert!(fails(&a, &b, &wrong).await.contains("cancelled"));
    assert!(
        fails(&a, &b, &code)
            .await
            .contains("no active pairing code")
    );
    let result: Result<Saved, String> = connection.receive().await.unwrap();
    assert!(result.unwrap_err().contains("3 wrong tries"));
    assert!(b.node().db.peers().unwrap().is_empty());
}

#[tokio::test]
async fn an_expired_code_fails() {
    let a = TestDevice::start("a", &[]).await;
    let b = TestDevice::start("b", &[]).await;
    let node = b.node();
    let (board, _copies) = Board::new(Box::new(b.clipboard.clone()));
    let server = Arc::new(Server::new(
        node.clone(),
        Arc::new(Health::new(node.clone(), Box::new(b.machine.clone()))),
        Arc::new(Delivery::new(node.clone(), b.client().clone())),
        Arc::new(Replay::new(node.clone(), Arc::new(board))),
        Arc::default(),
        Arc::new(Serving::new(&b.home, node.clone())),
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let (code, _result) = server.open_pairing(Duration::ZERO);
    tokio::spawn(async move { axum::serve(listener, server.router()).await });
    let error = a.client().pair(&address, &code).await.unwrap_err();
    assert!(error.to_string().contains("no active pairing code"));
}

#[tokio::test]
async fn closing_the_command_cancels_its_code() {
    let a = TestDevice::start("a", &[]).await;
    let b = TestDevice::start("b", &[]).await;
    let (first, old) = b.show_code().await;
    // A newer command replaces the code, and closing the older one doesn't affect it.
    let (second, new) = b.show_code().await;
    drop(first);
    assert!(fails(&a, &b, &old).await.contains("wrong"));
    drop(second);
    let mut error = String::new();
    for _ in 0..50 {
        error = fails(&a, &b, &wrong(&new)).await;
        if error.contains("no active pairing code") {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the code still works: {error}");
}

#[tokio::test]
async fn a_device_cannot_pair_with_itself() {
    let a = TestDevice::start("a", &[]).await;
    let (_connection, code) = a.show_code().await;
    assert!(fails(&a, &a, &code).await.contains("paired with itself"));
    assert!(a.node().db.peers().unwrap().is_empty());
}

#[tokio::test]
async fn a_new_device_does_not_get_the_mounts_of_one_that_is_gone() {
    let hub = TestDevice::start("hub", &[]).await;
    let first = TestDevice::start("mac", &[]).await;
    let second = TestDevice::start("mac", &[]).await;
    hub.pair_with(&first).await;
    let folder = tempfile::tempdir().unwrap();
    hub.mount_for("mac", "files", folder.path(), "").await;
    // Its own mounts don't keep a device from its name.
    let (_, at_hub) = first.pair_with(&hub).await;
    assert_eq!((at_hub.name.as_str(), at_hub.name_taken), ("mac", false));
    // Without `beam peers remove`, which removes the mounts too.
    hub.node().db.remove_peer("mac").unwrap();
    let (_, at_hub) = second.pair_with(&hub).await;
    assert_eq!((at_hub.name.as_str(), at_hub.name_taken), ("mac-2", true));
}

#[tokio::test]
async fn a_taken_name_is_reported_on_both_sides() {
    let hub = TestDevice::start("hub", &[]).await;
    let first = TestDevice::start("mac", &[]).await;
    let second = TestDevice::start("mac", &[]).await;
    hub.pair_with(&first).await;
    let (at_hub, _) = hub.pair_with(&second).await;
    assert_eq!((at_hub.name.as_str(), at_hub.name_taken), ("mac-2", true));
    // Pairing the same device again keeps its name.
    let (_, at_hub) = second.pair_with(&hub).await;
    assert_eq!((at_hub.name.as_str(), at_hub.name_taken), ("mac-2", false));
    hub.clipboard.copy("to both");
    first.receives("to both").await;
    second.receives("to both").await;
}

#[tokio::test]
async fn a_new_key_is_rejected_until_pairing_again() {
    let a = TestDevice::start("a", &[]).await;
    let mut b = TestDevice::start("b", &[]).await;
    a.pair_with(&b).await;
    b.stop().await;
    std::fs::remove_file(b.home.device_key()).unwrap();
    b.restart(&[]).await;
    a.set_addresses("b", &[&b.address()]);
    let error = a.client().hello(&a.peer("b")).await.unwrap_err();
    assert!(error.to_string().contains("a new key"), "{error}");
    let error = b.client().hello(&b.peer("a")).await.unwrap_err();
    assert!(error.to_string().contains("a new key"), "{error}");
    a.node().db.remove_peer("b").unwrap();
    a.pair_with(&b).await;
    b.clipboard.copy("hello again");
    a.receives("hello again").await;
}

//! Peers that can be reached at several addresses.

use super::TestDevice;
use super::proxy::record_traffic;

async fn add(device: &TestDevice, peer: &str, mirrors: &[&str]) -> Result<(), String> {
    let mirrors: Vec<_> = mirrors.iter().map(|mirror| mirror.to_string()).collect();
    let peer = device.peer(peer);
    let added = device.client().add_mirrors(&peer, &mirrors).await;
    added.map_err(|error| format!("{error:#}"))
}

#[tokio::test]
async fn mirrors_need_no_code_and_lead_to_the_same_peer() {
    let a = TestDevice::start("a", &[]).await;
    let b = TestDevice::start("b", &[]).await;
    a.pair_with(&b).await;
    let (direct, _) = record_traffic(b.address()).await;
    let (tunnel, traffic) = record_traffic(b.address()).await;
    let tunnel = format!("http://{tunnel}");
    add(&a, "b", &[&tunnel, &direct]).await.unwrap();
    assert_eq!(a.peer("b").addresses, [b.address(), direct, tunnel.clone()]);
    assert!(a.peer("b").auto_addresses);

    // With the other addresses dead, items still arrive, and b knows who sent them.
    a.set_addresses("b", &["127.0.0.1:1"]);
    add(&a, "b", &[&tunnel]).await.unwrap();
    traffic.lock().unwrap().clear();
    a.clipboard.copy("through a mirror");
    b.receives("through a mirror").await;
    assert!(!traffic.lock().unwrap().is_empty());
    assert_eq!(b.entries()[0].from.as_deref(), Some("a"));
    assert_eq!(b.node().db.peers().unwrap().len(), 1);
}

#[tokio::test]
async fn only_the_peer_itself_can_be_added_as_a_mirror() {
    let a = TestDevice::start("a", &[]).await;
    let b = TestDevice::start("b", &[]).await;
    let other_peer = TestDevice::start("c", &[]).await;
    let stranger = TestDevice::start("d", &[]).await;
    a.pair_with(&b).await;
    a.pair_with(&other_peer).await;
    // An address that b doesn't announce any more. Hearing from b would remove it.
    let id = a.peer("b").id;
    let hello = b.node().hello().unwrap();
    let old = ["127.0.0.1:2".to_owned()];
    a.node().db.update_peer(id, &hello, &old).unwrap();
    let before = [b.address(), old[0].clone()];
    assert_eq!(a.peer("b").addresses, before);
    let (mirror, _) = record_traffic(b.address()).await;
    for wrong in [
        other_peer.address(),
        stranger.address(),
        a.address(),
        "127.0.0.1:1".into(),
    ] {
        // Not even the one that works is added.
        let error = add(&a, "b", &[&mirror, &wrong]).await.unwrap_err();
        assert!(error.contains("nothing was added"), "{error}");
        assert!(error.contains(&wrong), "{error}");
        assert_eq!(a.peer("b").addresses, before);
    }
    assert_eq!(a.peer("c").addresses, [other_peer.address()]);
    assert!(stranger.node().db.peers().unwrap().is_empty());
}

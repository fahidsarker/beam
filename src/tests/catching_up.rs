//! Items copied while a peer is away, busy or stopped.

use std::sync::atomic::Ordering;

use tokio::time::sleep;

use super::proxy::lose_a_reply;
use super::{QUIET, TestDevice, eventually};
use crate::control::{Ask, Contacted};

impl TestDevice {
    /// Copies something and waits until it is queued for the peers.
    async fn copy_and_queue(&self, text: &str) {
        let count = || self.statuses().len();
        let before = count();
        self.clipboard.copy(text);
        eventually("noticing a copy", || count() > before).await;
    }

    /// The status of every item, oldest first, with the reason if there is one.
    pub fn statuses(&self) -> Vec<String> {
        let entries = self.entries().into_iter().rev();
        let statuses = entries.flat_map(|entry| {
            if !entry.own {
                return vec!["received".into()];
            }
            let to = entry.to.into_iter().map(|to| match to.reason {
                Some(reason) => format!("{}: {reason}", to.status),
                None => to.status,
            });
            to.collect()
        });
        statuses.collect()
    }

    pub async fn sync(&self, peer: Option<&str>) -> Vec<Contacted> {
        let peer = peer.map(str::to_owned);
        self.ask(&Ask::Sync { peer }).await
    }
}

async fn pair(settings: &[(&str, &str)]) -> (TestDevice, TestDevice) {
    let a = TestDevice::start("a", settings).await;
    let b = TestDevice::start("b", settings).await;
    a.pair_with(&b).await;
    (a, b)
}

#[tokio::test]
async fn twelve_missed_items_arrive_in_order_even_if_a_reply_is_lost() {
    let (a, mut b) = pair(&[("retry_delays_seconds", "1")]).await;
    b.stop().await;
    let copies: Vec<_> = (1..=12).map(|n| format!("item {n}")).collect();
    for copy in &copies {
        a.copy_and_queue(copy).await;
    }
    b.restart(&[]).await;
    let (address, lost) = lose_a_reply(b.address()).await;
    a.set_addresses("b", &[&address]);
    b.sync(None).await;
    b.receives("item 12").await;
    sleep(QUIET).await;
    assert_eq!(b.clipboard.written(), copies);
    assert!(lost.load(Ordering::SeqCst));
    assert_eq!(a.statuses(), ["sent"; 12]);
    assert_eq!(b.statuses(), ["received"; 12]);
}

#[tokio::test]
async fn pausing_holds_items_and_a_newer_copy_ends_up_on_the_clipboard() {
    let (a, b) = pair(&[]).await;
    b.node().db.set_paused(true).unwrap();
    a.copy_and_queue("one").await;
    a.copy_and_queue("two").await;
    let waiting = "waiting: syncing is paused there";
    eventually("being declined", || a.statuses() == [waiting, waiting]).await;
    b.copy_and_queue("mine").await;
    sleep(QUIET).await;
    assert!(a.clipboard.written().is_empty() && b.clipboard.written().is_empty());

    b.node().db.set_paused(false).unwrap();
    b.sync(None).await;
    b.receives("mine").await;
    a.receives("mine").await;
    assert_eq!(b.clipboard.written(), ["one", "two", "mine"]);
    assert_eq!(b.clipboard.text(), "mine");
    sleep(QUIET).await;
    assert_eq!(a.clipboard.written(), ["mine"]);
}

#[tokio::test]
async fn a_declined_item_shows_the_reason_and_arrives_after_recovery() {
    let (a, b) = pair(&[]).await;
    b.machine.set(Some((10, false)), u64::MAX);
    a.copy_and_queue("one").await;
    eventually("being declined", || {
        a.statuses() == ["waiting: low battery"]
    })
    .await;
    b.machine.set(Some((10, true)), 0);
    sleep(QUIET).await;
    assert!(b.clipboard.written().is_empty());
    b.machine.set(Some((10, true)), u64::MAX);
    b.receives("one").await;
    eventually("being sent", || a.statuses() == ["sent"]).await;
}

#[tokio::test]
async fn restarting_in_the_middle_loses_nothing() {
    // So slow that only the first item is used before the restart.
    let (mut a, mut b) = pair(&[("replay_interval_ms", "60000")]).await;
    b.stop().await;
    let copies = ["one", "two", "three"];
    for copy in copies {
        a.copy_and_queue(copy).await;
    }
    a.restart(&[]).await;
    assert_eq!(a.statuses().len(), 3);
    b.restart(&[]).await;
    b.set_addresses("a", &[&a.address()]);
    b.sync(None).await;
    eventually("receiving everything", || b.statuses().len() == 3).await;
    b.receives("one").await;
    assert_eq!(b.clipboard.written(), ["one"]);
    b.restart(&[("replay_interval_ms", "20")]).await;
    b.receives("three").await;
    sleep(QUIET).await;
    assert_eq!(b.clipboard.written(), copies);
}

#[tokio::test]
async fn syncing_by_hand_reports_who_was_reached() {
    let (a, mut b) = pair(&[("retry_delays_seconds", "600")]).await;
    let c = TestDevice::start("c", &[]).await;
    a.pair_with(&c).await;
    b.stop().await;
    let contacted = a.sync(None).await;
    let names: Vec<_> = contacted.iter().map(|peer| peer.name.as_str()).collect();
    assert_eq!(names, ["b", "c"]);
    let problem = contacted[0].problem.as_ref().unwrap();
    assert!(problem.contains("can't reach it"), "{problem}");
    assert!(contacted[1].problem.is_none());

    a.copy_and_queue("one").await;
    c.receives("one").await;
    b.restart(&[]).await;
    a.set_addresses("b", &[&b.address()]);
    let contacted = a.sync(Some("b")).await;
    assert_eq!(contacted.len(), 1);
    assert!(contacted[0].problem.is_none());
    b.receives("one").await;
}

//! Clipboard sync and the history, which are off until the user turns them on.

use std::fs;

use tempfile::tempdir;
use tokio::time::sleep;

use super::proxy::lose_a_reply;
use super::transfers::{into_folder, to_clipboard, write};
use super::{QUIET, TestDevice, eventually};
use crate::cli::{clipboard, history};
use crate::clipboard::Content;
use crate::control::{Ask, Checked};

impl TestDevice {
    /// Runs `beam clipboard on` or `off`.
    async fn switch(&self, on: bool) {
        assert!(
            clipboard::switch(&self.home, self.node(), on)
                .await
                .unwrap()
        );
    }

    fn count(&self, table: &str) -> i64 {
        let query = format!("SELECT count(*) FROM {table}");
        let db = self.node().db.lock();
        db.query_row(&query, [], |row| row.get(0)).unwrap()
    }

    /// The texts of the history, newest first.
    fn texts(&self) -> Vec<String> {
        let entries = self.entries().into_iter();
        entries.filter_map(|entry| entry.preview).collect()
    }
}

async fn pair_plain(settings: &[(&str, &str)]) -> (TestDevice, TestDevice) {
    let a = TestDevice::start_plain("a", settings).await;
    let b = TestDevice::start_plain("b", settings).await;
    a.pair_with(&b).await;
    (a, b)
}

#[tokio::test]
async fn nothing_is_synced_until_both_turn_it_on() {
    let (a, b) = pair_plain(&[]).await;
    a.clipboard.copy("before");
    sleep(QUIET).await;
    assert_eq!((a.clipboard.reads(), a.count("items")), (0, 0));

    // Only one of them: it is read, but not for anyone.
    a.switch(true).await;
    eventually("hearing about it", || b.peer("a").clipboard).await;
    a.clipboard.copy("only here");
    eventually("noticing the copy", || a.count("items") == 1).await;
    sleep(QUIET).await;
    assert_eq!(a.count("deliveries"), 0);
    assert!(b.clipboard.written().is_empty());

    b.clipboard.copy("before too");
    b.switch(true).await;
    eventually("hearing about it", || a.peer("b").clipboard).await;
    sleep(QUIET).await;
    assert!(a.clipboard.written().is_empty() && b.clipboard.written().is_empty());
    a.clipboard.copy("now");
    b.receives("now").await;
    b.clipboard.copy("and back");
    a.receives("and back").await;

    b.switch(false).await;
    eventually("hearing about it", || !a.peer("b").clipboard).await;
    a.clipboard.copy("not any more");
    b.clipboard.copy("nor back");
    sleep(QUIET).await;
    assert_eq!(b.clipboard.written(), ["now"]);
    assert_eq!(a.clipboard.written(), ["and back"]);
    assert_eq!(b.count("items"), 0);
}

#[tokio::test]
async fn a_peer_that_missed_the_change_is_told() {
    let a = TestDevice::start("a", &[]).await;
    let b = TestDevice::start("b", &[]).await;
    a.pair_with(&b).await;
    // As if the announcement was lost.
    b.node().store.set_clipboard(false).unwrap();
    a.clipboard.copy("one");
    let skipped = "skipped: clipboard sync is off there";
    eventually("being told", || a.statuses() == [skipped]).await;
    assert!(!a.peer("b").clipboard);
    a.clipboard.copy("two");
    sleep(QUIET).await;
    // The second one isn't meant for anyone.
    assert_eq!(a.statuses(), [skipped]);
}

#[tokio::test]
async fn sending_by_hand_works_without_clipboard_sync() {
    let (a, b) = pair_plain(&[]).await;
    let _receiving = b.receive(to_clipboard()).await;
    a.send("b", Content::text("secret")).await.unwrap();
    b.receives("secret").await;
    // It is on the clipboard now, so beam has no use for it any more.
    eventually("forgetting it", || b.count("items") == 0).await;
    assert_eq!(b.clipboard.reads(), 0);
}

#[tokio::test]
async fn without_a_history_missed_copies_are_dropped() {
    let (a, mut b) = pair_plain(&[("retry_delays_seconds", "1")]).await;
    a.switch(true).await;
    b.switch(true).await;
    eventually("hearing about it", || a.peer("b").clipboard).await;
    b.stop().await;
    a.clipboard.copy("missed");
    eventually("noticing the copy", || a.count("deliveries") == 1).await;
    eventually("giving up", || a.count("deliveries") == 0).await;

    b.restart(&[]).await;
    eventually("coming back", || {
        a.peer("b").addresses.contains(&b.address())
    })
    .await;
    a.clipboard.copy("later");
    b.receives("later").await;
    sleep(QUIET).await;
    assert_eq!(b.clipboard.written(), ["later"]);
    // Only what is on the clipboard right now is left.
    for device in [&a, &b] {
        let db = device.node().db.lock();
        let read = |row: &rusqlite::Row| row.get(0);
        let left: Vec<u8> = db.query_row("SELECT content FROM items", [], read).unwrap();
        assert_eq!(left, b"later");
    }
    assert_eq!((a.count("deliveries"), b.count("deliveries")), (0, 0));
}

#[tokio::test]
async fn without_a_history_a_late_copy_arrives_once_even_if_a_reply_is_lost() {
    let (a, b) = pair_plain(&[("retry_delays_seconds", "1 1 1 1")]).await;
    a.switch(true).await;
    b.switch(true).await;
    let (address, lost) = lose_a_reply(b.address()).await;
    a.set_addresses("b", &["127.0.0.1:1"]);
    a.clipboard.copy("one");
    eventually("noticing the copy", || a.count("deliveries") == 1).await;
    sleep(QUIET).await;
    a.set_addresses("b", &[&address]);
    b.receives("one").await;
    eventually("being done", || a.count("deliveries") == 0).await;
    sleep(QUIET).await;
    assert!(lost.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(b.clipboard.written(), ["one"]);
}

#[tokio::test]
async fn pausing_without_a_history_drops_what_is_copied() {
    let (a, b) = pair_plain(&[]).await;
    a.switch(true).await;
    b.switch(true).await;
    eventually("hearing about it", || a.peer("b").clipboard).await;
    a.node().db.set_paused(true).unwrap();
    a.clipboard.copy("paused");
    eventually("noticing the copy", || a.count("items") == 1).await;
    a.node().db.set_paused(false).unwrap();
    a.sync(None).await;
    a.clipboard.copy("after");
    b.receives("after").await;
    assert_eq!(b.clipboard.written(), ["after"]);
}

#[tokio::test]
async fn the_history_never_gets_too_large() {
    let a = TestDevice::start("a", &[]).await;
    a.node().store.start_history(Some(50_000)).unwrap();
    for number in 1..=5 {
        a.clipboard.copy(&format!("{number}{}", "x".repeat(19_999)));
        let first = number.to_string();
        eventually("noticing the copy", || {
            a.texts()
                .first()
                .is_some_and(|text| text.starts_with(&first))
        })
        .await;
        let (entries, used) = a.node().store.history_use().unwrap();
        assert!(used <= 50_000 && entries <= 2, "{used}");
    }
    let firsts: Vec<_> = a.texts().iter().map(|text| text[..1].to_owned()).collect();
    assert_eq!(firsts, ["5", "4"]);
    // Their content is gone too, not only the entries.
    assert_eq!(a.kept().len(), 2);

    // Too large for the whole history, so only its details are kept.
    a.clipboard.copy(&"y".repeat(50_001));
    eventually("noticing the copy", || a.entries().len() == 3).await;
    assert!(!a.entries()[0].kept || a.entries()[0].preview.is_none());
    a.node().store.start_history(Some(20_000)).unwrap();
    assert_eq!(a.node().store.history_use().unwrap().1, 20_000);
    assert_eq!(a.node().store.clear_history().unwrap(), 2);
    assert!(a.entries().is_empty());
}

#[tokio::test]
async fn what_is_chosen_from_the_history_is_copied_again() {
    let a = TestDevice::start("a", &[]).await;
    let b = TestDevice::start("b", &[]).await;
    a.pair_with(&b).await;
    a.clipboard.copy("one");
    b.receives("one").await;
    a.clipboard.copy("two");
    b.receives("two").await;
    eventually("being sent", || a.statuses() == ["sent", "sent"]).await;

    let id = a.entries()[1].id.clone();
    history::pick(&a.home, &id).await.unwrap();
    assert_eq!(a.clipboard.text(), "one");
    // It moved to the top, and is synced like something new.
    assert_eq!(a.texts(), ["one", "two"]);
    eventually("receiving it again", || {
        b.clipboard.written() == ["one", "two", "one"]
    })
    .await;
    sleep(QUIET).await;
    assert_eq!(a.texts(), ["one", "two"]);
    assert!(a.clipboard.written() == ["one"] && a.statuses() == ["sent", "sent"]);

    let error = history::pick(&a.home, &id).await.unwrap_err();
    assert!(error.to_string().contains("isn't in the history"));

    // On its own if the clipboard isn't synced.
    a.switch(false).await;
    let id = a.entries()[1].id.clone();
    history::pick(&a.home, &id).await.unwrap();
    assert_eq!(a.clipboard.text(), "two");
    sleep(QUIET).await;
    assert_eq!(b.clipboard.written().len(), 3);
}

#[tokio::test]
async fn the_history_lists_what_was_sent_by_hand() {
    let a = TestDevice::start("a", &[]).await;
    let b = TestDevice::start("b", &[]).await;
    a.pair_with(&b).await;
    let temp = tempdir().unwrap();
    let inbox = temp.path().join("inbox");
    fs::create_dir(&inbox).unwrap();
    let report = write(temp.path(), "report.pdf", "x");
    let _receiving = b.receive(into_folder(&inbox)).await;
    a.send_file("b", &report).await.unwrap();
    a.send("b", Content::text("a note")).await.unwrap();
    for device in [&a, &b] {
        eventually("recording both", || device.entries().len() == 2).await;
        assert_eq!(device.texts(), ["a note"]);
        // The files stay where they are.
        assert!(device.kept().is_empty());
    }

    // Both can be copied from there, on both devices.
    let [note, file] = [0, 1].map(|n| b.entries()[n].id.clone());
    history::pick(&b.home, &file).await.unwrap();
    assert_eq!(b.files(), [inbox.join("report.pdf")]);
    eventually("syncing it", || !a.files().is_empty()).await;
    history::pick(&b.home, &note).await.unwrap();
    assert_eq!(b.clipboard.text(), "a note");

    fs::remove_file(inbox.join("report.pdf")).unwrap();
    let entries = b.entries();
    let file = entries.iter().find(|entry| entry.kind == "files").unwrap();
    let error = history::pick(&b.home, &file.id).await.unwrap_err();
    assert_eq!(error.to_string(), "some or all of its files are gone");
    assert_eq!(b.clipboard.text(), "a note");
}

#[tokio::test]
async fn the_clipboard_is_only_checked_if_it_is_synced() {
    let (a, _b) = pair_plain(&[]).await;
    assert!(a.ask::<Checked>(&Ask::Check).await.clipboard.is_none());
    a.switch(true).await;
    assert!(a.ask::<Checked>(&Ask::Check).await.clipboard.is_some());
}

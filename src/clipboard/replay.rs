//! Puts received items on the clipboard one by one, oldest first, so that a clipboard history app
//! records each of them. What the user copied in the meantime is put back at the end.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use tokio::time::{Instant, sleep, timeout_at};

use super::{Board, Content};
use crate::node::Node;
use crate::protocol::Offer;

/// How long something that can't be put back, like a password, may stay before an older item
/// replaces it.
const UNSAVED_PAUSE: Duration = Duration::from_secs(120);
const AFTER_ERROR: Duration = Duration::from_secs(10);
/// How often to look for a clipboard while there is none.
const CHECK_AGAIN: Duration = Duration::from_millis(if cfg!(test) { 100 } else { 5000 });

pub struct Replay {
    node: Arc<Node>,
    board: Arc<Board>,
}

/// What to do after a look at the waiting items.
#[derive(Debug, PartialEq, Eq)]
enum Next {
    /// Nothing is waiting.
    Idle,
    Wait(Instant),
    /// Look again, because something changed.
    Again,
    Written,
}

impl Replay {
    pub fn new(node: Arc<Node>, board: Arc<Board>) -> Self {
        Self { node, board }
    }

    /// Looks for waiting items again.
    pub fn wake(&self) {
        self.board.news.notify_one();
    }

    /// Why nothing can be put on the clipboard right now, if so. May block.
    pub fn unavailable(&self) -> Option<&'static str> {
        self.board.unavailable()
    }

    pub async fn run(self: Arc<Self>) -> Result<()> {
        let interval = Duration::from_millis(self.node.config.replay_interval_ms);
        let mut not_before = Instant::now();
        loop {
            let replay = self.clone();
            let step = tokio::task::spawn_blocking(move || replay.step(not_before)).await?;
            match step {
                Ok(Next::Idle) => self.board.news.notified().await,
                Ok(Next::Wait(until)) => {
                    let _ = timeout_at(until, self.board.news.notified()).await;
                }
                Ok(Next::Again) => {}
                Ok(Next::Written) => not_before = Instant::now() + interval,
                Err(error) => {
                    tracing::error!("can't put a received item on the clipboard: {error:#}");
                    sleep(AFTER_ERROR).await;
                }
            }
        }
    }

    /// Writes the next item if it is time to.
    fn step(&self, not_before: Instant) -> Result<Next> {
        let (db, store) = (&self.node.db, &self.node.store);
        let switches = db.switches()?;
        let paused = switches.paused || !switches.clipboard;
        let user_copy = self.board.user_copy();
        let item = match db.next_to_use()? {
            // Something sent by hand comes first, even if syncing is paused or off.
            Some(item) if item.manual || !paused => item,
            _ if paused => return Ok(Next::Idle),
            _ => match db.next_to_restore()? {
                Some(item) if user_copy.is_some() => {
                    // The user just copied something newer, so there is nothing to put back.
                    store.used(&item.id)?;
                    return Ok(Next::Idle);
                }
                Some(item) => item,
                None => return Ok(Next::Idle),
            },
        };
        if self.unavailable().is_some() {
            return Ok(Next::Wait(Instant::now() + CHECK_AGAIN));
        }
        let mut from = not_before;
        // A newer item replaces the user's copy at once, like any copy does. An older one is only
        // passing through, so it waits until the user is done with theirs.
        if let Some(copy) = user_copy
            && item.copied_at < copy.at
        {
            let pause = if db.has_copy_from(copy.at)? {
                Duration::from_secs(self.node.config.replay_pause_seconds)
            } else {
                UNSAVED_PAUSE
            };
            from = from.max(copy.since + pause);
        }
        if Instant::now() < from {
            return Ok(Next::Wait(from));
        }
        if let Some(content) = self.content(&item)?
            && !self.board.write(&item.id, &content, user_copy)?
        {
            return Ok(Next::Again);
        }
        store.used(&item.id)?;
        Ok(Next::Written)
    }

    /// Returns `None` if the content is gone or damaged, so that it can't hold up other items.
    fn content(&self, item: &Offer) -> Result<Option<Content>> {
        match self.node.store.content(item) {
            Ok(Some(content)) => return Ok(Some(content)),
            Ok(None) => tracing::error!("the content of a received item is gone"),
            Err(error) => tracing::error!("can't use a received item: {error:#}"),
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::mpsc::UnboundedReceiver;

    use super::super::Copied;
    use super::super::fake::{FakeClipboard, describe};
    use super::*;
    use crate::config::Home;
    use crate::db::NewPeer;
    use crate::protocol::{Format, Part};
    use crate::store::Added;
    use crate::util::now_ms;

    struct Setup {
        _temp: tempfile::TempDir,
        node: Arc<Node>,
        fake: FakeClipboard,
        board: Arc<Board>,
        copies: UnboundedReceiver<Copied>,
        replay: Arc<Replay>,
    }

    impl Setup {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let home = Home::open(Some(temp.path().join("home"))).unwrap();
            let node = Arc::new(Node::open(&home).unwrap());
            let peer = NewPeer {
                key: &[1; 32],
                name: "peer",
                encryption: true,
                clipboard: true,
                max_item_size: 100,
                typed_address: None,
                addresses: &[],
                taken: &[],
            };
            node.db.save_peer(&peer).unwrap();
            node.store.set_clipboard(true).unwrap();
            node.store.start_history(None).unwrap();
            let fake = FakeClipboard::default();
            let (board, copies) = Board::new(Box::new(fake.clone()));
            board.turn(true);
            let board = Arc::new(board);
            let replay = Arc::new(Replay::new(node.clone(), board.clone()));
            Self {
                _temp: temp,
                node,
                fake,
                board,
                copies,
                replay,
            }
        }

        fn offer(id: &str, text: &str, copied_at: i64) -> Offer {
            Offer {
                id: id.into(),
                copied_at,
                parts: vec![Part::data(Format::Text, text.len() as u64)],
                manual: false,
            }
        }

        /// Receives an item that was copied this many seconds ago.
        fn receive(&self, text: &str, seconds_ago: i64) {
            let offer = Self::offer(text, text, now_ms() - seconds_ago * 1000);
            let peer = self.node.db.peers().unwrap()[0].id;
            let store = &self.node.store;
            let added = store.add_received(peer, &offer, text.as_bytes());
            assert_eq!(added.unwrap(), Added::New);
            self.replay.wake();
        }

        /// Handles something the user copied like the background program does.
        fn notice_copy(&mut self) {
            self.board.check(&mut self.board.lock());
            if let Ok(copied) = self.copies.try_recv() {
                let text = describe(&copied.content);
                let offer = Self::offer(&format!("own{text}"), &text, copied.at);
                let store = &self.node.store;
                store.add_copy(&offer, text.as_bytes()).unwrap();
                self.replay.wake();
            }
        }

        fn run(&self) {
            tokio::spawn(self.replay.clone().run());
        }

        /// Everything beam wrote after waiting this long.
        async fn written_after(&self, milliseconds: u64) -> String {
            sleep(Duration::from_millis(milliseconds)).await;
            self.fake.written().join(" ")
        }
    }

    #[tokio::test(start_paused = true)]
    async fn items_are_written_one_per_second_oldest_first() {
        let setup = Setup::new();
        for (text, seconds_ago) in [("b", 20), ("c", 10), ("a", 30)] {
            setup.receive(text, seconds_ago);
        }
        setup.run();
        assert_eq!(setup.written_after(500).await, "a");
        assert_eq!(setup.written_after(1000).await, "a b");
        // One that arrives late still goes before newer ones.
        setup.receive("b2", 15);
        assert_eq!(setup.written_after(1000).await, "a b b2");
        assert_eq!(setup.written_after(1000).await, "a b b2 c");
        assert_eq!(setup.written_after(60_000).await, "a b b2 c");
        assert!(setup.node.db.next_to_use().unwrap().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_copy_made_during_a_replay_pauses_it_and_is_put_back() {
        let mut setup = Setup::new();
        for (text, seconds_ago) in [("a", 30), ("b", 20), ("c", 10)] {
            setup.receive(text, seconds_ago);
        }
        setup.run();
        assert_eq!(setup.written_after(500).await, "a");
        setup.fake.copy("mine");
        setup.notice_copy();
        assert_eq!(setup.written_after(9_900).await, "a");
        assert_eq!(setup.fake.text(), "mine");
        assert_eq!(setup.written_after(200).await, "a b");
        assert_eq!(setup.written_after(1000).await, "a b c");
        assert_eq!(setup.written_after(1000).await, "a b c mine");
        assert_eq!(setup.written_after(60_000).await, "a b c mine");
        // Putting it back is not a new copy.
        setup.notice_copy();
        assert!(setup.copies.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn catching_up_works_the_same_without_a_history() {
        let mut setup = Setup::new();
        setup.node.store.stop_history().unwrap();
        for (text, seconds_ago) in [("a", 30), ("b", 20)] {
            setup.receive(text, seconds_ago);
        }
        setup.run();
        assert_eq!(setup.written_after(500).await, "a");
        setup.fake.copy("mine");
        setup.notice_copy();
        assert_eq!(setup.written_after(60_000).await, "a b mine");
        // What was used is forgotten, except for what is on the clipboard.
        let left =
            setup
                .node
                .db
                .lock()
                .query_row("SELECT group_concat(id) FROM items", [], |row| {
                    row.get::<_, String>(0)
                });
        assert_eq!(left.unwrap(), "ownmine");
    }

    #[tokio::test(start_paused = true)]
    async fn a_newer_item_replaces_the_users_copy_at_once() {
        let mut setup = Setup::new();
        setup.run();
        setup.fake.copy("mine");
        setup.notice_copy();
        setup.receive("newer", -1);
        assert_eq!(setup.written_after(100).await, "newer");
        // An older one from another device arrives late.
        setup.receive("older", 5);
        assert_eq!(setup.written_after(2000).await, "newer older newer");
    }

    #[tokio::test(start_paused = true)]
    async fn something_that_cannot_be_put_back_stays_for_two_minutes() {
        let mut setup = Setup::new();
        setup.run();
        for (item, change) in [("a", None), ("b", Some(FakeClipboard::clear))] {
            let before = setup.fake.written().len();
            setup.fake.copy_concealed("hunter2");
            setup.notice_copy();
            setup.receive(item, 30);
            setup.written_after(119_000).await;
            assert_eq!(setup.fake.written().len(), before);
            // The second time, the password manager empties the clipboard.
            let wait = match change {
                Some(change) => {
                    change(&setup.fake);
                    setup.notice_copy();
                    100
                }
                None => 1_100,
            };
            setup.written_after(wait).await;
            assert_eq!(setup.fake.text(), item);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_password_copied_at_the_end_is_not_replaced() {
        let mut setup = Setup::new();
        setup.fake.copy("mine");
        setup.notice_copy();
        setup.receive("a", 30);
        setup.run();
        assert_eq!(setup.written_after(10_100).await, "a");
        // "mine" is about to be put back.
        setup.fake.copy_concealed("hunter2");
        setup.notice_copy();
        assert_eq!(setup.written_after(300_000).await, "a");
        assert_eq!(setup.fake.text(), "hunter2");
    }

    #[tokio::test(start_paused = true)]
    async fn a_damaged_item_does_not_hold_up_the_next() {
        let setup = Setup::new();
        setup.receive("damaged", 20);
        let damage = "UPDATE items SET content = x'ff'";
        setup.node.db.lock().execute(damage, []).unwrap();
        setup.receive("fine", 10);
        setup.run();
        assert_eq!(setup.written_after(2000).await, "fine");
    }

    #[tokio::test(start_paused = true)]
    async fn pausing_leaves_the_clipboard_alone() {
        let setup = Setup::new();
        setup.node.db.set_paused(true).unwrap();
        setup.receive("a", 30);
        setup.run();
        assert_eq!(setup.written_after(60_000).await, "");
        // Except for something sent by hand.
        let offer = Offer {
            manual: true,
            ..Setup::offer("b", "b", now_ms())
        };
        let peer = setup.node.db.peers().unwrap()[0].id;
        let added = setup.node.store.add_received(peer, &offer, &b"b"[..]);
        assert_eq!(added.unwrap(), Added::New);
        setup.replay.wake();
        assert_eq!(setup.written_after(60_000).await, "b");
        setup.node.db.set_paused(false).unwrap();
        setup.replay.wake();
        assert_eq!(setup.written_after(5_000).await, "b a b");
    }
}

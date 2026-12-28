//! Sends the queued items to every peer: each peer in order, several peers at once.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::Result;
use bytes::Bytes;
use tokio::sync::Semaphore;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::time::{Instant, timeout_at};

use crate::client::{CallError, Client, Link, Payload};
use crate::config::Size;
use crate::content::archive::Archive;
use crate::control::Contacted;
use crate::db::{Peer, Status};
use crate::node::Node;
use crate::protocol::{Answer, Offer, Refusal, files};

/// A reason to look at a peer's queue again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// Something was copied.
    Copied,
    /// The peer said that it is online and ready.
    Online,
    /// This device came online or recovered, and every peer should know.
    Announce,
}

pub struct Delivery {
    node: Arc<Node>,
    client: Arc<Client>,
    slots: Arc<Semaphore>,
    /// One worker per peer, so a slow peer doesn't hold up the others.
    workers: Mutex<HashMap<i64, UnboundedSender<Event>>>,
}

impl Delivery {
    pub fn new(node: Arc<Node>, client: Arc<Client>) -> Self {
        Self {
            slots: Arc::new(Semaphore::new(node.config.max_concurrent_peers)),
            node,
            client,
            workers: Mutex::default(),
        }
    }

    pub fn tell_all(&self, event: Event) {
        let peers = match self.node.db.peers() {
            Ok(peers) => peers,
            Err(error) => return tracing::error!("can't read the peer list: {error:#}"),
        };
        // Dropping the sender of a removed peer ends its worker.
        self.workers()
            .retain(|id, _| peers.iter().any(|peer| peer.id == *id));
        for peer in peers {
            self.tell(peer.id, event);
        }
    }

    pub fn tell(&self, peer: i64, event: Event) {
        let mut workers = self.workers();
        let worker = workers.entry(peer).or_insert_with(|| {
            let (worker, events) = unbounded_channel();
            tokio::spawn(
                Worker {
                    peer,
                    node: self.node.clone(),
                    link: self.client.clone(),
                    slots: self.slots.clone(),
                    announce: false,
                }
                .run(events),
            );
            worker
        });
        let _ = worker.send(event);
    }

    /// Says hello to one peer, or to all of them, and sends what they missed.
    pub async fn contact(&self, name: Option<&str>) -> Result<Vec<Contacted>> {
        let mut peers = self.node.db.peers()?;
        peers.retain(|peer| name.is_none_or(|name| peer.name == name));
        let mut tasks = Vec::new();
        for peer in peers {
            let (client, slots) = (self.client.clone(), self.slots.clone());
            let (id, name) = (peer.id, peer.name.clone());
            let hello = tokio::spawn(async move {
                let _slot = slots.acquire().await;
                client.hello(&peer).await
            });
            tasks.push((id, name, hello));
        }
        let mut contacted = Vec::new();
        for (id, name, hello) in tasks {
            let problem = hello.await?.err().map(|error| error.to_string());
            let event = match problem {
                None => Event::Online,
                // Keep trying for a while.
                Some(_) => Event::Announce,
            };
            self.tell(id, event);
            contacted.push(Contacted { name, problem });
        }
        Ok(contacted)
    }

    fn workers(&self) -> MutexGuard<'_, HashMap<i64, UnboundedSender<Event>>> {
        self.workers.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Delivers to one peer. What is left to send is in the database, so nothing is lost when beam
/// stops.
struct Worker<L> {
    peer: i64,
    node: Arc<Node>,
    link: Arc<L>,
    slots: Arc<Semaphore>,
    /// Whether the peer still has to be told that this device is online.
    announce: bool,
}

/// How going through a peer's queue ended.
enum Outcome {
    /// Nothing is left to do for now.
    Done,
    /// It didn't work. `progress` is set if something did get through before.
    Failed {
        reason: String,
        progress: bool,
    },
    Declined(String),
    Removed,
}

impl<L: Link> Worker<L> {
    async fn run(mut self, mut events: UnboundedReceiver<Event>) {
        let delays = self.node.config.retry_delays_seconds.clone();
        let when_declined = Duration::from_secs(self.node.config.denied_retry_minutes * 60);
        let mut failures = 0;
        let mut declined: Option<String> = None;
        let mut retry: Option<Instant> = None;
        loop {
            let mut event = match retry {
                Some(at) => timeout_at(at, events.recv()).await,
                None => Ok(events.recv().await),
            };
            // Several events are one reason to try, not several.
            let mut due = event.is_err();
            while let Ok(received) = event {
                let Some(received) = received else { return };
                self.announce |= received == Event::Announce;
                // A peer that declined says when it is ready. Asking for every copy is pointless.
                if received != Event::Copied || declined.is_none() {
                    due = true;
                    failures = 0;
                }
                match events.try_recv() {
                    Ok(next) => event = Ok(Some(next)),
                    Err(_) => break,
                }
            }
            if !due {
                self.postpone(Status::Waiting, declined.as_deref().unwrap_or_default());
                continue;
            }
            let outcome = self
                .go_through_queue()
                .await
                .unwrap_or_else(|error| Outcome::Failed {
                    reason: format!("{error:#}"),
                    progress: false,
                });
            declined = None;
            retry = match outcome {
                Outcome::Done => {
                    failures = 0;
                    None
                }
                Outcome::Failed { reason, progress } => {
                    self.postpone(Status::Queued, &reason);
                    if progress {
                        failures = 0;
                    }
                    let delay = delays.get(failures).copied();
                    if delay.is_none() {
                        self.give_up();
                    }
                    failures += 1;
                    delay.map(|seconds| Instant::now() + Duration::from_secs(seconds))
                }
                Outcome::Declined(reason) => {
                    self.postpone(Status::Waiting, &reason);
                    declined = Some(reason);
                    failures = 0;
                    Some(Instant::now() + when_declined)
                }
                Outcome::Removed => return,
            };
        }
    }

    fn postpone(&self, status: Status, reason: &str) {
        if let Err(error) = self.node.db.postpone(self.peer, status, reason) {
            tracing::error!("can't update the queue: {error:#}");
        }
    }

    /// Drops the copies that were tried often enough, unless there is a history to catch up from.
    fn give_up(&self) {
        if let Err(error) = self.node.store.give_up() {
            tracing::error!("can't update the queue: {error:#}");
        }
    }

    async fn go_through_queue(&mut self) -> Result<Outcome> {
        let mut progress = false;
        // This device may have slept for longer than copies are kept.
        self.node.store.give_up_late()?;
        loop {
            let _slot = self.slots.acquire().await;
            // Read again for every item: its address, name or settings may have changed.
            let Some(peer) = self.node.db.peer(self.peer)? else {
                return Ok(Outcome::Removed);
            };
            let name = &peer.name;
            if self.announce {
                if let Err(error) = self.link.hello(&peer).await {
                    tracing::info!("{name} is not online: {error}");
                    let reason = error.to_string();
                    return Ok(Outcome::Failed { reason, progress });
                }
                tracing::info!("{name} is online");
                self.announce = false;
                progress = true;
            }
            if self.node.db.switches()?.paused {
                return Ok(Outcome::Done);
            }
            let Some(offer) = self.node.db.next_to_send(self.peer)? else {
                return Ok(Outcome::Done);
            };
            let id = &offer.id;
            let (status, reason) = match self.send(&peer, &offer).await {
                Ok(Sent::Answered(Answer::Accept | Answer::AlreadyHave)) => (Status::Sent, None),
                Ok(Sent::Answered(Answer::Deny { reason })) => {
                    tracing::debug!("{name} declined {id} for now: {reason}");
                    return Ok(Outcome::Declined(reason));
                }
                Ok(Sent::Answered(Answer::TooLarge { limit })) => {
                    let reason = format!("over the size limit of {name} ({})", Size(limit));
                    (Status::Skipped, Some(reason))
                }
                Ok(Sent::Answered(Answer::Unsupported)) => {
                    let reason = format!("{name} can't use this kind of item");
                    (Status::Skipped, Some(reason))
                }
                Ok(Sent::Answered(Answer::ClipboardOff)) => {
                    self.node.db.clipboard_is_off(self.peer)?;
                    (Status::Skipped, Some("clipboard sync is off there".into()))
                }
                Ok(Sent::Lost(reason)) => (Status::Expired, Some(reason)),
                Ok(Sent::Cancelled) => continue,
                // Sending it again would only hold up the items after it.
                Err(CallError::Refused(refusal @ Refusal::Invalid(_))) => {
                    (Status::Skipped, Some(refusal.to_string()))
                }
                Err(error) => {
                    tracing::warn!("could not send to {name}: {}", error.for_log());
                    let reason = error.to_string();
                    return Ok(Outcome::Failed { reason, progress });
                }
            };
            tracing::debug!("{id} for {name}: {}", status.name());
            self.node
                .store
                .settle(id, self.peer, status, reason.as_deref())?;
            progress = true;
        }
    }

    /// Offers an item and sends its content if the peer accepts.
    async fn send(&self, peer: &Peer, offer: &Offer) -> Result<Sent, CallError> {
        let (answer, address) = self.link.offer(peer, offer).await?;
        if answer == Answer::Accept {
            // From here on it is kept until it arrived, however long that takes.
            if !self.node.db.start_sending(&offer.id, peer.id)? {
                return Ok(Sent::Cancelled);
            }
            let (node, offer) = (self.node.clone(), offer.clone());
            let id = offer.id.clone();
            let content = tokio::task::spawn_blocking(move || payload(&node, &offer))
                .await
                .map_err(anyhow::Error::from)??;
            match content {
                Ok(content) => self.link.send_content(peer, &address, &id, content).await?,
                Err(reason) => return Ok(Sent::Lost(reason)),
            }
        }
        Ok(Sent::Answered(answer))
    }
}

/// The content of an item, or why it can't be sent any more.
fn payload(node: &Node, offer: &Offer) -> Result<Result<Payload, String>> {
    let gone = || Err("its content is gone".to_owned());
    let Some(part) = files(&offer.parts) else {
        let content = node.store.read(&offer.id)?;
        return Ok(content.map_or_else(gone, |content| Ok(Bytes::from(content).into())));
    };
    let Some(paths) = node.store.files(&offer.id)? else {
        return Ok(gone());
    };
    // Files from the history are still where the user has them.
    Ok(match Archive::of(&paths) {
        Ok(archive) if archive.part() == *part => Ok(archive.into()),
        Ok(_) => Err("its files changed in the meantime".into()),
        Err(error) => Err(format!("{error:#}")),
    })
}

enum Sent {
    Answered(Answer),
    /// The content can't be sent any more, and why.
    Lost(String),
    /// It isn't meant to be sent any more.
    Cancelled,
}

#[cfg(test)]
mod tests {
    use tokio::time::sleep;

    use super::*;
    use crate::config::{Config, Home};
    use crate::db::NewPeer;
    use crate::history::Filter;
    use crate::protocol::{Format, Part};
    use crate::util::now_ms;

    /// A peer that records when it is contacted, in seconds since the start.
    struct FakeLink {
        start: Instant,
        answer: Mutex<Option<Answer>>,
        tried: Mutex<Vec<u64>>,
        received: Mutex<Vec<Bytes>>,
    }

    impl FakeLink {
        /// `None` means that it can't be reached.
        fn answer(&self, answer: Option<Answer>) {
            *self.answer.lock().unwrap() = answer;
        }

        fn tried(&self) -> Vec<u64> {
            std::mem::take(&mut self.tried.lock().unwrap())
        }

        fn received(&self) -> Vec<Bytes> {
            std::mem::take(&mut self.received.lock().unwrap())
        }

        fn contact(&self) -> Result<Answer, CallError> {
            let seconds = self.start.elapsed().as_secs();
            self.tried.lock().unwrap().push(seconds);
            let answer = self.answer.lock().unwrap().clone();
            answer.ok_or_else(|| CallError::Unreachable("asleep".into()))
        }
    }

    impl Link for FakeLink {
        async fn hello(&self, _: &Peer) -> Result<(), CallError> {
            self.contact().map(drop)
        }

        async fn offer(&self, _: &Peer, _: &Offer) -> Result<(Answer, String), CallError> {
            self.contact().map(|answer| (answer, "first".into()))
        }

        async fn send_content(
            &self,
            _: &Peer,
            address: &str,
            _: &str,
            content: Payload,
        ) -> Result<(), CallError> {
            assert_eq!(address, "first");
            let Payload::Data(content) = content else {
                panic!("these tests only copy text");
            };
            self.received.lock().unwrap().push(content);
            Ok(())
        }
    }

    struct Setup {
        _temp: tempfile::TempDir,
        node: Arc<Node>,
        link: Arc<FakeLink>,
        events: UnboundedSender<Event>,
        copies: i64,
    }

    impl Setup {
        fn new() -> Self {
            let setup = Self::without_history();
            setup.node.store.start_history(None).unwrap();
            setup
        }

        fn without_history() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let home = Home::open(Some(temp.path().join("home"))).unwrap();
            Config::set(&home, "name", "here").unwrap();
            let node = Arc::new(Node::open(&home).unwrap());
            let peer = NewPeer {
                key: &[1; 32],
                name: "laptop",
                encryption: true,
                clipboard: true,
                max_item_size: 100,
                typed_address: None,
                addresses: &[],
                taken: &[],
            };
            node.db.save_peer(&peer).unwrap();
            node.store.set_clipboard(true).unwrap();
            let link = Arc::new(FakeLink {
                start: Instant::now(),
                answer: Mutex::default(),
                tried: Mutex::default(),
                received: Mutex::default(),
            });
            let (events, receiver) = unbounded_channel();
            let worker = Worker {
                peer: node.db.peers().unwrap()[0].id,
                node: node.clone(),
                link: link.clone(),
                slots: Arc::new(Semaphore::new(1)),
                announce: false,
            };
            tokio::spawn(worker.run(receiver));
            Self {
                _temp: temp,
                node,
                link,
                events,
                copies: 0,
            }
        }

        fn copy(&mut self, text: &str) {
            self.copy_from(text, now_ms());
        }

        fn copy_from(&mut self, text: &str, copied_at: i64) {
            self.copies += 1;
            let offer = Offer {
                id: format!("item{}", self.copies),
                copied_at,
                parts: vec![Part::data(Format::Text, text.len() as u64)],
                manual: false,
            };
            self.node.store.add_copy(&offer, text.as_bytes()).unwrap();
            self.tell(Event::Copied);
        }

        fn tell(&self, event: Event) {
            self.events.send(event).unwrap();
        }

        /// The status and reason of every item, oldest first.
        fn statuses(&self) -> Vec<(String, String)> {
            let entries = self.node.store.entries(&Filter::default()).unwrap();
            let deliveries = entries.into_iter().rev().flat_map(|entry| entry.to);
            deliveries
                .map(|delivery| (delivery.status, delivery.reason.unwrap_or_default()))
                .collect()
        }
    }

    async fn after(seconds: u64) {
        // A little more, so everything due at that moment is done.
        sleep(Duration::from_millis(seconds * 1000 + 1)).await;
    }

    #[tokio::test(start_paused = true)]
    async fn an_unreachable_peer_is_tried_less_and_less_often() {
        let mut setup = Setup::new();
        setup.copy("one");
        after(10_000).await;
        assert_eq!(setup.link.tried(), [0, 2, 7, 22, 52, 112]);
        let expected = ("queued".into(), "can't reach it (asleep)".into());
        assert_eq!(setup.statuses(), [expected]);

        // A new copy starts over, in the middle of a round too.
        setup.copy("two");
        after(10).await;
        setup.copy("three");
        after(10_000).await;
        let times = [0, 2, 7, 10, 12, 17, 32, 62, 122].map(|time| time + 10_000);
        assert_eq!(setup.link.tried(), times);

        // It announces itself.
        setup.link.answer(Some(Answer::Accept));
        setup.tell(Event::Online);
        after(1).await;
        assert_eq!(setup.link.received(), ["one", "two", "three"]);
        assert!(setup.statuses().iter().all(|(status, _)| status == "sent"));
        setup.link.tried();
        after(100_000).await;
        assert!(setup.link.tried().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn being_declined_causes_no_retries() {
        let mut setup = Setup::new();
        let reason = "low battery".to_owned();
        setup.link.answer(Some(Answer::Deny { reason }));
        setup.copy("one");
        after(600).await;
        setup.copy("two");
        after(600).await;
        // Only the first item was offered, once.
        assert_eq!(setup.link.tried(), [0]);
        let waiting = ("waiting".to_owned(), "low battery".to_owned());
        assert_eq!(setup.statuses(), [waiting.clone(), waiting]);
        // The fallback, in case the peer's announcement is lost.
        after(3600 * 2 - 1200).await;
        assert_eq!(setup.link.tried(), [3600, 7200]);

        setup.link.answer(Some(Answer::Accept));
        setup.tell(Event::Online);
        after(1).await;
        assert_eq!(setup.link.received(), ["one", "two"]);
    }

    #[tokio::test(start_paused = true)]
    async fn announcing_is_retried_and_pausing_holds_the_queue() {
        let mut setup = Setup::new();
        setup.tell(Event::Announce);
        after(3).await;
        setup.node.db.set_paused(true).unwrap();
        setup.link.answer(Some(Answer::Accept));
        setup.copy("one");
        after(10_000).await;
        // The announcement got through with the copy. The copy itself did not.
        assert_eq!(setup.link.tried(), [0, 2, 3]);
        assert!(setup.link.received().is_empty());
        setup.node.db.set_paused(false).unwrap();
        setup.tell(Event::Announce);
        after(1).await;
        assert_eq!(setup.link.received(), ["one"]);
    }

    #[tokio::test(start_paused = true)]
    async fn an_item_the_peer_cannot_take_does_not_hold_up_the_next() {
        let mut setup = Setup::new();
        setup.link.answer(Some(Answer::TooLarge { limit: 2 }));
        setup.copy("one");
        after(1).await;
        setup.link.answer(Some(Answer::Accept));
        setup.copy("2");
        after(1).await;
        assert_eq!(setup.link.received(), ["2"]);
        let skipped = "over the size limit of laptop (2B)".to_owned();
        let expected = [("skipped".into(), skipped), ("sent".into(), String::new())];
        assert_eq!(setup.statuses(), expected);
    }

    #[tokio::test(start_paused = true)]
    async fn without_a_history_a_copy_is_dropped_after_the_last_try() {
        let mut setup = Setup::without_history();
        let left = |setup: &Setup| {
            let db = setup.node.db.lock();
            db.query_row("SELECT count(*) FROM deliveries", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap()
        };
        // As if it was copied when the tries started. Only the clock of the test is fast.
        setup.copy_from("one", now_ms() - 112_001);
        after(111).await;
        assert_eq!(left(&setup), 1);
        after(2).await;
        assert_eq!(setup.link.tried(), [0, 2, 7, 22, 52, 112]);
        assert_eq!(left(&setup), 0);

        // One that arrives with a retry is gone from here too.
        setup.copy("two");
        after(3).await;
        setup.link.answer(Some(Answer::Accept));
        after(10).await;
        assert_eq!(setup.link.received(), ["two"]);
        assert_eq!(left(&setup), 0);
        assert!(setup.statuses().is_empty());
        // Another reason for not getting it in time, like a long sleep.
        setup.copy_from("three", now_ms() - 200_000);
        after(1).await;
        assert!(setup.link.received().is_empty());
        assert_eq!(left(&setup), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_peer_that_turned_clipboard_sync_off_gets_no_more_copies() {
        let mut setup = Setup::new();
        setup.link.answer(Some(Answer::ClipboardOff));
        setup.copy("one");
        after(1).await;
        assert_eq!(setup.statuses()[0].0, "skipped");
        assert!(!setup.node.db.peers().unwrap()[0].clipboard);
        setup.copy("two");
        after(10_000).await;
        assert_eq!(setup.link.tried(), [0]);
    }
}

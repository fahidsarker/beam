//! Whole copies of ipclip talking to each other, with fake clipboards and temporary folders.

mod catching_up;
mod pairing;
mod requests;
mod syncing;

use std::sync::Arc;
use std::time::Duration;

use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::time::{Instant, sleep};

use crate::client::Client;
use crate::clipboard::fake::FakeClipboard;
use crate::config::{Config, Home};
use crate::control::{Ask, Code, Connection};
use crate::daemon::Daemon;
use crate::db::{Peer, Saved};
use crate::health::fake::FakeMachine;
use crate::node::Node;

/// Long enough for a change to be noticed and sent, when checking that nothing happens.
const QUIET: Duration = Duration::from_millis(600);

struct TestDevice {
    clipboard: FakeClipboard,
    machine: FakeMachine,
    daemon: Daemon,
    node: Arc<Node>,
    home: Home,
    _folder: TempDir,
}

impl TestDevice {
    async fn start(name: &str, settings: &[(&str, &str)]) -> Self {
        let folder = tempfile::tempdir().unwrap();
        let home = Home::open(Some(folder.path().join("home"))).unwrap();
        for (key, value) in [
            ("name", name),
            ("listen", "127.0.0.1"),
            ("addresses", "127.0.0.1"),
            ("poll_interval_ms", "100"),
            ("replay_interval_ms", "20"),
            ("replay_pause_seconds", "1"),
        ]
        .iter()
        .chain(settings)
        {
            Config::set(&home, key, value).unwrap();
        }
        let clipboard = FakeClipboard::default();
        let machine = FakeMachine::default();
        let (daemon, node) = run(&home, &clipboard, &machine).await;
        Self {
            daemon,
            node,
            clipboard,
            machine,
            home,
            _folder: folder,
        }
    }

    /// Stops the background program and starts it on another port, after changing settings.
    async fn restart(&mut self, settings: &[(&str, &str)]) {
        self.stop().await;
        for (key, value) in settings {
            Config::set(&self.home, key, value).unwrap();
        }
        (self.daemon, self.node) = run(&self.home, &self.clipboard, &self.machine).await;
    }

    async fn stop(&mut self) {
        self.daemon.stop().await;
    }

    fn node(&self) -> &Arc<Node> {
        &self.node
    }

    fn address(&self) -> String {
        format!("127.0.0.1:{}", self.node().port)
    }

    fn client(&self) -> Client {
        Client::new(self.node().clone()).unwrap()
    }

    /// This device's record of a peer.
    fn peer(&self, name: &str) -> Peer {
        let peers = self.node().db.peers().unwrap();
        peers.into_iter().find(|peer| peer.name == name).unwrap()
    }

    fn set_addresses(&self, peer: &str, addresses: &[&str]) {
        let addresses: Vec<_> = addresses.iter().map(|a| a.to_string()).collect();
        self.node().db.set_addresses(peer, &addresses).unwrap();
    }

    async fn show_code(&self) -> (Connection, String) {
        let mut connection = Connection::open(&self.home).await.unwrap().unwrap();
        connection.send(&Ask::Pair).await.unwrap();
        let shown: Code = connection.receive().await.unwrap();
        (connection, shown.code)
    }

    /// Pairs like the commands do, with the code shown on `host`.
    async fn pair_with(&self, host: &Self) -> (Saved, Saved) {
        let (mut connection, code) = host.show_code().await;
        let here = self.client().pair(&host.address(), &code).await.unwrap();
        let there: Result<Saved, String> = connection.receive().await.unwrap();
        (here, there.unwrap())
    }

    async fn receives(&self, text: &str) {
        eventually(&format!("receiving {:.30}", text), || {
            self.clipboard.written().iter().any(|item| item == text)
        })
        .await;
    }
}

async fn run(home: &Home, clipboard: &FakeClipboard, machine: &FakeMachine) -> (Daemon, Arc<Node>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut node = Node::open(home).unwrap();
    node.port = listener.local_addr().unwrap().port();
    let node = Arc::new(node);
    let clipboard = Box::new(clipboard.clone());
    let machine = Box::new(machine.clone());
    let daemon = Daemon::start(home, node.clone(), listener, clipboard, machine).await;
    (daemon.unwrap(), node)
}

async fn eventually(what: &str, check: impl Fn() -> bool) {
    let start = Instant::now();
    while !check() {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "{what} took too long"
        );
        sleep(Duration::from_millis(20)).await;
    }
}

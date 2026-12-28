//! Whole copies of beam talking to each other, with fake clipboards and temporary folders.

mod add_ons;
mod always_receiving;
mod browsing;
mod catching_up;
mod changing;
mod memory;
mod mirrors;
mod names;
mod no_desktop;
mod pairing;
mod pieces;
mod proxy;
mod requests;
mod serving;
mod syncing;
mod transfers;
mod uploading;
mod urls;

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Result, bail};
use ring::digest::{SHA256, digest};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::time::{Instant, sleep};

use crate::client::Client;
use crate::clipboard::fake::FakeClipboard;
use crate::config::{Config, Home};
use crate::content::files::contents;
use crate::control::{Ask, Code, Connection};
use crate::daemon::Daemon;
use crate::db::{Peer, Saved};
use crate::health::fake::FakeMachine;
use crate::history::{Entry, Filter};
use crate::node::Node;
use crate::service::Service;
use crate::store::Store;

/// Outside the range that the system picks from, so that no other test gets it.
pub fn free_port() -> u16 {
    static NEXT: AtomicU16 = AtomicU16::new(20_000);
    loop {
        let port = NEXT.fetch_add(1, Ordering::Relaxed);
        if let Ok(listener) = std::net::TcpListener::bind(("127.0.0.1", port)) {
            close(listener);
            return port;
        }
    }
}

/// Closes a port. A program that another test starts right now can have it too for a moment.
pub fn close(listener: std::net::TcpListener) {
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    // Opening it again to find out would only make another one that can be copied.
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Long enough for a change to be noticed and sent, when checking that nothing happens.
const QUIET: Duration = Duration::from_millis(600);

pub struct TestDevice {
    pub clipboard: FakeClipboard,
    machine: FakeMachine,
    daemon: Daemon,
    node: Arc<Node>,
    /// Made once, because that takes a while on Linux, which reads all certificates.
    client: OnceLock<Arc<Client>>,
    pub home: Home,
    _folder: TempDir,
}

impl TestDevice {
    /// Syncs its clipboard and keeps a history, so that tests can see what happened.
    pub async fn start(name: &str, settings: &[(&str, &str)]) -> Self {
        Self::start_with(name, settings, |store| {
            store.set_clipboard(true).unwrap();
            store.start_history(None).unwrap();
        })
        .await
    }

    /// Like after installing it: without clipboard sync and history.
    pub async fn start_plain(name: &str, settings: &[(&str, &str)]) -> Self {
        Self::start_with(name, settings, |_| {}).await
    }

    async fn start_with(
        name: &str,
        settings: &[(&str, &str)],
        prepare: impl FnOnce(&Store),
    ) -> Self {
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
        prepare(&Node::open(&home).unwrap().store);
        let clipboard = FakeClipboard::default();
        let machine = FakeMachine::default();
        let (daemon, node) = run(&home, &clipboard, &machine).await;
        Self {
            daemon,
            node,
            client: OnceLock::new(),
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
        self.client = OnceLock::new();
    }

    pub async fn stop(&mut self) {
        self.daemon.stop().await;
    }

    pub fn node(&self) -> &Arc<Node> {
        &self.node
    }

    pub fn address(&self) -> String {
        format!("127.0.0.1:{}", self.node().port)
    }

    fn client(&self) -> &Arc<Client> {
        self.client
            .get_or_init(|| Arc::new(Client::new(self.node().clone()).unwrap()))
    }

    /// This device's record of a peer.
    pub fn peer(&self, name: &str) -> Peer {
        let peers = self.node().db.peers().unwrap();
        peers.into_iter().find(|peer| peer.name == name).unwrap()
    }

    fn set_addresses(&self, peer: &str, addresses: &[&str]) {
        let addresses: Vec<_> = addresses.iter().map(|a| a.to_string()).collect();
        self.node().db.set_addresses(peer, &addresses).unwrap();
    }

    pub async fn show_code(&self) -> (Connection, String) {
        let mut connection = Connection::open(&self.home).await.unwrap().unwrap();
        connection.send(&Ask::Pair).await.unwrap();
        let shown: Code = connection.receive().await.unwrap();
        (connection, shown.code)
    }

    /// Pairs like the commands do, with the code shown on `host`.
    pub async fn pair_with(&self, host: &Self) -> (Saved, Saved) {
        let (mut connection, code) = host.show_code().await;
        let here = self.client().pair(&host.address(), &code).await.unwrap();
        let there: Result<Saved, String> = connection.receive().await.unwrap();
        (here, there.unwrap())
    }

    /// Runs one step of a command that talks to the background program.
    async fn ask<T: serde::de::DeserializeOwned>(&self, ask: &Ask) -> T {
        let mut connection = Connection::open(&self.home).await.unwrap().unwrap();
        connection.send(ask).await.unwrap();
        connection.receive().await.unwrap()
    }

    /// The history, newest first.
    fn entries(&self) -> Vec<Entry> {
        self.node.store.entries(&Filter::default()).unwrap()
    }

    /// The content that is kept in files.
    fn kept(&self) -> Vec<PathBuf> {
        contents(&self.home.content()).unwrap()
    }

    pub async fn receives(&self, text: &str) {
        eventually(&format!("receiving {:.30}", text), || {
            self.clipboard.written().iter().any(|item| item == text)
        })
        .await;
    }
}

/// For commands that must not change what runs on this computer.
pub struct NoService;

impl Service for NoService {
    fn start(&self) -> Result<String> {
        bail!("not in tests")
    }

    fn stop(&self) -> Result<bool> {
        Ok(false)
    }
}

/// Everything about a file or folder that has to survive: names, permissions, times, links and
/// content.
pub fn describe(path: &Path) -> Vec<String> {
    let details = fs::symlink_metadata(path).unwrap();
    let name = path.file_name().unwrap().to_string_lossy();
    if details.is_symlink() {
        let target = fs::read_link(path).unwrap();
        return vec![format!("{name} -> {}", target.display())];
    }
    let mut lines = vec![format!(
        "{name} {:o} {}",
        details.mode() & 0o777,
        details.mtime()
    )];
    if details.is_dir() {
        for path in contents(path).unwrap() {
            let inside = describe(&path);
            lines.extend(inside.iter().map(|line| format!("{name}/{line}")));
        }
    } else {
        let content = fs::read(path).unwrap();
        lines.push(hex::encode(digest(&SHA256, &content)));
    }
    lines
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

pub async fn eventually(what: &str, check: impl Fn() -> bool) {
    let start = Instant::now();
    while !check() {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "{what} took too long"
        );
        sleep(Duration::from_millis(20)).await;
    }
}

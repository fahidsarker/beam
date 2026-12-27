//! The background program: watches the clipboard, answers peers and commands.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::task::JoinSet;

use crate::cleanup;
use crate::client::Client;
use crate::clipboard::replay::Replay;
use crate::clipboard::{Board, Clipboard, Copied};
use crate::config::{Home, Size};
use crate::control;
use crate::delivery::{Delivery, Event};
use crate::health::{Health, Machine};
use crate::node::Node;
use crate::presence;
use crate::protocol::Offer;
use crate::server::Server;
use crate::util;

/// The log is emptied at startup once it is larger than this.
const MAX_LOG: u64 = 5_000_000;

/// A running background program. Dropping it stops everything.
pub struct Daemon {
    tasks: JoinSet<Result<()>>,
}

impl Daemon {
    pub async fn start(
        home: &Home,
        node: Arc<Node>,
        listener: TcpListener,
        clipboard: Box<dyn Clipboard>,
        machine: Box<dyn Machine>,
    ) -> Result<Self> {
        let commands = control::listen(home).await?;
        let client = Arc::new(Client::new(node.clone())?);
        let (board, copies) = Board::new(clipboard);
        let board = Arc::new(board);
        let replay = Arc::new(Replay::new(node.clone(), board.clone()));
        let health = Arc::new(Health::new(node.clone(), machine));
        let delivery = Arc::new(Delivery::new(node.clone(), client));
        let server = Arc::new(Server::new(
            node.clone(),
            health.clone(),
            delivery.clone(),
            replay.clone(),
        ));
        let parts = control::Parts {
            node: node.clone(),
            server: server.clone(),
            delivery: delivery.clone(),
            replay: replay.clone(),
        };

        let mut tasks = JoinSet::new();
        let router = server.router();
        tasks.spawn(async move { Ok(axum::serve(listener, router).await?) });
        tasks.spawn(control::serve(commands, parts));
        tasks.spawn(send_copies(
            node.clone(),
            delivery.clone(),
            replay.clone(),
            copies,
        ));
        tasks.spawn(replay.run());
        tasks.spawn(health.watch(delivery.clone()));
        tasks.spawn(presence::announce(delivery));
        tasks.spawn(cleanup::daily(node.clone()));
        board.watch(Duration::from_millis(node.config.poll_interval_ms));
        Ok(Self { tasks })
    }

    #[cfg(test)]
    pub async fn stop(&mut self) {
        self.tasks.shutdown().await;
    }

    /// Returns when a part of the program fails.
    pub async fn wait(&mut self) -> Result<()> {
        match self.tasks.join_next().await {
            Some(result) => result?,
            None => Ok(()),
        }
    }
}

async fn send_copies(
    node: Arc<Node>,
    delivery: Arc<Delivery>,
    replay: Arc<Replay>,
    mut copies: UnboundedReceiver<Copied>,
) -> Result<()> {
    while let Some(copied) = copies.recv().await {
        let node = node.clone();
        match tokio::task::spawn_blocking(move || keep_copy(&node, copied)).await? {
            Ok(()) => delivery.tell_all(Event::Copied),
            Err(error) => tracing::error!("can't send a copied item: {error:#}"),
        }
        // It waits less for a copy that it can put back.
        replay.wake();
    }
    Ok(())
}

/// Queues a copied item for every peer.
fn keep_copy(node: &Node, copied: Copied) -> Result<()> {
    let offer = Offer {
        id: hex::encode(util::random::<16>()),
        copied_at: copied.at,
        parts: copied.content.parts(),
        manual: false,
    };
    let (size, limit) = (offer.size(), node.config.max_item_size);
    if size > limit.0 {
        tracing::warn!(
            "a copied item was not sent: {} is over the {limit} limit",
            Size(size)
        );
        return Ok(());
    }
    let kind = copied.content.kind();
    if !node
        .cache
        .add_copy(&offer, kind, &copied.content.into_bytes())?
    {
        tracing::warn!("a copied item was not sent: the cache is full");
    }
    Ok(())
}

/// Runs the background program until it is told to stop.
pub async fn run(home: &Home) -> Result<()> {
    let log = util::private_file(&home.log())?;
    if log.metadata()?.len() > MAX_LOG {
        log.set_len(0)?;
    }
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_target(false)
        .with_writer(std::io::stderr)
        .init();
    let node = Arc::new(Node::open(home)?);
    let place = (node.config.listen, node.config.port);
    let listener = TcpListener::bind(place)
        .await
        .with_context(|| format!("can't listen on port {}", node.config.port))?;
    let clipboard = Box::new(crate::clipboard::macos::MacClipboard::new()?);
    let mut terminate = signal(SignalKind::terminate())?;
    let machine = Box::new(crate::health::macos::Mac);
    let mut daemon = Daemon::start(home, node, listener, clipboard, machine).await?;
    tracing::info!("ipclip {} is running", env!("CARGO_PKG_VERSION"));
    tokio::select! {
        result = daemon.wait() => result?,
        _ = terminate.recv() => {}
        result = tokio::signal::ctrl_c() => result?,
    }
    tracing::info!("ipclip stopped");
    Ok(())
}

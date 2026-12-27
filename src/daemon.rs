//! The background program: watches the clipboard, answers peers and commands.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::Semaphore;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::task::JoinSet;

use crate::client::Client;
use crate::clipboard::{Board, Clipboard, Copied};
use crate::config::{Home, Size};
use crate::control;
use crate::db::Item;
use crate::delivery::{Delivery, Outgoing};
use crate::node::Node;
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
    ) -> Result<Self> {
        let commands = control::listen(home).await?;
        let client = Arc::new(Client::new(node.clone())?);
        let (board, copies) = Board::new(clipboard);
        let board = Arc::new(board);
        let server = Arc::new(Server::new(node.clone(), board.clone()));
        let delivery = Delivery::new(node.clone(), client.clone());

        let mut tasks = JoinSet::new();
        let router = server.clone().router();
        tasks.spawn(async move { Ok(axum::serve(listener, router).await?) });
        tasks.spawn(control::serve(commands, node.clone(), server));
        tasks.spawn(send_copies(node.clone(), delivery, copies));
        announce(&node, &client)?;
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

/// Tells every peer that this device is online.
fn announce(node: &Node, client: &Arc<Client>) -> Result<()> {
    let slots = Arc::new(Semaphore::new(node.config.max_concurrent_peers));
    for peer in node.db.peers()? {
        let (client, slots) = (client.clone(), slots.clone());
        tokio::spawn(async move {
            let _slot = slots.acquire().await;
            match client.hello(&peer).await {
                Ok(()) => tracing::info!("{} is online", peer.name),
                Err(error) => tracing::info!("{} is not online: {error}", peer.name),
            }
        });
    }
    Ok(())
}

async fn send_copies(
    node: Arc<Node>,
    delivery: Delivery,
    mut copies: UnboundedReceiver<Copied>,
) -> Result<()> {
    while let Some(copied) = copies.recv().await {
        if let Err(error) = send_copy(&node, &delivery, copied) {
            tracing::error!("can't send a copied item: {error:#}");
        }
    }
    Ok(())
}

fn send_copy(node: &Node, delivery: &Delivery, copied: Copied) -> Result<()> {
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
    node.db.add_item(&Item {
        id: &offer.id,
        from_peer: None,
        kind: copied.content.kind(),
        size,
        copied_at: copied.at,
    })?;
    let content = copied.content.into_bytes().into();
    delivery.send_to_all(Outgoing { offer, content })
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
    let mut daemon = Daemon::start(home, node, listener, clipboard).await?;
    tracing::info!("ipclip {} is running", env!("CARGO_PKG_VERSION"));
    tokio::select! {
        result = daemon.wait() => result?,
        _ = terminate.recv() => {}
        result = tokio::signal::ctrl_c() => result?,
    }
    tracing::info!("ipclip stopped");
    Ok(())
}

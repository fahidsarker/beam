//! The background program: watches the clipboard, answers peers and commands.

use std::ffi::OsStr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::task::{JoinHandle, JoinSet, spawn_blocking};
use tokio::time::timeout;

use crate::cleanup;
use crate::client::Client;
use crate::clipboard::replay::Replay;
use crate::clipboard::{Board, Clipboard, Content, Copied, SystemClipboard};
use crate::config::Home;
use crate::content::files::{self, Snapshot};
use crate::control;
use crate::delivery::{Delivery, Event};
use crate::health::{Health, Machine, ThisMachine};
use crate::node::Node;
use crate::presence;
use crate::protocol::Offer;
use crate::receiving::Inbox;
use crate::server::Server;
use crate::serving::Serving;
use crate::store::Keep;
use crate::{util, words};

/// The log is emptied at startup once it is larger than this.
const MAX_LOG: u64 = 5_000_000;

/// How long copied files may take to be read. It takes forever if macOS asks for permission and
/// nobody answers, or if a network share is gone, and later copies have to wait.
const FILE_ACCESS: Duration = Duration::from_secs(30);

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
        let inbox = Arc::new(Inbox::default());
        let serving = Arc::new(Serving::new(home, node.clone()));
        node.store.recover()?;
        let server = Arc::new(Server::new(
            node.clone(),
            health.clone(),
            delivery.clone(),
            replay.clone(),
            inbox.clone(),
            serving.clone(),
        ));
        let parts = control::Parts {
            config: home.config().to_owned(),
            node: node.clone(),
            server: server.clone(),
            delivery: delivery.clone(),
            replay: replay.clone(),
            board: board.clone(),
            health: health.clone(),
            inbox,
            serving: serving.clone(),
        };

        let mut tasks = JoinSet::new();
        let router = server.router();
        tasks.spawn(async move { Ok(axum::serve(listener, router).await?) });
        tasks.spawn(control::serve(commands, parts));
        tasks.spawn(send_copies(
            node.clone(),
            health.clone(),
            delivery.clone(),
            replay.clone(),
            copies,
        ));
        tasks.spawn(replay.run());
        tasks.spawn(health.watch(delivery.clone()));
        tasks.spawn(presence::announce(delivery));
        tasks.spawn(serving.close_old());
        tasks.spawn(cleanup::daily(node.clone()));
        tasks.spawn(cleanup::give_up(node.clone()));
        let is_on = node.db.switches()?.clipboard;
        // Looking at the clipboard can take a while.
        let turned = board.clone();
        spawn_blocking(move || turned.turn(is_on)).await?;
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
    health: Arc<Health>,
    delivery: Arc<Delivery>,
    replay: Arc<Replay>,
    mut copies: UnboundedReceiver<Copied>,
) -> Result<()> {
    while let Some(copied) = copies.recv().await {
        match keep_copy(node.clone(), health.clone(), copied).await {
            Ok(()) => delivery.tell_all(Event::Copied),
            Err(error) => tracing::error!("can't send a copied item: {error:#}"),
        }
        // It waits less for a copy that it can put back.
        replay.wake();
    }
    Ok(())
}

/// Queues a copied item for every peer.
async fn keep_copy(node: Arc<Node>, health: Arc<Health>, copied: Copied) -> Result<()> {
    let at = copied.at;
    match copied.content {
        Content::Data(formats) => {
            spawn_blocking(move || {
                let offer = Offer::new(at, formats.parts(), false);
                let limit = node.config.max_item_size;
                if offer.size() > limit.0 {
                    return skip(&node, &offer, &files::over_limit(limit));
                }
                if let Some(reason) = health.space_problem(offer.size())? {
                    return skip(&node, &offer, reason);
                }
                node.store.add_copy(&offer, &formats.into_bytes()[..])
            })
            .await?
        }
        Content::Files(paths) => {
            let (keeper, copied) = (node.clone(), paths.clone());
            let snapshot = spawn_blocking(move || {
                let limit = keeper.config.max_item_size;
                files::snapshot(&keeper.store, &copied, limit, |size| {
                    health.space_problem(size)
                })
            });
            let snapshot = in_time(snapshot, &paths, FILE_ACCESS).await?;
            spawn_blocking(move || {
                for (part, reason) in snapshot.left_out {
                    skip(&node, &Offer::new(at, vec![part], false), &reason)?;
                }
                match snapshot.kept {
                    // Added last, so it counts as what is on the clipboard.
                    Some((draft, part)) => {
                        let offer = Offer::new(at, vec![part], false);
                        node.store.add_copy(&offer, Keep::Files(draft))
                    }
                    None => Ok(()),
                }
            })
            .await?
        }
    }
}

/// Gives up on a snapshot that takes too long, so that it can't hold up later copies.
async fn in_time(
    snapshot: JoinHandle<Result<Snapshot>>,
    paths: &[PathBuf],
    limit: Duration,
) -> Result<Snapshot> {
    // If it finishes later after all, it is dropped, which removes its files.
    if let Ok(snapshot) = timeout(limit, snapshot).await {
        return snapshot?;
    }
    let names: Vec<_> = paths.iter().filter_map(|path| path.file_name()).collect();
    let names: Vec<_> = names.into_iter().map(OsStr::to_owned).collect();
    Ok(Snapshot {
        kept: None,
        left_out: vec![(files::named(&names, 0), words::SLOW_FILE.into())],
    })
}

fn skip(node: &Node, offer: &Offer, reason: &str) -> Result<()> {
    // The reason can contain a file name, which doesn't belong in the log.
    tracing::debug!("a copied item was not sent");
    node.store.add_skipped(offer, reason)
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
    let clipboard = Box::new(SystemClipboard::default());
    let mut terminate = signal(SignalKind::terminate())?;
    let machine = Box::new(ThisMachine);
    let mut daemon = Daemon::start(home, node, listener, clipboard, machine).await?;
    tracing::info!("beam {} is running", env!("CARGO_PKG_VERSION"));
    tokio::select! {
        result = daemon.wait() => result?,
        _ = terminate.recv() => {}
        result = tokio::signal::ctrl_c() => result?,
    }
    tracing::info!("beam stopped");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::eventually;

    #[tokio::test]
    async fn files_that_nobody_allows_to_be_read_are_given_up() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home::open(Some(temp.path().join("home"))).unwrap();
        let node = Arc::new(Node::open(&home).unwrap());
        let path = temp.path().join("report.pdf");
        std::fs::write(&path, "x").unwrap();
        let paths = [path];
        let (answer, answered) = std::sync::mpsc::channel();
        let (keeper, copied) = (node.clone(), paths.to_vec());
        let snapshot = spawn_blocking(move || {
            answered.recv()?;
            let limit = keeper.config.max_item_size;
            files::snapshot(&keeper.store, &copied, limit, |_| Ok(None))
        });
        let given_up = in_time(snapshot, &paths, Duration::from_millis(10)).await;
        let given_up = given_up.unwrap();
        assert!(given_up.kept.is_none());
        let (part, reason) = &given_up.left_out[0];
        assert_eq!(part.name.as_deref(), Some("report.pdf"));
        assert_eq!(reason, words::SLOW_FILE);

        // The user allows it later. The copy is not needed any more.
        answer.send(()).unwrap();
        drop(answer);
        eventually("removing the late copy", || {
            Arc::strong_count(&node) == 1
                && files::contents(node.store.folder()).unwrap().is_empty()
        })
        .await;
    }
}

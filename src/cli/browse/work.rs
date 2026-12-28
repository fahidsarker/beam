//! Does what the view asks for, while the view stays usable.

use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail, ensure};
use crossterm::event::KeyEvent;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::task::{AbortHandle, JoinHandle, spawn_blocking};
use tokio::time::sleep;

use super::folder::{Folder, Item};
use super::view::{Content, Job, News, Order, Problem, Side, View, Work, text};
use crate::cli::{count, fetch, send};
use crate::client::{CallError, Client};
use crate::content::archive::Archive;
use crate::content::files::ADD_FORCE;
use crate::db::Peer;
use crate::node::Node;
use crate::protocol::{Counted, FileProblem};
use crate::serving::{MAX_ENTRIES, describe, is_temporary, start_of};

/// How long something has to stay selected before it is loaded for the preview.
const PAUSE: Duration = Duration::from_millis(150);

/// The view with everything that runs behind it, but without a terminal.
pub struct Browser {
    pub view: View,
    link: Arc<PeerLink>,
    sender: UnboundedSender<News>,
    news: UnboundedReceiver<News>,
    preview: Option<AbortHandle>,
    jobs: UnboundedSender<(usize, Arc<Job>)>,
    transferring: JoinHandle<()>,
}

struct PeerLink {
    node: Arc<Node>,
    client: Arc<Client>,
    peer: Peer,
}

impl Browser {
    /// `path` is where to start on the peer, and `here` on this device.
    pub fn new(node: Arc<Node>, client: Arc<Client>, peer: Peer, path: &str, here: &Path) -> Self {
        let view = View::new(&peer.name, path.into(), here.into());
        Self::with(view, node, client, peer)
    }

    /// To choose the folder of the peer that this is uploaded into.
    pub fn picking(node: Arc<Node>, client: Arc<Client>, peer: Peer, what: String) -> Self {
        let view = View::picking(&peer.name, what);
        Self::with(view, node, client, peer)
    }

    fn with(view: View, node: Arc<Node>, client: Arc<Client>, peer: Peer) -> Self {
        let (sender, news) = unbounded_channel();
        let (jobs, waiting) = unbounded_channel();
        let link = Arc::new(PeerLink { node, client, peer });
        let transferring = tokio::spawn(link.clone().transfer_all(waiting, sender.clone()));
        let mut browser = Self {
            view,
            link,
            sender,
            news,
            preview: None,
            jobs,
            transferring,
        };
        browser.obey();
        browser
    }

    pub fn press(&mut self, key: KeyEvent) {
        self.view.press(key);
        self.obey();
    }

    /// Waits until something is done, and shows it.
    pub async fn next(&mut self) {
        // There is always one more sender, so this doesn't end.
        if let Some(news) = self.news.recv().await {
            self.view.hear(news);
            self.obey();
        }
    }

    /// Stops what is still running, and removes what arrived only partly.
    pub async fn close(self) {
        self.view.stop_transfers();
        drop(self.jobs);
        let _ = self.transferring.await;
    }

    fn obey(&mut self) {
        for order in self.view.take_orders() {
            let (link, sender) = (self.link.clone(), self.sender.clone());
            // Nobody listens any more once the view is closed.
            let tell = move |news| drop(sender.send(news));
            match order {
                Order::List { side, path, ticket } => {
                    tokio::spawn(async move {
                        let result = link.list(side, &path).await;
                        tell(News::Listed { ticket, result });
                    });
                }
                Order::Preview {
                    side,
                    path,
                    is_folder,
                    ticket,
                } => {
                    let loading = tokio::spawn(async move {
                        sleep(PAUSE).await;
                        let content = link.preview(side, &path, is_folder).await;
                        tell(News::Previewed { ticket, content });
                    });
                    // Only the last one is of use.
                    if let Some(before) = self.preview.replace(loading.abort_handle()) {
                        before.abort();
                    }
                }
                Order::Count { paths, ticket } => {
                    tokio::spawn(async move {
                        let result = link.count(&paths).await;
                        tell(News::Counted { ticket, result });
                    });
                }
                Order::Change { requests, done } => {
                    tokio::spawn(async move {
                        let mut result = Ok(done);
                        for (number, request) in requests.iter().enumerate() {
                            let changed = link.client.change_files(&link.peer(), request).await;
                            if let Err(error) = changed {
                                let hint = "Use another name, or rename that one first";
                                let problem = link.explain(error).replace(ADD_FORCE, hint);
                                let before = count(number, "change was", "changes were");
                                result = Err(match number {
                                    0 => problem,
                                    _ => format!("{problem} ({before} made before that)"),
                                });
                                break;
                            }
                        }
                        tell(News::Changed(result));
                    });
                }
                Order::Transfer { id, job } => drop(self.jobs.send((id, job))),
            }
        }
    }
}

impl PeerLink {
    /// With its current addresses.
    fn peer(&self) -> Peer {
        let peer = self.node.db.peer(self.peer.id);
        peer.ok().flatten().unwrap_or_else(|| self.peer.clone())
    }

    fn explain(&self, error: impl Into<anyhow::Error>) -> String {
        format!("{:#}", fetch::explain(&self.node, &self.peer, error))
    }

    async fn list(&self, side: Side, path: &Path) -> Result<Folder, Problem> {
        match side {
            Side::Peer => match self.client.list_folder(&self.peer(), &text(path)).await {
                Ok(listed) => {
                    let items = listed.entries.into_iter().map(Item::from).collect();
                    Ok(Folder::new(items, listed.cut, listed.read_only))
                }
                Err(error) => Err(Problem {
                    is_gone: matches!(
                        error,
                        CallError::Files(
                            FileProblem::NoMount
                                | FileProblem::NotFound
                                | FileProblem::NotAFolder
                                | FileProblem::Outside
                                | FileProblem::FolderGone
                        )
                    ),
                    text: self.explain(error),
                }),
            },
            Side::Here => {
                let folder = path.to_owned();
                let listed = spawn_blocking(move || list_here(&folder)).await;
                let listed = listed.unwrap_or_else(|error| Err(io::Error::other(error)));
                listed.map_err(|error| Problem {
                    is_gone: matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory),
                    text: format!("can't read {}: {error}", path.display()),
                })
            }
        }
    }

    async fn preview(&self, side: Side, path: &Path, is_folder: bool) -> Content {
        if is_folder {
            let listed = self.list(side, path).await;
            return listed.map_or_else(|problem| Content::Problem(problem.text), Content::Folder);
        }
        let start = match side {
            Side::Peer => {
                let start = self.client.read_start(&self.peer(), &text(path)).await;
                start.map_err(|error| self.explain(error))
            }
            Side::Here => {
                let path = path.to_owned();
                let start = spawn_blocking(move || start_of(&fs::canonicalize(path)?)).await;
                let start = start.unwrap_or_else(|error| Err(io::Error::other(error)));
                start.map_err(|error| format!("can't read it: {error}"))
            }
        };
        match start {
            Ok(Some(start)) => Content::text(&start),
            Ok(None) => Content::Details,
            Err(problem) => Content::Problem(problem),
        }
    }

    async fn count(&self, paths: &[PathBuf]) -> Result<Counted, String> {
        let mut total = Counted::default();
        for path in paths {
            let counted = self.client.count_files(&self.peer(), &text(path)).await;
            let counted = counted.map_err(|error| self.explain(error))?;
            total.files += counted.files;
            total.size += counted.size;
            total.more |= counted.more;
        }
        Ok(total)
    }

    /// Runs transfers one after another.
    async fn transfer_all(
        self: Arc<Self>,
        mut jobs: UnboundedReceiver<(usize, Arc<Job>)>,
        sender: UnboundedSender<News>,
    ) {
        while let Some((id, job)) = jobs.recv().await {
            let _ = sender.send(News::Started(id));
            let result = self.transfer(&job).await;
            let hint = "To replace it, paste with P";
            let result = result.map_err(|error| self.explain(error).replace(ADD_FORCE, hint));
            let _ = sender.send(News::Finished { id, result });
        }
    }

    /// Returns what was done.
    async fn transfer(&self, job: &Job) -> Result<String> {
        let (client, peer, force) = (&*self.client, self.peer(), job.force);
        let stop = async {
            job.stop.notified().await;
            Ok(())
        };
        match &job.work {
            Work::Download { path, to } => {
                let path = text(path);
                let saved = fetch::download(client, &peer, &path, to, force, &job.progress, stop);
                let saved = saved.await?;
                let left_out = match saved.left_out {
                    0 => String::new(),
                    number => format!(", without {number} that can't be downloaded"),
                };
                Ok(format!("Downloaded {}{left_out}", saved.what))
            }
            Work::Upload { paths, to } => {
                let paths = paths.clone();
                let archive = tokio::select! {
                    // First, so that nothing starts if it was stopped while it waited.
                    biased;
                    () = job.stop.notified() => bail!("stopped"),
                    archive = async { spawn_blocking(move || Archive::of(&paths)).await } => archive??,
                };
                ensure!(!archive.is_empty(), "that is not a file, folder or link");
                let left_out = match archive.left_out.len() {
                    0 => String::new(),
                    number => format!(", without {number} that can't be uploaded"),
                };
                let to = text(to);
                let sent =
                    send::folder::send(client, &peer, archive, &to, force, &job.progress, stop);
                Ok(format!("Uploaded {}{left_out}", sent.await?.what))
            }
        }
    }
}

fn list_here(path: &Path) -> io::Result<Folder> {
    let mut items = Vec::new();
    for entry in fs::read_dir(path)?.flatten() {
        if items.len() == MAX_ENTRIES {
            return Ok(Folder::new(items, true, false));
        }
        let (path, name) = (entry.path(), entry.file_name());
        let Ok(details) = fs::symlink_metadata(&path) else {
            continue;
        };
        if is_temporary(name.as_bytes()) {
            continue;
        }
        // What a link leads to counts.
        let can_open = path.is_dir() || path.is_file();
        let entry = describe(&path, &details, can_open);
        items.push(Item { name, entry });
    }
    Ok(Folder::new(items, false, false))
}

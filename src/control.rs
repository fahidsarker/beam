//! How commands talk to the background program: one JSON message per line over a private socket.

use std::fs::{self, Permissions};
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{UnixListener, UnixStream};

use crate::clipboard::Board;
use crate::clipboard::replay::Replay;
use crate::config::{Home, Mount};
use crate::content::pipe::Interrupted;
use crate::crypto::pairing::CODE_LIFETIME;
use crate::db::Saved;
use crate::delivery::{Delivery, Event};
use crate::health::{ACCESS_ANSWER, Access, Health};
use crate::history;
use crate::node::Node;
use crate::protocol::Part;
use crate::receiving::{Arrived, Inbox, Incoming, Options, Transfer};
use crate::server::Server;
use crate::serving::Serving;

#[derive(Serialize, Deserialize)]
pub enum Ask {
    Status,
    /// Shows a pairing code. It stays valid only while the connection is open.
    Pair,
    /// Contacts one peer, or all of them, and sends what they missed.
    Sync {
        peer: Option<String>,
    },
    /// Accepts items sent by hand while the connection is open.
    Receive(Options),
    /// Finds out what the system lets the background program do.
    Check,
    /// Finds out why there is no clipboard, if so.
    Clipboard,
    /// Says that clipboard sync was turned on or off.
    Switched,
    /// Finds out whether the background program can save something in this folder.
    TryFolder(PathBuf),
    /// Uses the mounts in the settings file from now on.
    Reload,
    /// Finds out whether peers can use a mount, with the background program's permissions.
    TryMount(Mount),
    /// Puts something from the history on the clipboard.
    Pick {
        id: String,
    },
}

/// What `beam receive` is told about an item.
#[derive(Debug, Serialize, Deserialize)]
pub enum News {
    /// Its content follows: pieces, an empty piece at the end, and whether it is complete. Has to
    /// be answered with where it was saved, or why it wasn't. That can be done early.
    ToSave {
        from: String,
        parts: Vec<Part>,
    },
    Handled(Arrived),
}

/// The answer to [`News::ToSave`].
pub type Saving = Result<Vec<PathBuf>, String>;

#[derive(Debug, Serialize, Deserialize)]
pub struct Checked {
    /// The state of clipboard sync, if it is on.
    pub clipboard: Option<ClipboardChecked>,
    /// The folders where files from approved peers are saved.
    pub approved: Vec<(PathBuf, Access)>,
    pub mounts: Vec<(Mount, Access)>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ClipboardChecked {
    /// Why the clipboard can't be read.
    pub problem: Option<String>,
    /// The folders from which copied files can be read only if the user allows it.
    pub folders: Vec<(PathBuf, Access)>,
}

/// The result of contacting a peer.
#[derive(Debug, Serialize, Deserialize)]
pub struct Contacted {
    pub name: String,
    /// Why it could not be reached, if so.
    pub problem: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Status {
    pub pid: u32,
    pub version: String,
    pub port: u16,
    pub addresses: Vec<String>,
    /// The settings file in use.
    pub config: PathBuf,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Code {
    pub code: String,
    pub addresses: Vec<String>,
}

/// One end of a control connection.
pub struct Connection {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
}

impl From<UnixStream> for Connection {
    fn from(stream: UnixStream) -> Self {
        let (reader, writer) = stream.into_split();
        Self {
            reader: BufReader::new(reader),
            writer,
        }
    }
}

impl Connection {
    /// Connects to the background program, or returns `None` if it isn't running.
    pub async fn open(home: &Home) -> Result<Option<Self>> {
        match UnixStream::connect(home.socket()).await {
            Ok(stream) => Ok(Some(stream.into())),
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::NotFound | ErrorKind::ConnectionRefused
                ) =>
            {
                Ok(None)
            }
            Err(error) => Err(error).context("can't talk to the background program"),
        }
    }

    pub async fn send(&mut self, message: &impl Serialize) -> Result<()> {
        send(&mut self.writer, message).await
    }

    pub async fn receive<T: DeserializeOwned>(&mut self) -> Result<T> {
        receive(&mut self.reader).await
    }

    /// The next piece of content. The last one is empty.
    pub async fn receive_piece(&mut self) -> Result<Bytes> {
        let length = self.reader.read_u32().await? as usize;
        ensure!(length <= MAX_PIECE, "a piece is too large");
        let mut piece = vec![0; length];
        self.reader.read_exact(&mut piece).await?;
        Ok(piece.into())
    }

    async fn closed(&mut self) {
        while matches!(self.reader.read_line(&mut String::new()).await, Ok(1..)) {}
    }
}

/// How long the user may take to allow access to a folder.
const USER_ANSWER: Duration = Duration::from_secs(15);

/// Far more than one chunk of a request.
const MAX_PIECE: usize = 16 * 1024 * 1024;

async fn send(writer: &mut OwnedWriteHalf, message: &impl Serialize) -> Result<()> {
    let mut line = serde_json::to_vec(message)?;
    line.push(b'\n');
    Ok(writer.write_all(&line).await?)
}

async fn receive<T: DeserializeOwned>(reader: &mut BufReader<OwnedReadHalf>) -> Result<T> {
    let mut line = String::new();
    if reader.read_line(&mut line).await? == 0 {
        bail!("the background program stopped answering. See what happened with: beam logs");
    }
    Ok(serde_json::from_str(&line)?)
}

async fn send_piece(writer: &mut OwnedWriteHalf, piece: &[u8]) -> Result<()> {
    writer.write_u32(piece.len() as u32).await?;
    Ok(writer.write_all(piece).await?)
}

/// The state of the background program, or `None` if it isn't running.
pub async fn status(home: &Home) -> Result<Option<Status>> {
    let Some(mut connection) = Connection::open(home).await? else {
        return Ok(None);
    };
    connection.send(&Ask::Status).await?;
    connection.receive().await.map(Some)
}

pub async fn listen(home: &Home) -> Result<UnixListener> {
    if let Some(running) = status(home).await? {
        bail!("beam is already running (process {})", running.pid);
    }
    let path = home.socket();
    // Left over from a run that was killed.
    let _ = fs::remove_file(&path);
    let listener = UnixListener::bind(&path)
        .with_context(|| format!("can't create {}. Its path may be too long", path.display()))?;
    fs::set_permissions(&path, Permissions::from_mode(0o600))?;
    Ok(listener)
}

/// The parts of the background program that commands use.
pub struct Parts {
    /// The settings file in use.
    pub config: PathBuf,
    pub node: Arc<Node>,
    pub server: Arc<Server>,
    pub delivery: Arc<Delivery>,
    pub replay: Arc<Replay>,
    pub board: Arc<Board>,
    pub health: Arc<Health>,
    pub inbox: Arc<Inbox>,
    pub serving: Arc<Serving>,
}

pub async fn serve(listener: UnixListener, parts: Parts) -> Result<()> {
    let parts = Arc::new(parts);
    loop {
        let (stream, _) = listener.accept().await?;
        let parts = parts.clone();
        tokio::spawn(async move {
            if let Err(error) = answer(stream.into(), &parts).await {
                tracing::debug!("a command disconnected: {error:#}");
            }
        });
    }
}

async fn answer(mut connection: Connection, parts: &Parts) -> Result<()> {
    let (node, server) = (&parts.node, &parts.server);
    match connection.receive().await? {
        Ask::Status => {
            let status = Status {
                pid: std::process::id(),
                version: env!("CARGO_PKG_VERSION").into(),
                port: node.port,
                addresses: node.addresses()?,
                config: parts.config.clone(),
            };
            connection.send(&status).await
        }
        Ask::Pair => {
            let addresses = node.addresses()?;
            let (code, result) = server.open_pairing(CODE_LIFETIME);
            let shown = Code {
                code: code.clone(),
                addresses,
            };
            let outcome = async {
                connection.send(&shown).await?;
                let result: Result<Saved, String> = tokio::select! {
                    result = result => result.unwrap_or_else(|_| Err("a newer `beam pair` replaced this one".into())),
                    () = tokio::time::sleep(CODE_LIFETIME) => Err("the code expired".into()),
                    () = connection.closed() => return Ok(()),
                };
                connection.send(&result).await
            }
            .await;
            server.close_pairing(&code);
            outcome
        }
        Ask::Sync { peer } => {
            parts.replay.wake();
            let contacted = parts.delivery.contact(peer.as_deref()).await?;
            connection.send(&contacted).await
        }
        Ask::Receive(options) => {
            let no_clipboard = match options.clipboard {
                true => no_clipboard(&parts.board).await?,
                false => None,
            };
            let from = match &options.from {
                Some(name) => node.db.peer_named(name).map(|peer| Some(peer.id)),
                None => Ok(None),
            };
            let session = from.and_then(|from| {
                if let Some(reason) = no_clipboard {
                    bail!(reason);
                }
                let session = parts.inbox.open(options, from);
                session.context("another `beam receive` is already running on this device")
            });
            let session = session.map_err(|error| error.to_string());
            connection
                .send(&session.as_ref().map(drop).map_err(Clone::clone))
                .await?;
            let Ok(mut session) = session else {
                return Ok(());
            };
            loop {
                tokio::select! {
                    () = connection.closed() => return Ok(()),
                    incoming = session.incoming.recv() => match incoming {
                        Some(Incoming::ToSave(transfer)) => hand_over(&mut connection, transfer).await?,
                        Some(Incoming::Handled(arrived)) => connection.send(&News::Handled(arrived)).await?,
                        None => return Ok(()),
                    },
                }
            }
        }
        Ask::Clipboard => {
            let reason = no_clipboard(&parts.board).await?;
            connection.send(&reason).await
        }
        Ask::Check => connection.send(&check(parts).await?).await,
        Ask::Switched => {
            let (node, board) = (node.clone(), parts.board.clone());
            let turn = move || {
                board.turn(node.db.switches()?.clipboard);
                Ok::<_, anyhow::Error>(())
            };
            tokio::task::spawn_blocking(turn).await??;
            parts.replay.wake();
            parts.delivery.tell_all(Event::Announce);
            connection.send(&()).await
        }
        Ask::TryFolder(folder) => {
            let access = parts.health.can_write(folder, USER_ANSWER).await;
            connection.send(&access).await
        }
        Ask::Reload => {
            let serving = parts.serving.clone();
            let reloaded = tokio::task::spawn_blocking(move || serving.reload()).await?;
            let reloaded = reloaded.map_err(|error| format!("{error:#}"));
            connection.send(&reloaded).await
        }
        Ask::TryMount(mount) => {
            let access = parts.health.can_use(&mount, USER_ANSWER).await;
            connection.send(&access).await
        }
        Ask::Pick { id } => {
            let (node, board) = (node.clone(), parts.board.clone());
            let copy = move || {
                // Before anything is changed in the history.
                if let Some(reason) = board.unavailable() {
                    bail!("there is no clipboard: {reason}");
                }
                history::copy_again(&node, &board, &id)
            };
            let copied = tokio::task::spawn_blocking(copy).await?;
            if copied.is_ok() {
                parts.delivery.tell_all(Event::Copied);
            }
            let copied = copied.map_err(|error| format!("{error:#}"));
            connection.send(&copied).await
        }
    }
}

async fn no_clipboard(board: &Arc<Board>) -> Result<Option<String>> {
    let board = board.clone();
    let reason = tokio::task::spawn_blocking(move || board.unavailable()).await?;
    Ok(reason.map(|reason| format!("there is no clipboard: {reason}")))
}

async fn check(parts: &Parts) -> Result<Checked> {
    let (node, health) = (&parts.node, &parts.health);
    let clipboard = if node.db.switches()?.clipboard {
        let board = parts.board.clone();
        let find = move || board.unavailable().or_else(|| board.problem());
        let problem = tokio::task::spawn_blocking(find).await?;
        Some(ClipboardChecked {
            problem: problem.map(str::to_owned),
            folders: health.folder_access().await,
        })
    } else {
        None
    };
    let mut approved: Vec<(PathBuf, Access)> = Vec::new();
    for folder in node
        .db
        .approvals()?
        .into_iter()
        .filter_map(|approval| approval.folder)
    {
        if approved.iter().all(|(known, _)| *known != folder) {
            let access = health.can_write(folder.clone(), ACCESS_ANSWER).await;
            approved.push((folder, access));
        }
    }
    let mut mounts: Vec<(Mount, Access)> = Vec::new();
    for mount in parts.serving.mounts() {
        // Several peers can have the same folder, which is only tried once.
        let same = |(known, _): &&(Mount, Access)| {
            (&known.folder, known.writable) == (&mount.folder, mount.writable)
        };
        let access = match mounts.iter().find(same) {
            Some((_, access)) => *access,
            None => health.can_use(&mount, ACCESS_ANSWER).await,
        };
        mounts.push((mount, access));
    }
    Ok(Checked {
        clipboard,
        approved,
        mounts,
    })
}

/// Passes something sent by hand on to `beam receive`. Dropping the transfer on an error tells
/// the sender that receiving stopped.
async fn hand_over(connection: &mut Connection, mut transfer: Transfer) -> Result<()> {
    let Connection { reader, writer } = connection;
    let news = News::ToSave {
        from: transfer.from,
        parts: transfer.parts,
    };
    send(writer, &news).await?;
    let mut answer = pin!(receive::<Saving>(reader));
    let mut early = None;
    let complete = loop {
        tokio::select! {
            saving = &mut answer => {
                early = Some(saving?);
                break Err("it could not be saved".to_owned());
            }
            piece = transfer.data.next() => match piece {
                Ok(Some(piece)) => send_piece(writer, &piece).await?,
                Ok(None) => break Ok(()),
                Err(Interrupted) => break Err("the connection was interrupted".to_owned()),
            },
        }
    };
    send_piece(writer, &[]).await?;
    send(writer, &complete).await?;
    let saving = match early {
        Some(saving) => saving,
        None => answer.await?,
    };
    let _ = transfer.done.send(saving);
    Ok(())
}

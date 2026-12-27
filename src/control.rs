//! How commands talk to the background program: one JSON message per line over a private socket.

use std::fs::{self, Permissions};
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

use crate::clipboard::replay::Replay;
use crate::config::Home;
use crate::crypto::pairing::CODE_LIFETIME;
use crate::db::Saved;
use crate::delivery::Delivery;
use crate::node::Node;
use crate::server::Server;

#[derive(Serialize, Deserialize)]
pub enum Ask {
    Status,
    /// Shows a pairing code. It stays valid only while the connection is open.
    Pair,
    /// Contacts one peer, or all of them, and sends what they missed.
    Sync {
        peer: Option<String>,
    },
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
    pub addresses: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Code {
    pub code: String,
    pub addresses: Vec<String>,
}

/// One end of a control connection.
pub struct Connection(BufReader<UnixStream>);

impl Connection {
    /// Connects to the background program, or returns `None` if it isn't running.
    pub async fn open(home: &Home) -> Result<Option<Self>> {
        match UnixStream::connect(home.socket()).await {
            Ok(stream) => Ok(Some(Self(BufReader::new(stream)))),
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
        let mut line = serde_json::to_vec(message)?;
        line.push(b'\n');
        Ok(self.0.write_all(&line).await?)
    }

    pub async fn receive<T: DeserializeOwned>(&mut self) -> Result<T> {
        let mut line = String::new();
        if self.0.read_line(&mut line).await? == 0 {
            bail!("the background program stopped answering. See what happened with: ipclip logs");
        }
        Ok(serde_json::from_str(&line)?)
    }

    async fn closed(&mut self) {
        while matches!(self.0.read_line(&mut String::new()).await, Ok(1..)) {}
    }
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
        bail!("ipclip is already running (process {})", running.pid);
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
    pub node: Arc<Node>,
    pub server: Arc<Server>,
    pub delivery: Arc<Delivery>,
    pub replay: Arc<Replay>,
}

pub async fn serve(listener: UnixListener, parts: Parts) -> Result<()> {
    let parts = Arc::new(parts);
    loop {
        let (stream, _) = listener.accept().await?;
        let parts = parts.clone();
        tokio::spawn(async move {
            let connection = Connection(BufReader::new(stream));
            if let Err(error) = answer(connection, &parts).await {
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
                addresses: node.addresses()?,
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
                    result = result => result.unwrap_or_else(|_| Err("a newer `ipclip pair` replaced this one".into())),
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
    }
}

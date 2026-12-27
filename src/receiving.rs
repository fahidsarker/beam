//! Items sent by hand. They are only accepted while `ipclip receive` runs, which saves them itself:
//! it may write where the background program may not.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};

use crate::content::pipe::PipeReader;
use crate::db::Peer;
use crate::protocol::{NOT_RECEIVING, Offer, Part, Refusal, files};

/// What `ipclip receive` was asked to do.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Options {
    /// Where to save what arrives.
    pub folder: Option<PathBuf>,
    pub clipboard: bool,
    /// Only accept items from the peer with this name.
    pub from: Option<String>,
}

/// Something sent by hand, on its way to `ipclip receive`.
pub enum Incoming {
    /// Has to be saved in the folder.
    ToSave(Transfer),
    /// Was put on the clipboard, or not, by the background program.
    Handled(Arrived),
}

pub struct Transfer {
    pub from: String,
    pub parts: Vec<Part>,
    pub data: PipeReader,
    /// Where it was saved, or why it wasn't.
    pub done: oneshot::Sender<Result<Vec<PathBuf>, String>>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Arrived {
    pub from: String,
    pub parts: Vec<Part>,
    pub problem: Option<String>,
}

/// Holds the running `ipclip receive`, if there is one.
#[derive(Default)]
pub struct Inbox(Mutex<Option<Arc<Session>>>);

pub struct Session {
    pub options: Options,
    /// The only peer to accept items from.
    from: Option<i64>,
    pub incoming: mpsc::Sender<Incoming>,
    busy: AtomicBool,
}

impl Inbox {
    /// Starts receiving until the returned session is dropped. Returns `None` if another
    /// `ipclip receive` is running.
    pub fn open(self: &Arc<Self>, options: Options, from: Option<i64>) -> Option<Open> {
        let mut current = self.current();
        if current.is_some() {
            return None;
        }
        let (sender, incoming) = mpsc::channel(1);
        *current = Some(Arc::new(Session {
            options,
            from,
            incoming: sender,
            busy: AtomicBool::new(false),
        }));
        let inbox = self.clone();
        Some(Open { incoming, inbox })
    }

    fn current(&self) -> MutexGuard<'_, Option<Arc<Session>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The running session, if it accepts items from this peer right now, or else why not.
    pub fn session_for(&self, peer: &Peer) -> Result<Arc<Session>, &'static str> {
        let session = self.current().clone().ok_or(NOT_RECEIVING)?;
        if session.from.is_some_and(|from| from != peer.id) {
            return Err("only receiving from another device");
        }
        if session.busy.load(Ordering::SeqCst) {
            return Err("busy with another transfer");
        }
        Ok(session)
    }

    /// Reserves the running session for one transfer.
    pub fn begin(&self, peer: &Peer) -> Result<Turn, Refusal> {
        let session = self
            .session_for(peer)
            .map_err(|reason| Refusal::Declined(format!("is {reason}")))?;
        if session.busy.swap(true, Ordering::SeqCst) {
            return Err(Refusal::Declined("is busy with another transfer".into()));
        }
        Ok(Turn(session))
    }
}

/// The background program's end of a running `ipclip receive`.
pub struct Open {
    pub incoming: mpsc::Receiver<Incoming>,
    inbox: Arc<Inbox>,
}

impl Drop for Open {
    fn drop(&mut self) {
        *self.inbox.current() = None;
    }
}

/// The right to use a session. There is one transfer at a time.
pub struct Turn(Arc<Session>);

impl std::ops::Deref for Turn {
    type Target = Session;

    fn deref(&self) -> &Session {
        &self.0
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        self.0.busy.store(false, Ordering::SeqCst);
    }
}

impl Session {
    /// The folder for this item, or `None` if it goes straight to the clipboard: text and images
    /// don't need a file to be pasted.
    pub fn folder_for(&self, offer: &Offer) -> Option<&PathBuf> {
        let folder = self.options.folder.as_ref()?;
        (!self.options.clipboard || files(&offer.parts).is_some()).then_some(folder)
    }
}

/// `ipclip receive` was closed.
pub fn stopped() -> Refusal {
    Refusal::Declined("stopped receiving".into())
}

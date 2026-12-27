//! Items sent by hand. They are accepted while `beam receive` runs, which saves them itself: it may
//! write where the background program may not. From approved peers, the background program accepts
//! them at any time.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};

use crate::content::pipe::PipeReader;
use crate::db::{Approval, Peer};
use crate::protocol::{NOT_RECEIVING, Offer, Part, Refusal, files};

/// What `beam receive` was asked to do.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Options {
    /// Where to save what arrives.
    pub folder: Option<PathBuf>,
    pub clipboard: bool,
    /// Only accept items from the peer with this name.
    pub from: Option<String>,
}

/// Something sent by hand, on its way to `beam receive`.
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

/// Holds the running `beam receive`, if there is one.
#[derive(Default)]
pub struct Inbox {
    session: Mutex<Option<Arc<Session>>>,
    /// The approved peers that are sending something right now.
    sending: Mutex<HashSet<i64>>,
}

pub struct Session {
    options: Options,
    /// The only peer to accept items from.
    from: Option<i64>,
    pub incoming: mpsc::Sender<Incoming>,
    busy: AtomicBool,
}

/// What takes something sent by hand.
#[derive(Clone)]
pub enum Place {
    /// A running `beam receive`.
    Open(Arc<Session>),
    Approved(Approval),
}

impl Place {
    pub fn clipboard(&self) -> bool {
        match self {
            Self::Open(session) => session.options.clipboard,
            Self::Approved(approval) => approval.clipboard,
        }
    }

    /// The folder for this item, or `None` if it goes straight to the clipboard: text and images
    /// don't need a file to be pasted.
    pub fn folder_for(&self, offer: &Offer) -> Option<&PathBuf> {
        let folder = match self {
            Self::Open(session) => session.options.folder.as_ref(),
            Self::Approved(approval) => approval.folder.as_ref(),
        };
        folder.filter(|_| !self.clipboard() || files(&offer.parts).is_some())
    }
}

const BUSY: &str = "busy with another transfer";

impl Inbox {
    /// Starts receiving until the returned session is dropped. Returns `None` if another
    /// `beam receive` is running.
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
        self.session.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn sending(&self) -> MutexGuard<'_, HashSet<i64>> {
        self.sending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What can take an item from this peer right now, or else why nothing can. A running
    /// `beam receive` goes before an approval.
    pub fn place_for(
        &self,
        peer: &Peer,
        approval: Option<Approval>,
    ) -> Result<Place, &'static str> {
        match (self.session_for(peer), approval) {
            (Ok(session), _) => Ok(Place::Open(session)),
            (Err(_), Some(_)) if self.sending().contains(&peer.id) => Err(BUSY),
            (Err(_), Some(approval)) => Ok(Place::Approved(approval)),
            (Err(reason), None) => Err(reason),
        }
    }

    fn session_for(&self, peer: &Peer) -> Result<Arc<Session>, &'static str> {
        let session = self.current().clone().ok_or(NOT_RECEIVING)?;
        if session.from.is_some_and(|from| from != peer.id) {
            return Err("only receiving from another device");
        }
        if session.busy.load(Ordering::SeqCst) {
            return Err(BUSY);
        }
        Ok(session)
    }

    /// Reserves a place for one transfer.
    pub fn begin(self: &Arc<Self>, peer: &Peer, place: Place) -> Result<Turn, Refusal> {
        let is_free = match &place {
            Place::Open(session) if session.incoming.is_closed() => return Err(stopped()),
            Place::Open(session) => !session.busy.swap(true, Ordering::SeqCst),
            Place::Approved(_) => self.sending().insert(peer.id),
        };
        if !is_free {
            return Err(Refusal::Declined(format!("is {BUSY}")));
        }
        Ok(Turn {
            place,
            peer: peer.id,
            inbox: self.clone(),
        })
    }
}

/// The background program's end of a running `beam receive`.
pub struct Open {
    pub incoming: mpsc::Receiver<Incoming>,
    inbox: Arc<Inbox>,
}

impl Drop for Open {
    fn drop(&mut self) {
        *self.inbox.current() = None;
    }
}

/// The right to use a place. There is one transfer at a time.
pub struct Turn {
    pub place: Place,
    peer: i64,
    inbox: Arc<Inbox>,
}

impl Drop for Turn {
    fn drop(&mut self) {
        match &self.place {
            Place::Open(session) => session.busy.store(false, Ordering::SeqCst),
            Place::Approved(_) => drop(self.inbox.sending().remove(&self.peer)),
        }
    }
}

/// `beam receive` was closed.
pub fn stopped() -> Refusal {
    Refusal::Declined("stopped receiving".into())
}

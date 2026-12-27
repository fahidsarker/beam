use anyhow::Result;
use clap::ValueEnum;
use rusqlite::{Connection, OptionalExtension, params};

use super::items::{OFFER, read_offer};
use super::{Db, Transaction};
use crate::protocol::Offer;

/// What became of an item: one status for each peer it was meant for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Status {
    /// To be sent
    Queued,
    /// Declined for now, for example because of a low battery. It will be sent later
    Waiting,
    /// On its way right now
    Sending,
    Sent,
    /// Not meant to be sent, for example because it is over the peer's size limit
    Skipped,
    /// Given up, because the peer could not get it in time
    Expired,
    /// Came from a peer
    Received,
    /// Sent by hand, but it did not arrive
    Failed,
}

impl Status {
    pub fn name(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Waiting => "waiting",
            Self::Sending => "sending",
            Self::Sent => "sent",
            Self::Skipped => "skipped",
            Self::Expired => "expired",
            Self::Received => "received",
            Self::Failed => "failed",
        }
    }
}

/// Matches deliveries that still have to happen.
pub const UNSENT: &str = "status IN ('queued', 'waiting', 'sending')";

impl Db {
    /// The oldest item that a peer still has to get.
    pub fn next_to_send(&self, peer: i64) -> Result<Option<Offer>> {
        self.lock()
            .prepare_cached(&format!(
                "SELECT {OFFER} FROM deliveries JOIN items ON id = item_id
                 WHERE peer_id = ?1 AND {UNSENT}
                 ORDER BY copied_at, items.rowid LIMIT 1"
            ))?
            .query_row([peer], read_offer)
            .optional()?
            .map(TryInto::try_into)
            .transpose()
    }

    /// Notes that the content of an item is about to be sent, so that it isn't removed meanwhile.
    /// Returns false if it isn't meant to be sent any more.
    pub fn start_sending(&self, item: &str, peer: i64) -> Result<bool> {
        let changed = self.lock().execute(
            &format!(
                "UPDATE deliveries SET status = 'sending', reason = NULL
                 WHERE item_id = ?1 AND peer_id = ?2 AND {UNSENT}"
            ),
            params![item, peer],
        )?;
        Ok(changed > 0)
    }

    /// Notes why the items meant for a peer could not be sent yet.
    pub fn postpone(&self, peer: i64, status: Status, reason: &str) -> Result<()> {
        self.lock().execute(
            &format!(
                "UPDATE deliveries SET status = ?1, reason = ?2 WHERE peer_id = ?3 AND {UNSENT}"
            ),
            params![status.name(), reason, peer],
        )?;
        Ok(())
    }

    /// How many items a peer still has to get.
    pub fn unsent(&self, peer: i64) -> Result<u64> {
        let count: i64 = self.lock().query_row(
            &format!("SELECT count(*) FROM deliveries WHERE peer_id = ?1 AND {UNSENT}"),
            [peer],
            |row| row.get(0),
        )?;
        Ok(count as u64)
    }
}

/// Queues an item for every peer that syncs its clipboard.
pub fn add_deliveries(db: &Transaction, item: &str) -> Result<()> {
    db.execute(
        "INSERT INTO deliveries (item_id, peer_id, status) SELECT ?1, id, 'queued'
         FROM peers WHERE clipboard",
        [item],
    )?;
    Ok(())
}

/// Notes what became of an item for one peer.
pub fn set_status(
    db: &Connection,
    item: &str,
    peer: i64,
    status: Status,
    reason: Option<&str>,
) -> Result<()> {
    db.execute(
        "UPDATE deliveries SET status = ?1, reason = ?2 WHERE item_id = ?3 AND peer_id = ?4",
        params![status.name(), reason, item, peer],
    )?;
    Ok(())
}

use anyhow::Result;
use clap::ValueEnum;
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::Serialize;

use super::items::{OFFER, read_offer};
use super::peers::named;
use super::{Db, Transaction};
use crate::protocol::{self, Offer, Part};
use crate::util::now_ms;

/// What became of an item: one status for each peer it was meant for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Status {
    /// To be sent
    Queued,
    /// Declined for now, for example because of a low battery. It will be sent later
    Waiting,
    Sent,
    /// Not meant to be sent, for example because it is over the peer's size limit
    Skipped,
    /// Given up, because it was too old or the cache was full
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
            Self::Sent => "sent",
            Self::Skipped => "skipped",
            Self::Expired => "expired",
            Self::Received => "received",
            Self::Failed => "failed",
        }
    }
}

/// Matches deliveries that still have to happen.
pub const UNSENT: &str = "status IN ('queued', 'waiting')";

/// One line of the history: an item going to or coming from one peer.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Sync {
    pub copied_at: i64,
    /// `None` if the peer was removed.
    pub peer: Option<String>,
    pub sent: bool,
    /// Whether it was sent by hand.
    pub manual: bool,
    pub kind: String,
    /// The name of a file, or of the first one.
    pub name: Option<String>,
    pub size: u64,
    pub status: String,
    pub reason: Option<String>,
}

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

    /// The newest syncs, optionally with one peer or one status only.
    pub fn syncs(
        &self,
        peer: Option<&str>,
        status: Option<Status>,
        limit: u32,
    ) -> Result<Vec<Sync>> {
        let db = self.lock();
        if let Some(peer) = peer {
            named(&db, peer)?;
        }
        let mut query = db.prepare(
            "SELECT * FROM (
                 SELECT copied_at, peers.name AS peer, 1, manual, kind, items.name, size, status,
                        reason, items.rowid AS number
                 FROM deliveries
                 JOIN items ON items.id = item_id
                 JOIN peers ON peers.id = peer_id
                 UNION ALL
                 SELECT copied_at, peers.name, 0, manual, kind, items.name, size, 'received',
                        iif(used_at IS NULL, 'not on the clipboard yet', NULL), items.rowid
                 FROM items LEFT JOIN peers ON peers.id = from_peer WHERE NOT own
                 UNION ALL
                 SELECT time, peers.name, sent, 1, kind, transfers.name, size,
                        CASE WHEN reason IS NOT NULL THEN 'failed'
                             WHEN sent THEN 'sent' ELSE 'received' END,
                        reason, transfers.rowid
                 FROM transfers LEFT JOIN peers ON peers.id = peer_id
             )
             WHERE (?1 IS NULL OR peer = ?1) AND (?2 IS NULL OR status = ?2)
             ORDER BY copied_at DESC, number DESC, peer LIMIT ?3",
        )?;
        let rows = query.query_map(params![peer, status.map(Status::name), limit], read)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }
}

impl Db {
    /// Records something sent by hand to or from a peer. `problem` says why it did not arrive.
    pub fn add_transfer(
        &self,
        peer: i64,
        sent: bool,
        parts: &[Part],
        problem: Option<&str>,
    ) -> Result<()> {
        let size = parts.iter().map(|part| part.size as i64).sum::<i64>();
        self.lock().execute(
            "INSERT INTO transfers (peer_id, sent, kind, name, size, time, reason)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                peer,
                sent,
                protocol::kind(parts),
                protocol::name(parts),
                size,
                now_ms(),
                problem
            ],
        )?;
        Ok(())
    }
}

/// Queues an item for every peer.
pub fn add_deliveries(db: &Transaction, item: &str) -> Result<()> {
    db.execute(
        "INSERT INTO deliveries (item_id, peer_id, status) SELECT ?1, id, 'queued' FROM peers",
        [item],
    )?;
    Ok(())
}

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

fn read(row: &Row) -> rusqlite::Result<Sync> {
    Ok(Sync {
        copied_at: row.get(0)?,
        peer: row.get(1)?,
        sent: row.get(2)?,
        manual: row.get(3)?,
        kind: row.get(4)?,
        name: row.get(5)?,
        size: row.get::<_, i64>(6)? as u64,
        status: row.get(7)?,
        reason: row.get(8)?,
    })
}

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, Row, params};

use super::Db;
use crate::protocol::{Offer, kind, name};
use crate::util::now_ms;

pub const OFFER: &str = "id, copied_at, parts, manual";
/// Later than every other use, even if two happen at once or the clock was changed.
const NEXT_USE: &str = "(SELECT ifnull(max(used_at), 0) + 1 FROM items)";

/// How an item got here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// Copied on this device, so it is on the clipboard already.
    Copied,
    /// From this peer, to be put on the clipboard.
    Received(i64),
    /// Sent by hand to a peer, which the item's delivery says.
    SentByHand,
    /// Sent by hand by this peer, but not for the clipboard.
    SavedByHand(i64),
}

impl Db {
    /// Whether this item was received before.
    pub fn has_seen(&self, id: &str) -> Result<bool> {
        has_seen(&self.lock(), id)
    }

    /// Whether what the user put on the clipboard at this time can be put back there.
    pub fn has_copy_from(&self, copied_at: i64) -> Result<bool> {
        Ok(self
            .lock()
            .prepare_cached("SELECT 1 FROM items WHERE copied_at = ?1 AND used_at > 0 AND stored")?
            .exists([copied_at])?)
    }

    /// The oldest received item that wasn't on the clipboard yet. Something sent by hand goes
    /// first.
    pub fn next_to_use(&self) -> Result<Option<Offer>> {
        offer(
            &self.lock(),
            &format!(
                "SELECT {OFFER} FROM items WHERE used_at IS NULL
                 ORDER BY manual DESC, copied_at, rowid LIMIT 1"
            ),
        )
    }

    /// The item that belongs on the clipboard, if an older one was put there after it.
    pub fn next_to_restore(&self) -> Result<Option<Offer>> {
        let db = self.lock();
        let current = last_used(&db)?;
        Ok(newest(&db)?.filter(|newest| Some(&newest.id) != current.as_ref()))
    }
}

pub fn has_seen(db: &Connection, id: &str) -> Result<bool> {
    Ok(db
        .prepare_cached("SELECT 1 FROM seen_items WHERE id = ?1")?
        .exists([id])?)
}

/// Records the details of an item, without its content.
pub fn add_item(db: &Connection, offer: &Offer, origin: Origin, history: u8) -> Result<()> {
    let (own, peer, used_at) = match origin {
        Origin::Copied => (true, None, Some(offer.copied_at)),
        Origin::Received(peer) => (false, Some(peer), None),
        Origin::SentByHand => (true, None, Some(0)),
        Origin::SavedByHand(peer) => (false, Some(peer), Some(0)),
    };
    db.execute(
        &format!(
            "INSERT INTO items
                 (id, from_peer, own, manual, kind, name, size, parts, copied_at, used_at, history)
             VALUES (?1, (SELECT id FROM peers WHERE id = ?2), ?3, ?4, ?5, ?6, ?7, ?8, ?9,
                     iif(?10 > 0, max(?10, {NEXT_USE}), ?10), ?11)"
        ),
        params![
            offer.id,
            peer,
            own,
            offer.manual,
            kind(&offer.parts),
            name(&offer.parts),
            offer.size() as i64,
            serde_json::to_string(&offer.parts)?,
            offer.copied_at,
            used_at,
            history,
        ],
    )?;
    Ok(())
}

/// Turns an item into one that the user put on the clipboard just now. It gets a new ID, because
/// the peers would refuse the old one.
pub fn renew_item(db: &Connection, id: &str, new: &Offer) -> Result<()> {
    db.execute(
        &format!(
            "UPDATE items SET id = ?1, manual = 0, name = ?2, size = ?3, parts = ?4,
                 copied_at = ?5, used_at = max(?5, {NEXT_USE})
             WHERE id = ?6"
        ),
        params![
            new.id,
            name(&new.parts),
            new.size() as i64,
            serde_json::to_string(&new.parts)?,
            new.copied_at,
            id,
        ],
    )?;
    Ok(())
}

/// Notes that an item was just put on the clipboard.
pub fn use_item(db: &Connection, id: &str) -> Result<()> {
    db.execute(
        &format!("UPDATE items SET used_at = max(?1, {NEXT_USE}) WHERE id = ?2"),
        params![now_ms(), id],
    )?;
    Ok(())
}

/// The items whose content must stay: the one on the clipboard, and the one to put back there.
/// Empty when there is none.
pub fn protected(db: &Connection) -> Result<[String; 2]> {
    let newest = newest(db)?.map(|offer| offer.id);
    Ok([last_used(db)?, newest].map(Option::unwrap_or_default))
}

/// The item the user would want on the clipboard once a replay is over: what was copied here last,
/// or something newer that was received and used since then.
fn newest(db: &Connection) -> Result<Option<Offer>> {
    offer(
        db,
        &format!(
            "WITH last AS
                 (SELECT ifnull(max(copied_at), 0) AS copy FROM items WHERE own AND used_at > 0)
             SELECT {OFFER} FROM items, last
             WHERE stored AND used_at > 0 AND (used_at > last.copy OR own AND copied_at = last.copy)
             ORDER BY copied_at DESC, used_at DESC, items.rowid DESC LIMIT 1"
        ),
    )
}

fn last_used(db: &Connection) -> Result<Option<String>> {
    Ok(db
        .query_row(
            "SELECT id FROM items WHERE used_at > 0
             ORDER BY used_at DESC, rowid DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()?)
}

fn offer(db: &Connection, query: &str) -> Result<Option<Offer>> {
    db.query_row(query, [], read_offer)
        .optional()?
        .map(TryInto::try_into)
        .transpose()
}

/// An offer as it is stored.
pub struct StoredOffer {
    id: String,
    copied_at: i64,
    parts: String,
    manual: bool,
}

pub fn read_offer(row: &Row) -> rusqlite::Result<StoredOffer> {
    Ok(StoredOffer {
        id: row.get(0)?,
        copied_at: row.get(1)?,
        parts: row.get(2)?,
        manual: row.get(3)?,
    })
}

impl TryFrom<StoredOffer> for Offer {
    type Error = anyhow::Error;

    fn try_from(stored: StoredOffer) -> Result<Self> {
        Ok(Self {
            parts: serde_json::from_str(&stored.parts)?,
            id: stored.id,
            copied_at: stored.copied_at,
            manual: stored.manual,
        })
    }
}

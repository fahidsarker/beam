use anyhow::Result;
use rusqlite::{OptionalExtension, params};

use super::Db;

/// The details of a copied item. Its content is never stored here.
pub struct Item<'a> {
    pub id: &'a str,
    /// The peer it came from, or `None` if it was copied on this device.
    pub from_peer: Option<i64>,
    pub kind: &'a str,
    pub size: u64,
    pub copied_at: i64,
}

impl Db {
    pub fn add_item(&self, item: &Item) -> Result<()> {
        self.lock().execute(
            "INSERT INTO items (id, from_peer, kind, size, copied_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                item.id,
                item.from_peer,
                item.kind,
                item.size as i64,
                item.copied_at
            ],
        )?;
        Ok(())
    }

    pub fn has_item(&self, id: &str) -> Result<bool> {
        Ok(self
            .lock()
            .prepare_cached("SELECT 1 FROM items WHERE id = ?1")?
            .exists([id])?)
    }

    /// The newest item received from a peer.
    pub fn last_received(&self, peer: i64) -> Result<Option<String>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT id FROM items WHERE from_peer = ?1 ORDER BY copied_at DESC LIMIT 1",
                [peer],
                |row| row.get(0),
            )
            .optional()?)
    }
}

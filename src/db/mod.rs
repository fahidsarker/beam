//! The SQLite database: peers, their addresses, and what was synced. The background program and
//! the commands open it separately, so nothing is cached in memory.

mod deliveries;
pub mod items;
mod peers;

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

pub use deliveries::{Status, UNSENT, add_deliveries, set_status};
pub use peers::{NewPeer, Peer, Saved};

use crate::config::Home;
use crate::util;

/// Each entry upgrades the database by one version.
const MIGRATIONS: [&str; 3] = [
    "
    CREATE TABLE peers (
        id              INTEGER PRIMARY KEY AUTOINCREMENT,
        public_key      TEXT    NOT NULL UNIQUE,
        name            TEXT    NOT NULL UNIQUE,
        encryption      INTEGER NOT NULL,
        max_item_size   INTEGER NOT NULL,
        auto_addresses  INTEGER NOT NULL DEFAULT 1,
        clock_offset_ms INTEGER NOT NULL DEFAULT 0,
        last_seen       INTEGER
    ) STRICT;
    CREATE TABLE peer_addresses (
        peer_id  INTEGER NOT NULL REFERENCES peers ON DELETE CASCADE,
        position INTEGER NOT NULL,
        address  TEXT    NOT NULL,
        typed    INTEGER NOT NULL,
        PRIMARY KEY (peer_id, position)
    ) STRICT;
    CREATE TABLE items (
        id        TEXT    PRIMARY KEY,
        from_peer INTEGER REFERENCES peers ON DELETE SET NULL,
        kind      TEXT    NOT NULL,
        size      INTEGER NOT NULL,
        copied_at INTEGER NOT NULL
    ) STRICT;
    CREATE INDEX items_by_peer ON items (from_peer, copied_at);
    CREATE TABLE seen_requests (
        nonce      TEXT    PRIMARY KEY,
        expires_at INTEGER NOT NULL
    ) STRICT;
    CREATE INDEX seen_requests_by_expiry ON seen_requests (expires_at);
",
    // `used_at` is when an item was last put on the clipboard here, by a copy or by ipclip.
    // `stored` is 1 while its content is kept, in `content` or else in the cache folder. It is 2
    // if the item is files that were saved elsewhere, and `content` says where.
    "
    ALTER TABLE items ADD COLUMN own INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE items ADD COLUMN parts TEXT NOT NULL DEFAULT '[]';
    ALTER TABLE items ADD COLUMN used_at INTEGER;
    ALTER TABLE items ADD COLUMN stored INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE items ADD COLUMN content BLOB;
    UPDATE items SET own = from_peer IS NULL, used_at = copied_at;
    CREATE INDEX items_by_use ON items (used_at);
    CREATE INDEX own_items ON items (copied_at) WHERE own;
    CREATE INDEX stored_items ON items (copied_at) WHERE stored;
    CREATE TABLE deliveries (
        item_id TEXT    NOT NULL REFERENCES items ON DELETE CASCADE,
        peer_id INTEGER NOT NULL REFERENCES peers ON DELETE CASCADE,
        status  TEXT    NOT NULL,
        reason  TEXT,
        PRIMARY KEY (item_id, peer_id)
    ) STRICT;
    CREATE INDEX deliveries_by_peer ON deliveries (peer_id, status);
",
    // `manual` is set on items sent by hand. If they are only saved in a folder, they never become
    // items, and are listed in `transfers`.
    "
    ALTER TABLE items ADD COLUMN manual INTEGER NOT NULL DEFAULT 0;
    CREATE TABLE transfers (
        peer_id INTEGER REFERENCES peers ON DELETE SET NULL,
        sent    INTEGER NOT NULL,
        kind    TEXT    NOT NULL,
        name    TEXT,
        size    INTEGER NOT NULL,
        time    INTEGER NOT NULL,
        reason  TEXT
    ) STRICT;
    ALTER TABLE items ADD COLUMN name TEXT;
",
];

#[derive(Clone)]
pub struct Db(Arc<Mutex<Connection>>);

impl Db {
    pub fn open(home: &Home) -> Result<Self> {
        let path = home.database();
        // SQLite gives its extra files the same permissions as this one.
        util::private_file(&path)?;
        Self::open_path(&path).with_context(|| format!("can't open {}", path.display()))
    }

    fn open_path(path: &Path) -> Result<Self> {
        let mut connection = Connection::open(path)?;
        connection.busy_timeout(Duration::from_secs(5))?;
        connection.pragma_update(None, "journal_mode", "WAL")?;
        connection.pragma_update(None, "synchronous", "NORMAL")?;
        connection.pragma_update(None, "foreign_keys", true)?;
        migrate(&mut connection)?;
        Ok(Self(Arc::new(Mutex::new(connection))))
    }

    pub fn lock(&self) -> MutexGuard<'_, Connection> {
        // A panic while holding the lock rolls its transaction back, so the data is still good.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs `work` as one step that other processes can't interleave with.
    pub fn write<T>(&self, work: impl FnOnce(&Transaction) -> Result<T>) -> Result<T> {
        let mut connection = self.lock();
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let result = work(&transaction)?;
        transaction.commit()?;
        Ok(result)
    }

    /// Records a request, returning false if it was seen before. It is kept until `expires_at`,
    /// when its timestamp is too old to be accepted anyway.
    pub fn first_use(&self, nonce: &str, expires_at: i64, now: i64) -> Result<bool> {
        self.write(|tx| {
            tx.execute("DELETE FROM seen_requests WHERE expires_at < ?1", [now])?;
            let added = tx.execute(
                "INSERT OR IGNORE INTO seen_requests (nonce, expires_at) VALUES (?1, ?2)",
                params![nonce, expires_at],
            )?;
            Ok(added == 1)
        })
    }

    /// Whether the user paused syncing with `ipclip pause`.
    pub fn paused(&self) -> Result<bool> {
        Ok(self.meta("paused")?.is_some_and(|paused| paused != 0))
    }

    pub fn set_paused(&self, paused: bool) -> Result<()> {
        self.set_meta("paused", paused.into())
    }

    pub fn last_cleanup(&self) -> Result<Option<i64>> {
        self.meta("last_cleanup")
    }

    pub fn set_last_cleanup(&self, time: i64) -> Result<()> {
        self.set_meta("last_cleanup", time)
    }

    fn meta(&self, key: &str) -> Result<Option<i64>> {
        read_meta(&self.lock(), key)
    }

    fn set_meta(&self, key: &str, value: i64) -> Result<()> {
        write_meta(&self.lock(), key, value)
    }

    /// Gives the space of deleted rows back to the system.
    pub fn shrink(&self) -> Result<()> {
        let db = self.lock();
        db.execute_batch("VACUUM")?;
        // Until then, the smaller copy is only in SQLite's extra file.
        db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        Ok(())
    }
}

fn migrate(connection: &mut Connection) -> Result<()> {
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value INTEGER NOT NULL) STRICT",
    )?;
    let version = read_meta(&tx, "schema_version")?.unwrap_or(0) as usize;
    ensure!(
        version <= MIGRATIONS.len(),
        "it was made by a newer version of ipclip. Update ipclip on this device"
    );
    for migration in &MIGRATIONS[version..] {
        tx.execute_batch(migration)?;
    }
    if version < MIGRATIONS.len() {
        write_meta(&tx, "schema_version", MIGRATIONS.len() as i64)?;
    }
    tx.commit()?;
    Ok(())
}

fn read_meta(db: &Connection, key: &str) -> Result<Option<i64>> {
    Ok(db
        .query_row("SELECT value FROM meta WHERE key = ?1", [key], |row| {
            row.get(0)
        })
        .optional()?)
}

fn write_meta(db: &Connection, key: &str, value: i64) -> Result<()> {
    db.execute(
        "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
        params![key, value],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reopening_keeps_data_and_a_newer_database_is_refused() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home::open(Some(temp.path().join("home"))).unwrap();
        let db = Db::open(&home).unwrap();
        assert!(db.first_use("n", 100, 0).unwrap());
        // A command opens the database while the background program has it open.
        let second = Db::open(&home).unwrap();
        assert!(!second.first_use("n", 100, 0).unwrap());
        db.lock().execute("UPDATE meta SET value = 99", []).unwrap();
        let error = Db::open(&home).err().unwrap();
        assert!(format!("{error:#}").contains("newer version"));
    }

    #[test]
    fn an_older_database_is_upgraded_with_its_history() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home::open(Some(temp.path().join("home"))).unwrap();
        let old = Connection::open(home.database()).unwrap();
        old.execute_batch(MIGRATIONS[0]).unwrap();
        old.execute_batch(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value INTEGER NOT NULL) STRICT;
             INSERT INTO meta VALUES ('schema_version', 1);
             INSERT INTO peers VALUES (1, 'key', 'mac', 1, 100, 1, 0, NULL);
             INSERT INTO items VALUES ('mine', NULL, 'text', 1, 10), ('theirs', 1, 'text', 1, 20);",
        )
        .unwrap();
        let db = Db::open(&home).unwrap();
        let own: Vec<(String, bool)> = db
            .lock()
            .prepare("SELECT id, own FROM items ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(own, [("mine".into(), true), ("theirs".into(), false)]);
        // Neither is put on the clipboard again.
        assert!(db.next_to_use().unwrap().is_none());
        assert!(db.next_to_restore().unwrap().is_none());
    }

    #[test]
    fn requests_are_forgotten_once_they_expire() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home::open(Some(temp.path().join("home"))).unwrap();
        let db = Db::open(&home).unwrap();
        assert!(db.first_use("a", 100, 0).unwrap());
        assert!(!db.first_use("a", 100, 100).unwrap());
        assert!(db.first_use("b", 300, 101).unwrap());
        let count: i64 = db
            .lock()
            .query_row("SELECT count(*) FROM seen_requests", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }
}

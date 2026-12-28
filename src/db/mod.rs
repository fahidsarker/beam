//! The SQLite database: peers, approvals, the items that are needed right now, and the history. The
//! background program and the commands open it separately, so nothing is kept in memory.

mod approvals;
mod deliveries;
pub mod items;
mod peers;
mod served;

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use rusqlite::{
    Connection, ErrorCode, OptionalExtension, Transaction, TransactionBehavior, params,
};

pub use approvals::Approval;
pub use deliveries::{Status, UNSENT, add_deliveries, set_status};
pub use peers::{NewPeer, Peer, Saved};

use crate::config::Home;
use crate::util;

/// Each entry upgrades the database by one version.
const MIGRATIONS: [&str; 2] = [
    "
    CREATE TABLE peers (
        id              INTEGER PRIMARY KEY AUTOINCREMENT,
        public_key      TEXT    NOT NULL UNIQUE,
        name            TEXT    NOT NULL UNIQUE,
        encryption      INTEGER NOT NULL,
        -- Whether its clipboard sync is on.
        clipboard       INTEGER NOT NULL,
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
    -- The peers whose files are accepted without `beam receive`. A folder can have a name that is
    -- not valid text.
    CREATE TABLE approvals (
        peer_id   INTEGER PRIMARY KEY REFERENCES peers ON DELETE CASCADE,
        folder    BLOB,
        clipboard INTEGER NOT NULL
    ) STRICT;
    CREATE TABLE items (
        id        TEXT    PRIMARY KEY,
        from_peer INTEGER REFERENCES peers ON DELETE SET NULL,
        -- Copied or sent on this device.
        own       INTEGER NOT NULL,
        -- Sent by hand.
        manual    INTEGER NOT NULL,
        kind      TEXT    NOT NULL,
        name      TEXT,
        size      INTEGER NOT NULL,
        parts     TEXT    NOT NULL,
        copied_at INTEGER NOT NULL,
        -- When it was last put on the clipboard here, by a copy or by beam. NULL while it waits
        -- for that, 0 if it isn't meant for the clipboard.
        used_at   INTEGER,
        -- 1 while its content is kept, in `content` or else in the content folder. 2 if it is files
        -- that are elsewhere, and `content` says where.
        stored    INTEGER NOT NULL DEFAULT 0,
        content   BLOB,
        -- 0 if it goes away once nothing needs it, 1 if the history keeps its details, 2 if the
        -- history keeps its content too.
        history   INTEGER NOT NULL,
        -- The start of a text in the history.
        preview   TEXT,
        -- Why something sent here by hand did not arrive.
        problem   TEXT
    ) STRICT;
    CREATE INDEX items_by_use ON items (used_at);
    CREATE INDEX items_by_time ON items (copied_at);
    CREATE TABLE deliveries (
        item_id TEXT    NOT NULL REFERENCES items ON DELETE CASCADE ON UPDATE CASCADE,
        peer_id INTEGER NOT NULL REFERENCES peers ON DELETE CASCADE,
        status  TEXT    NOT NULL,
        reason  TEXT,
        PRIMARY KEY (item_id, peer_id)
    ) STRICT;
    CREATE INDEX deliveries_by_peer ON deliveries (peer_id, status);
    -- The IDs of received items, so that one that is sent again isn't used twice.
    CREATE TABLE seen_items (
        id         TEXT    PRIMARY KEY,
        expires_at INTEGER NOT NULL
    ) STRICT;
    CREATE TABLE seen_requests (
        nonce      TEXT    PRIMARY KEY,
        expires_at INTEGER NOT NULL
    ) STRICT;
    CREATE INDEX seen_requests_by_expiry ON seen_requests (expires_at);
",
    "
    -- The peers that may use the mounts.
    CREATE TABLE served (
        peer_id INTEGER PRIMARY KEY REFERENCES peers ON DELETE CASCADE
    ) STRICT;
",
];

/// How long to wait while another program uses the database.
const BUSY: Duration = Duration::from_secs(5);

/// The most the history may hold, unless the user chose another size.
const HISTORY_SIZE: u64 = 250_000_000;

/// The settings that apply at once. They are here because the background program reads its settings
/// file only when it starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Switches {
    /// Whether what is copied here is synced.
    pub clipboard: bool,
    /// Set by `beam clip pause`.
    pub paused: bool,
    pub history: bool,
    /// The most content the history may hold, in bytes.
    pub history_size: u64,
}

impl Switches {
    pub fn read(db: &Connection) -> Result<Self> {
        let is_set = |key| Ok::<_, anyhow::Error>(read_meta(db, key)?.unwrap_or(0) != 0);
        Ok(Self {
            clipboard: is_set("clipboard")?,
            paused: is_set("paused")?,
            history: is_set("history")?,
            history_size: read_meta(db, "history_size")?.map_or(HISTORY_SIZE, |size| size as u64),
        })
    }

    pub fn write(&self, db: &Connection) -> Result<()> {
        write_meta(db, "clipboard", self.clipboard.into())?;
        write_meta(db, "paused", self.paused.into())?;
        write_meta(db, "history", self.history.into())?;
        write_meta(db, "history_size", self.history_size as i64)
    }
}

#[derive(Clone)]
pub struct Db(Arc<Mutex<Connection>>);

impl Db {
    pub fn open(home: &Home) -> Result<Self> {
        let path = home.database();
        // SQLite gives its extra files the same permissions as this one.
        util::private_file(&path)?;
        let start = Instant::now();
        loop {
            match Self::open_path(&path) {
                // SQLite doesn't wait by itself while another program creates the database.
                Err(error) if is_busy(&error) && start.elapsed() < BUSY => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                db => return db.with_context(|| format!("can't open {}", path.display())),
            }
        }
    }

    fn open_path(path: &Path) -> Result<Self> {
        let mut connection = Connection::open(path)?;
        connection.busy_timeout(BUSY)?;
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

    pub fn switches(&self) -> Result<Switches> {
        Switches::read(&self.lock())
    }

    pub fn set_paused(&self, paused: bool) -> Result<()> {
        self.write(|tx| write_meta(tx, "paused", paused.into()))
    }

    pub fn last_cleanup(&self) -> Result<Option<i64>> {
        read_meta(&self.lock(), "last_cleanup")
    }

    pub fn set_last_cleanup(&self, time: i64) -> Result<()> {
        write_meta(&self.lock(), "last_cleanup", time)
    }

    /// A number that changes when another connection, like the background program's, changed
    /// something.
    pub fn version(&self) -> Result<i64> {
        let db = self.lock();
        Ok(db.query_row("PRAGMA data_version", [], |row| row.get(0))?)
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

fn is_busy(error: &anyhow::Error) -> bool {
    let error = error.downcast_ref::<rusqlite::Error>();
    error.and_then(rusqlite::Error::sqlite_error_code) == Some(ErrorCode::DatabaseBusy)
}

fn migrate(connection: &mut Connection) -> Result<()> {
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value INTEGER NOT NULL) STRICT",
    )?;
    let version = read_meta(&tx, "schema_version")?.unwrap_or(0) as usize;
    ensure!(
        version <= MIGRATIONS.len(),
        "it was made by a newer version of beam. Update beam on this device"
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
    fn a_database_from_before_there_were_mounts_is_upgraded() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home::open(Some(temp.path().join("home"))).unwrap();
        let old = Connection::open(home.database()).unwrap();
        let meta = "CREATE TABLE meta (key TEXT PRIMARY KEY, value INTEGER NOT NULL) STRICT";
        old.execute(meta, []).unwrap();
        old.execute_batch(MIGRATIONS[0]).unwrap();
        write_meta(&old, "schema_version", 1).unwrap();
        let add = "INSERT INTO peers (public_key, name, encryption, clipboard, max_item_size)
                   VALUES (?1, 'laptop', 1, 0, 100)";
        old.execute(add, [hex::encode([1; 32])]).unwrap();
        drop(old);
        for _ in 0..2 {
            let db = Db::open(&home).unwrap();
            assert_eq!(db.peers().unwrap()[0].name, "laptop");
            db.serve_to(&["laptop".into()]).unwrap();
            assert_eq!(db.served().unwrap(), ["laptop"]);
        }
    }

    #[test]
    fn access_is_given_to_all_or_none_and_goes_with_the_peer() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home::open(Some(temp.path().join("home"))).unwrap();
        let db = Db::open(&home).unwrap();
        let names = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let pair = |key, name| {
            let new = NewPeer {
                key: &[key; 32],
                name,
                encryption: true,
                clipboard: false,
                max_item_size: 1,
                typed_address: None,
                addresses: &[],
                taken: &[],
            };
            db.save_peer(&new).unwrap();
        };
        for (key, name) in [(1, "a"), (2, "b"), (3, "c")] {
            pair(key, name);
        }
        let error = db.serve_to(&names(&["a", "nobody"])).unwrap_err();
        assert!(error.to_string().contains("no peer named nobody"));
        assert!(db.served().unwrap().is_empty());
        db.serve_to(&names(&["b", "a", "c"])).unwrap();
        assert!(db.stop_serving(&names(&["a", "nobody"])).is_err());
        assert_eq!(db.served().unwrap(), ["a", "b", "c"]);
        db.rename_peer("a", "z").unwrap();
        assert_eq!(db.served().unwrap(), ["b", "c", "z"]);
        db.remove_peer("z").unwrap();
        pair(1, "a");
        assert_eq!(db.stop_serving(&names(&["a", "b"])).unwrap(), ["b"]);
        assert_eq!(db.stop_serving(&[]).unwrap(), ["c"]);
        assert!(db.served().unwrap().is_empty());
    }

    #[test]
    fn programs_can_create_the_database_at_the_same_moment() {
        for _ in 0..5 {
            let temp = tempfile::tempdir().unwrap();
            let home = Home::open(Some(temp.path().join("home"))).unwrap();
            std::thread::scope(|scope| {
                for _ in 0..8 {
                    scope.spawn(|| drop(Db::open(&home).unwrap()));
                }
            });
        }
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

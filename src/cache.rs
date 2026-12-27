//! The content of items that still have to be sent or put on the clipboard, within a size limit.
//! It is dropped as soon as nothing needs it, except for the latest item, and received files that
//! an app may still be using.

use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, Params, Transaction, params};
use tempfile::TempDir;

use crate::config::{CacheMode, Config, Home};
use crate::content::files::contents;
use crate::db::items::{add_item, has_item, protected, use_item};
use crate::db::{Db, Status, UNSENT, add_deliveries, set_status};
use crate::protocol::Offer;
use crate::util::{self, now_ms};

/// Larger content is kept in its own file instead of in the database.
const MAX_IN_DATABASE: usize = 16 * 1024;
/// How long received files stay after they were put on the clipboard, if there is room.
const KEEP_FILES_MS: i64 = 24 * 60 * 60 * 1000;
/// Marks folders that are still being filled.
const DRAFT: &str = ".part";

pub struct Cache {
    db: Db,
    folder: PathBuf,
    limit: u64,
    mode: CacheMode,
    /// The space set aside for drafts.
    reserved: Arc<AtomicU64>,
}

/// A folder for files that are still arriving, with space set aside for them. Dropping it removes
/// them again.
pub struct Draft {
    folder: TempDir,
    size: u64,
    reserved: Arc<AtomicU64>,
}

impl Draft {
    pub fn path(&self) -> &Path {
        self.folder.path()
    }
}

impl Drop for Draft {
    fn drop(&mut self) {
        // Unlike the `TempDir`, this can remove read-only folders. It is gone if it was stored.
        let _ = remove(self.path());
        self.reserved.fetch_sub(self.size, Ordering::SeqCst);
    }
}

/// The content of a new item.
pub enum Keep<'a> {
    Data(&'a [u8]),
    Files(Draft),
    /// Files that were saved outside of the cache.
    Elsewhere(Vec<PathBuf>),
}

impl<'a> From<&'a [u8]> for Keep<'a> {
    fn from(data: &'a [u8]) -> Self {
        Self::Data(data)
    }
}

impl Keep<'_> {
    /// How much more space it needs in the cache.
    fn size(&self) -> u64 {
        match self {
            Self::Data(data) => data.len() as u64,
            Self::Files(_) | Self::Elsewhere(_) => 0,
        }
    }
}

/// What happened to a received item.
#[derive(Debug, PartialEq, Eq)]
pub enum Added {
    New,
    Known,
    /// There is no room for it until other items were used.
    Full,
}

/// What [`Cache::tidy`] removed.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Tidied {
    pub expired: usize,
    pub forgotten: usize,
    pub stray_files: usize,
}

impl Cache {
    pub fn open(home: &Home, config: &Config, db: Db) -> Result<Self> {
        let folder = home.cache();
        fs::create_dir_all(&folder)
            .with_context(|| format!("can't create {}", folder.display()))?;
        Ok(Self {
            db,
            folder,
            limit: config.cache_size.0,
            mode: config.cache_mode,
            reserved: Arc::default(),
        })
    }

    /// Makes room for files of this size. Returns `None` if that is not possible.
    pub fn draft(&self, size: u64) -> Result<Option<Draft>> {
        self.db.write(|tx| {
            if !self.make_room(tx, size)? {
                return Ok(None);
            }
            let folder = tempfile::Builder::new()
                .suffix(DRAFT)
                .tempdir_in(&self.folder)?;
            self.reserved.fetch_add(size, Ordering::SeqCst);
            Ok(Some(Draft {
                folder,
                size,
                reserved: self.reserved.clone(),
            }))
        })
    }

    /// Removes what was left when ipclip was killed. Only for the background program, because
    /// nothing else uses drafts.
    pub fn remove_drafts(&self) -> Result<()> {
        for path in contents(&self.folder)? {
            if is_draft(&path) {
                remove(&path)?;
            }
        }
        Ok(())
    }

    pub fn folder(&self) -> &Path {
        &self.folder
    }

    /// Records something copied on this device and queues it for every peer. Returns false if the
    /// cache has no room for it, because of received items that weren't on the clipboard yet.
    pub fn add_copy<'a>(&self, offer: &Offer, content: impl Into<Keep<'a>>) -> Result<bool> {
        let content = content.into();
        self.db.write(|tx| {
            if self.mode == CacheMode::Latest {
                tx.execute(
                    &format!(
                        "UPDATE deliveries SET status = 'skipped',
                             reason = 'a newer item replaced it' WHERE {UNSENT}"
                    ),
                    [],
                )?;
            }
            add_item(tx, offer, None)?;
            add_deliveries(tx, &offer.id)?;
            let fits = self.make_room(tx, content.size())?;
            if fits {
                self.store(tx, &offer.id, content)?;
            } else {
                expire(tx, &offer.id)?;
            }
            Ok(fits)
        })
    }

    /// Records something copied on this device that no peer will get.
    pub fn add_skipped(&self, offer: &Offer, reason: &str) -> Result<()> {
        self.db.write(|tx| {
            add_item(tx, offer, None)?;
            add_deliveries(tx, &offer.id)?;
            tx.execute(
                "UPDATE deliveries SET status = 'skipped', reason = ?1 WHERE item_id = ?2",
                [reason, &offer.id],
            )?;
            Ok(())
        })
    }

    /// Records an item from a peer, to be put on the clipboard.
    pub fn add_received<'a>(
        &self,
        peer: i64,
        offer: &Offer,
        content: impl Into<Keep<'a>>,
    ) -> Result<Added> {
        let content = content.into();
        self.db.write(|tx| {
            if has_item(tx, &offer.id)? {
                return Ok(Added::Known);
            }
            if !self.make_room(tx, content.size())? {
                return Ok(Added::Full);
            }
            add_item(tx, offer, Some(peer))?;
            self.store(tx, &offer.id, content)?;
            Ok(Added::New)
        })
    }

    /// Where the files of an item are, or `None` if they are gone.
    pub fn files(&self, id: &str) -> Result<Option<Vec<PathBuf>>> {
        let elsewhere: Option<Option<String>> = self
            .db
            .lock()
            .query_row(
                "SELECT CAST(content AS TEXT) FROM items WHERE id = ?1 AND stored",
                [id],
                |row| row.get(0),
            )
            .optional()?;
        let mut paths = match elsewhere {
            None => return Ok(None),
            Some(Some(paths)) => serde_json::from_str(&paths)?,
            Some(None) => match contents(&self.folder.join(id)) {
                Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
                paths => paths.context("can't read an item from the cache")?,
            },
        };
        paths.retain(|path| path.symlink_metadata().is_ok());
        Ok((!paths.is_empty()).then_some(paths))
    }

    /// The content of an item that is not files, or `None` if it is gone.
    pub fn read(&self, id: &str) -> Result<Option<Vec<u8>>> {
        let content: Option<Option<Vec<u8>>> = self
            .db
            .lock()
            .query_row(
                "SELECT content FROM items WHERE id = ?1 AND stored",
                [id],
                |row| row.get(0),
            )
            .optional()?;
        match content {
            Some(None) => match fs::read(self.folder.join(id)) {
                Ok(content) => Ok(Some(content)),
                Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error).context("can't read an item from the cache"),
            },
            content => Ok(content.flatten()),
        }
    }

    /// Notes what became of an item for one peer.
    pub fn settle(&self, id: &str, peer: i64, status: Status, reason: Option<&str>) -> Result<()> {
        self.db.write(|tx| {
            set_status(tx, id, peer, status, reason)?;
            self.release(tx, now_ms() - KEEP_FILES_MS)
        })
    }

    /// Notes that an item was just put on the clipboard.
    pub fn used(&self, id: &str) -> Result<()> {
        self.db.write(|tx| {
            use_item(tx, id)?;
            self.release(tx, now_ms() - KEEP_FILES_MS)
        })
    }

    /// Whether an item of this size can be received now.
    pub fn has_room(&self, size: u64) -> Result<bool> {
        self.can_fit(&self.db.lock(), size)
    }

    /// Deletes the history. Items that weren't sent yet are kept, unless `unsent` is set. Returns
    /// how many entries were deleted.
    pub fn clear(&self, unsent: bool) -> Result<usize> {
        self.db.write(|tx| {
            let mut deleted = 0;
            if unsent {
                deleted = tx.execute(&format!("DELETE FROM deliveries WHERE {UNSENT}"), [])?;
            }
            Ok(deleted + self.forget(tx, i64::MAX)?)
        })
    }

    /// Removes everything from before the given times, and files that don't belong to any item.
    pub fn tidy(&self, history_from: i64, unsent_from: i64) -> Result<Tidied> {
        self.db.write(|tx| {
            let expired = tx.execute(
                &format!(
                    "UPDATE deliveries SET status = 'expired', reason = 'it was not sent in time'
                     WHERE {UNSENT} AND item_id IN (SELECT id FROM items WHERE copied_at < ?1)"
                ),
                [unsent_from],
            )?;
            // The limit may be lower than it was.
            self.make_room(tx, 0)?;
            Ok(Tidied {
                expired,
                forgotten: self.forget(tx, history_from)?,
                stray_files: self.remove_strays(tx)?,
            })
        })
    }

    /// Deletes the history from before the given time, except for items that may be on the
    /// clipboard. Returns how many entries were deleted, counting an item once for each peer.
    fn forget(&self, tx: &Transaction, before: i64) -> Result<usize> {
        let deliveries = tx.execute(
            &format!(
                "DELETE FROM deliveries WHERE NOT {UNSENT}
                     AND item_id IN (SELECT id FROM items WHERE copied_at < ?1)"
            ),
            [before],
        )?;
        let transfers = tx.execute("DELETE FROM transfers WHERE time < ?1", [before])?;
        self.release(tx, before.max(now_ms() - KEEP_FILES_MS))?;
        let [current, newest] = protected(tx)?;
        let received: Vec<bool> = tx
            .prepare(&format!(
                "DELETE FROM items
                 WHERE copied_at < ?1 AND used_at IS NOT NULL AND NOT stored
                     AND id NOT IN (?2, ?3)
                     AND NOT EXISTS (SELECT 1 FROM deliveries WHERE item_id = id AND {UNSENT})
                 RETURNING NOT own"
            ))?
            .query_map(params![before, current, newest], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        let received = received.into_iter().filter(|received| *received).count();
        Ok(deliveries + transfers + received)
    }

    fn remove_strays(&self, tx: &Transaction) -> Result<usize> {
        let mut known =
            tx.prepare("SELECT 1 FROM items WHERE id = ?1 AND stored AND content IS NULL")?;
        let mut removed = 0;
        for path in contents(&self.folder)? {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            if !is_draft(&path) && !known.exists([name])? {
                remove(&path)?;
                removed += 1;
            }
        }
        Ok(removed)
    }

    fn store(&self, tx: &Transaction, id: &str, content: Keep) -> Result<()> {
        let path = self.folder.join(id);
        let (stored, in_database) = match content {
            Keep::Data(data) if data.len() <= MAX_IN_DATABASE => (1, Some(data.to_vec())),
            Keep::Data(data) => {
                util::write_private(&path, data)?;
                (1, None)
            }
            Keep::Files(draft) => {
                fs::rename(draft.path(), &path).context("can't add files to the cache")?;
                (1, None)
            }
            Keep::Elsewhere(paths) => (2, Some(serde_json::to_vec(&paths)?)),
        };
        tx.execute(
            "UPDATE items SET stored = ?1, content = ?2 WHERE id = ?3",
            params![stored, in_database, id],
        )?;
        Ok(())
    }

    /// Makes sure that `size` more bytes stay within the limit, giving up received files that were
    /// used, then the oldest unsent items, if necessary. Returns false, without giving up any, if
    /// that is not enough.
    fn make_room(&self, tx: &Transaction, size: u64) -> Result<bool> {
        self.release(tx, now_ms() - KEEP_FILES_MS)?;
        if !self.can_fit(tx, size)? {
            return Ok(false);
        }
        let mut total = total_size(tx, "SELECT sum(size) FROM items WHERE stored = 1", [])?
            + self.reserved.load(Ordering::SeqCst);
        let least_needed: Vec<(String, i64)> = tx
            .prepare(
                "SELECT id, size FROM items
                 WHERE stored = 1 AND used_at IS NOT NULL AND id NOT IN (?1, ?2)
                 ORDER BY own, copied_at, rowid",
            )?
            .query_map(protected(tx)?, |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<_, _>>()?;
        for (id, freed) in least_needed {
            if total + size <= self.limit {
                break;
            }
            expire(tx, &id)?;
            self.drop_content(tx, &id)?;
            total -= freed as u64;
        }
        Ok(true)
    }

    /// Whether `size` more bytes would fit next to everything that can't be given up: items that
    /// weren't on the clipboard yet, the one that is there, and the one to put back.
    fn can_fit(&self, db: &Connection, size: u64) -> Result<bool> {
        let fixed = total_size(
            db,
            "SELECT sum(size) FROM items WHERE stored = 1 AND (used_at IS NULL OR id IN (?1, ?2))",
            protected(db)?,
        )?;
        let needed = fixed.saturating_add(self.reserved.load(Ordering::SeqCst));
        Ok(needed.saturating_add(size) <= self.limit)
    }

    /// Drops the content of every item that nothing needs any more. Received files are kept if they
    /// were put on the clipboard after `files_from`.
    fn release(&self, tx: &Transaction, files_from: i64) -> Result<()> {
        let [current, newest] = protected(tx)?;
        let done: Vec<String> = tx
            .prepare_cached(&format!(
                "SELECT id FROM items
                 WHERE stored AND used_at IS NOT NULL AND id NOT IN (?1, ?2)
                     AND NOT EXISTS (SELECT 1 FROM deliveries WHERE item_id = id AND {UNSENT})
                     AND NOT (stored = 1 AND kind = 'files' AND NOT own AND used_at > ?3)"
            ))?
            .query_map(params![current, newest, files_from], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        for id in done {
            self.drop_content(tx, &id)?;
        }
        Ok(())
    }

    fn drop_content(&self, tx: &Transaction, id: &str) -> Result<()> {
        tx.execute(
            "UPDATE items SET stored = 0, content = NULL WHERE id = ?1",
            [id],
        )?;
        remove(&self.folder.join(id)).context("can't remove an item from the cache")
    }
}

fn is_draft(path: &Path) -> bool {
    path.to_string_lossy().ends_with(DRAFT)
}

/// Removes a file or folder, if it is there.
pub fn remove(path: &Path) -> io::Result<()> {
    let result = match path.symlink_metadata() {
        Ok(details) if details.is_dir() => match fs::remove_dir_all(path) {
            Err(error) if error.kind() == ErrorKind::PermissionDenied => {
                make_writable(path).and_then(|()| fs::remove_dir_all(path))
            }
            result => result,
        },
        Ok(_) => fs::remove_file(path),
        Err(error) => Err(error),
    };
    match result {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// Received folders can be read-only, which keeps what is in them from being removed.
fn make_writable(folder: &Path) -> io::Result<()> {
    fs::set_permissions(folder, fs::Permissions::from_mode(0o700))?;
    for path in contents(folder)? {
        if path.symlink_metadata()?.is_dir() {
            make_writable(&path)?;
        }
    }
    Ok(())
}

/// Gives up sending an item to the peers that didn't get it yet.
fn expire(tx: &Transaction, id: &str) -> Result<()> {
    tx.execute(
        &format!(
            "UPDATE deliveries SET status = 'expired', reason = 'the cache was full'
             WHERE item_id = ?1 AND {UNSENT}"
        ),
        [id],
    )?;
    Ok(())
}

fn total_size(db: &Connection, query: &str, params: impl Params) -> Result<u64> {
    let size: Option<i64> = db
        .prepare_cached(query)?
        .query_row(params, |row| row.get(0))?;
    Ok(size.unwrap_or(0) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::NewPeer;
    use crate::protocol::{Format, Part};

    /// Two peers, and room for 100KB. Items are 30KB, so they are kept in files, except for the
    /// small ones.
    struct Setup {
        _temp: tempfile::TempDir,
        home: Home,
        db: Db,
        cache: Cache,
        peers: Vec<i64>,
    }

    fn setup(mode: CacheMode) -> Setup {
        let temp = tempfile::tempdir().unwrap();
        let home = Home::open(Some(temp.path().join("home"))).unwrap();
        let db = Db::open(&home).unwrap();
        for (key, name) in [(1, "a"), (2, "b")] {
            let peer = NewPeer {
                key: &[key; 32],
                name,
                encryption: true,
                max_item_size: 100,
                typed_address: None,
                addresses: &[],
            };
            db.save_peer(&peer).unwrap();
        }
        let config = Config {
            cache_size: crate::config::Size(100_000),
            cache_mode: mode,
            ..Config::default()
        };
        let cache = Cache::open(&home, &config, db.clone()).unwrap();
        let peers = db.peers().unwrap().iter().map(|peer| peer.id).collect();
        Setup {
            _temp: temp,
            home,
            db,
            cache,
            peers,
        }
    }

    fn offer(id: &str, copied_at: i64, size: usize) -> Offer {
        Offer {
            id: id.into(),
            copied_at,
            parts: vec![Part::data(Format::Text, size as u64)],
            manual: false,
        }
    }

    impl Setup {
        fn copy(&self, id: &str, copied_at: i64, size: usize) -> bool {
            let content = vec![b'x'; size];
            let offer = offer(id, copied_at, size);
            let added = self.cache.add_copy(&offer, &content[..]).unwrap();
            self.check_limit();
            added
        }

        fn receive(&self, id: &str, copied_at: i64, size: usize) -> Added {
            let (content, offer) = (vec![b'x'; size], offer(id, copied_at, size));
            let added = self.cache.add_received(self.peers[0], &offer, &content[..]);
            self.check_limit();
            added.unwrap()
        }

        fn sent(&self, id: &str) {
            for peer in &self.peers {
                self.cache.settle(id, *peer, Status::Sent, None).unwrap();
            }
        }

        fn check_limit(&self) {
            let files = fs::read_dir(self.home.cache()).unwrap();
            let on_disk: u64 = files
                .map(|file| file.unwrap().metadata().unwrap().len())
                .sum();
            assert!(on_disk <= 100_000, "{on_disk} bytes are stored");
        }

        /// The items whose content is still there.
        fn stored(&self) -> Vec<String> {
            let ids: Vec<String> = self
                .db
                .lock()
                .prepare("SELECT id FROM items ORDER BY id")
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            let kept = |id: &String| self.cache.read(id).unwrap().is_some();
            ids.into_iter().filter(kept).collect()
        }

        fn status(&self, status: Status) -> usize {
            self.db.syncs(None, Some(status), 1000).unwrap().len()
        }
    }

    #[test]
    fn content_is_kept_until_every_peer_has_it() {
        let setup = setup(CacheMode::All);
        for (id, copied_at, size) in [("a", 1, 30_000), ("b", 2, 10), ("c", 3, 30_000)] {
            assert!(setup.copy(id, copied_at, size));
            assert_eq!(setup.cache.read(id).unwrap().unwrap().len(), size);
        }
        let first = setup.peers[0];
        setup.cache.settle("a", first, Status::Sent, None).unwrap();
        assert_eq!(setup.stored(), ["a", "b", "c"]);
        for id in ["a", "b", "c"] {
            setup.sent(id);
        }
        // Except the latest item, which may have to be put back on the clipboard.
        assert_eq!(setup.stored(), ["c"]);
        assert_eq!(setup.status(Status::Sent), 6);
    }

    #[test]
    fn a_full_cache_gives_up_the_oldest_unsent_items() {
        let setup = setup(CacheMode::All);
        for (n, id) in ["a", "b", "c", "d"].iter().enumerate() {
            assert!(setup.copy(id, n as i64 + 1, 30_000));
        }
        assert_eq!(setup.stored(), ["b", "c", "d"]);
        assert_eq!(setup.status(Status::Expired), 2);
        // Something received needs the space, but the item on the clipboard is never given up.
        assert_eq!(setup.receive("e", 5, 60_000), Added::New);
        assert_eq!(setup.stored(), ["d", "e"]);
        assert_eq!(setup.receive("f", 6, 60_000), Added::Full);
        assert_eq!(setup.stored(), ["d", "e"]);
        assert!(!setup.cache.has_room(10_001).unwrap());
        assert!(setup.cache.has_room(10_000).unwrap());
        // A received item was promised to arrive, so a new copy has to do without.
        assert!(!setup.copy("g", 7, 60_000));
        assert_eq!(setup.stored(), ["d", "e"]);
        // Once it was used, its space is free for the next one.
        setup.cache.used("e").unwrap();
        assert!(setup.copy("h", util::now_ms(), 90_000));
        assert_eq!(setup.stored(), ["h"]);
    }

    #[test]
    fn an_item_that_arrives_twice_is_used_once() {
        let setup = setup(CacheMode::All);
        assert_eq!(setup.receive("a", 1, 10), Added::New);
        assert_eq!(setup.receive("a", 1, 10), Added::Known);
        setup.cache.used("a").unwrap();
        assert_eq!(setup.receive("a", 1, 10), Added::Known);
        assert!(setup.db.next_to_use().unwrap().is_none());
    }

    #[test]
    fn the_latest_mode_keeps_one_unsent_item() {
        let setup = setup(CacheMode::Latest);
        setup.copy("a", 1, 30_000);
        setup
            .cache
            .settle("a", setup.peers[0], Status::Sent, None)
            .unwrap();
        setup.copy("b", 2, 30_000);
        assert_eq!(setup.stored(), ["b"]);
        assert_eq!(setup.status(Status::Sent), 1);
        assert_eq!(setup.status(Status::Skipped), 1);
        for peer in &setup.peers {
            assert_eq!(setup.db.next_to_send(*peer).unwrap().unwrap().id, "b");
        }
    }

    #[test]
    fn tidying_removes_what_is_too_old_but_not_the_clipboard() {
        let setup = setup(CacheMode::All);
        setup.copy("sent", 10, 30_000);
        setup.sent("sent");
        setup.copy("unsent", 20, 30_000);
        assert_eq!(setup.receive("received", 30, 10), Added::New);
        setup.cache.used("received").unwrap();
        assert_eq!(setup.receive("waiting", 40, 10), Added::New);
        setup.copy("latest", 50, 30_000);
        setup.sent("latest");
        fs::write(setup.home.cache().join("stray"), "x").unwrap();

        let tidied = setup.cache.tidy(1, 1).unwrap();
        let strays = Tidied {
            stray_files: 1,
            ..Tidied::default()
        };
        assert_eq!(tidied, strays);
        assert_eq!(setup.stored(), ["latest", "unsent", "waiting"]);

        let tidied = setup.cache.tidy(1000, 1000).unwrap();
        assert_eq!((tidied.expired, tidied.forgotten), (2, 7));
        assert_eq!(setup.stored(), ["latest", "waiting"]);
        for (id, known) in [("sent", false), ("unsent", false), ("received", false)] {
            assert_eq!(setup.db.has_item(id).unwrap(), known, "{id}");
        }
    }

    #[test]
    fn clearing_the_history_keeps_unsent_items_and_shrinks_the_database() {
        let setup = setup(CacheMode::All);
        for n in 0..300 {
            assert!(setup.copy(&format!("sent{n}"), n, 300));
            setup.sent(&format!("sent{n}"));
        }
        setup.copy("unsent", 1000, 10);
        setup.copy("latest", 1001, 10);
        setup.sent("latest");
        setup.db.shrink().unwrap();
        let before = util::file_size(&setup.home.database());
        assert_eq!(setup.cache.clear(false).unwrap(), 602);
        setup.db.shrink().unwrap();
        let after = util::file_size(&setup.home.database());
        assert!(after < before, "{before} -> {after}");
        assert_eq!(setup.stored(), ["latest", "unsent"]);
        assert_eq!(setup.db.unsent(setup.peers[0]).unwrap(), 1);
        assert_eq!(setup.cache.clear(true).unwrap(), 2);
        assert_eq!(setup.stored(), ["latest"]);
        assert_eq!(setup.db.unsent(setup.peers[0]).unwrap(), 0);
    }

    impl Setup {
        /// Files that arrived completely, but were not added yet.
        fn draft(&self, size: usize) -> Option<Draft> {
            let draft = self.cache.draft(size as u64).unwrap()?;
            fs::create_dir(draft.path().join("dir")).unwrap();
            fs::write(draft.path().join("dir/file"), vec![b'x'; size]).unwrap();
            Some(draft)
        }

        fn receive_files(&self, id: &str, copied_at: i64, size: usize) {
            let draft = self.draft(size).unwrap();
            let offer = Offer {
                parts: vec![Part::data(Format::Files, size as u64)],
                ..offer(id, copied_at, 0)
            };
            let added = self
                .cache
                .add_received(self.peers[0], &offer, Keep::Files(draft));
            assert_eq!(added.unwrap(), Added::New);
        }

        fn has_files(&self, id: &str) -> bool {
            let files = self.cache.files(id).unwrap();
            assert_eq!(files.is_some(), self.home.cache().join(id).exists());
            files.is_some()
        }
    }

    #[test]
    fn received_files_stay_for_a_day_if_there_is_room() {
        let setup = setup(CacheMode::All);
        for (n, id) in ["a", "b", "c"].iter().enumerate() {
            setup.receive_files(id, n as i64, 30_000);
            setup.cache.used(id).unwrap();
        }
        assert_eq!(setup.cache.clear(false).unwrap(), 2);
        assert!(!setup.has_files("a") && !setup.has_files("b") && setup.has_files("c"));

        setup.receive_files("d", 4, 30_000);
        setup.cache.used("d").unwrap();
        assert!(setup.has_files("c"));
        // They are given up before unsent items, unless they are on the clipboard.
        assert!(setup.copy("unsent", 0, 30_000));
        setup.receive_files("e", 5, 30_000);
        assert!(!setup.has_files("c") && setup.has_files("d") && setup.has_files("e"));
        assert_eq!(setup.db.unsent(setup.peers[0]).unwrap(), 1);

        setup.cache.used("e").unwrap();
        let yesterday = now_ms() - KEEP_FILES_MS;
        let update = "UPDATE items SET used_at = ?1 WHERE id = 'd'";
        setup.db.lock().execute(update, [yesterday]).unwrap();
        setup.cache.tidy(0, 0).unwrap();
        assert!(!setup.has_files("d") && setup.has_files("e"));
    }

    #[test]
    fn files_that_are_still_arriving_count_towards_the_limit() {
        let setup = setup(CacheMode::All);
        let draft = setup.draft(60_000).unwrap();
        assert!(!setup.cache.has_room(40_001).unwrap());
        assert!(setup.draft(40_001).is_none());
        assert_eq!(setup.receive("a", 1, 40_001), Added::Full);
        // Cleaning up leaves them alone.
        assert_eq!(setup.cache.tidy(0, 0).unwrap().stray_files, 0);
        assert!(draft.path().exists());
        drop(draft);
        assert_eq!(setup.receive("a", 1, 40_001), Added::New);
        assert_eq!(fs::read_dir(setup.home.cache()).unwrap().count(), 1);
        // Left over when ipclip is killed.
        fs::create_dir(setup.home.cache().join("x.part")).unwrap();
        setup.cache.remove_drafts().unwrap();
        assert_eq!(fs::read_dir(setup.home.cache()).unwrap().count(), 1);
    }

    #[test]
    fn read_only_folders_can_be_removed() {
        let setup = setup(CacheMode::All);
        let draft = |setup: &Setup| {
            let draft = setup.cache.draft(10).unwrap().unwrap();
            let folder = draft.path().join("folder/inside");
            fs::create_dir_all(&folder).unwrap();
            fs::write(folder.join("file"), "x").unwrap();
            for folder in [&folder, &draft.path().join("folder")] {
                fs::set_permissions(folder, fs::Permissions::from_mode(0o500)).unwrap();
            }
            draft
        };
        let left = |setup: &Setup| contents(setup.cache.folder()).unwrap().len();
        drop(draft(&setup));
        assert_eq!(left(&setup), 0);

        let offer = Offer {
            parts: vec![Part::data(Format::Files, 10)],
            ..offer("a", 1, 0)
        };
        let content = Keep::Files(draft(&setup));
        let added = setup.cache.add_received(setup.peers[0], &offer, content);
        assert_eq!(added.unwrap(), Added::New);
        assert_eq!(left(&setup), 1);
        remove(&setup.cache.folder().join("a")).unwrap();
        assert_eq!(left(&setup), 0);
    }

    #[test]
    fn files_saved_elsewhere_are_never_removed() {
        let setup = setup(CacheMode::All);
        let path = setup.home.dir().join("saved.txt");
        fs::write(&path, "x").unwrap();
        let offer = Offer {
            parts: vec![Part::data(Format::Files, 5_000_000)],
            ..offer("a", 1, 0)
        };
        let content = Keep::Elsewhere(vec![path.clone()]);
        let added = setup.cache.add_received(setup.peers[0], &offer, content);
        assert_eq!(added.unwrap(), Added::New);
        assert_eq!(setup.cache.files("a").unwrap(), Some(vec![path.clone()]));
        // They don't take up room here.
        assert!(setup.copy("b", 2, 90_000));
        setup.cache.used("a").unwrap();
        setup.cache.used("b").unwrap();
        assert!(setup.cache.files("a").unwrap().is_none());
        assert!(path.exists());
    }
}

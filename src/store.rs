//! The content of items that are needed right now: copies that still have to be sent, received items
//! that wait for the clipboard, and what is on it. Everything else is removed at once, unless the
//! history keeps it (see [`crate::history`]).

use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rusqlite::{OptionalExtension, Transaction, params};
use tempfile::TempDir;

use crate::clipboard::{Content, Formats};
use crate::config::{Config, Home};
use crate::content::files::contents;
use crate::db::items::{Origin, add_item, has_seen, protected, use_item};
use crate::db::{Db, Status, Switches, UNSENT, add_deliveries, set_status};
use crate::history;
use crate::protocol::{Offer, files};
use crate::util::{self, DAY_MS, now_ms};

/// Larger content is kept in its own file instead of in the database.
const MAX_IN_DATABASE: usize = 16 * 1024;
/// How long received files stay at least after they were put on the clipboard. An app may still be
/// using them.
const KEEP_FILES_MS: i64 = 60 * 60 * 1000;
/// How much longer than the retry window a copy is kept, so that the last retry comes first.
const LAST_RETRY_MS: i64 = 5_000;
/// Marks folders that are still being filled.
const DRAFT: &str = ".part";

pub struct Store {
    pub(crate) db: Db,
    folder: PathBuf,
    /// How long a copy is kept for a peer that can't get it, unless there is a history.
    retry_window_ms: i64,
    /// How long a peer may send an item again.
    unsent_ms: i64,
}

/// A folder for files that are still arriving. Dropping it removes them again.
pub struct Draft(TempDir);

impl Draft {
    pub fn path(&self) -> &Path {
        self.0.path()
    }
}

impl Drop for Draft {
    fn drop(&mut self) {
        // Unlike the `TempDir`, this can remove read-only folders. It is gone if it was stored.
        let _ = remove(self.path());
    }
}

/// The content of a new item.
pub enum Keep<'a> {
    Data(&'a [u8]),
    Files(Draft),
    /// Files that are somewhere else. Only their location is kept.
    Elsewhere(Vec<PathBuf>),
    /// There is nothing to keep, because it wasn't sent or did not arrive.
    Nothing,
}

impl<'a> From<&'a [u8]> for Keep<'a> {
    fn from(data: &'a [u8]) -> Self {
        Self::Data(data)
    }
}

/// What became of an item from a peer.
#[derive(Debug, PartialEq, Eq)]
pub enum Added {
    New,
    /// It was received before.
    Before,
    /// Clipboard sync was turned off while it arrived, so it was dropped.
    ClipboardOff,
}

/// What [`Store::tidy`] removed.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Tidied {
    pub expired: usize,
    pub stray_files: usize,
}

impl Store {
    pub fn open(home: &Home, config: &Config, db: Db) -> Result<Self> {
        let folder = home.content();
        fs::create_dir_all(&folder)
            .with_context(|| format!("can't create {}", folder.display()))?;
        Ok(Self {
            db,
            folder,
            retry_window_ms: config.retry_window().as_millis() as i64,
            unsent_ms: i64::from(config.unsent_days) * DAY_MS,
        })
    }

    pub fn draft(&self) -> Result<Draft> {
        let mut folder = tempfile::Builder::new();
        Ok(Draft(folder.suffix(DRAFT).tempdir_in(&self.folder)?))
    }

    /// Cleans up what was left when beam was killed. Only for the background program, because
    /// nothing else uses drafts or sends copies.
    pub fn recover(&self) -> Result<()> {
        for path in contents(&self.folder)? {
            if is_draft(&path) {
                remove(&path)?;
            }
        }
        self.db.lock().execute(
            "UPDATE deliveries SET status = 'queued' WHERE status = 'sending'",
            [],
        )?;
        Ok(())
    }

    pub fn folder(&self) -> &Path {
        &self.folder
    }

    /// Records something copied on this device and queues it for the peers.
    pub fn add_copy<'a>(&self, offer: &Offer, content: impl Into<Keep<'a>>) -> Result<()> {
        self.db.write(|tx| {
            let switches = Switches::read(tx)?;
            // It may have been turned off since then.
            if !switches.clipboard {
                return Ok(());
            }
            self.add(tx, offer, Origin::Copied, content.into())?;
            // Without a history there is no catching up, so a pause means that it isn't sent.
            if switches.history || !switches.paused {
                add_deliveries(tx, &offer.id)?;
            }
            self.finish(tx)
        })
    }

    /// Records something copied on this device that no peer will get.
    pub fn add_skipped(&self, offer: &Offer, reason: &str) -> Result<()> {
        self.db.write(|tx| {
            let switches = Switches::read(tx)?;
            if !switches.clipboard || !switches.history {
                return Ok(());
            }
            self.add(tx, offer, Origin::Copied, Keep::Nothing)?;
            add_deliveries(tx, &offer.id)?;
            skip_all(tx, &offer.id, reason)?;
            self.finish(tx)
        })
    }

    /// Records an item from a peer, to be put on the clipboard.
    pub fn add_received<'a>(
        &self,
        peer: i64,
        offer: &Offer,
        content: impl Into<Keep<'a>>,
    ) -> Result<Added> {
        self.db.write(|tx| {
            if has_seen(tx, &offer.id)? {
                return Ok(Added::Before);
            }
            if !offer.manual && !Switches::read(tx)?.clipboard {
                return Ok(Added::ClipboardOff);
            }
            tx.execute(
                "INSERT INTO seen_items (id, expires_at) VALUES (?1, ?2)",
                params![offer.id, now_ms() + self.unsent_ms],
            )?;
            self.add(tx, offer, Origin::Received(peer), content.into())?;
            self.finish(tx)?;
            Ok(Added::New)
        })
    }

    /// Adds an item with its content, and to the history if that is on. [`Store::finish`] has to
    /// follow.
    pub(crate) fn add(
        &self,
        tx: &Transaction,
        offer: &Offer,
        origin: Origin,
        content: Keep,
    ) -> Result<()> {
        let history = history::level(&Switches::read(tx)?, offer, &content);
        add_item(tx, offer, origin, history)?;
        let path = self.folder.join(&offer.id);
        let mut preview = None;
        let (stored, in_database) = match content {
            Keep::Data(data) => {
                if history == 2 {
                    preview = history::preview(offer, data);
                }
                if data.len() <= MAX_IN_DATABASE {
                    (1, Some(data.to_vec()))
                } else {
                    util::write_private(&path, data)?;
                    (1, None)
                }
            }
            Keep::Files(draft) => {
                fs::rename(draft.path(), &path).context("can't keep the files")?;
                (1, None)
            }
            Keep::Elsewhere(paths) => (2, Some(serde_json::to_vec(&paths)?)),
            Keep::Nothing => (0, None),
        };
        tx.execute(
            "UPDATE items SET stored = ?1, content = ?2, preview = ?3 WHERE id = ?4",
            params![stored, in_database, preview, offer.id],
        )?;
        Ok(())
    }

    /// Has to be called after adding something: makes room in the history, and removes what isn't
    /// needed any more.
    pub(crate) fn finish(&self, tx: &Transaction) -> Result<()> {
        self.trim_history(tx)?;
        self.release(tx)
    }

    /// Where the files of an item are, or `None` if any of them is gone.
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
        let paths: Vec<PathBuf> = match elsewhere {
            None => return Ok(None),
            Some(Some(paths)) => serde_json::from_str(&paths)?,
            Some(None) => match contents(&self.folder.join(id)) {
                Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
                paths => paths.context("can't read a stored item")?,
            },
        };
        let complete = paths.iter().all(|path| path.symlink_metadata().is_ok());
        Ok((complete && !paths.is_empty()).then_some(paths))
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
                Err(error) => Err(error).context("can't read a stored item"),
            },
            content => Ok(content.flatten()),
        }
    }

    /// What to put on the clipboard for an item, or `None` if its content is gone.
    pub fn content(&self, item: &Offer) -> Result<Option<Content>> {
        if files(&item.parts).is_some() {
            return Ok(self.files(&item.id)?.map(Content::Files));
        }
        match self.read(&item.id)? {
            Some(data) => {
                let formats = Formats::from_parts(&item.parts, &data).context("it is damaged")?;
                Ok(Some(Content::Data(formats)))
            }
            None => Ok(None),
        }
    }

    /// Notes what became of an item for one peer.
    pub fn settle(&self, id: &str, peer: i64, status: Status, reason: Option<&str>) -> Result<()> {
        self.db.write(|tx| {
            set_status(tx, id, peer, status, reason)?;
            self.release(tx)
        })
    }

    /// Notes that an item was just put on the clipboard.
    pub fn used(&self, id: &str) -> Result<()> {
        self.db.write(|tx| {
            use_item(tx, id)?;
            self.release(tx)
        })
    }

    /// Turns clipboard sync on or off. Off means that nothing copied is kept, sent or used any
    /// more.
    pub fn set_clipboard(&self, on: bool) -> Result<()> {
        self.db.write(|tx| {
            let switches = Switches::read(tx)?;
            Switches {
                clipboard: on,
                ..switches
            }
            .write(tx)?;
            if !on {
                tx.execute(
                    &format!(
                        "UPDATE deliveries SET status = 'skipped',
                             reason = 'clipboard sync was turned off' WHERE {UNSENT}"
                    ),
                    [],
                )?;
                tx.execute(
                    "UPDATE items SET used_at = 0 WHERE own OR used_at IS NULL AND NOT manual",
                    [],
                )?;
            }
            self.release(tx)
        })
    }

    /// Gives up on copies that no history keeps, if the normal retries are over.
    pub fn give_up(&self) -> Result<()> {
        self.db.write(|tx| self.expire(tx, 0))
    }

    /// The same, but leaves some time for the last retry. For peers that aren't being retried, like
    /// those that declined.
    pub fn give_up_late(&self) -> Result<()> {
        self.db.write(|tx| self.expire(tx, LAST_RETRY_MS))
    }

    /// Gives up on copies this long after the retry window, unless the history keeps them for a
    /// peer that comes back. One that is on its way is never cut off.
    pub(crate) fn expire(&self, tx: &Transaction, late_ms: i64) -> Result<()> {
        let before = now_ms() - self.retry_window_ms - late_ms;
        let expired = tx
            .prepare_cached(
                "UPDATE deliveries SET status = 'expired', reason = 'it could not be sent in time'
                 WHERE status IN ('queued', 'waiting') AND item_id IN
                     (SELECT id FROM items WHERE copied_at < ?1 AND NOT (history = 2 AND ?2))",
            )?
            .execute(params![before, Switches::read(tx)?.history])?;
        if expired > 0 {
            self.release(tx)?;
        }
        Ok(())
    }

    /// Removes received files that were on the clipboard long enough.
    pub fn release_files(&self) -> Result<()> {
        self.db.write(|tx| self.release(tx))
    }

    /// Removes everything that is too old, and files that don't belong to any item.
    pub fn tidy(&self) -> Result<Tidied> {
        self.db.write(|tx| {
            let expired = tx.execute(
                "UPDATE deliveries SET status = 'expired', reason = 'it could not be sent in time'
                 WHERE status IN ('queued', 'waiting') AND item_id IN
                     (SELECT id FROM items WHERE copied_at < ?1)",
                [now_ms() - self.unsent_ms],
            )?;
            tx.execute("DELETE FROM seen_items WHERE expires_at < ?1", [now_ms()])?;
            self.release(tx)?;
            Ok(Tidied {
                expired,
                stray_files: self.remove_strays(tx)?,
            })
        })
    }

    fn remove_strays(&self, tx: &Transaction) -> Result<usize> {
        let mut known =
            tx.prepare("SELECT 1 FROM items WHERE id = ?1 AND stored = 1 AND content IS NULL")?;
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

    /// Removes the items that nothing needs any more, with everything known about them. For those
    /// in the history, only removes content that is too large for it.
    pub(crate) fn release(&self, tx: &Transaction) -> Result<()> {
        tx.prepare_cached(&format!(
            "DELETE FROM deliveries WHERE NOT {UNSENT}
                 AND item_id IN (SELECT id FROM items WHERE history = 0)"
        ))?
        .execute([])?;
        let [current, newest] = protected(tx)?;
        // Without clipboard sync nothing is ever put back, but files on the clipboard have to stay.
        let puts_back = Switches::read(tx)?.clipboard;
        let done: Vec<(String, u8)> = tx
            .prepare_cached(&format!(
                "SELECT id, history FROM items
                 WHERE (history = 0 OR history = 1 AND stored)
                     AND used_at IS NOT NULL
                     AND NOT (id IN (?1, ?2) AND (?4 OR kind = 'files'))
                     AND NOT EXISTS (SELECT 1 FROM deliveries WHERE item_id = id AND {UNSENT})
                     AND NOT (stored = 1 AND kind = 'files' AND NOT own AND used_at > ?3)"
            ))?
            .query_map(
                params![current, newest, now_ms() - KEEP_FILES_MS, puts_back],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?
            .collect::<Result<_, _>>()?;
        for (id, history) in done {
            if history == 0 {
                tx.execute("DELETE FROM items WHERE id = ?1", [&id])?;
            } else {
                let update = "UPDATE items SET stored = 0, content = NULL WHERE id = ?1";
                tx.execute(update, [&id])?;
            }
            remove(&self.folder.join(id)).context("can't remove a stored item")?;
        }
        Ok(())
    }
}

/// Notes that an item is not meant to be sent to anyone.
pub(crate) fn skip_all(tx: &Transaction, id: &str, reason: &str) -> Result<()> {
    tx.execute(
        "UPDATE deliveries SET status = 'skipped', reason = ?1 WHERE item_id = ?2",
        [reason, id],
    )?;
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::NewPeer;
    use crate::history::Filter;
    use crate::protocol::{Format, Part};

    /// Two peers that sync their clipboards. Items over 16KB are kept in files.
    struct Setup {
        _temp: tempfile::TempDir,
        db: Db,
        store: Store,
        peers: Vec<i64>,
    }

    fn setup(history: bool) -> Setup {
        let temp = tempfile::tempdir().unwrap();
        let home = Home::open(Some(temp.path().join("home"))).unwrap();
        let db = Db::open(&home).unwrap();
        for (key, name) in [(1, "a"), (2, "b")] {
            let peer = NewPeer {
                key: &[key; 32],
                name,
                encryption: true,
                clipboard: true,
                max_item_size: 100,
                typed_address: None,
                addresses: &[],
                taken: &[],
            };
            db.save_peer(&peer).unwrap();
        }
        let store = Store::open(&home, &Config::default(), db.clone()).unwrap();
        store.set_clipboard(true).unwrap();
        if history {
            store.start_history(None).unwrap();
        }
        let peers = db.peers().unwrap().iter().map(|peer| peer.id).collect();
        Setup {
            _temp: temp,
            db,
            store,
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
        fn copy(&self, id: &str, copied_at: i64, size: usize) {
            let content = vec![b'x'; size];
            let offer = offer(id, copied_at, size);
            self.store.add_copy(&offer, &content[..]).unwrap();
        }

        fn receive(&self, id: &str, copied_at: i64, size: usize) -> bool {
            let (content, offer) = (vec![b'x'; size], offer(id, copied_at, size));
            let added = self.store.add_received(self.peers[0], &offer, &content[..]);
            added.unwrap() == Added::New
        }

        fn sent(&self, id: &str) {
            for peer in &self.peers {
                self.store.settle(id, *peer, Status::Sent, None).unwrap();
            }
        }

        fn column(&self, query: &str) -> Vec<String> {
            let db = self.db.lock();
            let mut query = db.prepare(query).unwrap();
            let rows = query.query_map([], |row| row.get(0)).unwrap();
            rows.collect::<Result<_, _>>().unwrap()
        }

        /// The items whose content is still there.
        fn stored(&self) -> Vec<String> {
            let ids = self.column("SELECT id FROM items ORDER BY id");
            let kept = |id: &String| self.store.read(id).unwrap().is_some();
            ids.into_iter().filter(kept).collect()
        }

        fn statuses(&self) -> Vec<String> {
            self.column(
                "SELECT status FROM deliveries JOIN items ON id = item_id ORDER BY copied_at",
            )
        }

        fn left_in_folder(&self) -> usize {
            contents(self.store.folder()).unwrap().len()
        }
    }

    #[test]
    fn content_is_kept_until_every_peer_has_it() {
        for history in [false, true] {
            let setup = setup(history);
            let now = now_ms();
            for (n, (id, size)) in [("a", 30_000), ("b", 10), ("c", 30_000)].iter().enumerate() {
                setup.copy(id, now + n as i64, *size);
                assert_eq!(setup.store.read(id).unwrap().unwrap().len(), *size);
            }
            let first = setup.peers[0];
            setup.store.settle("a", first, Status::Sent, None).unwrap();
            assert_eq!(setup.stored(), ["a", "b", "c"]);
            for id in ["a", "b", "c"] {
                setup.sent(id);
            }
            if history {
                assert_eq!(setup.stored(), ["a", "b", "c"]);
                assert_eq!(setup.statuses(), ["sent"; 6]);
            } else {
                // Except the latest item, which may have to be put back on the clipboard.
                assert_eq!(setup.column("SELECT id FROM items"), ["c"]);
                assert!(setup.statuses().is_empty());
                assert_eq!(setup.left_in_folder(), 1);
            }
        }
    }

    #[test]
    fn copies_are_given_up_after_the_retry_window_unless_there_is_a_history() {
        let late = now_ms() - Config::default().retry_window().as_millis() as i64 - 1000;
        let setup = setup(false);
        setup.copy("late", late, 30_000);
        setup.copy("sending", late, 30_000);
        assert!(setup.db.start_sending("sending", setup.peers[0]).unwrap());
        setup.copy("new", now_ms(), 10);
        // There may be one more try on its way.
        setup.store.give_up_late().unwrap();
        assert_eq!(setup.stored(), ["late", "new", "sending"]);
        setup.store.give_up().unwrap();
        // What is being sent at the moment is never cut off.
        assert_eq!(setup.stored(), ["new", "sending"]);
        assert_eq!(setup.db.unsent(setup.peers[0]).unwrap(), 2);
        assert_eq!(setup.db.unsent(setup.peers[1]).unwrap(), 1);
        assert!(!setup.db.start_sending("late", setup.peers[0]).unwrap());

        // Turning the history off means that waiting copies fall under the same rule.
        let setup = self::setup(true);
        setup.copy("late", late, 10);
        setup.store.give_up().unwrap();
        assert_eq!(setup.statuses(), ["queued"; 2]);
        setup.store.stop_history().unwrap();
        setup.store.give_up().unwrap();
        assert_eq!(setup.statuses(), ["expired"; 2]);
    }

    #[test]
    fn a_history_that_is_full_gives_up_the_oldest_items() {
        let setup = setup(true);
        setup.store.start_history(Some(100_000)).unwrap();
        // Too old to be kept outside of the history.
        for (n, id) in ["a", "b", "c", "d"].iter().enumerate() {
            setup.copy(id, n as i64 + 1, 30_000);
            let (_, used) = setup.store.history_use().unwrap();
            assert!(used <= 100_000);
        }
        assert_eq!(setup.stored(), ["b", "c", "d"]);
        // Even though both peers still miss them.
        assert_eq!(setup.db.unsent(setup.peers[0]).unwrap(), 3);
        setup.copy("large", 5, 100_001);
        let entries = setup.store.entries(&Filter::default()).unwrap();
        assert_eq!(entries.len(), 4);
        assert!(entries[0].id == "large" && entries[0].preview.is_none());
        // It is on the clipboard for now. After the next copy, only its details are left.
        setup.sent("large");
        setup.copy("e", 6, 10);
        assert_eq!(setup.stored(), ["b", "c", "d", "e"]);
        assert!(!setup.store.entries(&Filter::default()).unwrap()[1].kept);

        setup.store.start_history(Some(30_010)).unwrap();
        assert_eq!(setup.stored(), ["d", "e"]);
        assert_eq!(setup.left_in_folder(), 1);
    }

    #[test]
    fn a_smaller_history_keeps_what_still_fits() {
        let setup = setup(true);
        setup.copy("a", 1, 50);
        setup.copy("b", 2, 200);
        setup.copy("c", 3, 10);
        for id in ["a", "b", "c"] {
            setup.sent(id);
        }
        setup.store.start_history(Some(100)).unwrap();
        assert_eq!(setup.stored(), ["a", "c"]);
        // Only the details are left of the one that is too large on its own.
        let entries = setup.store.entries(&Filter::default()).unwrap();
        let left: Vec<_> = entries.iter().map(|e| (&e.id[..], e.kept)).collect();
        assert_eq!(left, [("c", true), ("b", false), ("a", true)]);
        assert!(entries[1].preview.is_none());
        assert_eq!(setup.store.history_use().unwrap(), (3, 60));
    }

    #[test]
    fn an_item_that_arrives_twice_is_used_once() {
        for history in [false, true] {
            let setup = setup(history);
            assert!(setup.receive("a", 1, 10));
            assert!(!setup.receive("a", 1, 10));
            setup.store.used("a").unwrap();
            assert!(!setup.receive("a", 1, 10));
            assert!(setup.db.next_to_use().unwrap().is_none());
            // Also after everything else about it is gone.
            setup.copy("b", now_ms(), 10);
            setup.store.clear_history().unwrap();
            assert_eq!(setup.column("SELECT id FROM items"), ["b"]);
            assert!(!setup.receive("a", 1, 10));
        }
    }

    #[test]
    fn tidying_removes_what_is_too_old_and_strays() {
        let setup = setup(true);
        let now = now_ms();
        setup.copy("old", now - 8 * DAY_MS, 10);
        setup.copy("new", now, 30_000);
        assert!(setup.receive("received", now, 10));
        let update = "UPDATE seen_items SET expires_at = 1";
        setup.db.lock().execute(update, []).unwrap();
        fs::write(setup.store.folder().join("stray"), "x").unwrap();
        let expected = Tidied {
            expired: 2,
            stray_files: 1,
        };
        assert_eq!(setup.store.tidy().unwrap(), expected);
        assert_eq!(setup.store.tidy().unwrap(), Tidied::default());
        assert_eq!(setup.stored(), ["new", "old", "received"]);
        assert!(!setup.db.has_seen("received").unwrap());
    }

    #[test]
    fn clearing_the_history_keeps_what_is_still_needed_and_shrinks_the_database() {
        let setup = setup(true);
        let now = now_ms();
        for n in 0..300 {
            setup.copy(&format!("sent{n}"), now - 1000 + n, 300);
            setup.sent(&format!("sent{n}"));
        }
        setup.copy("unsent", now, 10);
        setup.copy("too late", 1000, 10);
        setup.copy("latest", now + 1, 10);
        setup.sent("latest");
        let size = |setup: &Setup| {
            setup.db.shrink().unwrap();
            let folder = setup.store.folder().parent().unwrap();
            util::file_size(&folder.join("beam.db"))
        };
        let before = size(&setup);
        assert_eq!(setup.store.clear_history().unwrap(), 303);
        let after = size(&setup);
        assert!(after < before, "{before} -> {after}");
        assert_eq!(setup.stored(), ["latest", "unsent"]);
        assert_eq!(setup.db.unsent(setup.peers[0]).unwrap(), 1);
        assert_eq!(setup.store.history_use().unwrap(), (0, 0));
    }

    #[test]
    fn turning_clipboard_sync_off_forgets_what_was_copied() {
        let setup = setup(false);
        setup.copy("a", now_ms(), 30_000);
        assert!(setup.receive("b", 1, 10));
        setup.store.set_clipboard(false).unwrap();
        assert!(setup.column("SELECT id FROM items").is_empty());
        assert_eq!(setup.left_in_folder(), 0);
        // A copy that was noticed just before.
        setup.copy("c", now_ms(), 10);
        assert!(setup.column("SELECT id FROM items").is_empty());
    }

    impl Setup {
        /// Files that arrived completely, but were not added yet.
        fn draft(&self, size: usize) -> Draft {
            let draft = self.store.draft().unwrap();
            fs::create_dir(draft.path().join("dir")).unwrap();
            fs::write(draft.path().join("dir/file"), vec![b'x'; size]).unwrap();
            draft
        }

        fn receive_files(&self, id: &str, copied_at: i64, content: Keep) {
            let offer = Offer {
                parts: vec![Part::data(Format::Files, 10)],
                ..offer(id, copied_at, 0)
            };
            let added = self.store.add_received(self.peers[0], &offer, content);
            assert_eq!(added.unwrap(), Added::New);
        }

        fn has_files(&self, id: &str) -> bool {
            let files = self.store.files(id).unwrap();
            assert_eq!(files.is_some(), self.store.folder().join(id).exists());
            files.is_some()
        }
    }

    #[test]
    fn received_files_stay_while_they_are_on_the_clipboard_and_for_an_hour() {
        let setup = setup(false);
        let used_an_hour_ago = |id: &str| {
            let update = "UPDATE items SET used_at = ?1 WHERE id = ?2";
            let hour_ago = now_ms() - KEEP_FILES_MS - 1;
            let db = setup.db.lock();
            db.execute(update, params![hour_ago, id]).unwrap();
        };
        for (n, id) in ["a", "b", "c"].iter().enumerate() {
            setup.receive_files(id, n as i64, Keep::Files(setup.draft(10)));
            setup.store.used(id).unwrap();
        }
        used_an_hour_ago("a");
        setup.store.release_files().unwrap();
        assert!(!setup.has_files("a") && setup.has_files("b") && setup.has_files("c"));
        for id in ["b", "c"] {
            used_an_hour_ago(id);
        }
        setup.store.release_files().unwrap();
        // The last one is still on the clipboard.
        assert!(!setup.has_files("b") && setup.has_files("c"));
        setup.copy("d", now_ms(), 10);
        assert!(!setup.has_files("c"));
    }

    #[test]
    fn files_that_did_not_arrive_completely_are_removed() {
        let setup = setup(false);
        let draft = setup.draft(10);
        // Cleaning up leaves them alone while they arrive.
        assert_eq!(setup.store.tidy().unwrap().stray_files, 0);
        assert!(draft.path().exists());
        drop(draft);
        assert_eq!(setup.left_in_folder(), 0);
        // Left over when beam is killed.
        fs::create_dir(setup.store.folder().join("x.part")).unwrap();
        setup.copy("a", now_ms(), 10);
        assert!(setup.db.start_sending("a", setup.peers[0]).unwrap());
        setup.store.recover().unwrap();
        assert_eq!(setup.left_in_folder(), 0);
        assert_eq!(setup.statuses(), ["queued"; 2]);
    }

    #[test]
    fn read_only_folders_can_be_removed() {
        let setup = setup(false);
        let draft = || {
            let draft = setup.draft(10);
            let folder = draft.path().join("folder/inside");
            fs::create_dir_all(&folder).unwrap();
            fs::write(folder.join("file"), "x").unwrap();
            for folder in [&folder, &draft.path().join("folder")] {
                fs::set_permissions(folder, fs::Permissions::from_mode(0o500)).unwrap();
            }
            draft
        };
        drop(draft());
        assert_eq!(setup.left_in_folder(), 0);
        setup.receive_files("a", 1, Keep::Files(draft()));
        assert_eq!(setup.left_in_folder(), 1);
        remove(&setup.store.folder().join("a")).unwrap();
        assert_eq!(setup.left_in_folder(), 0);
    }

    #[test]
    fn files_saved_elsewhere_are_never_removed() {
        let setup = setup(false);
        let path = setup.store.folder().parent().unwrap().join("saved.txt");
        fs::write(&path, "x").unwrap();
        setup.receive_files("a", 1, Keep::Elsewhere(vec![path.clone()]));
        assert_eq!(setup.store.files("a").unwrap(), Some(vec![path.clone()]));
        // All of them have to be there, or it is not what was sent.
        let other = path.with_file_name("other.txt");
        setup.receive_files("both", 2, Keep::Elsewhere(vec![path.clone(), other]));
        assert!(setup.store.files("both").unwrap().is_none());
        setup.store.used("a").unwrap();
        setup.store.used("both").unwrap();
        setup.copy("b", now_ms(), 10);
        assert!(setup.store.files("a").unwrap().is_none());
        assert!(path.exists());
    }
}

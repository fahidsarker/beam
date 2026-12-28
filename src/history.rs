//! The history: an optional record of what was synced and sent by hand, with its content. It uses the
//! items of the [`Store`], which removes them once nothing needs them, unless they belong to it.

use std::collections::HashMap;
use std::fs;

use anyhow::{Context, Result, ensure};
use rusqlite::{OptionalExtension, Row, Transaction, params};
use serde::Serialize;

use crate::clipboard::{Board, Content};
use crate::content::archive::Archive;
use crate::content::files::{FOLDER, over_limit};
use crate::db::items::{OFFER, Origin, read_offer, renew_item};
use crate::db::{Status, Switches, add_deliveries};
use crate::node::Node;
use crate::protocol::{Format, Offer};
use crate::store::{Keep, Store, skip_all};
use crate::util::now_ms;

const MAX_ENTRIES: u32 = 10_000;
/// How much of a text is shown in a list, in characters.
const PREVIEW: usize = 200;

/// Something that was copied, received or sent.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Entry {
    pub id: String,
    /// When it was copied, sent or received.
    pub time: i64,
    /// Whether it was copied or sent on this device.
    pub own: bool,
    /// The peer that sent it. `None` if that was this device, or if the peer was removed.
    pub from: Option<String>,
    /// The peers it was meant for.
    pub to: Vec<Delivery>,
    /// Whether it was sent by hand.
    pub manual: bool,
    pub kind: String,
    /// The name of a file, or of the first one.
    pub name: Option<String>,
    /// The first line of a text.
    pub preview: Option<String>,
    pub size: u64,
    /// Whether it can be copied again.
    pub kept: bool,
    /// Why something sent here by hand did not arrive.
    pub problem: Option<String>,
}

/// What became of an item for one peer.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Delivery {
    pub peer: String,
    pub status: String,
    pub reason: Option<String>,
}

/// Which entries to list. `None` means all.
#[derive(Debug, Default)]
pub struct Filter<'a> {
    pub peer: Option<&'a str>,
    pub status: Option<Status>,
    pub limit: Option<u32>,
}

/// How the history keeps a new item: not at all, only its details, or with its content.
pub fn level(switches: &Switches, offer: &Offer, content: &Keep) -> u8 {
    match content {
        _ if !switches.history => 0,
        Keep::Data(_) | Keep::Files(_) if offer.size() > switches.history_size => 1,
        _ => 2,
    }
}

/// The first line of the text in `data`, without what could upset a terminal.
pub fn preview(offer: &Offer, data: &[u8]) -> Option<String> {
    let mut rest = data;
    for part in &offer.parts {
        let (this, after) = rest.split_at_checked(part.size as usize)?;
        if part.format == Format::Text {
            let start = &this[..this.len().min(16 * PREVIEW)];
            let text = String::from_utf8_lossy(start);
            let line = text.lines().find(|line| !line.trim().is_empty())?;
            let line = line.trim().replace('\t', " ");
            let line = line.chars().filter(|c| !c.is_control());
            return Some(line.take(PREVIEW).collect());
        }
        rest = after;
    }
    None
}

impl Store {
    /// Turns the history on, or changes its size. A smaller size removes the oldest entries.
    pub fn start_history(&self, size: Option<u64>) -> Result<Switches> {
        self.db.write(|tx| {
            let before = Switches::read(tx)?;
            let switches = Switches {
                history: true,
                history_size: size.unwrap_or(before.history_size),
                ..before
            };
            switches.write(tx)?;
            self.finish(tx)?;
            Ok(switches)
        })
    }

    /// Stops recording. What is there stays, until [`Store::clear_history`].
    pub fn stop_history(&self) -> Result<()> {
        self.db.write(|tx| {
            let switches = Switches::read(tx)?;
            Switches {
                history: false,
                ..switches
            }
            .write(tx)
        })
    }

    /// Deletes the history. Copies that are still being retried are not part of it any more, but
    /// are still sent. Returns how many entries were deleted.
    pub fn clear_history(&self) -> Result<usize> {
        self.db.write(|tx| {
            let update = "UPDATE items SET history = 0, preview = NULL WHERE history > 0";
            let deleted = tx.execute(update, [])?;
            self.expire(tx, 0)?;
            self.release(tx)?;
            Ok(deleted)
        })
    }

    /// Keeps only the details of what is too large on its own, and removes the oldest entries until
    /// the rest is within the limits.
    pub(crate) fn trim_history(&self, tx: &Transaction) -> Result<()> {
        let size = Switches::read(tx)?.history_size;
        let reduced = tx
            .prepare_cached(
                "UPDATE items SET history = 1, preview = NULL
                 WHERE history = 2 AND stored = 1 AND size > ?1",
            )?
            .execute([size as i64])?;
        let removed = tx
            .prepare_cached(
                "UPDATE items SET history = 0, preview = NULL WHERE id IN (
                     SELECT id FROM (
                         SELECT id,
                             sum(iif(history = 2 AND stored = 1, size, 0)) OVER newest AS total,
                             row_number() OVER newest AS number
                         FROM items WHERE history > 0
                         WINDOW newest AS (ORDER BY copied_at DESC, rowid DESC
                                           ROWS UNBOUNDED PRECEDING)
                     ) WHERE total > ?1 OR number > ?2)",
            )?
            .execute(params![size as i64, MAX_ENTRIES])?;
        if reduced + removed > 0 {
            self.expire(tx, 0)?;
        }
        Ok(())
    }

    /// Records something sent by hand that didn't go to the clipboard here. `problem` says why it
    /// did not arrive.
    pub fn record(
        &self,
        origin: Origin,
        offer: &Offer,
        content: Keep,
        to: Option<i64>,
        problem: Option<&str>,
    ) -> Result<()> {
        self.db.write(|tx| {
            if !Switches::read(tx)?.history {
                return Ok(());
            }
            self.add(tx, offer, origin, content)?;
            let status = if problem.is_some() {
                Status::Failed
            } else {
                Status::Sent
            };
            match to {
                Some(peer) => tx.execute(
                    "INSERT INTO deliveries (item_id, peer_id, status, reason)
                     SELECT ?1, id, ?2, ?3 FROM peers WHERE id = ?4",
                    params![offer.id, status.name(), problem, peer],
                )?,
                None => tx.execute(
                    "UPDATE items SET problem = ?1 WHERE id = ?2",
                    params![problem, offer.id],
                )?,
            };
            self.finish(tx)
        })
    }

    /// The newest entries first.
    pub fn entries(&self, filter: &Filter) -> Result<Vec<Entry>> {
        let peer = match filter.peer {
            Some(name) => Some(self.db.peer_named(name)?.id),
            None => None,
        };
        let db = self.db.lock();
        let mut query = db.prepare(
            "SELECT items.id, copied_at, own, peers.name, manual, kind, items.name, preview, size,
                    stored <> 0, problem
             FROM items LEFT JOIN peers ON peers.id = from_peer
             WHERE history > 0 AND (
                 ?1 IS NULL AND ?2 IS NULL
                 OR NOT own AND (?1 IS NULL OR from_peer = ?1)
                     AND (?2 IS NULL OR ?2 = iif(problem IS NULL, 'received', 'failed'))
                 OR EXISTS (SELECT 1 FROM deliveries WHERE item_id = items.id
                     AND (?1 IS NULL OR peer_id = ?1) AND (?2 IS NULL OR status = ?2)))
             ORDER BY copied_at DESC, items.rowid DESC LIMIT ?3",
        )?;
        let limit = filter.limit.unwrap_or(MAX_ENTRIES);
        let status = filter.status.map(Status::name);
        let mut entries: Vec<Entry> = query
            .query_map(params![peer, status, limit], read)?
            .collect::<Result<_, _>>()?;
        let mut deliveries: HashMap<String, Vec<Delivery>> = HashMap::new();
        let mut query = db.prepare(
            "SELECT item_id, name, status, reason
             FROM deliveries JOIN peers ON peers.id = peer_id ORDER BY name",
        )?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            deliveries.entry(row.get(0)?).or_default().push(Delivery {
                peer: row.get(1)?,
                status: row.get(2)?,
                reason: row.get(3)?,
            });
        }
        for entry in &mut entries {
            entry.to = deliveries.remove(&entry.id).unwrap_or_default();
        }
        Ok(entries)
    }

    /// How many entries there are, and how much space their content takes.
    pub fn history_use(&self) -> Result<(u64, u64)> {
        Ok(self.db.lock().query_row(
            "SELECT count(*), ifnull(sum(iif(history = 2 AND stored = 1, size, 0)), 0)
             FROM items WHERE history > 0",
            [],
            |row| Ok((row.get::<_, i64>(0)? as u64, row.get::<_, i64>(1)? as u64)),
        )?)
    }

    /// An entry whose content was kept.
    fn entry(&self, id: &str) -> Result<Offer> {
        let query = format!("SELECT {OFFER}, stored FROM items WHERE id = ?1 AND history > 0");
        let read = |row: &Row| Ok((read_offer(row)?, row.get::<_, bool>(4)?));
        let found = self.db.lock().query_row(&query, [id], read).optional()?;
        let (offer, kept) = found.context("it isn't in the history any more")?;
        ensure!(kept, "its content wasn't kept, so it can't be copied");
        offer.try_into()
    }

    /// Makes an entry the newest one, as if it was copied just now, and queues it for the peers
    /// unless there is a reason not to.
    fn renew(&self, id: &str, new: &Offer, unfit: Option<&str>) -> Result<()> {
        self.db.write(|tx| {
            renew_item(tx, id, new)?;
            let old = self.folder().join(id);
            if old.exists() {
                fs::rename(old, self.folder().join(&new.id)).context("can't keep the files")?;
            }
            if Switches::read(tx)?.clipboard {
                tx.execute("DELETE FROM deliveries WHERE item_id = ?1", [&new.id])?;
                add_deliveries(tx, &new.id)?;
                if let Some(reason) = unfit {
                    skip_all(tx, &new.id, reason)?;
                }
            }
            self.finish(tx)
        })
    }
}

/// Puts something from the history on the clipboard. May block.
pub fn copy_again(node: &Node, board: &Board, id: &str) -> Result<()> {
    let store = &node.store;
    let mut offer = store.entry(id)?;
    let content = store
        .content(&offer)?
        .context("some or all of its files are gone")?;
    let mut unfit = None;
    if let Content::Files(paths) = &content {
        let archive = Archive::of(paths)?;
        if paths.iter().any(|path| path.is_dir()) {
            unfit = Some(FOLDER.to_owned());
        }
        // They can have changed since then.
        offer.parts = vec![archive.part()];
    }
    let limit = node.config.max_item_size;
    if offer.size() > limit.0 {
        unfit = Some(over_limit(limit));
    }
    let new = Offer::new(now_ms(), offer.parts, false);
    store.renew(id, &new, unfit.as_deref())?;
    // Read again, because its files may have moved.
    let content = store.content(&new)?.context("its content is gone")?;
    board.replace(&new.id, &content, new.copied_at)
}

fn read(row: &Row) -> rusqlite::Result<Entry> {
    Ok(Entry {
        id: row.get(0)?,
        time: row.get(1)?,
        own: row.get(2)?,
        from: row.get(3)?,
        to: Vec::new(),
        manual: row.get(4)?,
        kind: row.get(5)?,
        name: row.get(6)?,
        preview: row.get(7)?,
        size: row.get::<_, i64>(8)? as u64,
        kept: row.get(9)?,
        problem: row.get(10)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, Home};
    use crate::db::NewPeer;
    use crate::protocol::Part;

    fn setup() -> (tempfile::TempDir, Store, i64) {
        let temp = tempfile::tempdir().unwrap();
        let home = Home::open(Some(temp.path().join("home"))).unwrap();
        let db = crate::db::Db::open(&home).unwrap();
        let peer = NewPeer {
            key: &[1; 32],
            name: "laptop",
            encryption: true,
            clipboard: true,
            max_item_size: 100,
            typed_address: None,
            addresses: &[],
            taken: &[],
        };
        db.save_peer(&peer).unwrap();
        let id = db.peers().unwrap()[0].id;
        let store = Store::open(&home, &Config::default(), db).unwrap();
        (temp, store, id)
    }

    fn text(id: &str, copied_at: i64, text: &str) -> Offer {
        Offer {
            id: id.into(),
            copied_at,
            parts: vec![Part::data(Format::Text, text.len() as u64)],
            manual: true,
        }
    }

    #[test]
    fn entries_can_be_filtered_and_show_why_something_failed() {
        let (_temp, store, peer) = setup();
        let record = |id, time, origin, to, problem| {
            let offer = text(id, time, "hi");
            store
                .record(origin, &offer, Keep::Data(b"hi"), to, problem)
                .unwrap();
        };
        // It is off at first.
        record("a", 1, Origin::SentByHand, Some(peer), None);
        assert_eq!(store.history_use().unwrap(), (0, 0));
        store.start_history(None).unwrap();
        record("b", 2, Origin::SentByHand, Some(peer), None);
        record(
            "c",
            3,
            Origin::SentByHand,
            Some(peer),
            Some("low disk space"),
        );
        record("d", 4, Origin::SavedByHand(peer), None, None);
        record("e", 5, Origin::SavedByHand(peer), None, Some("interrupted"));
        let ids = |filter: Filter| {
            let entries = store.entries(&filter).unwrap().into_iter();
            entries.map(|entry| entry.id).collect::<Vec<_>>()
        };
        let with = |status| Filter {
            status: Some(status),
            ..Filter::default()
        };
        assert_eq!(ids(Filter::default()), ["e", "d", "c", "b"]);
        assert_eq!(ids(with(Status::Sent)), ["b"]);
        assert_eq!(ids(with(Status::Failed)), ["e", "c"]);
        assert_eq!(ids(with(Status::Received)), ["d"]);
        assert!(ids(with(Status::Queued)).is_empty());
        let peer = Filter {
            peer: Some("laptop"),
            limit: Some(3),
            ..Filter::default()
        };
        assert_eq!(ids(peer), ["e", "d", "c"]);
        let nobody = Filter {
            peer: Some("nobody"),
            ..Filter::default()
        };
        assert!(store.entries(&nobody).is_err());

        let entries = store.entries(&Filter::default()).unwrap();
        assert_eq!(entries[0].problem.as_deref(), Some("interrupted"));
        assert_eq!(entries[0].from.as_deref(), Some("laptop"));
        assert_eq!(entries[2].to[0].reason.as_deref(), Some("low disk space"));
        assert_eq!(store.history_use().unwrap(), (4, 8));

        store.stop_history().unwrap();
        record("f", 6, Origin::SentByHand, None, None);
        assert_eq!(ids(Filter::default()).len(), 4);
        // The entries stay when the peer goes.
        store.db.remove_peer("laptop").unwrap();
        assert_eq!(ids(Filter::default()).len(), 4);
        assert_eq!(store.clear_history().unwrap(), 4);
        assert_eq!(store.history_use().unwrap(), (0, 0));
    }

    #[test]
    fn there_are_never_too_many_entries() {
        let (_temp, store, peer) = setup();
        store.start_history(None).unwrap();
        // As if many small items were there already.
        store
            .db
            .lock()
            .execute(
                "WITH RECURSIVE number(n) AS
                     (SELECT 1 UNION ALL SELECT n + 1 FROM number WHERE n < ?1)
                 INSERT INTO items (id, own, manual, kind, size, parts, copied_at, used_at, history)
                 SELECT 'item' || n, 1, 0, 'text', 1, '[]', n, 0, 2 FROM number",
                [MAX_ENTRIES],
            )
            .unwrap();
        let offer = text("new", now_ms(), "hi");
        let origin = Origin::SentByHand;
        store
            .record(origin, &offer, Keep::Data(b"hi"), Some(peer), None)
            .unwrap();
        let entries = store.entries(&Filter::default()).unwrap();
        assert_eq!(entries.len(), MAX_ENTRIES as usize);
        assert_eq!(entries[0].id, "new");
        assert_eq!(entries.last().unwrap().id, "item2");
    }

    #[test]
    fn a_preview_is_one_readable_line() {
        let show = |data: &str| preview(&text("a", 0, data), data.as_bytes());
        assert_eq!(
            show("\n  \n\tone\ttwo \x1b[2J\nthree").as_deref(),
            Some("one two [2J")
        );
        assert_eq!(show(" \n"), None);
        let long = "é".repeat(5000);
        assert_eq!(show(&long).unwrap().chars().count(), PREVIEW);
        // Formatting that comes first is skipped, and an image has no text.
        let offer = Offer::new(
            0,
            vec![Part::data(Format::Html, 3), Part::data(Format::Text, 2)],
            false,
        );
        assert_eq!(preview(&offer, b"<b>hi").as_deref(), Some("hi"));
        let image = Offer::new(0, vec![Part::data(Format::Png, 2)], false);
        assert_eq!(preview(&image, b"\x89P"), None);
    }
}

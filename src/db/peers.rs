use anyhow::{Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

use super::Db;
use crate::config::check_name;
use crate::crypto::{Key, parse_key};
use crate::util::now_ms;

#[derive(Clone, Debug)]
pub struct Peer {
    pub id: i64,
    pub key: Key,
    pub name: String,
    /// The peer's own setting: whether it wants data sent to it encrypted.
    pub encryption: bool,
    pub max_item_size: u64,
    /// Whether the peer's announcements may change its addresses.
    pub auto_addresses: bool,
    /// How far the peer's clock is ahead of this one.
    pub clock_offset_ms: i64,
    pub last_seen: Option<i64>,
    /// `host:port`, in the order to try them.
    pub addresses: Vec<String>,
}

pub struct NewPeer<'a> {
    pub key: &'a Key,
    pub name: &'a str,
    pub encryption: bool,
    pub max_item_size: u64,
    /// The address the user typed. Tried first, and kept even if the peer doesn't announce it.
    pub typed_address: Option<&'a str>,
    pub addresses: &'a [String],
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Saved {
    pub name: String,
    /// Set when the peer's own name belongs to another peer, so `name` is only a stand-in.
    pub name_taken: bool,
}

const COLUMNS: &str = "id, public_key, name, encryption, max_item_size, auto_addresses, \
                       clock_offset_ms, last_seen";

impl Db {
    pub fn peers(&self) -> Result<Vec<Peer>> {
        let db = self.lock();
        let mut query = db.prepare(&format!("SELECT {COLUMNS} FROM peers ORDER BY name"))?;
        let rows = query.query_map([], read)?.collect::<Result<Vec<_>, _>>()?;
        rows.into_iter().map(|row| row.finish(&db)).collect()
    }

    pub fn peer(&self, id: i64) -> Result<Option<Peer>> {
        find(&self.lock(), "id", id)
    }

    pub fn peer_by_key(&self, key: &Key) -> Result<Option<Peer>> {
        find(&self.lock(), "public_key", hex::encode(key))
    }

    pub fn peer_named(&self, name: &str) -> Result<Peer> {
        named(&self.lock(), name)
    }

    /// Adds a paired device, or updates it if this key was paired before.
    pub fn save_peer(&self, new: &NewPeer) -> Result<Saved> {
        check_name(new.name)?;
        let key = hex::encode(new.key);
        self.write(|tx| {
            let known = find(tx, "public_key", &key)?;
            let (name, name_taken) = match known {
                Some(peer) => (peer.name, false),
                None => {
                    let name = free_name(tx, new.name)?;
                    let taken = name != new.name;
                    (name, taken)
                }
            };
            let id: i64 = tx.query_row(
                "INSERT INTO peers (public_key, name, encryption, max_item_size, last_seen)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT (public_key) DO UPDATE SET
                     encryption = ?3, max_item_size = ?4, last_seen = ?5,
                     auto_addresses = 1
                 RETURNING id",
                params![
                    key,
                    name,
                    new.encryption,
                    new.max_item_size as i64,
                    now_ms()
                ],
                |row| row.get(0),
            )?;
            let typed = new.typed_address.map(|address| (address.to_owned(), true));
            let announced = new.addresses.iter().map(|address| (address.clone(), false));
            write_addresses(tx, id, typed.into_iter().chain(announced))?;
            Ok(Saved { name, name_taken })
        })
    }

    pub fn rename_peer(&self, name: &str, new_name: &str) -> Result<()> {
        check_name(new_name)?;
        self.write(|tx| {
            let peer = named(tx, name)?;
            if let Some(other) = find(tx, "name", new_name)? {
                ensure!(
                    other.id == peer.id,
                    "you already have a peer named {new_name}. Choose another name"
                );
            }
            tx.execute(
                "UPDATE peers SET name = ?1 WHERE id = ?2",
                params![new_name, peer.id],
            )?;
            Ok(())
        })
    }

    pub fn remove_peer(&self, name: &str) -> Result<()> {
        self.write(|tx| {
            let peer = named(tx, name)?;
            tx.execute("DELETE FROM peers WHERE id = ?1", [peer.id])?;
            Ok(())
        })
    }

    /// Uses exactly these addresses, in this order, until [`Db::follow_announcements`].
    pub fn set_addresses(&self, name: &str, addresses: &[String]) -> Result<()> {
        self.write(|tx| {
            let id = named(tx, name)?.id;
            tx.execute("UPDATE peers SET auto_addresses = 0 WHERE id = ?1", [id])?;
            write_addresses(
                tx,
                id,
                addresses.iter().map(|address| (address.clone(), true)),
            )
        })
    }

    /// Lets the peer's announcements update its addresses again.
    pub fn follow_announcements(&self, name: &str) -> Result<()> {
        self.write(|tx| {
            let id = named(tx, name)?.id;
            tx.execute("UPDATE peers SET auto_addresses = 1 WHERE id = ?1", [id])?;
            // Announced addresses take over as they arrive. The current ones work until then.
            tx.execute(
                "UPDATE peer_addresses SET typed = 0 WHERE peer_id = ?1",
                [id],
            )?;
            Ok(())
        })
    }

    /// Stores what a peer announced. The order of addresses already known stays the same.
    pub fn update_peer(&self, id: i64, max_item_size: u64, announced: &[String]) -> Result<()> {
        self.write(|tx| {
            let Some(peer) = find(tx, "id", id)? else {
                return Ok(());
            };
            tx.execute(
                "UPDATE peers SET max_item_size = ?1 WHERE id = ?2",
                params![max_item_size as i64, id],
            )?;
            if !peer.auto_addresses || announced.is_empty() {
                return Ok(());
            }
            let mut addresses = read_addresses(tx, id)?;
            addresses.retain(|(address, typed)| *typed || announced.contains(address));
            addresses.extend(announced.iter().map(|address| (address.clone(), false)));
            write_addresses(tx, id, addresses)
        })
    }

    /// Notes that a peer was just reached, with its current AES setting and clock.
    pub fn seen(&self, id: i64, encryption: bool, clock_offset_ms: i64, now: i64) -> Result<()> {
        self.lock().execute(
            "UPDATE peers SET encryption = ?1, clock_offset_ms = ?2, last_seen = ?3 WHERE id = ?4",
            params![encryption, clock_offset_ms, now, id],
        )?;
        Ok(())
    }
}

/// A peer without its addresses, which need another query.
struct PeerRow {
    key: String,
    peer: Peer,
}

fn read(row: &Row) -> rusqlite::Result<PeerRow> {
    Ok(PeerRow {
        key: row.get(1)?,
        peer: Peer {
            id: row.get(0)?,
            key: [0; 32],
            name: row.get(2)?,
            encryption: row.get(3)?,
            max_item_size: row.get::<_, i64>(4)? as u64,
            auto_addresses: row.get(5)?,
            clock_offset_ms: row.get(6)?,
            last_seen: row.get(7)?,
            addresses: Vec::new(),
        },
    })
}

impl PeerRow {
    fn finish(self, db: &Connection) -> Result<Peer> {
        let addresses = read_addresses(db, self.peer.id)?;
        Ok(Peer {
            key: parse_key(&self.key)?,
            addresses: addresses.into_iter().map(|(address, _)| address).collect(),
            ..self.peer
        })
    }
}

fn find(db: &Connection, column: &str, value: impl rusqlite::ToSql) -> Result<Option<Peer>> {
    db.prepare_cached(&format!("SELECT {COLUMNS} FROM peers WHERE {column} = ?1"))?
        .query_row([value], read)
        .optional()?
        .map(|row| row.finish(db))
        .transpose()
}

pub fn named(db: &Connection, name: &str) -> Result<Peer> {
    match find(db, "name", name)? {
        Some(peer) => Ok(peer),
        None => bail!("you have no peer named {name}. See your peers with: ipclip peers"),
    }
}

/// `wanted`, or `wanted-2`, `wanted-3` and so on if it is taken.
fn free_name(db: &Connection, wanted: &str) -> Result<String> {
    let mut name = wanted.to_owned();
    for number in 2.. {
        if find(db, "name", &name)?.is_none() {
            break;
        }
        let suffix = format!("-{number}");
        let kept = wanted.len().min(32 - suffix.len());
        name = format!("{}{suffix}", wanted[..kept].trim_end_matches('-'));
    }
    Ok(name)
}

fn read_addresses(db: &Connection, peer: i64) -> Result<Vec<(String, bool)>> {
    Ok(db
        .prepare_cached(
            "SELECT address, typed FROM peer_addresses WHERE peer_id = ?1 ORDER BY position",
        )?
        .query_map([peer], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?)
}

/// Replaces a peer's addresses, ignoring repeats.
fn write_addresses(
    db: &Connection,
    peer: i64,
    addresses: impl IntoIterator<Item = (String, bool)>,
) -> Result<()> {
    db.execute("DELETE FROM peer_addresses WHERE peer_id = ?1", [peer])?;
    let mut added: Vec<String> = Vec::new();
    for (address, typed) in addresses {
        if !added.contains(&address) {
            db.execute(
                "INSERT INTO peer_addresses (peer_id, position, address, typed)
                 VALUES (?1, ?2, ?3, ?4)",
                params![peer, added.len() as i64, address, typed],
            )?;
            added.push(address);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Home;
    use crate::db::items::add_item;
    use crate::protocol::Offer;

    fn db() -> (tempfile::TempDir, Db) {
        let temp = tempfile::tempdir().unwrap();
        let home = Home::open(Some(temp.path().join("home"))).unwrap();
        (temp, Db::open(&home).unwrap())
    }

    fn save(db: &Db, key: u8, name: &str, typed: Option<&str>, addresses: &[&str]) -> Saved {
        db.save_peer(&NewPeer {
            key: &[key; 32],
            name,
            encryption: true,
            max_item_size: 100,
            typed_address: typed,
            addresses: &addresses.iter().map(|a| a.to_string()).collect::<Vec<_>>(),
        })
        .unwrap()
    }

    fn announce(db: &Db, key: u8, addresses: &[&str]) -> Vec<String> {
        let addresses: Vec<_> = addresses.iter().map(|a| a.to_string()).collect();
        let peer = db.peer_by_key(&[key; 32]).unwrap().unwrap();
        db.update_peer(peer.id, 100, &addresses).unwrap();
        db.peer(peer.id).unwrap().unwrap().addresses
    }

    #[test]
    fn duplicate_and_invalid_names_are_refused() {
        let (_temp, db) = db();
        save(&db, 1, "mac", None, &[]);
        save(&db, 2, "laptop", None, &[]);
        let error = db.rename_peer("laptop", "mac").unwrap_err().to_string();
        assert!(error.contains("already have a peer named mac"));
        for bad in ["Big Mac", "", "-x", "x_y", &"x".repeat(33)] {
            assert!(db.rename_peer("laptop", bad).is_err(), "{bad}");
        }
        assert!(db.rename_peer("nobody", "x").is_err());
        db.rename_peer("laptop", "laptop").unwrap();
        db.rename_peer("laptop", "air").unwrap();
        let names: Vec<_> = db.peers().unwrap().into_iter().map(|p| p.name).collect();
        assert_eq!(names, ["air", "mac"]);
    }

    #[test]
    fn a_taken_name_gets_a_stand_in() {
        let (_temp, db) = db();
        assert!(!save(&db, 1, "mac", None, &[]).name_taken);
        for (key, expected) in [(2, "mac-2"), (3, "mac-3")] {
            let saved = save(&db, key, "mac", None, &[]);
            assert_eq!((saved.name.as_str(), saved.name_taken), (expected, true));
        }
        let long = "a".repeat(32);
        save(&db, 4, &long, None, &[]);
        assert_eq!(
            save(&db, 5, &long, None, &[]).name,
            format!("{}-2", "a".repeat(30))
        );
    }

    #[test]
    fn pairing_again_keeps_the_name_and_updates_the_addresses() {
        let (_temp, db) = db();
        save(&db, 1, "mac", None, &["a:1"]);
        db.rename_peer("mac", "work").unwrap();
        let saved = save(&db, 1, "mac", Some("t:1"), &["b:1", "t:1"]);
        assert_eq!(
            saved,
            Saved {
                name: "work".into(),
                name_taken: false
            }
        );
        let peers = db.peers().unwrap();
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].addresses, ["t:1", "b:1"]);
    }

    #[test]
    fn announcements_follow_the_peer_but_respect_the_user() {
        let (_temp, db) = db();
        save(&db, 1, "mac", Some("typed:1"), &["lan:1", "tail:1"]);
        // The network address changed. Known addresses keep their place.
        assert_eq!(
            announce(&db, 1, &["new:1", "tail:1"]),
            ["typed:1", "tail:1", "new:1"]
        );
        assert_eq!(announce(&db, 1, &[]), ["typed:1", "tail:1", "new:1"]);
        db.set_addresses("mac", &["tail:1".into()]).unwrap();
        assert_eq!(announce(&db, 1, &["new:1", "tail:1"]), ["tail:1"]);
        db.follow_announcements("mac").unwrap();
        assert_eq!(announce(&db, 1, &["new:1"]), ["new:1"]);
    }

    #[test]
    fn removing_a_peer_keeps_the_history() {
        let (_temp, db) = db();
        save(&db, 1, "mac", None, &["a:1"]);
        let id = db.peers().unwrap()[0].id;
        for (name, copied_at) in [("new", 2), ("old", 1)] {
            let offer = Offer {
                id: name.into(),
                copied_at,
                parts: Vec::new(),
                manual: false,
            };
            add_item(&db.lock(), &offer, "text", Some(id)).unwrap();
        }
        assert_eq!(db.last_received(id).unwrap().as_deref(), Some("new"));
        db.remove_peer("mac").unwrap();
        assert!(db.peers().unwrap().is_empty());
        assert!(db.has_item("old").unwrap());
        let syncs = db.syncs(None, None, 10).unwrap();
        assert!(syncs.iter().all(|sync| sync.peer.is_none() && !sync.sent));
        assert!(db.remove_peer("mac").is_err());
    }
}

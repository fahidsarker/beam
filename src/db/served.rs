use anyhow::Result;
use rusqlite::Connection;

use super::Db;
use super::peers::named;

impl Db {
    /// Gives these peers access to the mounts. Nothing is changed if one of the names is wrong.
    pub fn serve_to(&self, peers: &[String]) -> Result<()> {
        self.write(|tx| {
            for peer in peers {
                let id = named(tx, peer)?.id;
                tx.execute("INSERT OR IGNORE INTO served (peer_id) VALUES (?1)", [id])?;
            }
            Ok(())
        })
    }

    /// Ends the access of these peers, or of all. Returns those that had it.
    pub fn stop_serving(&self, peers: &[String]) -> Result<Vec<String>> {
        self.write(|tx| {
            if peers.is_empty() {
                let served = names(tx)?;
                tx.execute("DELETE FROM served", [])?;
                return Ok(served);
            }
            let mut ended = Vec::new();
            for peer in peers {
                let id = named(tx, peer)?.id;
                if tx.execute("DELETE FROM served WHERE peer_id = ?1", [id])? > 0 {
                    ended.push(peer.clone());
                }
            }
            Ok(ended)
        })
    }

    /// The names of the peers that have access.
    pub fn served(&self) -> Result<Vec<String>> {
        names(&self.lock())
    }

    pub fn is_served(&self, peer: i64) -> Result<bool> {
        let db = self.lock();
        let mut query = db.prepare_cached("SELECT 1 FROM served WHERE peer_id = ?1")?;
        Ok(query.exists([peer])?)
    }
}

fn names(db: &Connection) -> Result<Vec<String>> {
    let mut query =
        db.prepare("SELECT name FROM served JOIN peers ON peers.id = peer_id ORDER BY name")?;
    let names = query.query_map([], |row| row.get(0))?;
    Ok(names.collect::<Result<_, _>>()?)
}

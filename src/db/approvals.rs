use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;

use anyhow::Result;
use rusqlite::{Row, params};
use serde::Serialize;

use super::Db;
use super::peers::named;

/// Lets the background program accept what a peer sends by hand.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Approval {
    pub peer: String,
    /// Where to save what arrives.
    pub folder: Option<PathBuf>,
    pub clipboard: bool,
}

const APPROVALS: &str = "SELECT name, folder, approvals.clipboard
                         FROM approvals JOIN peers ON peers.id = peer_id";

impl Db {
    /// Replaces an earlier approval of the same peer. Returns whether there was one.
    pub fn approve(&self, approval: &Approval) -> Result<bool> {
        self.write(|tx| {
            let peer = named(tx, &approval.peer)?.id;
            let folder = approval.folder.as_ref();
            let folder = folder.map(|folder| folder.as_os_str().as_bytes());
            let replaced = tx.execute("DELETE FROM approvals WHERE peer_id = ?1", [peer])?;
            tx.execute(
                "INSERT INTO approvals (peer_id, folder, clipboard) VALUES (?1, ?2, ?3)",
                params![peer, folder, approval.clipboard],
            )?;
            Ok(replaced > 0)
        })
    }

    /// Returns whether the peer was approved.
    pub fn stop_approving(&self, peer: &str) -> Result<bool> {
        self.write(|tx| {
            let peer = named(tx, peer)?.id;
            Ok(tx.execute("DELETE FROM approvals WHERE peer_id = ?1", [peer])? > 0)
        })
    }

    pub fn approvals(&self) -> Result<Vec<Approval>> {
        let db = self.lock();
        let mut query = db.prepare(&format!("{APPROVALS} ORDER BY name"))?;
        let rows = query.query_map([], read)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn approval_of(&self, peer: i64) -> Result<Option<Approval>> {
        let db = self.lock();
        let mut query = db.prepare_cached(&format!("{APPROVALS} WHERE peer_id = ?1"))?;
        Ok(query.query_map([peer], read)?.next().transpose()?)
    }
}

fn read(row: &Row) -> rusqlite::Result<Approval> {
    let folder: Option<Vec<u8>> = row.get(1)?;
    Ok(Approval {
        peer: row.get(0)?,
        folder: folder.map(|folder| OsStr::from_bytes(&folder).into()),
        clipboard: row.get(2)?,
    })
}

//! Removes what is too old to keep.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use tokio::time::sleep;

use crate::node::Node;
use crate::store::Tidied;
use crate::util::{DAY_MS, now_ms};

const CHECK_EVERY: Duration = Duration::from_secs(60 * 60);
/// How often to look for copies that can't be sent any more.
const GIVE_UP_EVERY: Duration = if cfg!(test) {
    Duration::from_millis(100)
} else {
    Duration::from_secs(5)
};

/// Drops the copies that no peer can get in time.
pub async fn give_up(node: Arc<Node>) -> Result<()> {
    loop {
        sleep(GIVE_UP_EVERY).await;
        let node = node.clone();
        let work = move || node.store.give_up_late();
        if let Err(error) = tokio::task::spawn_blocking(work).await? {
            tracing::warn!("can't remove old copies: {error:#}");
        }
    }
}

/// Removes files that were on the clipboard long enough, and cleans up the rest whenever the last
/// time was over a day ago.
pub async fn daily(node: Arc<Node>) -> Result<()> {
    loop {
        let node = node.clone();
        let work = move || {
            node.store.release_files()?;
            if is_due(&node)? {
                run(&node).map(Some)
            } else {
                Ok(None)
            }
        };
        match tokio::task::spawn_blocking(work).await? {
            Ok(Some(tidied)) => tracing::info!("cleaned up: {tidied:?}"),
            Ok(None) => {}
            Err(error) => tracing::warn!("can't clean up: {error:#}"),
        }
        // Checked often, because a long wait doesn't count the time spent asleep.
        sleep(CHECK_EVERY).await;
    }
}

fn is_due(node: &Node) -> Result<bool> {
    let last = node.db.last_cleanup()?;
    // The difference is negative if the clock was wrong back then.
    Ok(last.is_none_or(|last| now_ms().abs_diff(last) > DAY_MS as u64))
}

/// Removes expired entries and stray files, and shrinks the database.
pub fn run(node: &Node) -> Result<Tidied> {
    let tidied = node.store.tidy()?;
    node.db.shrink()?;
    node.db.set_last_cleanup(now_ms())?;
    Ok(tidied)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Home;

    #[test]
    fn cleaning_up_is_due_once_a_day() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home::open(Some(temp.path().join("home"))).unwrap();
        let node = Node::open(&home).unwrap();
        assert!(is_due(&node).unwrap());
        run(&node).unwrap();
        assert!(!is_due(&node).unwrap());
        for (hours, due) in [(-23, false), (-25, true), (25, true)] {
            let time = now_ms() + hours * 60 * 60 * 1000;
            node.db.set_last_cleanup(time).unwrap();
            assert_eq!(is_due(&node).unwrap(), due, "{hours}");
        }
    }
}

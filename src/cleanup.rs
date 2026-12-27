//! Removes what is too old to keep, once a day.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use tokio::time::sleep;

use crate::cache::Tidied;
use crate::node::Node;
use crate::util::now_ms;

const DAY_MS: i64 = 24 * 60 * 60 * 1000;
const CHECK_EVERY: Duration = Duration::from_secs(60 * 60);

/// Cleans up whenever the last time was over a day ago.
pub async fn daily(node: Arc<Node>) -> Result<()> {
    loop {
        let node = node.clone();
        let work = move || {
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
    let now = now_ms();
    let days_ago = |days: u32| now - i64::from(days) * DAY_MS;
    let config = &node.config;
    let tidied = node
        .cache
        .tidy(days_ago(config.history_days), days_ago(config.unsent_days))?;
    node.db.shrink()?;
    node.db.set_last_cleanup(now)?;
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

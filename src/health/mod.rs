//! Whether this device can take on more items right now. The OS-specific part is behind
//! [`Machine`].

#[cfg(test)]
pub mod fake;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use tokio::time::{sleep, timeout};

use crate::config::Mount;
use crate::content::files::TEMPORARY;
use crate::delivery::{Delivery, Event};
use crate::node::Node;

#[cfg(target_os = "linux")]
pub use linux::{ThisMachine, firewall, port_owner};
#[cfg(target_os = "macos")]
pub use macos::{ThisMachine, firewall, port_owner};

/// How often to check whether this device recovered after it declined an item.
const CHECK_EVERY: Duration = if cfg!(test) {
    Duration::from_millis(100)
} else {
    Duration::from_secs(30)
};

/// How long to wait for the system to say whether a folder can be used.
pub const ACCESS_ANSWER: Duration = Duration::from_secs(2);

/// Why something is declined when the disk is almost full.
pub const LOW_SPACE: &str = "low disk space";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Battery {
    pub percent: u8,
    pub plugged_in: bool,
}

/// The state of the computer.
pub trait Machine: Send + Sync + 'static {
    /// `None` if there is no battery.
    fn battery(&self) -> Option<Battery>;
    /// The free space, in bytes, on the disk that holds this folder.
    fn free_space(&self, folder: &Path) -> Result<u64>;
    /// The folders that programs may only read if the user allows it.
    fn protected_folders(&self) -> Vec<PathBuf>;
}

/// What the firewall of this computer does with connections to beam.
#[derive(Debug)]
#[cfg_attr(
    target_os = "macos",
    expect(dead_code, reason = "macOS tells what it blocks")
)]
#[cfg_attr(
    target_os = "linux",
    expect(dead_code, reason = "Linux doesn't tell what it blocks")
)]
pub enum Firewall {
    Open,
    /// It may block them, but beam can't find out. Says what to do in that case.
    On(String),
    Blocks {
        problem: &'static str,
        fix: &'static str,
    },
}

/// Whether this program may use a folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Access {
    Allowed,
    Denied,
    /// The system is asking the user.
    Waiting,
    /// There is no such folder.
    Missing,
}

pub struct Health {
    node: Arc<Node>,
    machine: Box<dyn Machine>,
    /// The size of the smallest item that was declined since this device was last fine.
    declined: Mutex<Option<u64>>,
}

impl Health {
    pub fn new(node: Arc<Node>, machine: Box<dyn Machine>) -> Self {
        Self {
            node,
            machine,
            declined: Mutex::default(),
        }
    }

    /// Why an item of this size has to be declined for now, if it does. The peers are told once
    /// this is over. May block.
    pub fn decline(&self, size: u64) -> Result<Option<&'static str>> {
        let problem = self.problem(size)?;
        if problem.is_some() {
            self.remember(size);
        }
        Ok(problem)
    }

    fn remember(&self, size: u64) {
        let mut declined = self.declined();
        *declined = Some(declined.map_or(size, |smallest| smallest.min(size)));
    }

    fn problem(&self, size: u64) -> Result<Option<&'static str>> {
        let config = &self.node.config;
        if self.node.db.switches()?.paused {
            return Ok(Some("syncing is paused there"));
        }
        if let Some(battery) = self.machine.battery()
            && !battery.plugged_in
            && battery.percent < config.min_battery_percent
        {
            return Ok(Some("low battery"));
        }
        self.space_problem(size)
    }

    /// Why there is no space to keep an item of this size right now, if so.
    pub fn space_problem(&self, size: u64) -> Result<Option<&'static str>> {
        let is_low = self.is_low_on_space(self.node.store.folder(), size)?;
        Ok(is_low.then_some(LOW_SPACE))
    }

    /// Whether saving `size` bytes in this folder would leave too little free space.
    pub fn is_low_on_space(&self, folder: &Path, size: u64) -> Result<bool> {
        let free = self.machine.free_space(folder)?;
        Ok(free.saturating_sub(size) < self.node.config.min_free_space.0)
    }

    /// Finds out which folders beam may read, which can make the system ask the user.
    pub async fn folder_access(&self) -> Vec<(PathBuf, Access)> {
        let mut found = Vec::new();
        for folder in self.machine.protected_folders() {
            let access = self.can_read(folder.clone(), ACCESS_ANSWER).await;
            found.push((folder, access));
        }
        found
    }

    async fn can_read(&self, folder: PathBuf, wait: Duration) -> Access {
        access(move || std::fs::read_dir(folder).map(drop), wait).await
    }

    /// Finds out whether peers can use a mount, like [`Health::can_write`].
    pub async fn can_use(&self, mount: &Mount, wait: Duration) -> Access {
        let folder = mount.folder.clone();
        if mount.writable {
            self.can_write(folder, wait).await
        } else {
            self.can_read(folder, wait).await
        }
    }

    /// Finds out whether beam can save something in a folder, by doing it. That can make the
    /// system ask the user, whose answer is waited for this long.
    pub async fn can_write(&self, folder: PathBuf, wait: Duration) -> Access {
        let write = move || {
            let file = tempfile::Builder::new()
                .prefix(TEMPORARY)
                .tempfile_in(folder)?;
            file.close()
        };
        access(write, wait).await
    }

    fn declined(&self) -> MutexGuard<'_, Option<u64>> {
        self.declined.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Tells the peers when this device can receive again after it declined something.
    pub async fn watch(self: Arc<Self>, delivery: Arc<Delivery>) -> Result<()> {
        loop {
            sleep(CHECK_EVERY).await;
            let health = self.clone();
            match tokio::task::spawn_blocking(move || health.recovered()).await? {
                Ok(true) => {
                    tracing::info!("ready to receive again");
                    delivery.tell_all(Event::Announce);
                }
                Ok(false) => {}
                Err(error) => tracing::warn!("can't check this device's state: {error:#}"),
            }
        }
    }

    fn recovered(&self) -> Result<bool> {
        // Taken out first, so that an item declined in the meantime is not forgotten.
        let Some(size) = self.declined().take() else {
            return Ok(false);
        };
        let problem = self.problem(size);
        if !matches!(problem, Ok(None)) {
            self.remember(size);
        }
        Ok(problem?.is_none())
    }
}

async fn access(
    attempt: impl FnOnce() -> std::io::Result<()> + Send + 'static,
    wait: Duration,
) -> Access {
    match timeout(wait, tokio::task::spawn_blocking(attempt)).await {
        Ok(Ok(Ok(()))) => Access::Allowed,
        Ok(Ok(Err(error))) if error.kind() == ErrorKind::NotFound => Access::Missing,
        Ok(_) => Access::Denied,
        Err(_) => Access::Waiting,
    }
}

#[cfg(test)]
mod tests {
    use super::fake::FakeMachine;
    use super::*;
    use crate::config::{Config, Home};

    #[test]
    fn low_battery_and_disk_space_are_reasons_to_decline() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home::open(Some(temp.path().join("home"))).unwrap();
        Config::set(&home, "min_free_space", "1000B").unwrap();
        let node = Arc::new(Node::open(&home).unwrap());
        let machine = FakeMachine::default();
        let health = Health::new(node.clone(), Box::new(machine.clone()));
        let check = |battery: Option<(u8, bool)>, free| {
            machine.set(battery, free);
            health.decline(100).unwrap()
        };
        assert_eq!(check(None, 1100), None);
        assert!(!health.recovered().unwrap(), "nothing was declined yet");
        assert_eq!(check(None, 1099), Some("low disk space"));
        assert_eq!(check(Some((19, false)), 1100), Some("low battery"));
        assert!(!health.recovered().unwrap());
        assert_eq!(check(Some((19, true)), 1100), None);
        assert_eq!(check(Some((20, false)), 1100), None);
        assert!(health.recovered().unwrap());
        assert!(!health.recovered().unwrap(), "this is announced once");
        node.db.set_paused(true).unwrap();
        assert_eq!(check(None, 1100), Some("syncing is paused there"));
    }
}

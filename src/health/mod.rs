//! Whether this device can take on more items right now. The OS-specific part is behind
//! [`Machine`].

#[cfg(test)]
pub mod fake;
#[cfg(target_os = "macos")]
pub mod macos;

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::Result;
use tokio::time::sleep;

use crate::delivery::{Delivery, Event};
use crate::node::Node;

/// How often to check whether this device recovered after it declined an item.
const CHECK_EVERY: Duration = if cfg!(test) {
    Duration::from_millis(100)
} else {
    Duration::from_secs(30)
};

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
        if self.node.db.paused()? {
            return Ok(Some("syncing is paused there"));
        }
        if let Some(battery) = self.machine.battery()
            && !battery.plugged_in
            && battery.percent < config.min_battery_percent
        {
            return Ok(Some("low battery"));
        }
        let free = self.machine.free_space(self.node.cache.folder())?;
        if free.saturating_sub(size) < config.min_free_space.0 {
            return Ok(Some("low disk space"));
        }
        if !self.node.cache.has_room(size)? {
            return Ok(Some("its cache is full"));
        }
        Ok(None)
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

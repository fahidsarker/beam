//! A computer whose battery and disk are set by tests.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::Result;

use super::{Battery, Machine};

#[derive(Clone)]
pub struct FakeMachine(Arc<Mutex<(Option<Battery>, u64)>>);

impl Default for FakeMachine {
    fn default() -> Self {
        Self(Arc::new(Mutex::new((None, u64::MAX))))
    }
}

impl FakeMachine {
    /// The battery is its level and whether it is plugged in.
    pub fn set(&self, battery: Option<(u8, bool)>, free_space: u64) {
        let battery = battery.map(|(percent, plugged_in)| Battery {
            percent,
            plugged_in,
        });
        *self.0.lock().unwrap() = (battery, free_space);
    }
}

impl Machine for FakeMachine {
    fn battery(&self) -> Option<Battery> {
        self.0.lock().unwrap().0
    }

    fn free_space(&self, _: &Path) -> Result<u64> {
        Ok(self.0.lock().unwrap().1)
    }

    fn protected_folders(&self) -> Vec<PathBuf> {
        vec!["/usr".into(), "/no/such/folder".into()]
    }
}

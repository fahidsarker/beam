//! Keeping the background program running, now and after login.

#[cfg(target_os = "macos")]
mod macos;

use anyhow::Result;

use crate::config::Home;

/// The operating system's way to run background programs.
pub trait Service {
    /// Starts the program, and again at every login.
    fn start(&self) -> Result<()>;
    /// Stops it and keeps it from starting at login. Returns whether it was set up.
    fn stop(&self) -> Result<bool>;
}

pub fn for_home(home: &Home) -> Result<impl Service> {
    macos::LaunchAgent::new(home)
}

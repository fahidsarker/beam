//! Beam any files anywhere.

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
compile_error!("beam only supports Linux and macOS");

mod cleanup;
pub mod cli;
mod client;
mod clipboard;
mod config;
mod content;
mod control;
mod crypto;
mod daemon;
mod db;
mod delivery;
mod health;
mod history;
mod net;
mod node;
mod presence;
mod protocol;
mod receiving;
mod server;
mod service;
mod serving;
mod store;
#[cfg(test)]
mod tests;
mod util;
mod words;

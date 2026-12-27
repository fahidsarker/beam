//! Copy on one device, paste on your others.

#[cfg(not(target_os = "macos"))]
compile_error!("ipclip only supports macOS for now");

mod cache;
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
mod net;
mod node;
mod presence;
mod protocol;
mod receiving;
mod server;
mod service;
#[cfg(test)]
mod tests;
mod util;

//! Copy on one device, paste on your others.

#[cfg(not(target_os = "macos"))]
compile_error!("ipclip only supports macOS for now");

pub mod cli;
mod client;
mod clipboard;
mod config;
mod control;
mod crypto;
mod daemon;
mod db;
mod delivery;
mod net;
mod node;
mod protocol;
mod server;
mod service;
#[cfg(test)]
mod tests;
mod util;

//! Files and folders: keeping a copy of them, sending them as one stream, and saving them.

pub mod archive;
pub mod files;
#[cfg(target_os = "macos")]
mod macos;
pub mod pipe;

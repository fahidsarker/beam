//! Small helpers shared by every module.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use ring::rand::{SecureRandom, SystemRandom};

/// Milliseconds since the Unix epoch, the unit used in the database and between peers.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

pub fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];
    SystemRandom::new()
        .fill(&mut bytes)
        .expect("the system random generator is available");
    bytes
}

/// The size of a file, or 0 if it can't be read.
pub fn file_size(path: &Path) -> u64 {
    fs::metadata(path).map_or(0, |file| file.len())
}

/// Opens a file for appending, creating it readable only by its owner.
pub fn private_file(path: &Path) -> Result<File> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("can't open {}", path.display()))
}

/// Replaces a file in one step, readable only by its owner, following a symlink to its target.
pub fn write_private(path: &Path, content: &[u8]) -> Result<()> {
    let path = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let temp = path.with_extension(format!("{}.tmp", hex::encode(random::<4>())));
    let write = || {
        let mut file = private_file(&temp)?;
        file.write_all(content)?;
        file.sync_all()?;
        fs::rename(&temp, &path)?;
        Ok(())
    };
    write()
        .inspect_err(|_: &anyhow::Error| {
            let _ = fs::remove_file(&temp);
        })
        .with_context(|| format!("can't write {}", path.display()))
}

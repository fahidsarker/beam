//! Small helpers shared by every module.

use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use ring::rand::{SecureRandom, SystemRandom};

pub const DAY_MS: i64 = 24 * 60 * 60 * 1000;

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

/// A path for a system call.
pub fn c_path(path: &Path) -> io::Result<CString> {
    Ok(CString::new(path.as_os_str().as_bytes())?)
}

/// The result of a system call that returns 0 if it worked.
pub fn check(result: libc::c_int) -> io::Result<()> {
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Accepts that something to remove is not there.
pub fn ignore_missing(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        result => result,
    }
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

/// Creates a file readable only by its owner, unless another program does so at the same moment.
/// Then that one stays.
pub fn create_private(path: &Path, content: &[u8]) -> Result<()> {
    let folder = path.parent().unwrap_or(path);
    let create = || {
        let mut file = tempfile::NamedTempFile::new_in(folder)?;
        file.write_all(content)?;
        file.as_file().sync_all()?;
        match file.persist_noclobber(path) {
            Err(error) if error.error.kind() != ErrorKind::AlreadyExists => Err(error.error),
            _ => Ok(()),
        }
    };
    create().with_context(|| format!("can't create {}", path.display()))
}

/// Replaces a file in one step, readable only by its owner, following a symlink to its target.
pub fn write_private(path: &Path, content: &[u8]) -> Result<()> {
    let path = match (fs::canonicalize(path), fs::read_link(path), path.parent()) {
        (Ok(path), ..) => path,
        // A link to a file that doesn't exist yet.
        (Err(_), Ok(target), Some(folder)) => folder.join(target),
        _ => path.to_path_buf(),
    };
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

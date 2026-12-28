use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;

use super::rename_in_two_steps;
use crate::util::{c_path, check, now_ms, random};

/// Marks a received file like a browser marks a download, so that macOS checks it before it is
/// opened for the first time.
pub fn quarantine(file: &File) -> io::Result<()> {
    let id = hex::encode_upper(random::<16>());
    let value = format!("0083;{:x};beam;{id}", now_ms() / 1000);
    // SAFETY: the name ends in a zero byte, and the length matches the value.
    let result = unsafe {
        libc::fsetxattr(
            file.as_raw_fd(),
            c"com.apple.quarantine".as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
            0,
        )
    };
    match check(result) {
        // Some external disks have no place for it.
        Err(error) if error.raw_os_error() == Some(libc::ENOTSUP) => Ok(()),
        result => result,
    }
}

/// Moves a file or folder, but never onto an existing one.
pub fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    let (old, new) = (c_path(from)?, c_path(to)?);
    // SAFETY: both paths end in a zero byte.
    let result = unsafe { libc::renamex_np(old.as_ptr(), new.as_ptr(), libc::RENAME_EXCL) };
    match check(result) {
        // Some external disks can't check and move in one step.
        Err(error) if error.raw_os_error() == Some(libc::ENOTSUP) => rename_in_two_steps(from, to),
        result => result,
    }
}

/// Copies a file with its permissions and modified time, which macOS does by itself. The copy of a
/// locked file, which Finder allows, is unlocked, because it couldn't be deleted otherwise.
pub fn copy(from: &Path, to: &Path) -> io::Result<()> {
    fs::copy(from, to)?;
    let path = c_path(to)?;
    // SAFETY: the path ends in a zero byte.
    check(unsafe { libc::lchflags(path.as_ptr(), 0) })
}

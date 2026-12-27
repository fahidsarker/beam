use std::fs::File;
use std::io;
use std::path::Path;

use super::rename_in_two_steps;
use crate::util::{c_path, check};

/// Marks a received file as downloaded. Linux has no common way to do that.
pub fn quarantine(_: &File) -> io::Result<()> {
    Ok(())
}

/// Moves a file or folder, but never onto an existing one.
pub fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    let (old, new) = (c_path(from)?, c_path(to)?);
    // SAFETY: both paths end in a zero byte.
    let result = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            old.as_ptr(),
            libc::AT_FDCWD,
            new.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    match check(result) {
        // Some disks, like network shares, can't check and move in one step.
        Err(error)
            if matches!(
                error.raw_os_error(),
                Some(libc::EINVAL | libc::ENOSYS | libc::ENOTSUP)
            ) =>
        {
            rename_in_two_steps(from, to)
        }
        result => result,
    }
}

/// Unlocks a copied file. On Linux, copies are never locked.
pub fn unlock(_: &Path) -> io::Result<()> {
    Ok(())
}

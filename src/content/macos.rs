use std::ffi::CString;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use crate::util::{now_ms, random};

/// Marks a received file like a browser marks a download, so that macOS checks it before it is
/// opened for the first time.
pub fn quarantine(file: &File) -> io::Result<()> {
    let id = hex::encode_upper(random::<16>());
    let value = format!("0083;{:x};ipclip;{id}", now_ms() / 1000);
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
        Err(error) if error.raw_os_error() == Some(libc::ENOTSUP) => {
            if to.symlink_metadata().is_ok() {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            std::fs::rename(from, to)
        }
        result => result,
    }
}

/// Unlocks a file. A locked one, which Finder allows, can't be deleted.
pub fn unlock(path: &Path) -> io::Result<()> {
    let path = c_path(path)?;
    // SAFETY: the path ends in a zero byte.
    check(unsafe { libc::lchflags(path.as_ptr(), 0) })
}

fn c_path(path: &Path) -> io::Result<CString> {
    Ok(CString::new(path.as_os_str().as_bytes())?)
}

fn check(result: libc::c_int) -> io::Result<()> {
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

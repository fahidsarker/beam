use std::ffi::CString;
use std::io;
use std::mem::MaybeUninit;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result};

use super::{Battery, Machine};

pub struct Mac;

impl Machine for Mac {
    fn battery(&self) -> Option<Battery> {
        let output = Command::new("/usr/bin/pmset")
            .args(["-g", "batt"])
            .output()
            .ok()?;
        parse_battery(&String::from_utf8_lossy(&output.stdout))
    }

    fn free_space(&self, folder: &Path) -> Result<u64> {
        let path = CString::new(folder.as_os_str().as_bytes())?;
        let mut found = MaybeUninit::<libc::statfs>::uninit();
        // SAFETY: the path ends in a zero byte, and `found` is only read after a success.
        let found = unsafe {
            if libc::statfs(path.as_ptr(), found.as_mut_ptr()) != 0 {
                return Err(io::Error::last_os_error()).context("can't read the free space");
            }
            found.assume_init()
        };
        Ok(found.f_bavail * u64::from(found.f_bsize))
    }
}

/// Reads a line like `-InternalBattery-0 (id=123) 63%; discharging; 4:11 remaining`.
fn parse_battery(text: &str) -> Option<Battery> {
    let battery = text.lines().find(|line| line.contains("InternalBattery"))?;
    let (before, _) = battery.split_once('%')?;
    let digits = before.rfind(|c: char| !c.is_ascii_digit())? + 1;
    Some(Battery {
        percent: before[digits..].parse().ok()?,
        plugged_in: text.contains("'AC Power'"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_battery_is_read_from_pmset() {
        let text = |source, state| {
            format!(
                "Now drawing from '{source}'\n -InternalBattery-0 (id=22806627)\t{state} \
                 present: true\n"
            )
        };
        let battery = |percent, plugged_in| {
            Some(Battery {
                percent,
                plugged_in,
            })
        };
        let unplugged = text("Battery Power", "7%; discharging; 0:41 remaining");
        assert_eq!(parse_battery(&unplugged), battery(7, false));
        let charging = text("AC Power", "100%; charged; 0:00 remaining");
        assert_eq!(parse_battery(&charging), battery(100, true));
        assert_eq!(parse_battery("Now drawing from 'AC Power'\n"), None);
        assert_eq!(parse_battery(""), None);
    }

    #[test]
    fn free_space_is_found() {
        assert!(Mac.free_space(Path::new("/")).unwrap() > 0);
        assert!(Mac.free_space(Path::new("/no/such/folder")).is_err());
    }
}

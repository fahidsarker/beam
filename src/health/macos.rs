use std::ffi::OsStr;
use std::mem::MaybeUninit;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};

use super::{Battery, Firewall, Machine};
use crate::util::{c_path, check};

pub struct ThisMachine;

impl Machine for ThisMachine {
    fn battery(&self) -> Option<Battery> {
        let output = Command::new("/usr/bin/pmset")
            .args(["-g", "batt"])
            .output()
            .ok()?;
        parse_battery(&String::from_utf8_lossy(&output.stdout))
    }

    fn free_space(&self, folder: &Path) -> Result<u64> {
        let path = c_path(folder)?;
        let mut found = MaybeUninit::<libc::statfs>::uninit();
        // SAFETY: the path ends in a zero byte, and `found` is only read after a success.
        let found = unsafe {
            check(libc::statfs(path.as_ptr(), found.as_mut_ptr()))
                .context("can't read the free space")?;
            found.assume_init()
        };
        Ok(found.f_bavail * u64::from(found.f_bsize))
    }

    fn protected_folders(&self) -> Vec<PathBuf> {
        let home = std::env::home_dir().unwrap_or_default();
        ["Desktop", "Documents", "Downloads"]
            .map(|name| home.join(name))
            .into()
    }
}

/// Whether the firewall keeps other devices from reaching this program.
pub fn firewall(program: &Path, _: u16) -> Firewall {
    let ask = |arguments: &[&OsStr]| {
        let output = Command::new("/usr/libexec/ApplicationFirewall/socketfilterfw")
            .args(arguments)
            .output();
        output.map_or(String::new(), |output| {
            String::from_utf8_lossy(&output.stdout).into_owned()
        })
    };
    let state = ask(&["--getglobalstate".as_ref()]);
    let program = ask(&["--getappblocked".as_ref(), program.as_os_str()]);
    parse_firewall(&state, &program).map_or(Firewall::Open, |problem| Firewall::Blocks {
        problem,
        fix: "Open System Settings > Network > Firewall > Options, turn off \"Block all incoming \
              connections\", and allow incoming connections for beam.",
    })
}

fn parse_firewall(state: &str, program: &str) -> Option<&'static str> {
    if state.contains("State = 2") {
        Some("the firewall blocks all incoming connections")
    } else if state.contains("State = 1") && program.contains("block") {
        Some("the firewall blocks incoming connections to beam")
    } else {
        None
    }
}

/// The name and process ID of the program listening on a port, if macOS tells us.
pub fn port_owner(port: u16) -> Option<String> {
    let output = Command::new("/usr/sbin/lsof")
        .args(["-nP", "-sTCP:LISTEN", "-Fpc"])
        .arg(format!("-iTCP:{port}"))
        .output()
        .ok()?;
    let output = String::from_utf8(output.stdout).ok()?;
    let field = |name| output.lines().find_map(|line| line.strip_prefix(name));
    Some(format!("{} (process {})", field('c')?, field('p')?))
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
    fn the_firewall_is_only_a_problem_when_it_blocks_us() {
        let on = "Firewall is enabled. (State = 1)\n";
        let blocked = "Incoming connection to the application is blocked\n";
        let allowed = "Incoming connection to the application is permitted\n";
        let off = "Firewall is disabled. (State = 0)\n";
        assert_eq!(parse_firewall(off, blocked), None);
        assert_eq!(parse_firewall(on, allowed), None);
        assert!(parse_firewall(on, blocked).is_some());
        let all = "Firewall is blocking all non-essential incoming connections. (State = 2)\n";
        assert!(parse_firewall(all, allowed).is_some());
        assert_eq!(parse_firewall("", ""), None);
    }

    #[test]
    fn free_space_is_found() {
        assert!(ThisMachine.free_space(Path::new("/")).unwrap() > 0);
        assert!(
            ThisMachine
                .free_space(Path::new("/no/such/folder"))
                .is_err()
        );
    }
}

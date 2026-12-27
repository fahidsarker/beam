use std::fs;
use std::mem::MaybeUninit;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result};

use super::{Battery, Firewall, Machine};
use crate::util::{c_path, check};

pub struct ThisMachine;

impl Machine for ThisMachine {
    fn battery(&self) -> Option<Battery> {
        read_battery(Path::new("/sys/class/power_supply"))
    }

    fn free_space(&self, folder: &Path) -> Result<u64> {
        let path = c_path(folder)?;
        let mut found = MaybeUninit::<libc::statvfs>::uninit();
        // SAFETY: the path ends in a zero byte, and `found` is only read after a success.
        let found = unsafe {
            check(libc::statvfs(path.as_ptr(), found.as_mut_ptr()))
                .context("can't read the free space")?;
            found.assume_init()
        };
        // Smaller than 64 bits on some computers.
        #[allow(clippy::unnecessary_cast)]
        Ok(found.f_bavail as u64 * found.f_frsize as u64)
    }

    fn protected_folders(&self) -> Vec<PathBuf> {
        Vec::new()
    }
}

/// Reads the state of the power supplies, which have a folder each. Laptops can have two batteries.
fn read_battery(supplies: &Path) -> Option<Battery> {
    let mut levels = Vec::new();
    let (mut has_power, mut is_draining) = (false, false);
    for supply in fs::read_dir(supplies).ok()?.flatten() {
        let read = |name: &str| {
            let text = fs::read_to_string(supply.path().join(name)).unwrap_or_default();
            text.trim().to_owned()
        };
        match read("type").as_str() {
            // Mice and headphones have batteries too.
            "Battery" if read("scope") != "Device" => {
                levels.extend(read("capacity").parse::<u32>());
                is_draining |= read("status") == "Discharging";
            }
            "Mains" | "USB" => has_power |= read("online") == "1",
            _ => {}
        }
    }
    let average = levels
        .iter()
        .sum::<u32>()
        .checked_div(levels.len() as u32)?;
    Some(Battery {
        percent: average.min(100) as u8,
        plugged_in: has_power || !is_draining,
    })
}

/// Only the administrator can see what a firewall lets through, so this just finds out whether
/// there is one.
pub fn firewall(_: &Path, port: u16) -> Firewall {
    let ufw = fs::read_to_string("/etc/ufw/ufw.conf").unwrap_or_default();
    let is_on = |service: &str| {
        let mut command = Command::new("systemctl");
        command.args(["is-active", "--quiet", service]);
        let status = command.stdout(Stdio::null()).stderr(Stdio::null()).status();
        status.is_ok_and(|status| status.success())
    };
    describe_firewall(&ufw, is_on("firewalld"), port)
}

fn describe_firewall(ufw_settings: &str, firewalld: bool, port: u16) -> Firewall {
    let (name, command) = if ufw_settings
        .lines()
        .any(|line| line.trim().eq_ignore_ascii_case("ENABLED=yes"))
    {
        ("ufw", format!("sudo ufw allow {port}/tcp"))
    } else if firewalld {
        let open = format!("sudo firewall-cmd --permanent --add-port={port}/tcp");
        ("firewalld", format!("{open} && sudo firewall-cmd --reload"))
    } else {
        return Firewall::Open;
    };
    Firewall::On(format!(
        "{name} is on. If other devices can't connect, open beam's port with: {command}"
    ))
}

/// The name and process ID of the program listening on a port, if it belongs to this user.
pub fn port_owner(port: u16) -> Option<String> {
    let sockets: Vec<_> = ["/proc/net/tcp", "/proc/net/tcp6"]
        .into_iter()
        .filter_map(|table| fs::read_to_string(table).ok())
        .flat_map(|table| listening(&table, port))
        .collect();
    let holds_socket = |process: &Path| {
        let mut open = fs::read_dir(process.join("fd")).into_iter().flatten();
        open.any(|file| {
            let target = file.and_then(|file| fs::read_link(file.path()));
            target.is_ok_and(|target| sockets.iter().any(|socket| target == Path::new(socket)))
        })
    };
    let processes = fs::read_dir("/proc").ok()?.flatten();
    let mut processes = processes.filter_map(|process| {
        let id: u32 = process.file_name().to_str()?.parse().ok()?;
        Some((id, process.path()))
    });
    let (id, process) = processes.find(|(_, process)| holds_socket(process))?;
    let name = fs::read_to_string(process.join("comm")).ok()?;
    Some(format!("{} (process {id})", name.trim()))
}

/// The sockets that listen on a port, named like the links to them, in a table like
/// `/proc/net/tcp`.
fn listening(table: &str, port: u16) -> Vec<String> {
    const LISTEN: &str = "0A";
    let port = format!(":{port:04X}");
    let sockets = table.lines().skip(1).filter_map(|line| {
        let fields: Vec<_> = line.split_whitespace().collect();
        let (address, state, inode) = (fields.get(1)?, fields.get(3)?, fields.get(9)?);
        (address.ends_with(&port) && *state == LISTEN).then(|| format!("socket:[{inode}]"))
    });
    sockets.collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn battery(supplies: &[&[(&str, &str)]]) -> Option<(u8, bool)> {
        let temp = tempfile::tempdir().unwrap();
        for (n, files) in supplies.iter().enumerate() {
            let folder = temp.path().join(format!("supply{n}"));
            fs::create_dir(&folder).unwrap();
            for (name, value) in *files {
                fs::write(folder.join(name), format!("{value}\n")).unwrap();
            }
        }
        read_battery(temp.path()).map(|battery| (battery.percent, battery.plugged_in))
    }

    #[test]
    fn the_battery_is_read_from_its_folder() {
        let supply = |level, status| [("type", "Battery"), ("capacity", level), ("status", status)];
        let mains = |online| [("type", "Mains"), ("online", online)];
        let (low, full) = (supply("7", "Discharging"), supply("100", "Full"));
        assert_eq!(battery(&[&low, &mains("0")]), Some((7, false)));
        assert_eq!(battery(&[&full, &mains("1")]), Some((100, true)));
        assert_eq!(battery(&[&full]), Some((100, true)));
        // Some chargers deliver less than what is used.
        assert_eq!(battery(&[&low, &mains("1")]), Some((7, true)));
        let second = supply("60", "Unknown");
        assert_eq!(
            battery(&[&supply("20", "Discharging"), &second]),
            Some((40, false))
        );
        // A mouse is not what this computer runs on.
        let mouse = [
            ("type", "Battery"),
            ("scope", "Device"),
            ("capacity", "3"),
            ("status", "Discharging"),
        ];
        assert_eq!(battery(&[&mouse, &mains("1")]), None);
        assert_eq!(battery(&[&low, &mouse]), Some((7, false)));
        assert_eq!(battery(&[&[("type", "Battery")]]), None);
        assert_eq!(battery(&[]), None);
        assert!(read_battery(Path::new("/no/such/folder")).is_none());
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

    #[test]
    fn an_active_firewall_is_mentioned_with_a_command_that_opens_the_port() {
        let describe = |ufw, firewalld| match describe_firewall(ufw, firewalld, 7000) {
            Firewall::On(note) => note,
            _ => String::new(),
        };
        assert_eq!(describe("# comment\nENABLED=no\n", false), "");
        assert_eq!(describe("", false), "");
        assert!(describe("ENABLED=yes\n", false).contains("sudo ufw allow 7000/tcp"));
        assert!(describe("", true).contains("--add-port=7000/tcp"));
    }

    #[test]
    fn listening_sockets_are_found_by_their_port() {
        let table = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   \
                     uid  timeout inode\n   0: 0100007F:1D90 00000000:0000 0A 00000000:00000000 \
                     00:00000000 00000000  1000        0 41 1 0 100 0 0 10 0\n   1: 0100007F:1D90 \
                     0100007F:9C40 01 00000000:00000000 00:00000000 00000000  1000        0 42 1 \
                     0 20 4 30 10 -1\n";
        assert_eq!(listening(table, 0x1D90), ["socket:[41]"]);
        assert!(listening(table, 0x1D91).is_empty());
    }
}

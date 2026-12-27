//! Addresses: reading what the user typed and finding this device's own.

use std::net::{IpAddr, Ipv4Addr};

use anyhow::{Result, anyhow, ensure};

use crate::config::Config;

pub const DEFAULT_PORT: u16 = 7568;

/// Turns `host`, `host:port`, `::1` or `[::1]:port` into `host:port`.
pub fn normalize(address: &str, default_port: u16) -> Result<String> {
    let invalid = || {
        anyhow!("\"{address}\" is not an address. Write it like 192.168.1.20 or 192.168.1.20:7568")
    };
    let text = address.trim();
    if let Ok(IpAddr::V6(ip)) = text.parse() {
        return Ok(format!("[{ip}]:{default_port}"));
    }
    // A colon inside brackets belongs to the IPv6 address, not to a port.
    let (host, port) = match text.rsplit_once(':') {
        Some((host, port)) if !port.ends_with(']') => (host, port.parse().map_err(|_| invalid())?),
        _ => (text, default_port),
    };
    let valid_host = match host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        Some(ip) => matches!(ip.parse(), Ok(IpAddr::V6(_))),
        None => {
            !host.is_empty()
                && host
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.' || b == b'_')
        }
    };
    ensure!(valid_host && port != 0, invalid());
    Ok(format!("{host}:{port}"))
}

/// The addresses other devices should try to reach this one, best first.
pub fn own_addresses(config: &Config, port: u16) -> Result<Vec<String>> {
    if !config.addresses.is_empty() {
        return config
            .addresses
            .iter()
            .map(|address| normalize(address, port))
            .collect();
    }
    if !config.listen.is_unspecified() {
        return Ok(vec![normalize(&config.listen.to_string(), port)?]);
    }
    let best = best_first(detected_addresses()?.into_iter());
    Ok(best.iter().map(|ip| format!("{ip}:{port}")).collect())
}

/// The addresses this device has on its networks right now.
pub fn detected_addresses() -> Result<Vec<Ipv4Addr>> {
    Ok(if_addrs::get_if_addrs()?
        .into_iter()
        .filter_map(|interface| match interface.ip() {
            IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_link_local() => Some(ip),
            _ => None,
        })
        .collect())
}

/// Sorts addresses by [`preference`], otherwise keeping the system's order, without repeats.
fn best_first(found: impl Iterator<Item = Ipv4Addr>) -> Vec<Ipv4Addr> {
    let mut best = Vec::new();
    for ip in found {
        if !best.contains(&ip) {
            best.push(ip);
        }
    }
    best.sort_by_key(|ip| preference(*ip));
    best
}

/// Local network first, then Tailscale (100.64.0.0/10), then anything else.
fn preference(ip: Ipv4Addr) -> u8 {
    let [a, b, ..] = ip.octets();
    match (a, b) {
        _ if ip.is_private() => 0,
        (100, 64..=127) => 1,
        _ => 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_get_the_default_port() {
        for (typed, expected) in [
            ("192.168.1.20", "192.168.1.20:7568"),
            (" 192.168.1.20:9000 ", "192.168.1.20:9000"),
            ("work-mac.local", "work-mac.local:7568"),
            ("::1", "[::1]:7568"),
            ("[::1]", "[::1]:7568"),
            ("[::1]:9000", "[::1]:9000"),
        ] {
            assert_eq!(normalize(typed, DEFAULT_PORT).unwrap(), expected);
        }
        for bad in [
            "",
            "host:",
            "host:0",
            "host:99999",
            "a b",
            "http://x",
            "[x]",
            "a/b:1",
        ] {
            assert!(normalize(bad, DEFAULT_PORT).is_err(), "{bad}");
        }
    }

    #[test]
    fn local_addresses_come_before_tailscale() {
        let sorted = |ips: &[&str]| -> Vec<String> {
            let ips = ips.iter().map(|ip| ip.parse().unwrap());
            best_first(ips).iter().map(Ipv4Addr::to_string).collect()
        };
        assert_eq!(
            sorted(&[
                "8.8.8.8",
                "100.100.1.1",
                "192.168.1.2",
                "10.0.0.5",
                "192.168.1.2"
            ]),
            ["192.168.1.2", "10.0.0.5", "100.100.1.1", "8.8.8.8"]
        );
    }

    #[test]
    fn chosen_addresses_replace_detected_ones() {
        let config = Config {
            addresses: vec!["mac.local".into(), "10.0.0.2:1".into()],
            ..Config::default()
        };
        let found = own_addresses(&config, 9000).unwrap();
        assert_eq!(found, ["mac.local:9000", "10.0.0.2:1"]);
    }
}

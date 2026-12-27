//! Addresses: reading what the user typed and finding this device's own.

use std::net::{IpAddr, Ipv4Addr};

use anyhow::{Result, anyhow, ensure};
use reqwest::Url;

use crate::config::Config;

pub const DEFAULT_PORT: u16 = 7568;

/// Turns `host`, `host:port`, `::1` or `[::1]:port` into `host:port`, and checks URLs.
pub fn normalize(address: &str, default_port: u16) -> Result<String> {
    let invalid = || {
        anyhow!(
            "\"{address}\" is not an address. Write it like 192.168.1.20, 192.168.1.20:7568 or \
             https://beam.example.com"
        )
    };
    let text = address.trim();
    if text.contains("://") {
        return normalize_url(text);
    }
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

/// Leaves out the port if it is the usual one for `http` or `https`.
fn normalize_url(text: &str) -> Result<String> {
    let url = Url::parse(text).map_err(|error| anyhow!("\"{text}\" is not a URL: {error}"))?;
    ensure!(
        matches!(url.scheme(), "http" | "https") && url.port() != Some(0),
        "\"{text}\" can't be used. URLs start with http:// or https://"
    );
    ensure!(
        url.username().is_empty() && url.password().is_none(),
        "leave the user name and password out of the URL. beam signs its requests itself"
    );
    ensure!(
        url.path() == "/" && url.query().is_none() && url.fragment().is_none(),
        "\"{text}\" has something after the host name. beam signs the path of every request, so it \
         needs a host name of its own, like https://beam.example.com"
    );
    Ok(url.origin().ascii_serialization())
}

/// Whether an address is a URL. What is sent there passes through a proxy or tunnel.
pub fn is_url(address: &str) -> bool {
    address.contains("://")
}

/// Where to send requests for a normalized address.
pub fn base_url(address: &str) -> String {
    if is_url(address) {
        address.to_owned()
    } else {
        format!("http://{address}")
    }
}

/// The addresses other devices should try to reach this one, best first.
pub fn own_addresses(config: &Config, port: u16) -> Result<Vec<String>> {
    let mut addresses = local_addresses(config, port)?;
    for url in &config.public_urls {
        addresses.push(normalize(url, port)?);
    }
    Ok(addresses)
}

fn local_addresses(config: &Config, port: u16) -> Result<Vec<String>> {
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
            "ftp://x",
            "http://",
            "https://x:0",
            "https://x/beam",
            "https://x/?a=b",
            "https://x/#a",
            "https://user@x",
            "https://:secret@x",
            "[x]",
            "a/b:1",
        ] {
            assert!(normalize(bad, DEFAULT_PORT).is_err(), "{bad}");
        }
    }

    #[test]
    fn urls_keep_only_what_is_needed() {
        for (typed, expected) in [
            ("https://Beam.Example.com/", "https://beam.example.com"),
            ("https://x:443", "https://x"),
            (" http://x:80 ", "http://x"),
            ("http://x:7568", "http://x:7568"),
            ("https://[::1]:8443", "https://[::1]:8443"),
        ] {
            let url = normalize(typed, DEFAULT_PORT).unwrap();
            assert_eq!(url, expected);
            assert!(is_url(&url));
            assert_eq!(base_url(&url), expected);
        }
        assert_eq!(base_url("10.0.0.1:7568"), "http://10.0.0.1:7568");
        let error = normalize("https://example.com/beam", DEFAULT_PORT).unwrap_err();
        assert!(error.to_string().contains("a host name of its own"));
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
    fn chosen_addresses_replace_detected_ones_and_urls_come_last() {
        let config = Config {
            addresses: vec!["mac.local".into(), "10.0.0.2:1".into()],
            public_urls: vec!["https://beam.example.com/".into()],
            ..Config::default()
        };
        let found = own_addresses(&config, 9000).unwrap();
        let expected = ["mac.local:9000", "10.0.0.2:1", "https://beam.example.com"];
        assert_eq!(found, expected);
    }
}

//! Notices when this device comes back online: after sleep, or on another network.

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use tokio::time::sleep;

use crate::delivery::{Delivery, Event};
use crate::net;
use crate::util::now_ms;

const CHECK_EVERY: Duration = Duration::from_secs(5);
/// Checks that are further apart than this mean that the device was asleep.
const ASLEEP_MS: i64 = 20_000;

/// Tells every peer that this device is online, now and whenever it may have been away.
pub async fn announce(delivery: Arc<Delivery>) -> Result<()> {
    let mut last = Look::now();
    delivery.tell_all(Event::Announce);
    loop {
        sleep(CHECK_EVERY).await;
        let look = Look::now();
        if let Some(reason) = look.news_since(&last) {
            tracing::info!("telling the peers that this device is online: {reason}");
            delivery.tell_all(Event::Announce);
        }
        last = look;
    }
}

/// What a check found.
struct Look {
    at: i64,
    addresses: Vec<Ipv4Addr>,
}

impl Look {
    fn now() -> Self {
        let addresses = net::detected_addresses().unwrap_or_else(|error| {
            tracing::warn!("can't read this device's addresses: {error:#}");
            Vec::new()
        });
        Self {
            at: now_ms(),
            addresses,
        }
    }

    /// Why this device may be reachable again since the last look. Tailscale connecting shows up
    /// as a new address.
    fn news_since(&self, last: &Self) -> Option<&'static str> {
        if self.at - last.at > ASLEEP_MS {
            Some("it was asleep")
        } else if self.addresses.iter().any(|ip| !last.addresses.contains(ip)) {
            Some("it has a new address")
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waking_up_and_new_addresses_are_noticed() {
        let look = |at, addresses: &[&str]| Look {
            at,
            addresses: addresses.iter().map(|ip| ip.parse().unwrap()).collect(),
        };
        let home = look(0, &["192.168.1.2"]);
        let news = |later: Look| later.news_since(&home);
        assert_eq!(news(look(5_000, &["192.168.1.2"])), None);
        assert_eq!(news(look(5_000, &[])), None);
        assert!(news(look(3_600_000, &["192.168.1.2"])).is_some());
        // Another network, then Tailscale.
        assert!(news(look(5_000, &["10.0.0.7"])).is_some());
        assert!(news(look(5_000, &["192.168.1.2", "100.90.1.1"])).is_some());
        // Back on the same network after it was gone.
        assert!(home.news_since(&look(-5_000, &[])).is_some());
    }
}

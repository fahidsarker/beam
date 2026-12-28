//! This device: its settings, stored data and key. Used by the background program and commands.

use anyhow::{Result, ensure};

use crate::config::{Config, Home, Mount};
use crate::crypto::stream::Mode;
use crate::crypto::{Device, parse_key};
use crate::db::{Db, NewPeer, Peer, Saved};
use crate::net;
use crate::protocol::{Details, Hello};
use crate::store::Store;

/// More addresses than any device needs. Limits what a misbehaving peer can store here.
const MAX_ADDRESSES: usize = 16;

pub struct Node {
    pub config: Config,
    pub db: Db,
    pub store: Store,
    pub device: Device,
    /// The port in use. The same as in the settings, except in tests.
    pub port: u16,
}

impl Node {
    pub fn open(home: &Home) -> Result<Self> {
        let config = Config::load(home)?;
        let db = Db::open(home)?;
        Ok(Self {
            port: config.port,
            store: Store::open(home, &config, db.clone())?,
            config,
            db,
            device: Device::load(home)?,
        })
    }

    /// How data sent to this device should be protected.
    pub fn wanted_mode(&self) -> Mode {
        Mode::wanted_by(self.config.encryption)
    }

    pub fn addresses(&self) -> Result<Vec<String>> {
        net::own_addresses(&self.config, self.port)
    }

    pub fn hello(&self) -> Result<Hello> {
        Ok(Hello {
            addresses: self.addresses()?,
            max_item_size: self.config.max_item_size.0,
            encryption: self.config.encryption,
            clipboard: self.db.switches()?.clipboard,
        })
    }

    pub fn heard_hello(&self, peer: &Peer, hello: &Hello) -> Result<()> {
        let addresses = usable(&hello.addresses);
        self.db.update_peer(peer.id, hello, &addresses)
    }

    pub fn details(&self) -> Result<Details> {
        Ok(Details {
            name: self.config.name.clone(),
            public_key: hex::encode(self.device.public),
            encryption: self.config.encryption,
            addresses: self.addresses()?,
            max_item_size: self.config.max_item_size.0,
            clipboard: self.db.switches()?.clipboard,
        })
    }

    /// Stores a device that completed pairing. `mounts` are those in use. If some are left from a peer
    /// that is gone, a new one doesn't get its name, because it would get them too.
    pub fn add_peer(
        &self,
        details: &Details,
        typed_address: Option<&str>,
        mounts: &[Mount],
    ) -> Result<Saved> {
        let key = parse_key(&details.public_key)?;
        ensure!(
            key != self.device.public,
            "a device can't be paired with itself"
        );
        self.device.channel(&key)?;
        let taken: Vec<_> = mounts.iter().map(|mount| mount.peer.clone()).collect();
        self.db.save_peer(&NewPeer {
            key: &key,
            name: &details.name,
            encryption: details.encryption,
            clipboard: details.clipboard,
            max_item_size: details.max_item_size,
            typed_address,
            addresses: &usable(&details.addresses),
            taken: &taken,
        })
    }
}

/// Drops addresses that aren't valid, since they come from another device.
fn usable(addresses: &[String]) -> Vec<String> {
    addresses
        .iter()
        .filter_map(|address| net::normalize(address, net::DEFAULT_PORT).ok())
        .take(MAX_ADDRESSES)
        .collect()
}

//! Device keys, request signing, and the secrets shared by two paired devices.

pub mod pairing;
pub mod stream;

use std::fs;

use anyhow::{Context, Result, ensure};
use ring::{hkdf, hmac};
use x25519_dalek::{PublicKey, StaticSecret};

use crate::config::Home;
use crate::util;
use stream::Mode;

pub type Key = [u8; 32];
pub type Nonce = [u8; 16];

/// This device's key pair. The public half is its identity.
pub struct Device {
    secret: StaticSecret,
    pub public: Key,
}

impl Device {
    /// Reads the key, creating one on first use.
    pub fn load(home: &Home) -> Result<Self> {
        let path = home.device_key();
        if !path.exists() {
            util::create_private(&path, hex::encode(util::random::<32>()).as_bytes())?;
        }
        let text = fs::read_to_string(&path)
            .with_context(|| format!("can't read this device's key in {}", path.display()))?;
        let key = parse_key(text.trim()).with_context(|| {
            format!(
                "this device's key in {} is damaged. Delete the file to get a new key, then pair \
                 your devices again",
                path.display()
            )
        })?;
        Ok(Self::from_secret(key))
    }

    pub fn from_secret(key: Key) -> Self {
        let secret = StaticSecret::from(key);
        let public = PublicKey::from(&secret).to_bytes();
        Self { secret, public }
    }

    /// The secret only this device and the owner of `peer` can compute.
    pub fn channel(&self, peer: &Key) -> Result<Channel> {
        let shared = self.secret.diffie_hellman(&PublicKey::from(*peer));
        ensure!(
            shared.was_contributory(),
            "the other device's key is not valid"
        );
        Ok(Channel {
            secret: shared.to_bytes(),
            me: self.public,
            peer: *peer,
        })
    }
}

pub fn parse_key(text: &str) -> Result<Key> {
    let mut key = [0; 32];
    hex::decode_to_slice(text, &mut key).context("not a valid key")?;
    Ok(key)
}

/// What a request's signature covers. The body has its own checks, keyed by `nonce`.
pub struct Head<'a> {
    pub method: &'a str,
    pub path: &'a str,
    pub time: i64,
    pub nonce: Nonce,
    /// How the body is protected.
    pub mode: Mode,
    /// How the sender wants the reply protected.
    pub reply_mode: Mode,
}

/// Signs and protects traffic between this device and one peer. Every key is tied to one
/// direction, so a message can't be sent back to its author.
pub struct Channel {
    secret: Key,
    me: Key,
    peer: Key,
}

impl Channel {
    pub fn sign(&self, head: &Head) -> String {
        let key = self.signing_key(&self.me, &self.peer);
        hex::encode(hmac::sign(&key, &signed_text(head)))
    }

    pub fn verify(&self, head: &Head, signature: &str) -> bool {
        let key = self.signing_key(&self.peer, &self.me);
        hex::decode(signature)
            .is_ok_and(|signature| hmac::verify(&key, &signed_text(head), &signature).is_ok())
    }

    /// The key for a body this device sends. Each request nonce gives fresh keys.
    pub fn sending_key(&self, purpose: Purpose, nonce: &Nonce) -> Key {
        derive(
            &self.secret,
            &[purpose.label(), nonce, &self.me, &self.peer],
        )
    }

    /// The key for a body the peer sends.
    pub fn receiving_key(&self, purpose: Purpose, nonce: &Nonce) -> Key {
        derive(
            &self.secret,
            &[purpose.label(), nonce, &self.peer, &self.me],
        )
    }

    fn signing_key(&self, from: &Key, to: &Key) -> hmac::Key {
        hmac::Key::new(
            hmac::HMAC_SHA256,
            &derive(&self.secret, &[b"sign", from, to]),
        )
    }
}

#[derive(Clone, Copy)]
pub enum Purpose {
    Request,
    Reply,
}

impl Purpose {
    fn label(self) -> &'static [u8] {
        match self {
            Self::Request => b"request",
            Self::Reply => b"reply",
        }
    }
}

fn signed_text(head: &Head) -> Vec<u8> {
    format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        head.method,
        head.path,
        head.time,
        hex::encode(head.nonce),
        head.mode.name(),
        head.reply_mode.name(),
    )
    .into_bytes()
}

/// HKDF-SHA256. Callers pass fixed-length parts after the label, so inputs can't be confused.
fn derive(secret: &[u8], info: &[&[u8]]) -> Key {
    let mut key = [0; 32];
    hkdf::Salt::new(hkdf::HKDF_SHA256, b"beam v1")
        .extract(secret)
        .expand(info, hkdf::HKDF_SHA256)
        .and_then(|output| output.fill(&mut key))
        .expect("32 bytes is a valid HKDF length");
    key
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head() -> Head<'static> {
        Head {
            method: "POST",
            path: "/v1/hello",
            time: 1000,
            nonce: [7; 16],
            mode: Mode::Encrypted,
            reply_mode: Mode::Encrypted,
        }
    }

    #[test]
    fn signatures_only_verify_for_the_right_device_and_request() {
        let [a, b, c] = [1, 2, 3].map(|n| Device::from_secret([n; 32]));
        let signature = a.channel(&b.public).unwrap().sign(&head());
        let at_b = b.channel(&a.public).unwrap();
        assert!(at_b.verify(&head(), &signature));
        assert!(!b.channel(&c.public).unwrap().verify(&head(), &signature));
        assert!(!c.channel(&a.public).unwrap().verify(&head(), &signature));
        // The author can't be made to accept its own request.
        assert!(!a.channel(&b.public).unwrap().verify(&head(), &signature));
        for changed in [
            Head {
                path: "/v1/clips",
                ..head()
            },
            Head {
                method: "PUT",
                ..head()
            },
            Head {
                time: 1001,
                ..head()
            },
            Head {
                nonce: [8; 16],
                ..head()
            },
            Head {
                mode: Mode::Signed,
                ..head()
            },
            Head {
                reply_mode: Mode::Signed,
                ..head()
            },
        ] {
            assert!(!at_b.verify(&changed, &signature));
        }
        assert!(!at_b.verify(&head(), "not hex"));
    }

    #[test]
    fn both_devices_derive_the_same_body_keys() {
        let [a, b] = [1, 2].map(|n| Device::from_secret([n; 32]));
        let (at_a, at_b) = (a.channel(&b.public).unwrap(), b.channel(&a.public).unwrap());
        let sent = at_a.sending_key(Purpose::Request, &[1; 16]);
        assert_eq!(sent, at_b.receiving_key(Purpose::Request, &[1; 16]));
        assert_ne!(sent, at_b.receiving_key(Purpose::Request, &[2; 16]));
        assert_ne!(sent, at_b.receiving_key(Purpose::Reply, &[1; 16]));
        assert_ne!(sent, at_b.sending_key(Purpose::Request, &[1; 16]));
    }

    #[test]
    fn the_device_key_is_kept_and_a_damaged_one_is_reported() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home::open(Some(temp.path().join("home"))).unwrap();
        let first = Device::load(&home).unwrap().public;
        assert_eq!(Device::load(&home).unwrap().public, first);
        fs::write(home.device_key(), "oops").unwrap();
        assert!(Device::load(&home).is_err());
    }

    #[test]
    fn programs_that_start_at_the_same_moment_use_the_same_key() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home::open(Some(temp.path().join("home"))).unwrap();
        let load = || Device::load(&home).unwrap().public;
        let keys: Vec<_> = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..8).map(|_| scope.spawn(load)).collect();
            let keys = threads.into_iter().map(|thread| thread.join().unwrap());
            keys.collect()
        });
        assert!(keys.iter().all(|key| *key == keys[0]));
        assert_eq!(fs::read_dir(home.dir()).unwrap().count(), 1);
    }

    #[test]
    fn a_weak_public_key_is_refused() {
        assert!(Device::from_secret([1; 32]).channel(&[0; 32]).is_err());
    }
}

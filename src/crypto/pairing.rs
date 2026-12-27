//! One-time pairing codes. SPAKE2 turns the short code into a strong key, so recorded traffic
//! can't be used to guess it. The only way to test a guess is to spend one of the few tries.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use spake2::{Ed25519Group, Identity, Password, Spake2};

use super::stream::{self, Mode};
use super::{Key, derive};
use crate::util;

pub const CODE_LIFETIME: Duration = Duration::from_secs(5 * 60);
const TRIES: u8 = 3;
/// Joins that started but did not finish. More than this can only be someone misbehaving.
const MAX_SESSIONS: usize = 16;

/// The key both devices get from the same code, one for each direction.
pub struct Keys {
    joiner: Key,
    host: Key,
}

impl Keys {
    fn new(shared: &[u8]) -> Self {
        Self {
            joiner: derive(shared, &[b"pair joiner"]),
            host: derive(shared, &[b"pair host"]),
        }
    }

    pub fn seal_as_joiner(&self, message: &[u8]) -> Vec<u8> {
        stream::seal(&self.joiner, Mode::Encrypted, message)
    }

    pub fn open_from_joiner(&self, sealed: &[u8]) -> Result<Vec<u8>> {
        stream::open(&self.joiner, Mode::Encrypted, sealed)
    }

    pub fn seal_as_host(&self, message: &[u8]) -> Vec<u8> {
        stream::seal(&self.host, Mode::Encrypted, message)
    }

    pub fn open_from_host(&self, sealed: &[u8]) -> Result<Vec<u8>> {
        stream::open(&self.host, Mode::Encrypted, sealed)
    }
}

fn identities() -> (Identity, Identity) {
    (
        Identity::new(b"ipclip joiner"),
        Identity::new(b"ipclip host"),
    )
}

/// The side that typed the code.
pub struct Join(Spake2<Ed25519Group>);

impl Join {
    /// Returns the message to send to the host.
    pub fn start(code: &str) -> (Self, Vec<u8>) {
        let (joiner, host) = identities();
        let (state, message) = Spake2::start_a(&Password::new(digits(code)), &joiner, &host);
        (Self(state), message)
    }

    pub fn finish(self, host_message: &[u8]) -> Result<Keys> {
        finish(self.0, host_message)
    }
}

fn finish(state: Spake2<Ed25519Group>, message: &[u8]) -> Result<Keys> {
    match state.finish(message) {
        Ok(shared) => Ok(Keys::new(&shared)),
        Err(_) => Err(anyhow!("the other device sent an invalid pairing message")),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    Expired,
    WrongCode { tries_left: u8 },
    UnknownSession,
    Invalid,
}

/// The side that shows the code. Dropped after one successful pairing, so a code works once.
pub struct Host {
    code: String,
    expires: Instant,
    tries_left: u8,
    sessions: HashMap<String, Keys>,
}

impl Host {
    pub fn new(lifetime: Duration) -> Self {
        Self {
            code: random_code(),
            expires: Instant::now() + lifetime,
            tries_left: TRIES,
            sessions: HashMap::new(),
        }
    }

    /// The code as shown to the user, like `4821-9307`.
    pub fn code(&self) -> String {
        format!("{}-{}", &self.code[..4], &self.code[4..])
    }

    pub fn usable(&self) -> bool {
        self.tries_left > 0 && Instant::now() < self.expires
    }

    /// Answers a joiner's first message with a session name and this side's message.
    pub fn start(&mut self, joiner_message: &[u8]) -> Result<(String, Vec<u8>), Refused> {
        if !self.usable() {
            return Err(Refused::Expired);
        }
        let (joiner, host) = identities();
        let (state, message) = Spake2::start_b(&Password::new(&self.code), &joiner, &host);
        let keys = finish(state, joiner_message).map_err(|_| Refused::Invalid)?;
        if self.sessions.len() >= MAX_SESSIONS {
            self.sessions.clear();
        }
        let session = hex::encode(util::random::<16>());
        self.sessions.insert(session.clone(), keys);
        Ok((session, message))
    }

    /// Reads the joiner's details, which only decrypt if it used the right code.
    pub fn finish(&mut self, session: &str, sealed: &[u8]) -> Result<(Keys, Vec<u8>), Refused> {
        if !self.usable() {
            return Err(Refused::Expired);
        }
        let keys = self
            .sessions
            .remove(session)
            .ok_or(Refused::UnknownSession)?;
        match keys.open_from_joiner(sealed) {
            Ok(message) => Ok((keys, message)),
            Err(_) => {
                self.tries_left -= 1;
                Err(Refused::WrongCode {
                    tries_left: self.tries_left,
                })
            }
        }
    }
}

fn digits(code: &str) -> String {
    code.chars().filter(char::is_ascii_digit).collect()
}

fn random_code() -> String {
    loop {
        let number = u32::from_be_bytes(util::random());
        // Skip the uneven top of the range, so every code is equally likely.
        if number < 4_200_000_000 {
            return format!("{:08}", number % 100_000_000);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn join(host: &mut Host, code: &str) -> Result<Vec<u8>, Refused> {
        let (join, message) = Join::start(code);
        let (session, reply) = host.start(&message)?;
        let keys = join.finish(&reply).unwrap();
        let (_, message) = host.finish(&session, &keys.seal_as_joiner(b"hi"))?;
        Ok(message)
    }

    fn wrong(host: &Host) -> String {
        let first = if host.code.starts_with('1') { '2' } else { '1' };
        format!("{first}{}", &host.code[1..])
    }

    #[test]
    fn the_right_code_connects_both_sides() {
        let mut host = Host::new(CODE_LIFETIME);
        let (join, message) = Join::start(&format!(" {} ", host.code()));
        let (session, reply) = host.start(&message).unwrap();
        let joined = join.finish(&reply).unwrap();
        let (hosted, message) = host
            .finish(&session, &joined.seal_as_joiner(b"hi"))
            .unwrap();
        assert_eq!(message, b"hi");
        assert_eq!(
            joined.open_from_host(&hosted.seal_as_host(b"yo")).unwrap(),
            b"yo"
        );
        assert!(
            joined
                .open_from_host(&joined.seal_as_joiner(b"hi"))
                .is_err()
        );
        // The same session can't be finished twice.
        let again = host.finish(&session, &joined.seal_as_joiner(b"hi"));
        assert_eq!(again.err(), Some(Refused::UnknownSession));
    }

    #[test]
    fn three_wrong_codes_cancel_pairing() {
        let mut host = Host::new(CODE_LIFETIME);
        let wrong = wrong(&host);
        for tries_left in [2, 1, 0] {
            assert_eq!(
                join(&mut host, &wrong),
                Err(Refused::WrongCode { tries_left })
            );
        }
        let code = host.code();
        assert_eq!(join(&mut host, &code), Err(Refused::Expired));
    }

    #[test]
    fn an_expired_code_fails() {
        let mut host = Host::new(Duration::ZERO);
        let code = host.code();
        assert_eq!(join(&mut host, &code), Err(Refused::Expired));
    }

    #[test]
    fn invalid_messages_and_unfinished_sessions_are_harmless() {
        let mut host = Host::new(CODE_LIFETIME);
        assert_eq!(host.start(b"junk").err(), Some(Refused::Invalid));
        for _ in 0..MAX_SESSIONS * 3 {
            host.start(&Join::start("1").1).unwrap();
            assert!(host.sessions.len() <= MAX_SESSIONS);
        }
        let code = host.code();
        assert!(join(&mut host, &code).is_ok());
    }
}

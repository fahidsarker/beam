//! Bodies travel as numbered chunks, each checked on arrival. Missing, reordered, changed or
//! cut-off data is detected whether or not the body is encrypted.
//!
//! A chunk is a 4-byte header (its length, with the top bit set on the last chunk), the data, and
//! a 16-byte AES-256-GCM tag.

use std::io::{self, Write};

use anyhow::{Result, bail, ensure};
use bytes::{Bytes, BytesMut};
use futures_util::stream::{self, Stream};
use ring::aead::{self, Aad, LessSafeKey, UnboundKey};
use tokio::sync::mpsc;

use super::Key;

pub const CHUNK: usize = 64 * 1024;
const TAG: usize = 16;
const HEADER: usize = 4;
const LAST: u32 = 1 << 31;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Encrypted,
    /// Readable on the network, but any change is still detected.
    Signed,
}

impl Mode {
    /// The protection a device with this AES setting wants for data sent to it.
    pub fn wanted_by(encryption: bool) -> Self {
        if encryption {
            Self::Encrypted
        } else {
            Self::Signed
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Encrypted => "encrypted",
            Self::Signed => "signed",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        [Self::Encrypted, Self::Signed]
            .into_iter()
            .find(|mode| mode.name() == name)
    }
}

struct Chunks {
    key: LessSafeKey,
    mode: Mode,
    index: u64,
}

impl Chunks {
    fn new(key: &Key, mode: Mode) -> Self {
        // Separate keys per mode, so a signed chunk can't pass as an encrypted one.
        let key = super::derive(key, &[mode.name().as_bytes()]);
        let key = UnboundKey::new(&aead::AES_256_GCM, &key).expect("the key is 32 bytes");
        Self {
            key: LessSafeKey::new(key),
            mode,
            index: 0,
        }
    }

    /// The chunk's position, and whether it is the last one, are part of what its tag covers.
    fn next_nonce(&mut self, last: bool) -> aead::Nonce {
        let mut nonce = [0; aead::NONCE_LEN];
        nonce[0] = last.into();
        nonce[4..].copy_from_slice(&self.index.to_be_bytes());
        self.index += 1;
        aead::Nonce::assume_unique_for_key(nonce)
    }
}

pub struct Sealer(Chunks);

impl Sealer {
    pub fn new(key: &Key, mode: Mode) -> Self {
        Self(Chunks::new(key, mode))
    }

    /// Protects up to [`CHUNK`] bytes. The final call must set `last`.
    pub fn seal(&mut self, data: &[u8], last: bool) -> Bytes {
        assert!(data.len() <= CHUNK);
        let header = data.len() as u32 | if last { LAST } else { 0 };
        let mut frame = Vec::with_capacity(HEADER + data.len() + TAG);
        frame.extend(header.to_be_bytes());
        frame.extend(data);
        let nonce = self.0.next_nonce(last);
        let body = &mut frame[HEADER..];
        let tag = match self.0.mode {
            Mode::Encrypted => self
                .0
                .key
                .seal_in_place_separate_tag(nonce, Aad::empty(), body),
            Mode::Signed => self
                .0
                .key
                .seal_in_place_separate_tag(nonce, Aad::from(body), &mut []),
        };
        frame.extend(
            tag.expect("a chunk is far below the AES-GCM limit")
                .as_ref(),
        );
        frame.into()
    }

    /// Protects a whole body, one chunk at a time.
    pub fn frames(mut self, data: Bytes) -> impl Iterator<Item = Bytes> + Send + 'static {
        let count = data.len().div_ceil(CHUNK).max(1);
        (0..count).map(move |n| {
            let end = data.len().min((n + 1) * CHUNK);
            self.seal(&data[n * CHUNK..end], n + 1 == count)
        })
    }
}

/// Protects a body while it is being written, without knowing its length in advance.
pub struct SealedWriter<F> {
    sealer: Sealer,
    /// Kept back, because the last chunk is sealed differently.
    chunk: Vec<u8>,
    send: F,
}

impl<F: FnMut(Bytes) -> io::Result<()>> SealedWriter<F> {
    /// Every finished chunk is passed to `send`.
    pub fn new(sealer: Sealer, send: F) -> Self {
        Self {
            sealer,
            chunk: Vec::with_capacity(CHUNK),
            send,
        }
    }

    /// Has to be called at the end. Without it, the body counts as cut off.
    pub fn finish(mut self) -> io::Result<()> {
        (self.send)(self.sealer.seal(&self.chunk, true))
    }
}

impl<F: FnMut(Bytes) -> io::Result<()>> Write for SealedWriter<F> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.chunk.len() == CHUNK && !data.is_empty() {
            (self.send)(self.sealer.seal(&self.chunk, false))?;
            self.chunk.clear();
        }
        let count = data.len().min(CHUNK - self.chunk.len());
        self.chunk.extend_from_slice(&data[..count]);
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// How many chunks of a file may wait to be sent. Limits the memory a transfer uses.
const WAITING: usize = 8;

/// Protects a body while blocking code writes it. If `write` fails, the body ends early, so the other
/// device drops what it got.
pub fn sealed_body(
    sealer: Sealer,
    write: impl FnOnce(&mut dyn Write) -> Result<()> + Send + 'static,
) -> impl Stream<Item = Result<Bytes>> + Send + 'static {
    let (frames, mut receiver) = mpsc::channel(WAITING);
    tokio::task::spawn_blocking(move || {
        let mut out = SealedWriter::new(sealer, |frame| {
            let result = frames.blocking_send(Ok(frame));
            result.map_err(|_| io::ErrorKind::BrokenPipe.into())
        });
        if let Err(error) = write(&mut out).and_then(|()| Ok(out.finish()?)) {
            let _ = frames.blocking_send(Err(error));
        }
    });
    stream::poll_fn(move |context| receiver.poll_recv(context))
}

/// Checks and reads a protected body as it arrives.
pub struct Opener {
    chunks: Chunks,
    pending: BytesMut,
    finished: bool,
}

impl Opener {
    pub fn new(key: &Key, mode: Mode) -> Self {
        Self {
            chunks: Chunks::new(key, mode),
            pending: BytesMut::new(),
            finished: false,
        }
    }

    /// Adds received bytes and appends every chunk they complete to `out`.
    pub fn push(&mut self, received: &[u8], out: &mut Vec<u8>) -> Result<()> {
        self.pending.extend_from_slice(received);
        while let Some(header) = self.pending.first_chunk::<HEADER>() {
            ensure!(!self.finished, "there is data after the end");
            let header = u32::from_be_bytes(*header);
            let (length, last) = ((header & !LAST) as usize, header & LAST != 0);
            ensure!(length <= CHUNK, "a chunk is too large");
            // Otherwise a sender could go on forever without reaching a size limit.
            ensure!(length > 0 || last, "a chunk is empty");
            if self.pending.len() < HEADER + length + TAG {
                break;
            }
            let mut frame = self.pending.split_to(HEADER + length + TAG);
            self.open(&mut frame[HEADER..], last, out)?;
            self.finished = last;
        }
        Ok(())
    }

    fn open(&mut self, sealed: &mut [u8], last: bool, out: &mut Vec<u8>) -> Result<()> {
        let nonce = self.chunks.next_nonce(last);
        let key = &self.chunks.key;
        let data = match self.chunks.mode {
            Mode::Encrypted => key
                .open_in_place(nonce, Aad::empty(), sealed)
                .map(|data| &*data),
            Mode::Signed => {
                let (data, tag) = sealed.split_at_mut(sealed.len() - TAG);
                key.open_in_place(nonce, Aad::from(&*data), tag)
                    .map(|_| &*data)
            }
        };
        match data {
            Ok(data) => out.extend_from_slice(data),
            Err(_) => bail!("the data was changed on the way or uses another key"),
        }
        Ok(())
    }

    /// Call when the body ends. Fails if any of it is missing.
    pub fn finish(&self) -> Result<()> {
        ensure!(
            self.finished && self.pending.is_empty(),
            "the data was cut off"
        );
        Ok(())
    }
}

/// Protects a short message.
pub fn seal(key: &Key, mode: Mode, data: &[u8]) -> Vec<u8> {
    Sealer::new(key, mode)
        .frames(Bytes::copy_from_slice(data))
        .collect::<Vec<_>>()
        .concat()
}

/// Reads a short message made by [`seal`].
pub fn open(key: &Key, mode: Mode, sealed: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut opener = Opener::new(key, mode);
    opener.push(sealed, &mut out)?;
    opener.finish()?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: Key = [9; 32];
    const MODES: [Mode; 2] = [Mode::Encrypted, Mode::Signed];

    /// Three chunks: two full ones and a short one.
    fn sample() -> Bytes {
        (0..CHUNK * 2 + 100).map(|n| n as u8).collect()
    }

    fn frames(mode: Mode) -> Vec<Bytes> {
        Sealer::new(&KEY, mode).frames(sample()).collect()
    }

    #[test]
    fn bodies_round_trip_in_any_split() {
        for mode in MODES {
            for size in [0, 1, CHUNK - 1, CHUNK, CHUNK + 1] {
                let data = vec![5; size];
                assert_eq!(open(&KEY, mode, &seal(&KEY, mode, &data)).unwrap(), data);
            }
            let sealed = frames(mode).concat();
            let mut out = Vec::new();
            let mut opener = Opener::new(&KEY, mode);
            for piece in sealed.chunks(1000) {
                opener.push(piece, &mut out).unwrap();
            }
            opener.finish().unwrap();
            assert_eq!(out, sample());
        }
    }

    #[test]
    fn a_body_can_be_written_piece_by_piece() {
        for mode in MODES {
            for size in [0, 1, CHUNK - 1, CHUNK, CHUNK + 1, 3 * CHUNK] {
                let data: Bytes = (0..size).map(|n| n as u8).collect();
                let mut frames = Vec::new();
                let mut writer = SealedWriter::new(Sealer::new(&KEY, mode), |frame| {
                    frames.push(frame);
                    Ok(())
                });
                for piece in data.chunks(1000) {
                    writer.write_all(piece).unwrap();
                }
                writer.finish().unwrap();
                let expected: Vec<_> = Sealer::new(&KEY, mode).frames(data).collect();
                assert_eq!(frames, expected);
            }
        }
    }

    #[test]
    fn only_encrypted_bodies_hide_their_content() {
        let text = b"a secret that is easy to spot";
        let visible = |mode| {
            seal(&KEY, mode, text)
                .windows(text.len())
                .any(|part| part == text)
        };
        assert!(!visible(Mode::Encrypted));
        assert!(visible(Mode::Signed));
    }

    #[test]
    fn tampered_reordered_truncated_and_repeated_data_is_rejected() {
        for mode in MODES {
            let good = frames(mode);
            for position in [0, 3, HEADER, HEADER + CHUNK / 2, HEADER + CHUNK] {
                let mut sealed = good.concat();
                sealed[position] ^= 1;
                assert!(open(&KEY, mode, &sealed).is_err(), "byte {position}");
            }
            let rejected = |parts: &[usize]| {
                let sealed: Vec<_> = parts.iter().map(|n| good[*n].clone()).collect();
                open(&KEY, mode, &sealed.concat()).is_err()
            };
            assert!(!rejected(&[0, 1, 2]));
            assert!(rejected(&[1, 0, 2]), "reordered");
            assert!(rejected(&[0, 2]), "missing chunk");
            assert!(rejected(&[0, 1]), "cut off between chunks");
            assert!(rejected(&[0, 1, 1, 2]), "repeated chunk");
            assert!(rejected(&[0, 1, 2, 2]), "data after the end");
            assert!(rejected(&[]), "empty");
            let mut sealer = Sealer::new(&KEY, mode);
            let empty = [sealer.seal(b"", false), sealer.seal(b"", true)];
            assert!(open(&KEY, mode, &empty.concat()).is_err(), "empty chunk");
            let sealed = good.concat();
            assert!(open(&KEY, mode, &sealed[..sealed.len() - 1]).is_err());
        }
    }

    #[test]
    fn a_wrong_key_or_mode_is_rejected() {
        for mode in MODES {
            let sealed = seal(&KEY, mode, b"hello");
            assert!(open(&[8; 32], mode, &sealed).is_err());
            for other in MODES.into_iter().filter(|other| *other != mode) {
                assert!(open(&KEY, other, &sealed).is_err());
            }
        }
    }
}

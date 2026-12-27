//! Passes content from async code to blocking code, a few pieces at a time.

use std::io::{self, ErrorKind, Read};

use bytes::{Buf, Bytes};
use tokio::sync::mpsc;

/// How many pieces may wait. Limits the memory a transfer uses.
const WAITING: usize = 8;

/// The most that is passed on at once.
const MAX_PIECE: usize = 1 << 20;

pub fn pipe() -> (PipeWriter, PipeReader) {
    let (sender, receiver) = mpsc::channel(WAITING);
    let reader = PipeReader {
        pieces: receiver,
        current: Bytes::new(),
        finished: false,
    };
    (PipeWriter(sender), reader)
}

/// Content that arrived already, to be read like content that is still arriving.
impl From<Vec<u8>> for PipeReader {
    fn from(data: Vec<u8>) -> Self {
        Self {
            // It only has to be passed on, and the end is known.
            pieces: mpsc::channel(1).1,
            current: data.into(),
            finished: true,
        }
    }
}

/// `None` marks the end, so that the reader can tell it from an interruption.
pub struct PipeWriter(mpsc::Sender<Option<Bytes>>);

/// The other end is not reading any more.
#[derive(Debug)]
pub struct Closed;

impl PipeWriter {
    /// Empty pieces are left out, so that nobody mistakes one for the end.
    pub async fn send(&self, piece: Bytes) -> Result<(), Closed> {
        if piece.is_empty() {
            return Ok(());
        }
        self.0.send(Some(piece)).await.map_err(|_| Closed)
    }

    pub fn is_closed(&self) -> bool {
        self.0.is_closed()
    }

    /// Returns once the other end is not reading any more.
    pub async fn closed(&self) {
        self.0.closed().await;
    }

    /// Without this, the reader fails instead of reaching the end.
    pub async fn finish(self) -> Result<(), Closed> {
        self.0.send(None).await.map_err(|_| Closed)
    }
}

pub struct PipeReader {
    pieces: mpsc::Receiver<Option<Bytes>>,
    current: Bytes,
    finished: bool,
}

/// The writer went away before the end.
#[derive(Debug)]
pub struct Interrupted;

impl PipeReader {
    /// The next piece, or `None` at the end. For reading from async code.
    pub async fn next(&mut self) -> Result<Option<Bytes>, Interrupted> {
        if !self.current.is_empty() {
            let size = self.current.len().min(MAX_PIECE);
            return Ok(Some(self.current.split_to(size)));
        }
        if self.finished {
            return Ok(None);
        }
        self.pieces.recv().await.ok_or(Interrupted)
    }

    /// Everything that is left.
    pub async fn read_all(mut self) -> Result<Vec<u8>, Interrupted> {
        let mut all = Vec::new();
        while let Some(piece) = self.next().await? {
            all.extend(piece);
        }
        Ok(all)
    }
}

/// Must not be used in async code, because it blocks.
impl Read for PipeReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        while self.current.is_empty() && !self.finished {
            match self.pieces.blocking_recv() {
                Some(Some(piece)) => self.current = piece,
                Some(None) => self.finished = true,
                None => return Err(io::Error::new(ErrorKind::UnexpectedEof, "interrupted")),
            }
        }
        let count = buffer.len().min(self.current.len());
        self.current.copy_to_slice(&mut buffer[..count]);
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn complete_content_can_be_read_in_both_ways() {
        let data: Vec<u8> = (0..MAX_PIECE + 5).map(|n| n as u8).collect();
        let mut read = Vec::new();
        PipeReader::from(data.clone())
            .read_to_end(&mut read)
            .unwrap();
        assert_eq!(read, data);
        let all = PipeReader::from(data.clone()).read_all().await;
        assert_eq!(all.unwrap(), data);
    }

    #[tokio::test]
    async fn only_a_finished_stream_has_an_end() {
        for finish in [true, false] {
            let (writer, mut reader) = pipe();
            let reading = tokio::task::spawn_blocking(move || {
                let mut all = Vec::new();
                reader.read_to_end(&mut all).map(|_| all)
            });
            for piece in ["one ", "", "two"] {
                writer.send(piece.into()).await.unwrap();
            }
            if finish {
                writer.finish().await.unwrap();
                assert_eq!(reading.await.unwrap().unwrap(), b"one two");
            } else {
                drop(writer);
                assert!(reading.await.unwrap().is_err());
            }
        }
    }
}

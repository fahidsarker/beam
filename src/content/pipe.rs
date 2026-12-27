//! Passes content from async code to blocking code, a few pieces at a time.

use std::io::{self, ErrorKind, Read};

use bytes::{Buf, Bytes};
use tokio::sync::mpsc;

/// How many pieces may wait. Limits the memory a transfer uses.
const WAITING: usize = 8;

pub fn pipe() -> (PipeWriter, PipeReader) {
    let (sender, receiver) = mpsc::channel(WAITING);
    let reader = PipeReader {
        pieces: receiver,
        current: Bytes::new(),
        finished: false,
    };
    (PipeWriter(sender), reader)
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
        self.pieces.recv().await.ok_or(Interrupted)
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

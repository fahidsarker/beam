//! Watching and writing the clipboard. The OS-specific part is behind [`Clipboard`].

#[cfg(test)]
pub mod fake;
#[cfg(target_os = "macos")]
pub mod macos;

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use anyhow::{Result, bail, ensure};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::protocol::{Format, Part};
use crate::util::now_ms;

/// What was copied, in every form ipclip can carry. For now that is plain text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Content {
    pub text: String,
}

impl Content {
    pub fn kind(&self) -> &'static str {
        "text"
    }

    pub fn parts(&self) -> Vec<Part> {
        vec![Part {
            format: Format::Text,
            size: self.text.len() as u64,
        }]
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.text.into_bytes()
    }

    /// Reads content sent by a peer, ignoring parts this version doesn't know.
    pub fn from_parts(parts: &[Part], mut data: &[u8]) -> Result<Self> {
        let mut text = None;
        for part in parts {
            let Some((this, rest)) = data.split_at_checked(part.size as usize) else {
                bail!("the content is shorter than announced");
            };
            data = rest;
            if part.format == Format::Text {
                text = Some(std::str::from_utf8(this)?.to_owned());
            }
        }
        ensure!(data.is_empty(), "the content is longer than announced");
        match text {
            Some(text) if !text.is_empty() => Ok(Self { text }),
            _ => bail!("there is no text in it"),
        }
    }
}

/// What a look at the clipboard found.
pub enum Found {
    Content {
        content: Content,
        /// Set on content ipclip wrote itself.
        tag: Option<String>,
    },
    /// Something ipclip leaves alone, and why.
    Skipped(&'static str),
}

/// The operating system's clipboard.
pub trait Clipboard: Send + Sync + 'static {
    /// A number that changes whenever the clipboard does.
    fn change_count(&self) -> i64;
    fn read(&self) -> Result<Found>;
    /// Replaces the clipboard, marking the content with `tag`.
    fn write(&self, content: &Content, tag: &str) -> Result<()>;
}

/// Something the user copied on this device.
#[derive(Debug)]
pub struct Copied {
    pub content: Content,
    pub at: i64,
}

/// Tells the user's own copies apart from what ipclip put on the clipboard.
pub struct Board {
    clipboard: Box<dyn Clipboard>,
    state: Mutex<State>,
    copies: UnboundedSender<Copied>,
}

struct State {
    /// The change count that was last dealt with.
    seen: i64,
    /// The last item written here, until the user copies something else.
    ours: Option<(String, Content)>,
}

impl Board {
    /// Copies made from now on arrive on the returned channel.
    pub fn new(clipboard: Box<dyn Clipboard>) -> (Self, UnboundedReceiver<Copied>) {
        let (copies, receiver) = unbounded_channel();
        let state = Mutex::new(State {
            seen: clipboard.change_count(),
            ours: None,
        });
        let board = Self {
            clipboard,
            state,
            copies,
        };
        (board, receiver)
    }

    /// Checks for new copies until the receiving end of the channel is gone. Uses its own thread,
    /// because reading the clipboard can block, for example on a permission prompt.
    pub fn watch(self: Arc<Self>, every: Duration) {
        thread::spawn(move || {
            while !self.copies.is_closed() {
                self.check(&mut self.lock());
                thread::sleep(every);
            }
        });
    }

    /// Puts a received item on the clipboard. May block.
    pub fn write(&self, id: &str, content: Content) -> Result<()> {
        let mut state = self.lock();
        // The user may have copied something since the last check. Don't lose it.
        self.check(&mut state);
        self.clipboard.write(&content, id)?;
        state.seen = self.clipboard.change_count();
        state.ours = Some((id.to_owned(), content));
        Ok(())
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn check(&self, state: &mut State) {
        let count = self.clipboard.change_count();
        if count == state.seen {
            return;
        }
        let found = self.clipboard.read();
        if self.clipboard.change_count() != count {
            // It changed while reading, so what was read may not match its privacy markers.
            // The next check reads it again.
            return;
        }
        state.seen = count;
        match found {
            Ok(Found::Content { content, tag }) => {
                // Some apps rewrite the clipboard after every change, with or without our tag.
                let ours = state
                    .ours
                    .as_ref()
                    .is_some_and(|(id, ours)| tag.as_ref() == Some(id) || content == *ours);
                if !ours {
                    state.ours = None;
                    let at = now_ms();
                    let _ = self.copies.send(Copied { content, at });
                }
            }
            Ok(Found::Skipped(reason)) => {
                state.ours = None;
                tracing::debug!("copied item left alone: {reason}");
            }
            Err(error) => tracing::warn!("can't read the clipboard: {error:#}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::FakeClipboard;
    use super::*;

    fn text(text: &str) -> Content {
        Content { text: text.into() }
    }

    fn setup() -> (FakeClipboard, Board, UnboundedReceiver<Copied>) {
        let fake = FakeClipboard::default();
        fake.copy("before start");
        let (board, copies) = Board::new(Box::new(fake.clone()));
        (fake, board, copies)
    }

    fn check(board: &Board) {
        board.check(&mut board.lock());
    }

    fn next(copies: &mut UnboundedReceiver<Copied>) -> Option<String> {
        copies.try_recv().ok().map(|copied| copied.content.text)
    }

    #[test]
    fn only_new_copies_are_reported() {
        let (fake, board, mut copies) = setup();
        check(&board);
        assert_eq!(next(&mut copies), None);
        for _ in 0..2 {
            fake.copy("again");
            check(&board);
            check(&board);
            assert_eq!(next(&mut copies).as_deref(), Some("again"));
            assert_eq!(next(&mut copies), None);
        }
    }

    #[test]
    fn received_items_are_not_reported_back() {
        let (fake, board, mut copies) = setup();
        board.write("id", text("from peer")).unwrap();
        check(&board);
        // A clipboard app rewrites it without the tag, then with the tag but other content.
        fake.copy("from peer");
        check(&board);
        fake.write(&text("FROM PEER"), "id").unwrap();
        check(&board);
        assert_eq!(next(&mut copies), None);
        // Once the user copies something else, copying the same text again counts.
        for copy in ["mine", "from peer"] {
            fake.copy(copy);
            check(&board);
            assert_eq!(next(&mut copies).as_deref(), Some(copy));
        }
    }

    #[test]
    fn a_copy_made_just_before_an_item_arrives_is_not_lost() {
        let (fake, board, mut copies) = setup();
        fake.copy("mine");
        board.write("id", text("theirs")).unwrap();
        check(&board);
        assert_eq!(next(&mut copies).as_deref(), Some("mine"));
        assert_eq!(next(&mut copies), None);
        assert_eq!(fake.text(), "theirs");
    }

    #[test]
    fn concealed_items_are_never_reported() {
        let (fake, board, mut copies) = setup();
        fake.copy_concealed("hunter2");
        check(&board);
        // Concealed content that arrives while the old content is being read.
        fake.copy("harmless");
        fake.change_during_next_read();
        check(&board);
        assert_eq!(next(&mut copies), None);
    }

    #[test]
    fn content_must_match_what_was_announced() {
        let part = |format, size| Part { format, size };
        let parts = [part(Format::Text, 2), part(Format::Unknown, 3)];
        assert_eq!(Content::from_parts(&parts, b"hixyz").unwrap(), text("hi"));
        assert!(Content::from_parts(&parts, b"hixy").is_err());
        assert!(Content::from_parts(&parts, b"hixyz!").is_err());
        assert!(Content::from_parts(&parts[1..], b"xyz").is_err());
        assert!(Content::from_parts(&parts[..1], b"\xff\xff").is_err());
        assert!(Content::from_parts(&[part(Format::Text, 0)], b"").is_err());
        assert!(Content::from_parts(&[part(Format::Text, u64::MAX)], b"x").is_err());
    }
}

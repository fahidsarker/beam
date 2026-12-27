//! Watching and writing the clipboard. The OS-specific part is behind [`Clipboard`].

#[cfg(test)]
pub mod fake;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
pub mod replay;

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use ring::digest::{self, Digest};
use tokio::sync::Notify;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::time::Instant;

use crate::protocol::{Format, Part};
use crate::util::now_ms;

#[cfg(target_os = "linux")]
pub use linux::{LinuxClipboard as SystemClipboard, has_desktop};
#[cfg(target_os = "macos")]
pub use macos::MacClipboard as SystemClipboard;

/// What was copied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Content {
    Data(Formats),
    /// Files and folders, by their location.
    Files(Vec<PathBuf>),
}

/// The same thing in every format beam can carry, like formatted and plain text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Formats(Vec<(Format, Vec<u8>)>);

impl Content {
    pub fn text(text: &str) -> Self {
        Self::Data(Formats(vec![(Format::Text, text.into())]))
    }

    /// Recognizes the content, also when an app put only its plain text back on the clipboard.
    fn fingerprint(&self) -> Digest {
        let mut hash = digest::Context::new(&digest::SHA256);
        match self {
            Self::Data(formats) => match formats.get(Format::Text) {
                Some(text) => hash.update(text),
                None => formats.0.iter().for_each(|(_, data)| hash.update(data)),
            },
            Self::Files(paths) => {
                for path in paths {
                    hash.update(path.as_os_str().as_encoded_bytes());
                    hash.update(b"\0");
                }
            }
        }
        hash.finish()
    }
}

impl Formats {
    /// Leaves out empty formats. Returns `None` if nothing is left to use.
    pub fn new(mut formats: Vec<(Format, Vec<u8>)>) -> Option<Self> {
        formats.retain(|(_, data)| !data.is_empty());
        let formats = Self(formats);
        let is_usable = formats.get(Format::Text).is_some() || formats.get(Format::Png).is_some();
        is_usable.then_some(formats)
    }

    pub fn get(&self, format: Format) -> Option<&[u8]> {
        let mut formats = self.0.iter();
        let (_, data) = formats.find(|(this, _)| *this == format)?;
        Some(data)
    }

    pub fn iter(&self) -> impl Iterator<Item = (Format, &[u8])> {
        self.0.iter().map(|(format, data)| (*format, &data[..]))
    }

    pub fn parts(&self) -> Vec<Part> {
        self.iter()
            .map(|(format, data)| Part::data(format, data.len() as u64))
            .collect()
    }

    pub fn into_bytes(self) -> Vec<u8> {
        let mut data = self.0.into_iter().map(|(_, data)| data);
        let mut all = data.next().unwrap_or_default();
        data.for_each(|data| all.extend(data));
        all
    }

    /// Reads content sent by a peer, ignoring parts this version doesn't know.
    pub fn from_parts(parts: &[Part], mut data: &[u8]) -> Result<Self> {
        let mut formats = Vec::new();
        for part in parts {
            let Some((this, rest)) = data.split_at_checked(part.size as usize) else {
                bail!("the content is shorter than announced");
            };
            data = rest;
            match part.format {
                Format::Files | Format::Unknown => continue,
                Format::Text => drop(std::str::from_utf8(this)?),
                Format::Html | Format::Rtf | Format::Png => {}
            }
            formats.push((part.format, this.to_vec()));
        }
        ensure!(data.is_empty(), "the content is longer than announced");
        Self::new(formats).context("there is no text or image in it")
    }
}

/// What a look at the clipboard found.
pub enum Found {
    Content {
        content: Content,
        /// Set on content beam wrote itself.
        tag: Option<String>,
    },
    /// Nothing that was copied here: the clipboard is empty, or Universal Clipboard brought the
    /// content from another device. If that one runs beam, it sends the item itself.
    Nothing,
    /// Something beam leaves alone, and why.
    Skipped(&'static str),
}

/// The operating system's clipboard.
pub trait Clipboard: Send + Sync + 'static {
    /// Why there is no clipboard right now, if so. Without a desktop there is none.
    fn unavailable(&self) -> Option<&'static str> {
        None
    }
    /// Why the system keeps beam from reading the clipboard, if it does.
    fn problem(&self) -> Option<&'static str>;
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

/// Something the user copied that is still on the clipboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UserCopy {
    pub at: i64,
    /// The same moment, on a clock that nobody can change.
    pub since: Instant,
}

/// Tells the user's own copies apart from what beam put on the clipboard.
pub struct Board {
    clipboard: Box<dyn Clipboard>,
    state: Mutex<State>,
    copies: UnboundedSender<Copied>,
    /// Signalled when the clipboard changed or there is a new item for it.
    pub news: Notify,
}

struct State {
    /// Whether to look for copies. While it is off, the clipboard is never read.
    on: bool,
    /// The change count that was last dealt with.
    seen: i64,
    /// The last item written here, until the user copies something else.
    ours: Option<Ours>,
    /// What the user copied last, unless something of ours replaced it.
    user_copy: Option<UserCopy>,
}

struct Ours {
    id: String,
    content: Digest,
}

impl Board {
    /// While it is turned on, copies arrive on the returned channel.
    pub fn new(clipboard: Box<dyn Clipboard>) -> (Self, UnboundedReceiver<Copied>) {
        let (copies, receiver) = unbounded_channel();
        let state = Mutex::new(State {
            on: false,
            seen: 0,
            ours: None,
            user_copy: None,
        });
        let board = Self {
            clipboard,
            state,
            copies,
            news: Notify::new(),
        };
        (board, receiver)
    }

    /// Starts or stops looking for copies. What is on the clipboard already doesn't count.
    pub fn turn(&self, on: bool) {
        let mut state = self.lock();
        if on && !state.on {
            state.seen = self.clipboard.change_count();
        }
        if !on {
            state.user_copy = None;
        }
        state.on = on;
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

    /// Puts an item on the clipboard, replacing `expected`. Returns false if the user copied
    /// something else in the meantime. May block.
    pub fn write(&self, id: &str, content: &Content, expected: Option<UserCopy>) -> Result<bool> {
        let mut state = self.lock();
        self.check(&mut state);
        // The second part is a change that `check` could not read yet.
        let changed = || state.seen != self.clipboard.change_count();
        if state.user_copy != expected || state.on && changed() {
            return Ok(false);
        }
        self.put(&mut state, id, content)?;
        Ok(true)
    }

    /// Puts something on the clipboard that the user chose there, whatever is on it. May block.
    pub fn replace(&self, id: &str, content: &Content, at: i64) -> Result<()> {
        let mut state = self.lock();
        // What was copied just before is still synced.
        self.check(&mut state);
        self.put(&mut state, id, content)?;
        let since = Instant::now();
        state.user_copy = state.on.then_some(UserCopy { at, since });
        self.news.notify_one();
        Ok(())
    }

    fn put(&self, state: &mut State, id: &str, content: &Content) -> Result<()> {
        self.clipboard.write(content, id)?;
        state.seen = self.clipboard.change_count();
        state.ours = Some(Ours {
            id: id.to_owned(),
            content: content.fingerprint(),
        });
        state.user_copy = None;
        Ok(())
    }

    /// Why there is no clipboard right now, if so. May block.
    pub fn unavailable(&self) -> Option<&'static str> {
        self.clipboard.unavailable()
    }

    /// Why the clipboard can't be read, if that is so.
    pub fn problem(&self) -> Option<&'static str> {
        self.clipboard.problem()
    }

    /// What the user copied, if it is still on the clipboard. May block.
    pub fn user_copy(&self) -> Option<UserCopy> {
        self.lock().user_copy
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn check(&self, state: &mut State) {
        if !state.on {
            return;
        }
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
        let at = now_ms();
        let since = Instant::now();
        match found {
            Ok(Found::Content { content, tag }) => {
                // Some apps rewrite the clipboard after every change, with or without our tag.
                let is_ours = state.ours.as_ref().is_some_and(|ours| {
                    tag.as_ref() == Some(&ours.id)
                        || content.fingerprint().as_ref() == ours.content.as_ref()
                });
                if is_ours {
                    return;
                }
                let _ = self.copies.send(Copied { content, at });
            }
            Ok(Found::Nothing) => {
                state.ours = None;
                state.user_copy = None;
                self.news.notify_one();
                return;
            }
            Ok(Found::Skipped(reason)) => tracing::debug!("copied item left alone: {reason}"),
            Err(error) => tracing::warn!("can't read the clipboard: {error:#}"),
        }
        state.ours = None;
        state.user_copy = Some(UserCopy { at, since });
        self.news.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::fake::{FakeClipboard, describe};
    use super::*;

    fn text(text: &str) -> Content {
        Content::text(text)
    }

    fn setup() -> (FakeClipboard, Board, UnboundedReceiver<Copied>) {
        let fake = FakeClipboard::default();
        fake.copy("before start");
        let (board, copies) = Board::new(Box::new(fake.clone()));
        board.turn(true);
        (fake, board, copies)
    }

    fn check(board: &Board) {
        board.check(&mut board.lock());
    }

    fn write(board: &Board, id: &str, content: &str) {
        let expected = board.user_copy();
        assert!(board.write(id, &text(content), expected).unwrap());
    }

    fn next(copies: &mut UnboundedReceiver<Copied>) -> Option<String> {
        copies
            .try_recv()
            .ok()
            .map(|copied| describe(&copied.content))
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
    fn the_clipboard_is_only_read_while_it_is_turned_on() {
        let fake = FakeClipboard::default();
        let (board, mut copies) = Board::new(Box::new(fake.clone()));
        fake.copy("before");
        check(&board);
        // Items sent by hand still arrive.
        write(&board, "id", "by hand");
        assert_eq!(fake.text(), "by hand");
        fake.copy("not read either");
        board.turn(true);
        check(&board);
        assert_eq!((fake.reads(), next(&mut copies)), (0, None));

        fake.copy("read");
        check(&board);
        assert_eq!(next(&mut copies).as_deref(), Some("read"));
        board.turn(false);
        fake.copy("while off");
        check(&board);
        board.turn(true);
        check(&board);
        assert_eq!((fake.reads(), next(&mut copies)), (1, None));
        assert_eq!(board.user_copy(), None);
    }

    #[test]
    fn something_chosen_from_the_history_counts_as_the_users_copy() {
        let (fake, board, mut copies) = setup();
        fake.copy("mine");
        board.replace("id", &text("chosen"), 7).unwrap();
        assert_eq!(next(&mut copies).as_deref(), Some("mine"));
        check(&board);
        assert_eq!(next(&mut copies), None);
        assert_eq!(fake.text(), "chosen");
        assert_eq!(board.user_copy().unwrap().at, 7);
    }

    #[test]
    fn received_items_are_not_reported_back() {
        let (fake, board, mut copies) = setup();
        write(&board, "id", "from peer");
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
        assert!(!board.write("id", &text("theirs"), None).unwrap());
        assert_eq!(fake.text(), "mine");
        assert_eq!(next(&mut copies).as_deref(), Some("mine"));
        write(&board, "id", "theirs");
        check(&board);
        assert_eq!(next(&mut copies), None);
        assert_eq!(fake.text(), "theirs");
        // Even if the new content can't be read yet.
        fake.copy("mine");
        fake.change_during_next_read();
        assert!(!board.write("id", &text("theirs"), None).unwrap());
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
    fn the_board_knows_whether_the_users_copy_is_still_there() {
        let (fake, board, _copies) = setup();
        assert_eq!(board.user_copy(), None);
        for copy in [FakeClipboard::copy, FakeClipboard::copy_concealed] {
            copy(&fake, "mine");
            check(&board);
            assert!(board.user_copy().is_some());
            write(&board, "id", "theirs");
            assert_eq!(board.user_copy(), None);
        }
        // A password manager empties the clipboard after a while.
        fake.copy_concealed("hunter2");
        check(&board);
        fake.clear();
        check(&board);
        assert_eq!(board.user_copy(), None);
        // What was written before is gone too, so copying the same text counts.
        write(&board, "id", "theirs");
        fake.clear();
        check(&board);
        fake.copy("theirs");
        check(&board);
        assert!(board.user_copy().is_some());
    }

    #[test]
    fn formatted_text_is_recognized_by_its_plain_text() {
        let (fake, board, mut copies) = setup();
        let formatted = Formats::new(vec![
            (Format::Text, "hi".into()),
            (Format::Html, "<b>hi</b>".into()),
        ]);
        let formatted = Content::Data(formatted.unwrap());
        assert!(board.write("id", &formatted, None).unwrap());
        // A clipboard app strips the formatting.
        fake.copy("hi");
        check(&board);
        assert_eq!(next(&mut copies), None);
        let files = |names: &[&str]| Content::Files(names.iter().map(PathBuf::from).collect());
        assert!(board.write("id", &files(&["/a", "/b"]), None).unwrap());
        fake.copy_content(files(&["/a", "/b"]));
        check(&board);
        assert_eq!(next(&mut copies), None);
        fake.copy_content(files(&["/a/b"]));
        check(&board);
        assert_eq!(next(&mut copies).as_deref(), Some("/a/b"));
    }

    #[test]
    fn content_must_match_what_was_announced() {
        let part = Part::data;
        let read = |parts: &[Part], data: &[u8]| Formats::from_parts(parts, data);
        let parts = [part(Format::Text, 2), part(Format::Unknown, 3)];
        assert_eq!(Content::Data(read(&parts, b"hixyz").unwrap()), text("hi"));
        assert!(read(&parts, b"hixy").is_err());
        assert!(read(&parts, b"hixyz!").is_err());
        assert!(read(&parts[1..], b"xyz").is_err());
        assert!(read(&parts[..1], b"\xff\xff").is_err());
        assert!(read(&[part(Format::Text, 0)], b"").is_err());
        assert!(read(&[part(Format::Text, u64::MAX)], b"x").is_err());
        assert!(read(&[part(Format::Html, 1)], b"x").is_err());
    }

    #[test]
    fn every_format_survives_the_way() {
        let formats = Formats::new(vec![
            (Format::Text, "hi".into()),
            (Format::Html, "<b>hi</b>".into()),
            (Format::Rtf, Vec::new()),
            (Format::Png, vec![0xff, 0]),
        ])
        .unwrap();
        let parts = formats.parts();
        assert_eq!(parts.len(), 3);
        let sent = formats.clone().into_bytes();
        assert_eq!(Formats::from_parts(&parts, &sent).unwrap(), formats);
    }
}

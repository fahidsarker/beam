//! The messages two paired devices exchange. All of them travel inside a protected body, except
//! the pairing messages, which are protected by the pairing code instead.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::health::LOW_SPACE;
use crate::util::random;

pub const PAIR: &str = "/v1/pair";
pub const HELLO: &str = "/v1/hello";
pub const CLIPS: &str = "/v1/clips";
/// Everything about mounts. Paths can be read on the network, so names are only in the body.
pub const FILES: &str = "/v1/files";

pub const DEVICE_HEADER: &str = "x-beam-device";
pub const TIME_HEADER: &str = "x-beam-time";
pub const NONCE_HEADER: &str = "x-beam-nonce";
pub const MODE_HEADER: &str = "x-beam-mode";
pub const REPLY_MODE_HEADER: &str = "x-beam-reply-mode";
pub const SIGNATURE_HEADER: &str = "x-beam-signature";

/// Requests further from this device's clock than this are rejected.
pub const MAX_CLOCK_DIFFERENCE_MS: i64 = 10 * 60 * 1000;

/// The most content that is sent in one request, so that proxies with a limit for uploads and
/// tunnels with a time limit let it through.
pub const PIECE: u64 = 32 << 20;

/// Where a piece of an item's content goes. The path is signed, so nobody can change a piece's
/// number, or whether it is the last one.
pub fn piece_path(id: &str, number: u64, last: bool) -> String {
    format!("{CLIPS}/{id}/{number}/{}", if last { LAST } else { "more" })
}

/// Marks the last piece.
pub const LAST: &str = "last";

/// The answer to a request that no paired device signed.
pub const NOT_PAIRED: &str = "it isn't paired with this device, or one of them has a new key. Run \
                              `beam pair` to pair them again";

/// Wraps every reply, so the asking device always learns the other's AES setting and clock. If there
/// is content too, it follows after a line break.
#[derive(Serialize, Deserialize)]
pub struct Reply<T> {
    pub encryption: bool,
    pub time: i64,
    pub result: Result<T, Refusal>,
}

/// Why a correctly signed request was not handled.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Refusal {
    ClocksDiffer,
    Replayed,
    EncryptionRequired,
    /// The content was sent without being offered and accepted first.
    NotOffered,
    /// The content did not arrive completely. Sending it again may work.
    Interrupted,
    /// Something sent by hand could not be received. Says what the device did, like "stopped
    /// receiving".
    Declined(String),
    /// An upload into a mount could not go on.
    Files(FileProblem),
    Invalid(String),
    Failed,
}

impl Refusal {
    /// What to write in the log. The full reasons can contain file names, which don't belong there.
    pub fn for_log(&self) -> &'static str {
        match self {
            Self::ClocksDiffer => "the clocks differ too much",
            Self::Replayed => "it was received before",
            Self::EncryptionRequired => "it was not encrypted",
            Self::NotOffered => "it was not offered",
            Self::Interrupted => "the connection was interrupted",
            Self::Declined(_) => "it could not be received",
            Self::Files(problem) => problem.for_log(),
            Self::Invalid(_) => "it was not valid",
            Self::Failed => "something went wrong on the receiving device",
        }
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::ClocksDiffer => f.write_str("the clocks of the two devices differ too much"),
            Self::Replayed => f.write_str("it already received this request"),
            Self::EncryptionRequired => f.write_str("it only accepts encrypted data"),
            Self::NotOffered => f.write_str("it did not expect this item"),
            Self::Interrupted => f.write_str("the connection was interrupted"),
            Self::Declined(reason) => write!(f, "it {reason}"),
            Self::Files(problem) => problem.fmt(f),
            Self::Invalid(reason) => write!(f, "the request was not valid: {reason}"),
            Self::Failed => f.write_str("something went wrong there, see `beam logs` on it"),
        }
    }
}

/// "I'm online", with what the other device needs to know to send here.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Hello {
    pub addresses: Vec<String>,
    pub max_item_size: u64,
    /// Whether this device wants data sent to it encrypted.
    pub encryption: bool,
    /// Whether clipboard sync is on.
    pub clipboard: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    Text,
    Html,
    Rtf,
    Png,
    /// Files and folders, as a tar stream. Never combined with other parts.
    Files,
    /// Sent by a newer version. Ignored, as long as there is another part to use.
    #[serde(other)]
    Unknown,
}

/// One representation of an item. The content is all parts, one after another.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Part {
    pub format: Format,
    /// The number of bytes. For files, their total size without the archive around them.
    pub size: u64,
    /// What to call the files in the history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// How many files, folders and links the archive holds.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub entries: u64,
}

/// More than the archive needs for the details of one file, with the longest possible names.
const MAX_ENTRY_DETAILS: u64 = 8 * 1024;
const MAX_NAME: usize = 100;

impl Part {
    pub fn data(format: Format, size: u64) -> Self {
        Self {
            format,
            size,
            name: None,
            entries: 0,
        }
    }

    /// The most bytes it can take on the way.
    fn max_length(&self) -> u64 {
        match self.format {
            // One entry more, for the end of the archive.
            Format::Files => (self.entries.saturating_add(1))
                .saturating_mul(MAX_ENTRY_DETAILS)
                .saturating_add(self.size),
            _ => self.size,
        }
    }
}

fn is_zero(number: &u64) -> bool {
    *number == 0
}

/// Offered before the content, so nothing large is uploaded only to be declined.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Offer {
    pub id: String,
    pub copied_at: i64,
    pub parts: Vec<Part>,
    /// Sent by hand with `beam send`, not copied.
    pub manual: bool,
}

impl Offer {
    /// A new item with its own ID.
    pub fn new(copied_at: i64, parts: Vec<Part>, manual: bool) -> Self {
        Self {
            id: hex::encode(random::<16>()),
            copied_at,
            parts,
            manual,
        }
    }

    pub fn size(&self) -> u64 {
        total(&self.parts, |part| part.size)
    }

    /// The most bytes its content can take on the way.
    pub fn max_length(&self) -> u64 {
        total(&self.parts, Part::max_length)
    }

    /// Whether this version can do something with it.
    pub fn is_usable(&self) -> bool {
        match files(&self.parts) {
            Some(files) => files.entries > 0,
            None => {
                let formats = || self.parts.iter().map(|part| part.format);
                let usable = |part: &Part| {
                    matches!(part.format, Format::Text | Format::Png) && part.size > 0
                };
                !formats().any(|format| format == Format::Files) && self.parts.iter().any(usable)
            }
        }
    }

    /// Removes what could upset a terminal from the names.
    pub fn clean_names(&mut self) {
        for name in self.parts.iter_mut().filter_map(|part| part.name.as_mut()) {
            let clean = name.chars().filter(|c| !c.is_control());
            *name = clean.take(MAX_NAME).collect();
        }
    }
}

fn total(parts: &[Part], size: impl Fn(&Part) -> u64) -> u64 {
    parts
        .iter()
        .fold(0, |total, part| total.saturating_add(size(part)))
}

/// The files, if that is what these parts are.
pub fn files(parts: &[Part]) -> Option<&Part> {
    match parts {
        [part] if part.format == Format::Files => Some(part),
        _ => None,
    }
}

/// The word for an item in the history.
pub fn kind(parts: &[Part]) -> &'static str {
    let has = |format| parts.iter().any(|part| part.format == format);
    if has(Format::Files) {
        "files"
    } else if has(Format::Text) {
        "text"
    } else {
        "image"
    }
}

/// The name of an item in the history, if it has one.
pub fn name(parts: &[Part]) -> Option<&str> {
    files(parts)?.name.as_deref()
}

/// Why something sent by hand is declined if nobody asked for it.
pub const NOT_RECEIVING: &str = "not receiving";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Answer {
    Accept,
    AlreadyHave,
    Deny {
        reason: String,
    },
    TooLarge {
        limit: u64,
    },
    Unsupported,
    /// Something copied, for a device whose clipboard sync is off.
    ClipboardOff,
}

/// What a peer can do with the mounts of this device. A path is like `images/2026/a.jpg`: the name of
/// a mount, and a path in it.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileRequest {
    /// Lists a folder, or the mounts if the path is empty. The reply is a [`Listing`], and its content
    /// one [`Entry`] per line.
    List {
        path: String,
    },
    /// Prepares the download of a file or folder. The reply is [`Opened`].
    Open {
        path: String,
    },
    /// Up to [`PIECE`] bytes of an opened download from this position on, as the content of the reply.
    Read {
        id: String,
        position: u64,
    },
    /// Asks whether something can be uploaded. The reply is [`UploadAccepted`], and the content follows
    /// in pieces, like that of an [`Offer`].
    Upload(UploadOffer),
    /// Counts what is in a file or folder. The reply is [`Counted`].
    Count {
        path: String,
    },
    /// Reads the start of a file. The reply says whether it is text. If so, that is its content.
    Start {
        path: String,
    },
    /// Moves or renames something within its mount, but never onto something else.
    Move {
        from: String,
        to: String,
    },
    CreateFolder {
        path: String,
    },
    /// Deletes a file, a folder with everything in it, or a link, but not what the link leads to.
    Delete {
        path: String,
    },
}

/// The most files and folders that can be uploaded side by side. There can be any number in a folder.
pub const MAX_UPLOADS: usize = 1000;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UploadOffer {
    pub id: String,
    /// Where to save it. This folder is created if it is missing.
    pub folder: String,
    pub part: Part,
    /// What the archive has at its top level, in the same order.
    pub items: Vec<UploadItem>,
    /// Whether to replace files that are there, and merge folders.
    pub force: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UploadItem {
    pub name: String,
    pub is_folder: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct UploadAccepted {
    /// Where the folder really is on that device, so that the user notices a typo.
    pub folder: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Listing {
    /// Whether there is more in the folder than was listed.
    pub cut: bool,
    /// Whether peers can't change anything in it.
    #[serde(default)]
    pub read_only: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Counted {
    /// How many files, and other things that aren't folders.
    pub files: u64,
    pub size: u64,
    /// Whether there is more, because counting took too long or a folder can't be read.
    pub more: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub name: String,
    pub kind: EntryKind,
    pub size: u64,
    /// In milliseconds since 1970.
    pub modified: i64,
    /// The permissions, like in `chmod`.
    pub mode: u32,
    /// Not if it is a link that leads out of the mount, or a mount whose folder is gone.
    pub can_open: bool,
    /// Set for mounts in which peers can't change anything.
    #[serde(default)]
    pub read_only: bool,
    /// Set for links.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<Link>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Link {
    pub target: String,
    /// Whether it can be opened, and leads to a folder.
    pub is_folder: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    Folder,
    File,
    Link,
    /// Something like a socket.
    #[serde(other)]
    Other,
}

/// A download that can be read now. Its content is an archive.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Opened {
    pub id: String,
    pub part: Part,
    /// The length of the archive.
    pub length: u64,
    pub is_folder: bool,
    /// How many things in the folder can't be downloaded, like links that lead out of it.
    pub left_out: u64,
}

/// Why something could not be done with a mount.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileProblem {
    /// Says nothing about whether other peers have access.
    NotServed,
    EncryptionOff,
    NoMount,
    NotFound,
    /// The path leads out of the mount.
    Outside,
    FolderGone,
    NotAFolder,
    /// It is neither a file nor a folder.
    Unsupported,
    /// Something can't be read, or changed meanwhile. Says what, and why.
    Unreadable(String),
    /// Peers can't change anything in this mount.
    ReadOnly,
    /// There is something with this name already.
    Exists(String),
    LowSpace,
    /// Something could not be saved. Says what, and why.
    NotSaved(String),
    /// Something could not be moved, created or deleted. Says what, and why.
    NotChanged(String),
    /// The download isn't open any more.
    Interrupted,
    Failed,
}

impl FileProblem {
    /// What to write in the log, without file names.
    pub fn for_log(&self) -> &'static str {
        match self {
            Self::NotServed => "it has no access",
            Self::EncryptionOff => "encryption is off on this device",
            Self::NoMount | Self::NotFound => "there is no such file or folder",
            Self::Outside => "the path leads out of the shared folder",
            Self::FolderGone => "the shared folder is gone",
            Self::NotAFolder | Self::Unsupported => "that isn't possible with this kind of file",
            Self::Unreadable(_) => "something can't be read or changed meanwhile",
            Self::ReadOnly => "the shared folder is read-only",
            Self::Exists(_) => "there is something with this name already",
            Self::LowSpace => LOW_SPACE,
            Self::NotSaved(_) => "it could not be saved",
            Self::NotChanged(_) => "it could not be changed",
            Self::Interrupted => "the download isn't open any more",
            Self::Failed => "something went wrong on this device",
        }
    }
}

impl fmt::Display for FileProblem {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            Self::NotServed => "it doesn't give this device access to its files",
            Self::EncryptionOff => {
                "file access needs encryption, which is off there. Turn it on there with `beam \
                 config set encryption on`, then `beam restart`"
            }
            Self::NoMount => "it has no such shared folder",
            Self::NotFound => "there is no such file or folder",
            Self::Outside => "that leads out of the shared folder",
            Self::FolderGone => "this shared folder is gone. Maybe its disk is unplugged",
            Self::NotAFolder => "that isn't a folder",
            Self::Unsupported => "that is neither a file nor a folder",
            Self::Unreadable(reason) | Self::NotSaved(reason) | Self::NotChanged(reason) => reason,
            Self::ReadOnly => {
                "this shared folder is read-only, so nothing in it can be changed from here"
            }
            Self::Exists(path) => return write!(f, "{path} already exists"),
            Self::LowSpace => LOW_SPACE,
            Self::Interrupted => "the download was interrupted there. Start it again",
            Self::Failed => "something went wrong there, see `beam logs` on it",
        })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PairRequest {
    Start { message: String },
    Finish { session: String, details: String },
}

#[derive(Serialize, Deserialize)]
pub struct PairStarted {
    pub session: String,
    pub message: String,
}

#[derive(Serialize, Deserialize)]
pub struct PairFinished {
    pub details: String,
}

/// What two devices tell each other when pairing.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Details {
    pub name: String,
    pub public_key: String,
    pub encryption: bool,
    pub addresses: Vec<String>,
    pub max_item_size: u64,
    /// Whether clipboard sync is on.
    pub clipboard: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_from_newer_versions_are_readable() {
        let parts = r#"[{"format":"text","size":2},{"format":"hologram","size":9}]"#;
        let parts: Vec<Part> = serde_json::from_str(parts).unwrap();
        assert_eq!(parts[0].format, Format::Text);
        assert_eq!(parts[1].format, Format::Unknown);
    }

    #[test]
    fn only_items_with_something_to_use_are_usable() {
        let usable = |parts: &[Part]| Offer::new(0, parts.to_vec(), false).is_usable();
        let part = Part::data;
        let files = |entries| Part {
            entries,
            ..part(Format::Files, 0)
        };
        assert!(usable(&[part(Format::Text, 1), part(Format::Html, 9)]));
        assert!(usable(&[part(Format::Png, 1)]));
        // An empty file is still a file.
        assert!(usable(&[files(1)]));
        assert!(!usable(&[files(0)]));
        assert!(!usable(&[files(1), part(Format::Text, 1)]));
        assert!(!usable(&[part(Format::Html, 1)]));
        assert!(!usable(&[part(Format::Text, 0)]));
        assert!(!usable(&[]));
    }

    #[test]
    fn names_cannot_upset_the_terminal() {
        let part = Part {
            name: Some(format!("a\x1b[2J\n{}", "b".repeat(500))),
            ..Part::data(Format::Files, 1)
        };
        let mut offer = Offer::new(0, vec![part], false);
        offer.clean_names();
        let name = name(&offer.parts).unwrap();
        assert!(name.starts_with("a[2Jbbb"));
        assert_eq!(name.len(), MAX_NAME);
    }
}

//! The messages two paired devices exchange. All of them travel inside a protected body, except
//! the pairing messages, which are protected by the pairing code instead.

use std::fmt;

use serde::{Deserialize, Serialize};

pub const PAIR: &str = "/v1/pair";
pub const HELLO: &str = "/v1/hello";
pub const CLIPS: &str = "/v1/clips";

pub const DEVICE_HEADER: &str = "x-ipclip-device";
pub const TIME_HEADER: &str = "x-ipclip-time";
pub const NONCE_HEADER: &str = "x-ipclip-nonce";
pub const MODE_HEADER: &str = "x-ipclip-mode";
pub const REPLY_MODE_HEADER: &str = "x-ipclip-reply-mode";
pub const SIGNATURE_HEADER: &str = "x-ipclip-signature";

/// Requests further from this device's clock than this are rejected.
pub const MAX_CLOCK_DIFFERENCE_MS: i64 = 10 * 60 * 1000;

pub fn content_path(id: &str) -> String {
    format!("{CLIPS}/{id}/content")
}

/// Wraps every reply, so the asking device always learns the other's AES setting and clock.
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
    Invalid(String),
    Failed,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::ClocksDiffer => f.write_str("the clocks of the two devices differ too much"),
            Self::Replayed => f.write_str("it already received this request"),
            Self::EncryptionRequired => f.write_str("it only accepts encrypted data"),
            Self::NotOffered => f.write_str("it did not expect this item"),
            Self::Interrupted => f.write_str("the connection was interrupted"),
            Self::Invalid(reason) => write!(f, "the request was not valid: {reason}"),
            Self::Failed => f.write_str("something went wrong there, see `ipclip logs` on it"),
        }
    }
}

/// "I'm online", with what the other device needs to know to send here.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Hello {
    pub addresses: Vec<String>,
    pub max_item_size: u64,
    /// The newest item received from the device this is sent to.
    pub last_received: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    Text,
    /// Sent by a newer version. Ignored, as long as there is another part to use.
    #[serde(other)]
    Unknown,
}

/// One representation of an item. The content is all parts, one after another.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Part {
    pub format: Format,
    pub size: u64,
}

/// Offered before the content, so nothing large is uploaded only to be declined.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Offer {
    pub id: String,
    pub copied_at: i64,
    pub parts: Vec<Part>,
    /// Sent by hand with `ipclip send`, not copied.
    pub manual: bool,
}

impl Offer {
    pub fn size(&self) -> u64 {
        self.parts
            .iter()
            .fold(0, |total, part| total.saturating_add(part.size))
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Answer {
    Accept,
    AlreadyHave,
    Deny { reason: String },
    TooLarge { limit: u64 },
    Unsupported,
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
}

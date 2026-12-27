use anyhow::{Result, anyhow};
use clipboard_rs::{Clipboard as _, ClipboardContent, ClipboardContext};
use objc2::rc::autoreleasepool;
use objc2_app_kit::NSPasteboard;

use super::{Clipboard, Content, Found};

/// Marks content written by ipclip. Its value is the item's ID.
const TAG: &str = "com.ipclip.item";

pub struct MacClipboard(ClipboardContext);

impl MacClipboard {
    pub fn new() -> Result<Self> {
        ClipboardContext::new()
            .map(Self)
            .map_err(|error| anyhow!(error))
    }
}

impl Clipboard for MacClipboard {
    fn change_count(&self) -> i64 {
        autoreleasepool(|_| NSPasteboard::generalPasteboard().changeCount() as i64)
    }

    fn read(&self) -> Result<Found> {
        autoreleasepool(|_| {
            let types = self.0.available_formats().map_err(|error| anyhow!(error))?;
            if let Some(reason) = reason_to_skip(&types) {
                return Ok(Found::Skipped(reason));
            }
            let text = self.0.get_text().map_err(|error| anyhow!(error))?;
            if text.is_empty() {
                return Ok(Found::Skipped("the text is empty"));
            }
            let tag = self.0.get_buffer(TAG).ok();
            Ok(Found::Content {
                content: Content { text },
                tag: tag.and_then(|tag| String::from_utf8(tag).ok()),
            })
        })
    }

    fn write(&self, content: &Content, tag: &str) -> Result<()> {
        autoreleasepool(|_| {
            self.0
                .set(vec![
                    ClipboardContent::Text(content.text.clone()),
                    ClipboardContent::Other(TAG.to_owned(), tag.as_bytes().to_vec()),
                ])
                .map_err(|error| anyhow!(error))
        })
    }
}

fn reason_to_skip(types: &[String]) -> Option<&'static str> {
    let has = |name: &str| types.iter().any(|kind| kind == name);
    if [
        // The convention password managers follow, see nspasteboard.org.
        "org.nspasteboard.ConcealedType",
        "org.nspasteboard.TransientType",
        // Older versions of 1Password.
        "com.agilebits.onepassword",
    ]
    .into_iter()
    .any(has)
    {
        Some("it is marked as private")
    } else if has("com.apple.is-remote-clipboard") {
        // Only the device where something was copied sends it.
        Some("Universal Clipboard brought it from another device")
    } else if has("public.file-url") {
        // A copied file also offers its name as text.
        Some("files are not supported yet")
    } else if !has("public.utf8-plain-text") {
        Some("it has no text")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_remote_and_file_items_are_skipped() {
        let skipped = |types: &[&str]| {
            let types: Vec<_> = types.iter().map(|kind| kind.to_string()).collect();
            reason_to_skip(&types).is_some()
        };
        let text = "public.utf8-plain-text";
        assert!(!skipped(&[text]));
        assert!(!skipped(&["public.html", text, "public.tiff", TAG]));
        assert!(skipped(&[text, "org.nspasteboard.ConcealedType"]));
        assert!(skipped(&[text, "org.nspasteboard.TransientType"]));
        assert!(skipped(&[text, "com.agilebits.onepassword"]));
        assert!(skipped(&[text, "com.apple.is-remote-clipboard"]));
        assert!(skipped(&["public.file-url", text]));
        assert!(skipped(&["public.png"]));
        assert!(skipped(&[]));
    }
}

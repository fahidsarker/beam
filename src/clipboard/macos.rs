use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2::sel;
use objc2_app_kit::{
    NSBitmapImageFileType, NSBitmapImageRep, NSPasteboard, NSPasteboardAccessBehavior,
    NSPasteboardItem, NSPasteboardWriting,
};
use objc2_foundation::{NSArray, NSData, NSDictionary, NSString, NSURL};

use super::{Clipboard, Content, Formats, Found};
use crate::protocol::Format;

/// Marks content written by ipclip. Its value is the item's ID.
const TAG: &str = "com.ipclip.item";
const TEXT: &str = "public.utf8-plain-text";
const PNG: &str = "public.png";
/// What some apps offer instead of PNG.
const TIFF: &str = "public.tiff";
const FILE: &str = "public.file-url";

#[derive(Default)]
pub struct MacClipboard {
    /// Another clipboard than the one the user sees, for tests.
    name: Option<String>,
}

impl MacClipboard {
    fn pasteboard(&self) -> Retained<NSPasteboard> {
        match &self.name {
            None => NSPasteboard::generalPasteboard(),
            Some(name) => NSPasteboard::pasteboardWithName(&NSString::from_str(name)),
        }
    }
}

impl Clipboard for MacClipboard {
    fn problem(&self) -> Option<&'static str> {
        autoreleasepool(|_| {
            let pasteboard = self.pasteboard();
            // Older versions of macOS don't have this setting.
            if !pasteboard.respondsToSelector(sel!(accessBehavior)) {
                return None;
            }
            match pasteboard.accessBehavior() {
                NSPasteboardAccessBehavior::AlwaysDeny => Some("macOS doesn't let ipclip read it"),
                NSPasteboardAccessBehavior::Ask => Some("macOS asks every time ipclip reads it"),
                _ => None,
            }
        })
    }

    fn change_count(&self) -> i64 {
        autoreleasepool(|_| self.pasteboard().changeCount() as i64)
    }

    fn read(&self) -> Result<Found> {
        autoreleasepool(|_| {
            let pasteboard = self.pasteboard();
            let types = pasteboard
                .types()
                .context("macOS did not say what it holds")?;
            let types: Vec<_> = types.iter().map(|kind| kind.to_string()).collect();
            if let Some(found) = without_reading(&types) {
                return Ok(found);
            }
            let has = |name: &str| types.iter().any(|kind| kind == name);
            let content = if has(FILE) {
                // A copied file also offers its name as text, and often its icon.
                Content::Files(copied_files(&pasteboard))
            } else {
                match copied_formats(&pasteboard, has)? {
                    Some(formats) => Content::Data(formats),
                    None => return Ok(Found::Skipped("it is empty")),
                }
            };
            let tag = String::from_utf8(data(&pasteboard, TAG)).ok();
            Ok(Found::Content {
                content,
                tag: tag.filter(|tag| !tag.is_empty()),
            })
        })
    }

    fn write(&self, content: &Content, tag: &str) -> Result<()> {
        autoreleasepool(|_| {
            let mut items = Vec::new();
            match content {
                Content::Data(formats) => {
                    let item = NSPasteboardItem::new();
                    for (format, data) in formats.iter() {
                        set(&item, name(format), data);
                    }
                    items.push(item);
                }
                Content::Files(paths) => {
                    for path in paths {
                        let item = NSPasteboardItem::new();
                        set(&item, FILE, file_url(path)?.to_string().as_bytes());
                        items.push(item);
                    }
                }
            }
            if let Some(first) = items.first() {
                set(first, TAG, tag.as_bytes());
            }
            let items: Vec<Retained<ProtocolObject<dyn NSPasteboardWriting>>> = items
                .into_iter()
                .map(ProtocolObject::from_retained)
                .collect();
            let pasteboard = self.pasteboard();
            pasteboard.clearContents();
            ensure!(
                pasteboard.writeObjects(&NSArray::from_retained_slice(&items)),
                "macOS did not take the item"
            );
            Ok(())
        })
    }
}

fn set(item: &NSPasteboardItem, name: &str, data: &[u8]) {
    item.setData_forType(&NSData::with_bytes(data), &NSString::from_str(name));
}

/// Empty if the clipboard doesn't have this type.
fn data(pasteboard: &NSPasteboard, name: &str) -> Vec<u8> {
    let data = pasteboard.dataForType(&NSString::from_str(name));
    data.map_or(Vec::new(), |data| data.to_vec())
}

/// Like most apps do when pasting, an image is only used if there is no text: tables, for example,
/// come with a picture of themselves.
fn copied_formats(
    pasteboard: &NSPasteboard,
    has: impl Fn(&str) -> bool,
) -> Result<Option<Formats>> {
    let formats = if has(TEXT) {
        // As a string, because an app may have stored it in another encoding.
        let text = pasteboard.stringForType(&NSString::from_str(TEXT));
        let text = text.map_or(String::new(), |text| text.to_string());
        vec![
            (Format::Text, text.into_bytes()),
            (Format::Html, data(pasteboard, name(Format::Html))),
            (Format::Rtf, data(pasteboard, name(Format::Rtf))),
        ]
    } else if has(PNG) {
        vec![(Format::Png, data(pasteboard, PNG))]
    } else {
        vec![(Format::Png, to_png(&data(pasteboard, TIFF))?)]
    };
    Ok(Formats::new(formats))
}

fn copied_files(pasteboard: &NSPasteboard) -> Vec<PathBuf> {
    let items = pasteboard.pasteboardItems();
    let paths = items.iter().flatten().filter_map(|item| {
        let url = item.stringForType(&NSString::from_str(FILE))?;
        // This also finds the path of a file that is given by its number.
        let path = NSURL::URLWithString(&url)?.path()?;
        Some(path.to_string().into())
    });
    paths.collect()
}

/// What macOS calls a format.
fn name(format: Format) -> &'static str {
    match format {
        Format::Html => "public.html",
        Format::Rtf => "public.rtf",
        Format::Png => PNG,
        Format::Files => FILE,
        Format::Text | Format::Unknown => TEXT,
    }
}

fn file_url(path: &Path) -> Result<Retained<NSString>> {
    let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
    url.absoluteString()
        .with_context(|| format!("{} can't be put on the clipboard", path.display()))
}

fn to_png(image: &[u8]) -> Result<Vec<u8>> {
    let Some(image) = NSBitmapImageRep::imageRepWithData(&NSData::with_bytes(image)) else {
        bail!("the image can't be read");
    };
    // SAFETY: there are no properties whose types could be wrong.
    let png = unsafe {
        image.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new())
    };
    match png {
        Some(png) => Ok(png.to_vec()),
        None => bail!("the image can't be converted"),
    }
}

/// Decides about content that ipclip leaves alone, from its types only.
fn without_reading(types: &[String]) -> Option<Found> {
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
        Some(Found::Skipped("it is marked as private"))
    } else if types.is_empty() || has("com.apple.is-remote-clipboard") {
        Some(Found::Nothing)
    } else if ![FILE, TEXT, PNG, TIFF].into_iter().any(has) {
        Some(Found::Skipped("it has no text, image or file"))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::random;

    #[test]
    fn private_remote_and_unknown_items_are_skipped() {
        let skipped = |types: &[&str]| {
            let types: Vec<_> = types.iter().map(|kind| kind.to_string()).collect();
            matches!(without_reading(&types), Some(Found::Skipped(_)))
        };
        let text = "public.utf8-plain-text";
        for readable in [
            vec![text],
            vec!["public.html", text, "public.tiff", TAG],
            vec!["public.file-url", text],
            vec!["public.png"],
            vec!["public.tiff"],
        ] {
            let types: Vec<_> = readable.iter().map(|kind| kind.to_string()).collect();
            assert!(without_reading(&types).is_none());
        }
        assert!(skipped(&[text, "org.nspasteboard.ConcealedType"]));
        assert!(skipped(&[text, "org.nspasteboard.TransientType"]));
        assert!(skipped(&[text, "com.agilebits.onepassword"]));
        assert!(skipped(&[
            "public.file-url",
            "org.nspasteboard.ConcealedType"
        ]));
        assert!(skipped(&["com.adobe.pdf"]));
        for nothing in [vec![], vec![text, "com.apple.is-remote-clipboard"]] {
            let types: Vec<_> = nothing.iter().map(|kind| kind.to_string()).collect();
            assert!(matches!(without_reading(&types), Some(Found::Nothing)));
        }
    }

    /// A clipboard that only this test uses.
    struct Private(MacClipboard);

    impl Private {
        fn new() -> Self {
            Self(MacClipboard {
                name: Some(format!("com.ipclip.test.{}", hex::encode(random::<8>()))),
            })
        }

        /// What an app would do when the user copies something.
        fn copy(&self, types: &[(&str, &[u8])]) {
            let item = NSPasteboardItem::new();
            for (name, data) in types {
                set(&item, name, data);
            }
            let pasteboard = self.0.pasteboard();
            pasteboard.clearContents();
            let item = ProtocolObject::from_retained(item);
            assert!(pasteboard.writeObjects(&NSArray::from_retained_slice(&[item])));
        }

        fn read(&self) -> Option<(Content, Option<String>)> {
            match self.0.read().unwrap() {
                Found::Content { content, tag } => Some((content, tag)),
                Found::Nothing | Found::Skipped(_) => None,
            }
        }
    }

    impl Drop for Private {
        fn drop(&mut self) {
            // SAFETY: the method takes nothing and returns nothing.
            let () = unsafe { objc2::msg_send![&self.0.pasteboard(), releaseGlobally] };
        }
    }

    #[test]
    fn everything_written_can_be_read_again() {
        let clipboard = Private::new();
        assert!(clipboard.read().is_none());
        let formats = |formats| Content::Data(Formats::new(formats).unwrap());
        let temp = tempfile::tempdir().unwrap();
        let files = ["a b.txt", "ünïcödé#1.txt"].map(|name| {
            let path = temp.path().join(name);
            std::fs::write(&path, name).unwrap();
            path
        });
        for content in [
            Content::text("ünïcödé 🎉"),
            formats(vec![
                (Format::Text, "hi".into()),
                (Format::Html, "<b>hi</b>".into()),
                (Format::Rtf, "{\\rtf1 hi}".into()),
            ]),
            formats(vec![(Format::Png, b"\x89PNG".to_vec())]),
            Content::Files(files.to_vec()),
        ] {
            let before = clipboard.0.change_count();
            clipboard.0.write(&content, "id").unwrap();
            assert_ne!(clipboard.0.change_count(), before);
            let (read, tag) = clipboard.read().unwrap();
            assert_eq!(tag.as_deref(), Some("id"));
            match (&read, &content) {
                // macOS may write letters with dots in another way.
                (Content::Files(read), Content::Files(_)) => {
                    let names = read
                        .iter()
                        .map(|path| std::fs::read_to_string(path).unwrap());
                    assert_eq!(names.collect::<Vec<_>>(), ["a b.txt", "ünïcödé#1.txt"]);
                }
                _ => assert_eq!(read, content),
            }
        }
    }

    #[test]
    fn copies_by_other_apps_are_understood() {
        let clipboard = Private::new();
        let text = |name: &'static str| (name, &b"hi"[..]);
        clipboard.copy(&[text(TEXT), text(TIFF)]);
        assert_eq!(clipboard.read(), Some((Content::text("hi"), None)));
        clipboard.copy(&[text(TEXT), text("org.nspasteboard.ConcealedType")]);
        assert_eq!(clipboard.read(), None);
        clipboard.copy(&[(TEXT, b"")]);
        assert_eq!(clipboard.read(), None);
        clipboard.copy(&[(FILE, b"file:///usr/bin"), text(TEXT), text(PNG)]);
        let folder = Content::Files(vec!["/usr/bin".into()]);
        assert_eq!(clipboard.read(), Some((folder, None)));
        clipboard.copy(&[(TIFF, &tiff())]);
        let Some((Content::Data(image), None)) = clipboard.read() else {
            panic!("the image was not read");
        };
        assert!(image.get(Format::Png).unwrap().starts_with(b"\x89PNG"));
        clipboard.copy(&[text(TIFF)]);
        assert!(clipboard.0.read().is_err());
    }

    /// One grey pixel: a header, the pixel, and a directory of its properties.
    fn tiff() -> Vec<u8> {
        let mut tiff = b"II*\0\x0a\0\0\0\x80\0".to_vec();
        let entries: [(u16, u16, u32); 8] = [
            (256, 3, 1),
            (257, 3, 1),
            (258, 3, 8),
            (259, 3, 1),
            (262, 3, 1),
            (273, 4, 8),
            (278, 3, 1),
            (279, 4, 1),
        ];
        tiff.extend((entries.len() as u16).to_le_bytes());
        for (tag, kind, value) in entries {
            tiff.extend(tag.to_le_bytes());
            tiff.extend(kind.to_le_bytes());
            tiff.extend(1_u32.to_le_bytes());
            tiff.extend(value.to_le_bytes());
        }
        tiff.extend([0; 4]);
        tiff
    }

    #[test]
    fn unusual_file_names_become_links() {
        let url = file_url(Path::new("/tmp/a b#ü.txt")).unwrap().to_string();
        // macOS splits the letter from its dots, like it does in file names.
        assert_eq!(url, "file:///tmp/a%20b%23u%CC%88.txt");
    }
}

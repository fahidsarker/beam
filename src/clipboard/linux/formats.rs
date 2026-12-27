//! What programs on Linux call the formats that beam can carry.

use std::fmt::Write;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;

use super::{Desktop, Offers};
use crate::clipboard::{Content, Formats, Found};
use crate::protocol::Format;

/// Marks content written by beam. Its value is the item's ID.
pub const TAG: &str = "application/x-beam-item";
/// How password managers mark what they copy.
pub const PRIVATE: &str = "x-kde-passwordManagerHint";
const TEXT: [&str; 3] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];
/// Text in the Latin alphabet only, from older programs.
const OLD_TEXT: &str = "STRING";
const HTML: &str = "text/html";
const RTF: [&str; 2] = ["text/rtf", "application/rtf"];
const PNG: &str = "image/png";
/// Copied files, one per line, and how GNOME and similar desktops want them.
const FILES: &str = "text/uri-list";
const GNOME_FILES: &str = "x-special/gnome-copied-files";

pub fn read(desktop: &mut dyn Desktop) -> Result<Found> {
    let types = desktop.types()?;
    let has = |name: &str| types.iter().any(|kind| kind == name);
    if types.is_empty() {
        return Ok(Found::Nothing);
    }
    if has(PRIVATE) {
        return Ok(Found::Skipped("it is marked as private"));
    }
    let tag = match has(TAG) {
        true => String::from_utf8(desktop.get(TAG)?).ok(),
        false => None,
    };
    // Copied files usually offer their names as text too.
    if let Some(kind) = [FILES, GNOME_FILES].into_iter().find(|kind| has(kind)) {
        let paths = parse_files(&desktop.get(kind)?);
        // Browsers also use this for links to websites. Those are text.
        if !paths.is_empty() {
            let content = Content::Files(paths);
            return Ok(Found::Content { content, tag });
        }
    }
    let mut text = TEXT.into_iter().chain([OLD_TEXT]);
    let formats = if let Some(kind) = text.find(|kind| has(kind)) {
        let mut formats = vec![(Format::Text, decode(desktop.get(kind)?))];
        // The text is enough if one of these can't be read.
        if has(HTML) {
            let html = desktop.get(HTML).unwrap_or_default();
            formats.push((Format::Html, decode(html)));
        }
        if let Some(kind) = RTF.into_iter().find(|kind| has(kind)) {
            formats.push((Format::Rtf, desktop.get(kind).unwrap_or_default()));
        }
        formats
    } else if has(PNG) {
        vec![(Format::Png, desktop.get(PNG)?)]
    } else {
        return Ok(Found::Skipped("it has no text, PNG image or file"));
    };
    Ok(match Formats::new(formats) {
        Some(formats) => Found::Content {
            content: Content::Data(formats),
            tag,
        },
        None => Found::Skipped("it is empty"),
    })
}

pub fn offers(content: &Content, tag: &str) -> Offers {
    let mut offers = vec![(TAG, Arc::new(tag.into()))];
    let mut add = |names: &[&'static str], data: Vec<u8>| {
        let data = Arc::new(data);
        offers.extend(names.iter().map(|name| (*name, data.clone())));
    };
    match content {
        Content::Data(formats) => {
            for (format, data) in formats.iter() {
                let names: &[_] = match format {
                    Format::Text => &TEXT,
                    Format::Html => &[HTML],
                    Format::Rtf => &RTF,
                    Format::Png => &[PNG],
                    Format::Files | Format::Unknown => &[],
                };
                add(names, data.to_vec());
            }
        }
        Content::Files(paths) => {
            let links: Vec<_> = paths.iter().map(|path| link(path)).collect();
            add(&[FILES], (links.join("\r\n") + "\r\n").into());
            add(&[GNOME_FILES], format!("copy\n{}", links.join("\n")).into());
        }
    }
    offers
}

/// The files in a list of links. Leaves out comments, websites and files on other computers.
fn parse_files(list: &[u8]) -> Vec<PathBuf> {
    let list = String::from_utf8_lossy(list);
    let paths = list.lines().filter_map(|line| {
        let link = line.trim_end_matches('\0').strip_prefix("file://")?;
        let (host, path) = link.split_at(link.find('/')?);
        let is_here = ["", "localhost"].contains(&host)
            || hostname::get().is_ok_and(|name| name.to_string_lossy() == host);
        is_here.then(|| PathBuf::from(std::ffi::OsString::from_vec(unescape(path))))
    });
    paths.collect()
}

/// Turns `%20` back into a space.
fn unescape(text: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let [first, after @ ..] = rest {
        let escaped = after.first_chunk::<2>().filter(|_| *first == b'%');
        let byte = escaped.and_then(|digits| {
            let digit = |digit: u8| char::from(digit).to_digit(16);
            Some((digit(digits[0])? * 16 + digit(digits[1])?) as u8)
        });
        bytes.push(byte.unwrap_or(*first));
        rest = if byte.is_some() { &after[2..] } else { after };
    }
    bytes
}

fn link(path: &Path) -> String {
    let mut link = "file://".to_owned();
    for byte in path.as_os_str().as_bytes() {
        match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'/' | b'-' | b'.' | b'_' | b'~' => {
                link.push(char::from(*byte));
            }
            _ => write!(link, "%{byte:02X}").expect("a string takes everything"),
        }
    }
    link
}

/// Some programs hand over UTF-16, add a zero at the end, or only know Latin letters.
fn decode(data: Vec<u8>) -> Vec<u8> {
    let wide = |from: fn([u8; 2]) -> u16| {
        let (pairs, _) = data[2..].as_chunks::<2>();
        let units = pairs.iter().map(|pair| from(*pair));
        let text: String = char::decode_utf16(units)
            .map(|char| char.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect();
        text
    };
    let mut text = match data.first_chunk() {
        Some([0xFF, 0xFE]) => wide(u16::from_le_bytes),
        Some([0xFE, 0xFF]) => wide(u16::from_be_bytes),
        _ => match String::from_utf8(data) {
            Ok(text) => text,
            Err(error) => error.into_bytes().into_iter().map(char::from).collect(),
        },
    };
    text.truncate(text.trim_end_matches('\0').len());
    text.into()
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::*;

    #[test]
    fn links_lead_back_to_the_same_files() {
        let paths = [
            Path::new("/tmp/a b%20#ü.txt").to_owned(),
            Path::new("/").join(OsStr::from_bytes(b"caf\xe9\n")),
        ];
        assert_eq!(link(&paths[0]), "file:///tmp/a%20b%2520%23%C3%BC.txt");
        for (_, list) in &offers(&Content::Files(paths.to_vec()), "id")[1..] {
            assert_eq!(parse_files(list), paths);
        }
    }

    #[test]
    fn only_files_on_this_computer_count() {
        let host = hostname::get().unwrap();
        let list = format!(
            "# comment\r\nhttps://example.com/a\r\nfile://elsewhere/b\r\nfile://localhost/c\r\n\
             file://{}/d\r\nfile:/e\r\nfile:///f%2\0",
            host.to_string_lossy()
        );
        let expected = ["/c", "/d", "/f%2"].map(PathBuf::from);
        assert_eq!(parse_files(list.as_bytes()), expected);
        assert!(parse_files(b"copy\nhttps://example.com").is_empty());
    }

    #[test]
    fn text_in_other_encodings_is_understood() {
        let text = |data: &[u8]| String::from_utf8(decode(data.to_vec())).unwrap();
        assert_eq!(text("ü🎉".as_bytes()), "ü🎉");
        assert_eq!(text(b"caf\xe9"), "café");
        assert_eq!(text(b"end\0"), "end");
        assert_eq!(text(b"\xff\xfeh\0i\0"), "hi");
        assert_eq!(text(b"\xfe\xff\0h\0i"), "hi");
        assert_eq!(text(b""), "");
    }
}

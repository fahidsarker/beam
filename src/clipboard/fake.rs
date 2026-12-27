//! An in-memory clipboard for tests.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{Result, ensure};

use super::{Clipboard, Content, Found};
use crate::protocol::Format;

#[derive(Clone, Default)]
pub struct FakeClipboard(Arc<Mutex<Fake>>);

#[derive(Default)]
struct Fake {
    count: i64,
    content: Option<Content>,
    tag: Option<String>,
    concealed: bool,
    change_during_read: bool,
    reads: usize,
    unavailable: bool,
    /// Everything beam wrote, oldest first.
    written: Vec<Content>,
}

impl FakeClipboard {
    pub fn copy(&self, text: &str) {
        self.copy_content(Content::text(text));
    }

    pub fn copy_files(&self, paths: &[PathBuf]) {
        self.copy_content(Content::Files(paths.to_vec()));
    }

    pub fn copy_content(&self, content: Content) {
        self.set(Some(content), None, false);
    }

    pub fn copy_concealed(&self, text: &str) {
        self.set(Some(Content::text(text)), None, true);
    }

    pub fn clear(&self) {
        self.set(None, None, false);
    }

    pub fn change_during_next_read(&self) {
        self.0.lock().unwrap().change_during_read = true;
    }

    /// Like a desktop session that ends or begins.
    pub fn set_available(&self, available: bool) {
        self.0.lock().unwrap().unavailable = !available;
    }

    pub fn content(&self) -> Option<Content> {
        self.0.lock().unwrap().content.clone()
    }

    pub fn text(&self) -> String {
        self.content().as_ref().map(describe).unwrap_or_default()
    }

    /// How often it was read.
    pub fn reads(&self) -> usize {
        self.0.lock().unwrap().reads
    }

    /// The text, or the locations of the files, of everything beam wrote.
    pub fn written(&self) -> Vec<String> {
        let fake = self.0.lock().unwrap();
        fake.written.iter().map(describe).collect()
    }

    fn set(&self, content: Option<Content>, tag: Option<String>, concealed: bool) {
        let mut fake = self.0.lock().unwrap();
        fake.count += 1;
        fake.content = content;
        fake.tag = tag;
        fake.concealed = concealed;
    }
}

pub fn describe(content: &Content) -> String {
    match content {
        Content::Data(formats) => {
            let text = formats.get(Format::Text).unwrap_or(b"an image");
            String::from_utf8_lossy(text).into_owned()
        }
        Content::Files(paths) => {
            let paths: Vec<_> = paths.iter().map(|path| path.to_string_lossy()).collect();
            paths.join(", ")
        }
    }
}

impl Clipboard for FakeClipboard {
    fn unavailable(&self) -> Option<&'static str> {
        self.0.lock().unwrap().unavailable.then_some("no desktop")
    }

    fn problem(&self) -> Option<&'static str> {
        None
    }

    fn change_count(&self) -> i64 {
        self.0.lock().unwrap().count
    }

    fn read(&self) -> Result<Found> {
        let mut fake = self.0.lock().unwrap();
        fake.reads += 1;
        if std::mem::take(&mut fake.change_during_read) {
            fake.count += 1;
        }
        if fake.concealed {
            return Ok(Found::Skipped("concealed"));
        }
        Ok(match &fake.content {
            None => Found::Nothing,
            Some(content) => Found::Content {
                content: content.clone(),
                tag: fake.tag.clone(),
            },
        })
    }

    fn write(&self, content: &Content, tag: &str) -> Result<()> {
        ensure!(self.unavailable().is_none(), "there is no clipboard");
        self.set(Some(content.clone()), Some(tag.to_owned()), false);
        self.0.lock().unwrap().written.push(content.clone());
        Ok(())
    }
}

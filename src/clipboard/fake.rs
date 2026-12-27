//! An in-memory clipboard for tests.

use std::sync::{Arc, Mutex};

use anyhow::Result;

use super::{Clipboard, Content, Found};

#[derive(Clone, Default)]
pub struct FakeClipboard(Arc<Mutex<Fake>>);

#[derive(Default)]
struct Fake {
    count: i64,
    text: String,
    tag: Option<String>,
    concealed: bool,
    change_during_read: bool,
    /// Everything ipclip wrote, oldest first.
    written: Vec<String>,
}

impl FakeClipboard {
    pub fn copy(&self, text: &str) {
        self.set(text, None, false);
    }

    pub fn copy_concealed(&self, text: &str) {
        self.set(text, None, true);
    }

    pub fn clear(&self) {
        self.set("", None, false);
    }

    pub fn change_during_next_read(&self) {
        self.0.lock().unwrap().change_during_read = true;
    }

    pub fn text(&self) -> String {
        self.0.lock().unwrap().text.clone()
    }

    pub fn written(&self) -> Vec<String> {
        self.0.lock().unwrap().written.clone()
    }

    fn set(&self, text: &str, tag: Option<String>, concealed: bool) {
        let mut fake = self.0.lock().unwrap();
        fake.count += 1;
        fake.text = text.to_owned();
        fake.tag = tag;
        fake.concealed = concealed;
    }
}

impl Clipboard for FakeClipboard {
    fn change_count(&self) -> i64 {
        self.0.lock().unwrap().count
    }

    fn read(&self) -> Result<Found> {
        let mut fake = self.0.lock().unwrap();
        if std::mem::take(&mut fake.change_during_read) {
            fake.count += 1;
        }
        if fake.concealed {
            return Ok(Found::Skipped("concealed"));
        }
        if fake.text.is_empty() {
            return Ok(Found::Nothing);
        }
        Ok(Found::Content {
            content: Content {
                text: fake.text.clone(),
            },
            tag: fake.tag.clone(),
        })
    }

    fn write(&self, content: &Content, tag: &str) -> Result<()> {
        self.set(&content.text, Some(tag.to_owned()), false);
        self.0.lock().unwrap().written.push(content.text.clone());
        Ok(())
    }
}

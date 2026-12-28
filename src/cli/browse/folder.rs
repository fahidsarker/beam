//! A folder in the view: what is in it, in which order, and what is selected.

use std::cmp::Reverse;
use std::ffi::{OsStr, OsString};

use crate::protocol::{Entry, EntryKind};

pub struct Item {
    /// Its real name. On this device, it doesn't have to be valid text.
    pub name: OsString,
    pub entry: Entry,
}

impl Item {
    pub fn is_folder(&self) -> bool {
        let link = self.entry.link.as_ref();
        self.entry.kind == EntryKind::Folder || link.is_some_and(|link| link.is_folder)
    }

    fn matches(&self, text: &str) -> bool {
        self.entry
            .name
            .to_lowercase()
            .contains(&text.to_lowercase())
    }
}

impl From<Entry> for Item {
    fn from(entry: Entry) -> Self {
        Self {
            name: entry.name.clone().into(),
            entry,
        }
    }
}

#[derive(Clone, Copy, Default)]
pub enum Sort {
    #[default]
    Name,
    Modified,
    Size,
    Extension,
}

/// What is shown of a folder, and in which order.
#[derive(Clone, Default)]
pub struct Arrangement {
    pub sort: Sort,
    pub reversed: bool,
    /// Whether names that start with a dot are shown.
    pub hidden: bool,
    pub filter: String,
}

pub struct Folder {
    /// Everything in it, in the order in which it is shown.
    items: Vec<Item>,
    /// The places of what is shown.
    shown: Vec<usize>,
    /// Whether there is more than could be listed.
    pub cut: bool,
    pub read_only: bool,
    /// Counts only what is shown, like `top`.
    pub selected: usize,
    /// The first one on the screen.
    pub top: usize,
}

impl Folder {
    pub fn new(items: Vec<Item>, cut: bool, read_only: bool) -> Self {
        Self {
            shown: (0..items.len()).collect(),
            items,
            cut,
            read_only,
            selected: 0,
            top: 0,
        }
    }

    /// Applies an arrangement, and selects this name. If it isn't shown, the selection stays where it
    /// is on the screen.
    pub fn arrange(&mut self, how: &Arrangement, name: Option<&OsStr>) {
        self.items.sort_by_cached_key(|item| {
            let entry = &item.entry;
            let (number, text) = match how.sort {
                Sort::Name => (0, String::new()),
                Sort::Modified => (entry.modified, String::new()),
                Sort::Size => (entry.size as i64, String::new()),
                Sort::Extension => {
                    let extension = entry.name.rsplit_once('.');
                    (0, extension.map_or("", |(_, end)| end).to_lowercase())
                }
            };
            (number, text, entry.name.to_lowercase(), item.name.clone())
        });
        if how.reversed {
            self.items.reverse();
        }
        self.items.sort_by_key(|item| Reverse(item.is_folder()));
        let is_shown = |item: &Item| {
            (how.hidden || !item.entry.name.starts_with('.')) && item.matches(&how.filter)
        };
        let shown = self.items.iter().enumerate();
        let shown = shown.filter(|(_, item)| is_shown(item));
        self.shown = shown.map(|(place, _)| place).collect();
        let place = name.and_then(|name| self.shown().position(|item| item.name == name));
        self.selected = place.unwrap_or(self.selected).min(self.last());
    }

    /// Everything, shown or not.
    pub fn items(&self) -> impl Iterator<Item = &Item> {
        self.items.iter()
    }

    pub fn shown(&self) -> impl ExactSizeIterator<Item = &Item> {
        self.shown.iter().map(|place| &self.items[*place])
    }

    /// The place of the last one that is shown, or 0.
    pub fn last(&self) -> usize {
        self.shown.len().saturating_sub(1)
    }

    pub fn selected(&self) -> Option<&Item> {
        self.shown().nth(self.selected)
    }

    /// Whether something with this name is in it, shown or not.
    pub fn has(&self, name: &OsStr) -> bool {
        self.items.iter().any(|item| item.name == name)
    }

    /// Selects the next match after the selected one, or before it. Goes on at the other end.
    pub fn find(&mut self, text: &str, backwards: bool) -> bool {
        let count = self.shown.len();
        let place = |step| match backwards {
            true => (self.selected + count - step) % count,
            false => (self.selected + step) % count,
        };
        let matches = |place: &usize| self.items[self.shown[*place]].matches(text);
        let found = (1..=count).map(place).find(matches);
        self.selected = found.unwrap_or(self.selected);
        found.is_some()
    }
}

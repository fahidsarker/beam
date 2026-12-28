//! Draws the view as lines of text, for a screen of any size.

use unicode_width::UnicodeWidthStr;

use super::folder::{Folder, Item};
use super::view::{Clipboard, Content, Mode, Preview, Purpose, Side, State, Tab, View};
use crate::cli::screen::{Span, Style, clean, cut, fit, scroll, wrap};
use crate::cli::{ago, count, readable_size};
use crate::protocol::{Entry, EntryKind};

type Line = Vec<Span>;

const KEYS: &[(&str, &str)] = &[
    (
        "h j k l, arrows",
        "Move. l and Right open a folder, h and Left leave it",
    ),
    ("gg, G", "Go to the first or last one"),
    ("Page Up/Down, Ctrl+B/F", "Move by a page"),
    ("Ctrl+U/D", "Move by half a page"),
    ("J, K", "Move the preview"),
    (
        "Enter",
        "Open a folder, or download a file into the folder of tab 2",
    ),
    ("1, 2, Tab", "Switch between the peer and this device"),
    ("", ""),
    ("Space", "Mark, or unmark"),
    ("v", "Mark a range, until v or Esc"),
    (
        "Ctrl+A, Ctrl+R",
        "Mark all, or the ones that are not marked",
    ),
    ("Esc", "Remove the marks, then the filter"),
    ("", ""),
    (
        "y",
        "Copy. Then go to the other tab and paste, to download or upload",
    ),
    ("x", "Move. Then paste in another folder of the same mount"),
    ("p", "Paste into the open folder. Nothing is replaced"),
    (
        "P",
        "Paste, replace files with the same name, and merge folders",
    ),
    ("Y, X", "Forget what y or x was pressed on"),
    ("d, D", "Delete for good, after a question"),
    ("a", "Create a folder"),
    ("r", "Rename"),
    ("", ""),
    ("/, n, N", "Find a name, then the next or previous one"),
    ("f", "Only show names with this text"),
    (".", "Show or hide names that start with a dot"),
    (
        ", then a m s e",
        "Sort by name, time, size or extension. Upper case reverses it",
    ),
    ("F5", "Load everything again"),
    ("", ""),
    ("w", "Show the transfers. There, x stops one"),
    ("~, F1", "Show this help"),
    ("q, Ctrl+C", "Leave"),
];

impl View {
    /// The lines on a screen of this size.
    pub fn draw(&mut self, width: usize, height: usize) -> Vec<Line> {
        if width == 0 || height == 0 {
            return Vec::new();
        }
        let mut bottom = self.bottom(width);
        // Questions and problems can be long, but something else has to stay visible.
        bottom.truncate((height / 2).max(1));
        let top = usize::from(height > 1);
        let rows = height - top - bottom.len();
        self.rows = rows.max(1);
        let mut lines = Vec::new();
        if top == 1 {
            lines.push(self.header(width));
        }
        lines.extend(match self.mode {
            Mode::Help(first) => {
                let most = KEYS.len().saturating_sub(rows);
                self.mode = Mode::Help(first.min(most));
                help(first.min(most), width, rows)
            }
            Mode::Transfers(selected) => self.transfer_lines(selected, width, rows),
            _ => self.columns(width, rows),
        });
        lines.extend(bottom);
        lines
    }

    fn header(&self, width: usize) -> Line {
        let mut line = Row::new(width);
        for (number, side) in [(1, Side::Peer), (2, Side::Here)] {
            let name = match side {
                Side::Peer => &self.peer,
                Side::Here => "this device",
            };
            let style = if side == self.active {
                Style::Selected
            } else {
                Style::Dim
            };
            line.push(&format!(" {number} {name} "), style);
        }
        let tab = self.tab();
        let mut notes = String::new();
        if tab.open.as_ref().is_some_and(|open| open.read_only) {
            notes.push_str("  read-only");
        }
        if !tab.how.filter.is_empty() {
            notes.push_str(&format!("  filter: {}", clean(&tab.how.filter)));
        }
        let mut path = clean(&tab.path.to_string_lossy());
        if path.is_empty() {
            path = "mounts".into();
        }
        // The end matters most.
        while path.width() + 1 + notes.width() > line.left
            && let Some((_, rest)) = path.trim_start_matches("…/").split_once('/')
            && !rest.is_empty()
        {
            path = format!("…/{rest}");
        }
        line.push(&format!(" {path}"), Style::Bold);
        line.push(&notes, Style::Marked);
        line.spans
    }

    fn columns(&mut self, width: usize, rows: usize) -> Vec<Line> {
        // About 1:4:3, without the spaces in between.
        let (left, right) = match width {
            ..40 => (0, 0),
            40..70 => (0, width * 3 / 7),
            _ => (width / 8, width * 3 / 8),
        };
        let middle = width - left - right - usize::from(left > 0) - usize::from(right > 0);
        let parts = [
            (left, self.parent_lines(left, rows)),
            (middle, self.open_lines(middle, rows)),
            (right, self.preview_lines(right, rows)),
        ];
        let mut lines = vec![Line::new(); rows];
        for (column, part) in parts.into_iter().filter(|(column, _)| *column > 0) {
            let mut part = part.into_iter();
            for line in &mut lines {
                if !line.is_empty() {
                    line.push(Span::new(" ", Style::Plain));
                }
                let span = part.next().unwrap_or(Span::new("", Style::Plain));
                line.push(Span::new(fit(&span.text, column), span.style));
            }
        }
        lines
    }

    fn parent_lines(&mut self, width: usize, rows: usize) -> Vec<Span> {
        let parent = &mut self.tabs[self.active as usize].parent;
        parent.as_mut().map_or_else(Vec::new, |parent| {
            folder_lines(parent, width, rows, |_| false, true)
        })
    }

    fn open_lines(&mut self, width: usize, rows: usize) -> Vec<Span> {
        let Tab {
            open,
            problem,
            marks,
            how,
            ..
        } = self.tab_mut();
        match (open, problem) {
            (Some(open), _) if open.shown().len() > 0 => {
                folder_lines(open, width, rows, |item| marks.contains(&item.name), true)
            }
            (Some(_), _) if !how.filter.is_empty() => {
                message("Nothing has this in its name", width)
            }
            (Some(open), _) if open.items().next().is_some() => {
                message("Everything here is hidden. Press . to show it", width)
            }
            (Some(_), _) => message("Nothing here", width),
            (None, Some(problem)) => {
                let lines = wrap(&clean(problem), width).into_iter();
                lines.map(|line| Span::new(line, Style::Problem)).collect()
            }
            (None, None) => message("Loading…", width),
        }
    }

    fn preview_lines(&mut self, width: usize, rows: usize) -> Vec<Span> {
        let details = self.tab().selected().map(details);
        let Preview { content, top, .. } = &mut self.preview;
        let lines = match content {
            Content::Waiting => return message("Loading…", width),
            Content::Folder(folder) if folder.shown().len() == 0 => {
                return message("Nothing here", width);
            }
            Content::Folder(folder) => {
                *top = (*top).min(folder.shown().len().saturating_sub(rows));
                (folder.top, folder.selected) = (*top, *top);
                return folder_lines(folder, width, rows, |_| false, false);
            }
            Content::Text(lines) => {
                *top = (*top).min(lines.len().saturating_sub(rows));
                let lines = lines.iter().skip(*top).take(rows);
                return lines.map(|line| Span::new(line, Style::Plain)).collect();
            }
            Content::Details => details.unwrap_or_default(),
            Content::Problem(problem) => vec![clean(problem)],
        };
        let lines = lines.iter().flat_map(|line| wrap(line, width));
        let lines: Vec<_> = lines.collect();
        *top = (*top).min(lines.len().saturating_sub(rows));
        let lines = lines.into_iter().skip(*top);
        lines.map(|line| Span::new(line, Style::Plain)).collect()
    }

    /// The question, the problem or the details at the bottom of the screen.
    fn bottom(&self, width: usize) -> Vec<Line> {
        let several = |text: &str, style| {
            let lines = wrap(text, width).into_iter();
            lines.map(|line| vec![Span::new(line, style)]).collect()
        };
        match (&self.mode, &self.note) {
            (Mode::Type(input), _) => {
                let mut line = Row::new(width);
                line.push(
                    match input.purpose {
                        Purpose::Create => "New folder: ",
                        Purpose::Rename => "New name: ",
                        Purpose::Find => "Find: ",
                        Purpose::Filter => "Filter: ",
                    },
                    Style::Bold,
                );
                let mut before: String = input.text.chars().take(input.cursor).collect();
                before = clean(&before);
                // The cursor has to stay visible.
                while !before.is_empty() && before.width() + 1 > line.left {
                    before.remove(0);
                }
                line.push(&before, Style::Plain);
                let mut after = input.text.chars().skip(input.cursor);
                let at = after.next().map(|c| clean(&c.to_string()));
                line.push(
                    &at.filter(|at| !at.is_empty()).unwrap_or(" ".into()),
                    Style::Selected,
                );
                line.push(&clean(&after.collect::<String>()), Style::Plain);
                vec![line.spans]
            }
            (Mode::Delete(question), _) => several(&question.text(), Style::Problem),
            (Mode::Leave, _) => several(
                "Something is still running. Stop it and leave?   y: leave   Esc: stay",
                Style::Problem,
            ),
            (Mode::Help(_), _) => several("j, k: move   Esc: back", Style::Dim),
            (Mode::Transfers(selected), _) => {
                let failed = self.transfers.get(*selected);
                match failed.map(|transfer| &transfer.state) {
                    Some(State::Failed(problem)) => several(&clean(problem), Style::Problem),
                    _ => several("j, k: move   x: stop   Esc: back", Style::Dim),
                }
            }
            (Mode::Normal, Some((note, style))) => several(&clean(note), *style),
            (Mode::Normal, None) => vec![self.status(width)],
        }
    }

    fn status(&self, width: usize) -> Line {
        let mut line = Row::new(width);
        if self.first_key == Some(',') {
            let keys =
                "Sort by   a: name   m: time   s: size   e: extension   Upper case: reversed";
            line.push(keys, Style::Bold);
            return line.spans;
        }
        let tab = self.tab();
        let mut parts = Vec::new();
        if let (Some(open), Some(item)) = (&tab.open, tab.selected()) {
            parts.push(permissions(&item.entry));
            parts.extend(size(&item.entry));
            parts.extend(modified(&item.entry));
            let more = if open.cut { "+" } else { "" };
            parts.push(format!(
                "{}/{}{more}",
                open.selected + 1,
                open.shown().len()
            ));
        }
        line.push(&parts.join("  "), Style::Plain);
        let mut parts = Vec::new();
        if !tab.marks.is_empty() {
            parts.push(format!("{} marked", tab.marks.len()));
        }
        if let Some(Clipboard { paths, is_move, .. }) = &self.clipboard {
            let what = if *is_move { "to move" } else { "copied" };
            parts.push(format!("{} {what}", paths.len()));
        }
        let active = self.active_transfers().count();
        if active > 0 {
            let progress = self.active_transfers().find_map(|t| t.job.progress.text());
            let progress = progress.map_or_else(String::new, |text| format!(": {text}"));
            parts.push(format!(
                "{}{progress}",
                count(active, "transfer", "transfers")
            ));
        }
        for part in parts {
            line.push(&format!("  {part}"), Style::Marked);
        }
        line.push("   ~: help", Style::Dim);
        line.spans
    }

    fn transfer_lines(&self, selected: usize, width: usize, rows: usize) -> Vec<Line> {
        if self.transfers.is_empty() {
            return filled(message("No transfers yet", width), width, rows);
        }
        let first = scroll(0, selected, self.transfers.len(), rows.max(1));
        let shown = self.transfers.iter().enumerate().skip(first).take(rows);
        let lines = shown.map(|(place, transfer)| {
            let (state, style) = match &transfer.state {
                State::Waiting => ("waiting".into(), Style::Dim),
                State::Running => {
                    let progress = transfer.job.progress.text();
                    (progress.unwrap_or("starting".into()), Style::Plain)
                }
                State::Stopped => ("stopped".into(), Style::Dim),
                State::Done(done) => (clean(done), Style::Plain),
                State::Failed(_) => ("failed".into(), Style::Problem),
            };
            let line = match transfer.state {
                State::Done(_) => format!(" {state}"),
                _ => format!(" {}: {state}", transfer.what),
            };
            let style = if place == selected {
                Style::Selected
            } else {
                style
            };
            Span::new(line, style)
        });
        filled(lines.collect(), width, rows)
    }
}

/// One line that is filled from the left. What doesn't fit is cut.
struct Row {
    spans: Line,
    left: usize,
}

impl Row {
    fn new(width: usize) -> Self {
        Self {
            spans: Vec::new(),
            left: width,
        }
    }

    fn push(&mut self, text: &str, style: Style) {
        let text = cut(text, self.left);
        self.left -= text.width();
        self.spans.push(Span::new(text, style));
    }
}

/// Fills a part of the screen, so that nothing from before stays visible.
fn filled(spans: Vec<Span>, width: usize, rows: usize) -> Vec<Line> {
    let mut spans = spans.into_iter();
    let line = |_| {
        let span = spans.next().unwrap_or(Span::new("", Style::Plain));
        vec![Span::new(fit(&span.text, width), span.style)]
    };
    (0..rows).map(line).collect()
}

fn help(first: usize, width: usize, rows: usize) -> Vec<Line> {
    let lines = KEYS.iter().skip(first).map(|(keys, what)| {
        let line = format!(" {keys:<24}{what}");
        Span::new(line, Style::Plain)
    });
    filled(lines.take(rows).collect(), width, rows)
}

fn message(text: &str, width: usize) -> Vec<Span> {
    let lines = wrap(text, width).into_iter();
    lines.map(|line| Span::new(line, Style::Dim)).collect()
}

fn folder_lines(
    folder: &mut Folder,
    width: usize,
    rows: usize,
    is_marked: impl Fn(&Item) -> bool,
    shows_selected: bool,
) -> Vec<Span> {
    if rows == 0 {
        return Vec::new();
    }
    let count = folder.shown().len();
    folder.top = scroll(folder.top, folder.selected, count, rows);
    let shown = folder.shown().enumerate().skip(folder.top).take(rows);
    let lines = shown.map(|(place, item)| {
        let entry = &item.entry;
        let is_marked = is_marked(item);
        let mark = if is_marked { '*' } else { ' ' };
        let slash = if item.is_folder() { "/" } else { "" };
        let name = format!("{mark}{}{slash}", clean(&entry.name));
        let note = match (entry.can_open, entry.read_only) {
            (false, _) if entry.kind == EntryKind::Folder => "unavailable".into(),
            (_, true) => "read-only".into(),
            _ => size(entry).unwrap_or_default(),
        };
        // The name matters more than what is next to it.
        let line = match width.checked_sub(note.len() + 1) {
            Some(space) if width >= 24 && !note.is_empty() => {
                format!("{} {note}", fit(&name, space))
            }
            _ => name,
        };
        let style = match entry.kind {
            _ if shows_selected && place == folder.selected => Style::Selected,
            _ if is_marked => Style::Marked,
            _ if !entry.can_open => Style::Dim,
            EntryKind::Folder => Style::Folder,
            EntryKind::Link => Style::Link,
            _ => Style::Plain,
        };
        Span::new(fit(&line, width), style)
    });
    lines.collect()
}

/// Everything that is known about something, for the preview.
fn details(item: &Item) -> Vec<String> {
    let entry = &item.entry;
    let kind = match entry.kind {
        EntryKind::Folder => "Folder",
        EntryKind::File => "File",
        EntryKind::Link => "Link",
        EntryKind::Other => "Neither a file nor a folder",
    };
    let mut lines = vec![clean(&entry.name), String::new(), kind.into()];
    if let Some(link) = &entry.link {
        lines.push(format!("Leads to {}", clean(&link.target)));
    }
    if !entry.can_open {
        lines.push("Can't be opened".into());
    }
    lines.extend(size(entry));
    lines.extend(modified(entry).map(|time| format!("Changed {time}")));
    lines.push(permissions(entry));
    lines
}

/// Only for files, because that of a folder says nothing about what is in it.
fn size(entry: &Entry) -> Option<String> {
    (entry.kind == EntryKind::File).then(|| readable_size(entry.size))
}

fn modified(entry: &Entry) -> Option<String> {
    (entry.modified != 0).then(|| ago(Some(entry.modified)))
}

/// Like `-rw-r--r--`.
fn permissions(entry: &Entry) -> String {
    let kind = match entry.kind {
        EntryKind::Folder => 'd',
        EntryKind::File => '-',
        EntryKind::Link => 'l',
        EntryKind::Other => '?',
    };
    let rights = "rwxrwxrwx".chars().enumerate();
    let rights = rights.map(|(place, right)| match entry.mode >> (8 - place) & 1 {
        1 => right,
        _ => '-',
    });
    [kind].into_iter().chain(rights).collect()
}

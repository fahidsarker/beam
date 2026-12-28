//! The terminal while it shows a view, and text that fits on it.

use std::io::{self, Write, stdout};
use std::ops::Range;
use std::panic;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result};
use crossterm::event::{Event, KeyCode, poll, read};
use crossterm::style::{Attribute, Color, Print, SetAttribute, SetForegroundColor};
use crossterm::terminal::{self, Clear, ClearType};
use crossterm::{cursor, execute, queue};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// A part of a line that looks the same everywhere.
#[derive(Clone, Debug, PartialEq)]
pub struct Span {
    pub text: String,
    pub style: Style,
}

impl Span {
    pub fn new(text: impl Into<String>, style: Style) -> Self {
        let text = text.into();
        Self { text, style }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    Plain,
    Dim,
    Bold,
    Selected,
    Folder,
    Link,
    Marked,
    Problem,
}

/// The terminal while it shows a view. Dropping it brings back what was there before.
pub struct Screen(());

static IS_OPEN: AtomicBool = AtomicBool::new(false);

impl Screen {
    pub fn open() -> Result<Self> {
        let owner = thread::current().id();
        let report = panic::take_hook();
        panic::set_hook(Box::new(move |panic| {
            // Otherwise the message would disappear together with the view.
            if thread::current().id() == owner {
                restore();
            }
            report(panic);
        }));
        IS_OPEN.store(true, Ordering::SeqCst);
        let screen = Self(());
        terminal::enable_raw_mode().context("can't use this terminal")?;
        execute!(
            stdout(),
            terminal::EnterAlternateScreen,
            terminal::DisableLineWrap,
            cursor::Hide
        )?;
        Ok(screen)
    }

    /// Its width and height.
    pub fn size(&self) -> Result<(usize, usize)> {
        let (width, height) = terminal::size()?;
        Ok((width.into(), height.into()))
    }

    /// Shows these lines and nothing else. They have to fit.
    pub fn show(&self, lines: &[Vec<Span>]) -> Result<()> {
        let (width, height) = self.size()?;
        let mut out = stdout().lock();
        for (row, line) in lines.iter().enumerate() {
            let mut column = 0;
            for Span { text, style } in line {
                // Terminals don't agree on the width of every character. This way, a wrong guess only
                // affects one span.
                queue!(out, cursor::MoveTo(column as u16, row as u16))?;
                set(&mut out, *style)?;
                queue!(out, Print(text), SetAttribute(Attribute::Reset))?;
                column += text.width();
            }
            if column < width {
                queue!(out, cursor::MoveTo(column as u16, row as u16))?;
                queue!(out, Clear(ClearType::UntilNewLine))?;
            }
        }
        if lines.len() < height {
            queue!(out, cursor::MoveTo(0, lines.len() as u16))?;
            queue!(out, Clear(ClearType::FromCursorDown))?;
        }
        Ok(out.flush()?)
    }
}

fn set(out: &mut impl Write, style: Style) -> Result<()> {
    let attribute = match style {
        Style::Dim => Some(Attribute::Dim),
        Style::Bold | Style::Folder => Some(Attribute::Bold),
        Style::Selected => Some(Attribute::Reverse),
        _ => None,
    };
    let color = match style {
        Style::Folder => Some(Color::Blue),
        Style::Link => Some(Color::Cyan),
        Style::Marked => Some(Color::Yellow),
        Style::Problem => Some(Color::Red),
        _ => None,
    };
    if let Some(attribute) = attribute {
        queue!(out, SetAttribute(attribute))?;
    }
    if let Some(color) = color {
        queue!(out, SetForegroundColor(color))?;
    }
    Ok(())
}

impl Drop for Screen {
    fn drop(&mut self) {
        restore();
    }
}

fn restore() {
    if IS_OPEN.swap(false, Ordering::SeqCst) {
        let _ = execute!(
            stdout(),
            cursor::Show,
            terminal::EnableLineWrap,
            terminal::LeaveAlternateScreen
        );
        let _ = terminal::disable_raw_mode();
    }
}

/// How long it can take until no more keys are read.
const LAST_KEY: Duration = Duration::from_millis(50);

/// Reads what is typed until it is dropped.
pub struct Keys {
    is_over: Arc<AtomicBool>,
    reading: Option<JoinHandle<()>>,
}

impl Keys {
    pub fn read() -> (Self, UnboundedReceiver<io::Result<Event>>) {
        let (sender, events) = unbounded_channel();
        let is_over = Arc::new(AtomicBool::new(false));
        let ends = is_over.clone();
        let reading = thread::spawn(move || {
            while !ends.load(Ordering::Relaxed) {
                let event = match poll(LAST_KEY) {
                    Ok(false) => continue,
                    Ok(true) => read(),
                    Err(error) => Err(error),
                };
                // After an error, there is nothing more to read.
                let is_last = event.is_err();
                if sender.send(event).is_err() || is_last {
                    break;
                }
            }
        });
        let reading = Some(reading);
        (Self { is_over, reading }, events)
    }
}

impl Drop for Keys {
    fn drop(&mut self) {
        self.is_over.store(true, Ordering::Relaxed);
        if let Some(reading) = self.reading.take() {
            let _ = reading.join();
        }
    }
}

/// Removes what could upset the terminal: control characters, and marks that change the direction
/// of the text after them.
pub fn clean(text: &str) -> String {
    let is_mark = |c| matches!(c, '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}');
    let clean = text.chars().filter(|c| !c.is_control() && !is_mark(*c));
    clean.collect()
}

/// Cuts a text so that it is at most `width` columns wide.
pub fn cut(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_owned();
    }
    let mut left = width.saturating_sub(1);
    let mut cut = String::new();
    for c in text.chars() {
        let size = columns(c);
        if size > left {
            break;
        }
        left -= size;
        cut.push(c);
    }
    if width > 0 {
        cut.push('…');
    }
    cut
}

/// The most columns that a character adds to a text.
fn columns(c: char) -> usize {
    match c {
        // Makes the character before it wider.
        '\u{fe0f}' => 1,
        _ => c.width().unwrap_or(0),
    }
}

/// Cuts or fills up a text so that it is exactly `width` columns wide.
pub fn fit(text: &str, width: usize) -> String {
    let mut text = cut(text, width);
    text.extend(std::iter::repeat_n(' ', width - text.width()));
    text
}

/// Splits a text into lines of at most `width` columns, at spaces if possible.
pub fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in text.split_inclusive(' ') {
        if !line.is_empty() && line.width() + word.trim_end().width() > width {
            lines.push(std::mem::take(&mut line));
        }
        for c in word.chars() {
            if !line.is_empty() && line.width() + columns(c) > width {
                lines.push(std::mem::take(&mut line));
            }
            line.push(c);
        }
    }
    lines.push(line);
    lines
        .iter()
        .map(|line| cut(line.trim_end(), width))
        .collect()
}

/// The first of `rows` lines to show from a list, so that the selected one is among them. It moves as
/// little as possible, and shows no empty lines at the end without need.
pub fn scroll(top: usize, selected: usize, count: usize, rows: usize) -> usize {
    let lowest = (selected + 1).saturating_sub(rows);
    let most = count.saturating_sub(rows);
    top.clamp(lowest, selected).min(most.max(lowest))
}

/// Which line of a list is selected, and which lines are on the screen.
#[derive(Default)]
pub struct Selection {
    pub selected: usize,
    /// The first line on the screen.
    pub top: usize,
    /// How many lines fit on the screen.
    rows: usize,
}

impl Selection {
    /// Moves in a list with this many lines, if the key does that.
    pub fn press(&mut self, key: KeyCode, count: usize) {
        let last = count.saturating_sub(1);
        let page = self.rows.max(2) - 1;
        self.selected = match key {
            KeyCode::Up => self.selected.saturating_sub(1),
            KeyCode::Down => self.selected + 1,
            KeyCode::PageUp => self.selected.saturating_sub(page),
            KeyCode::PageDown => self.selected + page,
            KeyCode::Home => 0,
            KeyCode::End => last,
            _ => self.selected,
        }
        .min(last);
    }

    /// The lines to show of a list with this many, if `rows` fit on the screen.
    pub fn shown(&mut self, count: usize, rows: usize) -> Range<usize> {
        self.rows = rows;
        self.top = scroll(self.top, self.selected, count, rows);
        self.top..count.min(self.top + rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_fits_whatever_is_in_it() {
        let texts = [
            "",
            "a b",
            "one two  three",
            "漢字かな交じり文",
            "e\u{301}e\u{301}",
            "👨‍👩‍👧 family",
            "❤\u{fe0f}❤\u{fe0f}❤\u{fe0f}",
        ];
        for text in texts {
            for width in 0..20 {
                assert!(cut(text, width).width() <= width, "{text} {width}");
                assert_eq!(fit(text, width).width(), width, "{text} {width}");
                let lines = wrap(text, width);
                assert!(lines.iter().all(|line| line.width() <= width));
            }
        }
        assert_eq!(wrap("one two three", 8), ["one two", "three"]);
        assert_eq!(
            wrap("one twothree four", 5),
            ["one", "twoth", "ree", "four"]
        );
        assert_eq!(cut("漢字", 4), "漢字");
        assert_eq!(cut("漢字", 3), "漢…");
        assert_eq!(cut("漢字", 0), "");
    }
}

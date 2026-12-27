//! `history` and `cleanup`.

use std::io::{IsTerminal, Write, stdin, stdout};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use clap::{Args, Subcommand};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, poll, read};
use crossterm::style::{Attribute, Print, SetAttribute};
use crossterm::terminal::{self, Clear, ClearType};
use crossterm::{cursor, execute, queue};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::{ago, confirm, count, print_json, readable_size};
use crate::config::{Home, Size};
use crate::control::{Ask, Connection};
use crate::db::Status;
use crate::history::{Delivery, Entry, Filter};
use crate::node::Node;
use crate::{cleanup, util};

#[derive(Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct History {
    #[command(subcommand)]
    action: Option<Action>,
    /// Only list items sent to or received from this peer
    #[arg(long, value_name = "NAME")]
    peer: Option<String>,
    /// Only list items with this status
    #[arg(long)]
    status: Option<Status>,
    /// How many items to list. 20 if there is no other option
    #[arg(short = 'n', long)]
    lines: Option<u32>,
    /// Print as JSON. Times are in milliseconds since 1970
    #[arg(long)]
    json: bool,
}

#[derive(Subcommand)]
enum Action {
    /// Keep what is synced, sent and received from now on
    On {
        /// How much to keep, like 250MB or 1GB. The oldest items are removed first
        #[arg(long)]
        size: Option<Size>,
    },
    /// Stop keeping new items. What is there stays
    Off,
    /// Delete the whole history
    Clear {
        /// Don't ask
        #[arg(long)]
        yes: bool,
    },
}

pub async fn run(home: &Home, history: History) -> Result<()> {
    let node = Node::open(home)?;
    match history.action {
        Some(Action::On { size }) => turn_on(home, &node, size),
        Some(Action::Off) => turn_off(&node),
        Some(Action::Clear { yes }) => clear(&node, yes),
        None => {
            let is_plain = history.json
                || history.peer.is_some()
                || history.status.is_some()
                || history.lines.is_some();
            if is_plain || !stdin().is_terminal() || !stdout().is_terminal() {
                list(&node, &history)
            } else {
                choose(home, &node).await
            }
        }
    }
}

fn turn_on(home: &Home, node: &Node, size: Option<Size>) -> Result<()> {
    ensure!(
        size != Some(Size(0)),
        "a history needs some space. To stop keeping one, run: beam history off"
    );
    let (before, _) = node.store.history_use()?;
    let switches = node.store.start_history(size.map(|size| size.0))?;
    let (after, _) = node.store.history_use()?;
    println!(
        "The history is on and holds up to {}. It is only on this device, in {}, and not encrypted.",
        Size(switches.history_size),
        home.dir().display()
    );
    println!("Files that you send or receive by hand are listed, but not copied into it.");
    let removed = before.saturating_sub(after) as usize;
    if removed > 0 {
        println!(
            "Removed {} to fit.",
            count(removed, "old entry", "old entries")
        );
    }
    Ok(())
}

fn turn_off(node: &Node) -> Result<()> {
    node.store.stop_history()?;
    println!("Nothing new is kept.");
    let (entries, used) = node.store.history_use()?;
    if entries > 0 {
        println!(
            "{} ({}) are still there. Delete them with: beam history clear",
            count(entries as usize, "entry", "entries"),
            readable_size(used)
        );
    }
    Ok(())
}

fn clear(node: &Node, yes: bool) -> Result<()> {
    if !yes {
        let (entries, _) = node.store.history_use()?;
        let entries = count(entries as usize, "entry", "entries");
        println!("This deletes the whole history, {entries}.");
        println!("Files you received stay where you saved them.");
        if !confirm()? {
            return Ok(());
        }
    }
    let deleted = node.store.clear_history()?;
    node.db.shrink()?;
    println!("Deleted {}.", count(deleted, "entry", "entries"));
    Ok(())
}

fn explain_empty(node: &Node) -> Result<()> {
    if node.db.switches()?.history {
        println!("Nothing to show yet.");
    } else {
        println!("There is no history. Start one with: beam history on");
    }
    Ok(())
}

fn list(node: &Node, history: &History) -> Result<()> {
    let entries = node.store.entries(&Filter {
        peer: history.peer.as_deref(),
        status: history.status,
        limit: Some(history.lines.unwrap_or(20)),
    })?;
    if history.json {
        return print_json(&entries);
    }
    if entries.is_empty() {
        return explain_empty(node);
    }
    let rows: Vec<_> = entries.iter().map(|entry| (peers(entry), entry)).collect();
    let width = rows.iter().map(|(peers, _)| peers.len()).max().unwrap_or(0);
    let width = width.max(4);
    println!(
        "{:<15}  {:<width$}  {:<5}  {:<8}  ITEM",
        "TIME", "PEER", "KIND", "SIZE"
    );
    for (peers, entry) in rows {
        println!(
            "{:<15}  {peers:<width$}  {:<5}  {:<8}  {} [{}]",
            ago(Some(entry.time)),
            entry.kind,
            readable_size(entry.size),
            cut(&title(entry), 60),
            clean(&status(entry)),
        );
    }
    Ok(())
}

/// Like `to laptop` or `from phone`.
fn peers(entry: &Entry) -> String {
    if !entry.own {
        let from = entry.from.as_deref().unwrap_or("a removed peer");
        return format!("from {from}");
    }
    let names: Vec<_> = entry.to.iter().map(|to| to.peer.as_str()).collect();
    match names[..] {
        [] if entry.manual => "to a removed peer".into(),
        [] => "copied here".into(),
        _ => format!("to {}", names.join(", ")),
    }
}

/// What became of it. Says which peer is meant if there are several.
fn status(entry: &Entry) -> String {
    let with = |status: &str, reason: &Option<String>| match reason {
        Some(reason) => format!("{status}: {reason}"),
        None => status.to_owned(),
    };
    let text = match &entry.to[..] {
        _ if !entry.own && entry.problem.is_some() => with("failed", &entry.problem),
        _ if !entry.own => "received".into(),
        [] => "not sent".into(),
        [Delivery { status, reason, .. }] => with(status, reason),
        several if several.iter().all(|to| to.status == "sent") => "sent".into(),
        several => {
            let each = several
                .iter()
                .map(|to| format!("{} {}", to.peer, with(&to.status, &to.reason)));
            each.collect::<Vec<_>>().join("; ")
        }
    };
    if entry.manual {
        format!("by hand, {text}")
    } else {
        text
    }
}

/// The first line of a text, or the name of the files.
fn title(entry: &Entry) -> String {
    let text = entry.preview.as_ref().or(entry.name.as_ref());
    clean(text.unwrap_or(&entry.kind))
}

/// Removes what could upset the terminal: control characters, and marks that change the direction
/// of the text after them.
fn clean(text: &str) -> String {
    let is_mark = |c| matches!(c, '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}');
    let clean = text.chars().filter(|c| !c.is_control() && !is_mark(*c));
    clean.collect()
}

/// Cuts a text so that it is at most `width` columns wide.
fn cut(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_owned();
    }
    let mut left = width.saturating_sub(1);
    let mut cut = String::new();
    for c in text.chars() {
        let size = c.width().unwrap_or(0);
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

/// The list to choose from. Doesn't know about the terminal, so that it can be tested.
struct Picker {
    entries: Vec<Entry>,
    selected: usize,
    /// The first entry on the screen.
    top: usize,
    /// How many entries fit on the screen.
    rows: usize,
    /// Why the last choice didn't work.
    problem: Option<String>,
}

/// What to do after a key was pressed.
#[derive(Debug, PartialEq, Eq)]
enum Step {
    Stay,
    Leave,
    /// Copy the entry with this ID.
    Copy(String),
}

const HELP: &str = "Up/Down: choose   Enter: copy   Esc: leave";

impl Picker {
    fn new(entries: Vec<Entry>) -> Self {
        Self {
            entries,
            selected: 0,
            top: 0,
            rows: 1,
            problem: None,
        }
    }

    fn press(&mut self, key: KeyEvent) -> Step {
        self.problem = None;
        let last = self.entries.len().saturating_sub(1);
        let page = self.rows.max(2) - 1;
        self.selected = match key.code {
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                return Step::Leave;
            }
            KeyCode::Esc | KeyCode::Char('q') => return Step::Leave,
            KeyCode::Enter => {
                let chosen = self.entries.get(self.selected);
                return chosen.map_or(Step::Stay, |entry| Step::Copy(entry.id.clone()));
            }
            KeyCode::Up => self.selected.saturating_sub(1),
            KeyCode::Down => self.selected + 1,
            KeyCode::PageUp => self.selected.saturating_sub(page),
            KeyCode::PageDown => self.selected + page,
            KeyCode::Home => 0,
            KeyCode::End => last,
            _ => self.selected,
        }
        .min(last);
        Step::Stay
    }

    /// Shows the current history. The same entry stays selected, if it is still there.
    fn refresh(&mut self, entries: Vec<Entry>) {
        let find = |id: &str| entries.iter().position(|entry| entry.id == id);
        let selected = self.entries.get(self.selected);
        let place = selected.and_then(|entry| find(&entry.id));
        // It also stays at the same height on the screen.
        let above = self.selected.saturating_sub(self.top);
        let last = entries.len().saturating_sub(1);
        self.selected = place.unwrap_or(self.selected).min(last);
        self.top = self.selected.saturating_sub(above);
        self.entries = entries;
    }

    /// The lines on a screen of this size, and which of them is selected.
    fn draw(&mut self, width: usize, height: usize) -> (Vec<String>, usize) {
        // The last line is for help and problems, if there is space.
        let has_footer = height > 1;
        self.rows = (height - usize::from(has_footer)).max(1);
        let lowest = (self.selected + 1).saturating_sub(self.rows);
        let most = self.entries.len().saturating_sub(self.rows);
        self.top = self.top.clamp(lowest, self.selected).min(most.max(lowest));
        let shown = self.entries.iter().skip(self.top).take(self.rows);
        let shown: Vec<_> = shown.collect();
        let peers_width = shown.iter().map(|entry| peers(entry).len()).max();
        let peers_width = peers_width.unwrap_or(0).min(24);
        let mut lines: Vec<_> = shown
            .iter()
            .map(|entry| cut(&line(entry, width, peers_width), width))
            .collect();
        if has_footer {
            lines.resize(self.rows, String::new());
            lines.push(cut(&clean(self.problem.as_deref().unwrap_or(HELP)), width));
        }
        (lines, self.selected - self.top)
    }
}

/// The narrowest screen that has space for all details.
const WIDE: usize = 70;

fn line(entry: &Entry, width: usize, peers_width: usize) -> String {
    let peers = cut(&peers(entry), peers_width);
    let title = title(entry);
    if width < WIDE {
        return format!("{peers:<peers_width$}  {title}");
    }
    format!(
        "{:<14}  {peers:<peers_width$}  {:<5}  {:<8}  {title}",
        ago(Some(entry.time)),
        entry.kind,
        readable_size(entry.size),
    )
}

/// The terminal while it shows the picker. Dropping it brings back what was there before.
struct Screen;

impl Screen {
    fn open() -> Result<Self> {
        terminal::enable_raw_mode().context("can't use this terminal")?;
        let screen = Self;
        execute!(
            stdout(),
            terminal::EnterAlternateScreen,
            terminal::DisableLineWrap,
            cursor::Hide
        )?;
        Ok(screen)
    }

    fn show(&self, picker: &mut Picker) -> Result<()> {
        let (width, height) = terminal::size()?;
        let (lines, selected) = picker.draw(width.into(), height.into());
        let mut out = stdout().lock();
        for (row, line) in lines.iter().enumerate() {
            queue!(out, cursor::MoveTo(0, row as u16))?;
            if row == selected {
                // The whole line, so that it is easy to see.
                let space = usize::from(width).saturating_sub(line.width());
                let line = format!("{line}{}", " ".repeat(space));
                queue!(out, SetAttribute(Attribute::Reverse), Print(line))?;
                queue!(out, SetAttribute(Attribute::Reset))?;
            } else {
                queue!(out, Print(line), Clear(ClearType::UntilNewLine))?;
            }
        }
        queue!(out, Clear(ClearType::FromCursorDown))?;
        Ok(out.flush()?)
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = execute!(
            stdout(),
            cursor::Show,
            terminal::EnableLineWrap,
            terminal::LeaveAlternateScreen
        );
        let _ = terminal::disable_raw_mode();
    }
}

/// How often to look for new items while no key is pressed.
const LOOK_EVERY: Duration = Duration::from_millis(500);

/// Lets the user pick an entry, and copies it.
async fn choose(home: &Home, node: &Node) -> Result<()> {
    let entries = || node.store.entries(&Filter::default());
    let mut version = node.db.version()?;
    let mut picker = Picker::new(entries()?);
    if picker.entries.is_empty() {
        return explain_empty(node);
    }
    let screen = Screen::open()?;
    let copied = loop {
        screen.show(&mut picker)?;
        if poll(LOOK_EVERY)?
            && let Event::Key(key) = read()?
            && key.kind != KeyEventKind::Release
        {
            match picker.press(key) {
                Step::Stay => {}
                Step::Leave => return Ok(()),
                Step::Copy(id) => match pick(home, &id).await {
                    Ok(()) => break title(&picker.entries[picker.selected]),
                    Err(error) => picker.problem = Some(format!("{error:#}")),
                },
            }
        }
        let current = node.db.version()?;
        if current != version {
            version = current;
            picker.refresh(entries()?);
        }
    };
    drop(screen);
    println!("Copied: {}", cut(&copied, 60));
    Ok(())
}

/// Puts an entry on the clipboard. The background program does that, so that it knows that it
/// isn't a new copy.
pub async fn pick(home: &Home, id: &str) -> Result<()> {
    let mut connection = Connection::open(home)
        .await?
        .context("beam isn't running. Start it with: beam start")?;
    connection.send(&Ask::Pick { id: id.into() }).await?;
    let picked: Result<(), String> = connection.receive().await?;
    picked.map_err(anyhow::Error::msg)
}

pub fn cleanup(home: &Home) -> Result<()> {
    let node = Node::open(home)?;
    let before = util::file_size(&home.database());
    let tidied = cleanup::run(&node)?;
    let freed = before.saturating_sub(util::file_size(&home.database()));
    println!(
        "Gave up on {}, and removed {}. The database is {} smaller.",
        count(tidied.expired, "unsent item", "unsent items"),
        count(tidied.stray_files, "stray file", "stray files"),
        readable_size(freed)
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(number: usize, text: &str) -> Entry {
        Entry {
            id: format!("item{number}"),
            time: util::now_ms(),
            own: false,
            from: Some("laptop".into()),
            to: Vec::new(),
            manual: false,
            kind: "text".into(),
            name: None,
            preview: Some(text.into()),
            size: 5,
            kept: true,
            problem: None,
        }
    }

    fn picker(count: usize) -> Picker {
        let entries = (0..count).map(|number| entry(number, &format!("text {number}")));
        Picker::new(entries.collect())
    }

    fn press(picker: &mut Picker, code: KeyCode) -> Step {
        picker.press(KeyEvent::from(code))
    }

    /// The texts on a small screen, with a mark on the selected one.
    fn screen(picker: &mut Picker, height: usize) -> Vec<String> {
        let (lines, selected) = picker.draw(40, height);
        let lines = lines.into_iter().enumerate().map(|(row, line)| {
            let text = line.replace("from laptop  ", "");
            format!("{}{text}", if row == selected { ">" } else { "" })
        });
        lines.collect()
    }

    #[test]
    fn keys_move_the_selection_and_the_list_follows() {
        let mut picker = picker(5);
        assert_eq!(screen(&mut picker, 4)[..3], [">text 0", "text 1", "text 2"]);
        press(&mut picker, KeyCode::Up);
        for _ in 0..3 {
            press(&mut picker, KeyCode::Down);
        }
        assert_eq!(screen(&mut picker, 4)[..3], ["text 1", "text 2", ">text 3"]);
        press(&mut picker, KeyCode::PageUp);
        assert_eq!(screen(&mut picker, 4)[..3], [">text 1", "text 2", "text 3"]);
        for _ in 0..3 {
            press(&mut picker, KeyCode::PageDown);
        }
        assert_eq!(screen(&mut picker, 4)[..3], ["text 2", "text 3", ">text 4"]);
        press(&mut picker, KeyCode::Home);
        assert_eq!(screen(&mut picker, 4)[0], ">text 0");
        press(&mut picker, KeyCode::End);
        assert_eq!(
            press(&mut picker, KeyCode::Enter),
            Step::Copy("item4".into())
        );

        assert_eq!(press(&mut picker, KeyCode::Esc), Step::Leave);
        assert_eq!(press(&mut picker, KeyCode::Char('q')), Step::Leave);
        assert_eq!(press(&mut picker, KeyCode::Char('c')), Step::Stay);
        let interrupt = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(picker.press(interrupt), Step::Leave);
    }

    #[test]
    fn the_screen_can_have_any_size() {
        let mut picker = picker(5);
        press(&mut picker, KeyCode::End);
        // Larger than the list: nothing is scrolled out of sight.
        let large = screen(&mut picker, 9);
        assert_eq!(large.len(), 9);
        assert_eq!((&large[0][..], &large[4][..]), ("text 0", ">text 4"));
        assert_eq!(screen(&mut picker, 2)[0], ">text 4");
        assert_eq!(screen(&mut picker, 1), [">text 4"]);
        for width in 0..100 {
            for height in 0..4 {
                let (lines, _) = picker.draw(width, height);
                assert!(lines.iter().all(|line| line.width() <= width), "{width}");
                assert!(lines.len() <= height.max(1));
            }
        }
        picker.refresh(Vec::new());
        assert_eq!(press(&mut picker, KeyCode::Enter), Step::Stay);
        press(&mut picker, KeyCode::Down);
        assert_eq!(picker.draw(40, 3).0.len(), 3);
    }

    #[test]
    fn stored_text_cannot_upset_the_screen() {
        let nasty = "a\x1b[2Jb\u{202e}c\u{9b}d\r\n";
        assert_eq!(title(&entry(0, nasty)), "a[2Jbcd");
        // Each of these takes two columns.
        let wide = "漢字かな交じり文".repeat(20);
        let mut picker = Picker::new(vec![entry(0, &wide)]);
        for width in [40, 41, 100] {
            let (lines, _) = picker.draw(width, 2);
            assert!((width - 1..=width).contains(&lines[0].width()), "{width}");
            assert!(lines[0].ends_with('…'));
        }
        assert_eq!(cut("漢字", 4), "漢字");
        assert_eq!(cut("漢字", 3), "漢…");
        assert_eq!(cut("漢字", 0), "");
    }

    #[test]
    fn the_same_item_stays_selected_when_others_arrive() {
        let mut picker = picker(5);
        for _ in 0..2 {
            press(&mut picker, KeyCode::Down);
        }
        screen(&mut picker, 4);
        let ids = |ids: &[usize]| {
            ids.iter()
                .map(|n| entry(*n, &format!("text {n}")))
                .collect()
        };
        picker.refresh(ids(&[7, 6, 0, 1, 2, 3, 4]));
        assert_eq!(screen(&mut picker, 4)[..3], ["text 0", "text 1", ">text 2"]);
        // Also if the list was not drawn since a key was pressed.
        for _ in 0..4 {
            press(&mut picker, KeyCode::Down);
        }
        screen(&mut picker, 4);
        press(&mut picker, KeyCode::Home);
        picker.refresh(ids(&[8, 7, 6, 0, 1, 2, 3, 4]));
        assert_eq!(screen(&mut picker, 4)[..3], [">text 7", "text 6", "text 0"]);
        // It was removed, so its place is what stays.
        press(&mut picker, KeyCode::Down);
        picker.refresh(ids(&[7, 6]));
        assert_eq!(screen(&mut picker, 4)[..2], ["text 7", ">text 6"]);
    }

    #[test]
    fn a_problem_is_shown_until_the_next_key() {
        let mut picker = picker(1);
        assert!(screen(&mut picker, 3)[2].contains("Enter: copy"));
        picker.problem = Some("its files are gone".into());
        assert_eq!(screen(&mut picker, 3)[2], "its files are gone");
        press(&mut picker, KeyCode::Down);
        assert!(screen(&mut picker, 3)[2].contains("Enter: copy"));
    }

    #[test]
    fn details_say_what_became_of_an_item() {
        let to = |peer: &str, status: &str, reason: Option<&str>| Delivery {
            peer: peer.into(),
            status: status.into(),
            reason: reason.map(str::to_owned),
        };
        let own = |to| Entry {
            own: true,
            from: None,
            to,
            ..entry(0, "x")
        };
        let sent = own(vec![to("a", "sent", None), to("b", "sent", None)]);
        assert_eq!((&peers(&sent)[..], &status(&sent)[..]), ("to a, b", "sent"));
        let mixed = own(vec![
            to("a", "sent", None),
            to("b", "waiting", Some("low battery")),
        ]);
        assert_eq!(status(&mixed), "a sent; b waiting: low battery");
        let failed = Entry {
            manual: true,
            problem: Some("the connection was interrupted".into()),
            ..entry(0, "x")
        };
        assert_eq!(peers(&failed), "from laptop");
        let expected = "by hand, failed: the connection was interrupted";
        assert_eq!(status(&failed), expected);
        assert_eq!(peers(&own(Vec::new())), "copied here");
    }
}

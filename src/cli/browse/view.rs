//! What the view shows, and what the keys do. Doesn't know about the terminal or the network, so that
//! it can be tested: it gives orders, and hears later what became of them.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::mem::take;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use tokio::sync::Notify;

use super::folder::{Arrangement, Folder, Item, Sort};
use crate::cli::screen::{Style, clean};
use crate::cli::send::Progress;
use crate::cli::{count, readable_size};
use crate::protocol::{Counted, Entry, EntryKind, FileRequest};

const ONLY_COPY: &str = "Files of this device can only be copied from here, with y";
const NO_MOUNT: &str =
    "Open a shared folder first. They can only be changed on the device that shares them";
const READ_ONLY: &str =
    "This shared folder is read-only, so nothing in it can be changed from here";
const NOT_LOADED: &str = "This folder isn't loaded yet. If that doesn't change, try F5";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Peer,
    Here,
}

/// Something to do in the background.
pub enum Order {
    List {
        side: Side,
        path: PathBuf,
        ticket: u64,
    },
    /// Only counts if nothing else is selected soon.
    Preview {
        side: Side,
        path: PathBuf,
        is_folder: bool,
        ticket: u64,
    },
    Count {
        paths: Vec<PathBuf>,
        ticket: u64,
    },
    /// Changes something on the peer. `done` says what, once it worked.
    Change {
        requests: Vec<FileRequest>,
        done: String,
    },
    Transfer {
        id: usize,
        job: Arc<Job>,
    },
}

/// What became of an order. The ticket is the one of the order, so that late answers are noticed.
pub enum News {
    Listed {
        ticket: u64,
        result: Result<Folder, Problem>,
    },
    Previewed {
        ticket: u64,
        content: Content,
    },
    Counted {
        ticket: u64,
        result: Result<Counted, String>,
    },
    Changed(Result<String, String>),
    Started(usize),
    Finished {
        id: usize,
        result: Result<String, String>,
    },
}

pub struct Problem {
    pub text: String,
    /// Whether there is no such folder any more.
    pub is_gone: bool,
}

/// What the preview shows.
pub enum Content {
    Waiting,
    /// Only what is known already, like the size.
    Details,
    Folder(Folder),
    Text(Vec<String>),
    Problem(String),
}

impl Content {
    pub fn text(text: &str) -> Self {
        let lines = text.lines();
        Self::Text(
            lines
                .map(|line| clean(&line.replace('\t', "    ")))
                .collect(),
        )
    }
}

pub struct Preview {
    /// What it is about, as it was then.
    about: Option<(Side, PathBuf, Entry)>,
    /// Whether to load it again.
    is_old: bool,
    ticket: u64,
    pub content: Content,
    /// The first line that is shown.
    pub top: usize,
}

pub struct Tab {
    pub side: Side,
    pub path: PathBuf,
    /// `None` until it is loaded.
    pub open: Option<Folder>,
    pub parent: Option<Folder>,
    /// Why the open folder can't be shown.
    pub problem: Option<String>,
    /// The names that are marked in the open folder.
    pub marks: HashSet<OsString>,
    /// Where a range starts, and what was marked before.
    range: Option<(usize, HashSet<OsString>)>,
    pub how: Arrangement,
    /// What was selected in each folder.
    places: HashMap<PathBuf, OsString>,
    /// What to select once it is there.
    wanted: Option<OsString>,
    ticket: u64,
    parent_ticket: u64,
}

impl Tab {
    fn new(side: Side, path: PathBuf) -> Self {
        Self {
            side,
            path,
            open: None,
            parent: None,
            problem: None,
            marks: HashSet::new(),
            range: None,
            how: Arrangement::default(),
            places: HashMap::new(),
            wanted: None,
            ticket: 0,
            parent_ticket: 0,
        }
    }

    pub fn selected(&self) -> Option<&Item> {
        self.open.as_ref()?.selected()
    }

    /// Shows the open folder in the current arrangement.
    fn arrange(&mut self) {
        let name = self.selected().map(|item| item.name.clone());
        if let Some(open) = &mut self.open {
            open.arrange(&self.how, name.as_deref());
        }
    }

    /// The marked items, or the selected one if there are none.
    fn chosen(&self) -> Vec<&Item> {
        match &self.open {
            Some(open) if !self.marks.is_empty() => {
                let is_marked = |item: &&Item| self.marks.contains(&item.name);
                open.items().filter(is_marked).collect()
            }
            _ => self.selected().into_iter().collect(),
        }
    }

    fn select(&mut self, to: impl FnOnce(usize) -> usize) {
        let Some(open) = &mut self.open else {
            return;
        };
        open.selected = to(open.selected).min(open.last());
        if let Some((start, before)) = &self.range {
            let (first, last) = (*start.min(&open.selected), *start.max(&open.selected));
            let range = open.shown().skip(first).take(last - first + 1);
            self.marks = before.clone();
            self.marks.extend(range.map(|item| item.name.clone()));
        }
    }

    fn unmark(&mut self) {
        self.marks.clear();
        self.range = None;
    }

    /// Why nothing can be changed in the open folder, if so.
    fn fixed(&self) -> Option<&'static str> {
        let is_read_only = self.open.as_ref().is_some_and(|open| open.read_only);
        match self.side {
            Side::Here => Some(ONLY_COPY),
            Side::Peer if self.path.as_os_str().is_empty() => Some(NO_MOUNT),
            Side::Peer => is_read_only.then_some(READ_ONLY),
        }
    }
}

/// What `y` or `x` was pressed on.
pub struct Clipboard {
    pub side: Side,
    pub paths: Vec<PathBuf>,
    pub is_move: bool,
}

pub struct Transfer {
    /// Like `photo.jpg` or `3 items`.
    pub what: String,
    pub job: Arc<Job>,
    pub state: State,
}

#[derive(Debug, PartialEq, Eq)]
pub enum State {
    Waiting,
    Running,
    Stopped,
    Done(String),
    Failed(String),
}

pub struct Job {
    pub work: Work,
    pub force: bool,
    pub progress: Progress,
    pub stop: Notify,
}

pub enum Work {
    Download { path: PathBuf, to: PathBuf },
    Upload { paths: Vec<PathBuf>, to: PathBuf },
}

/// What the keys are for right now.
#[derive(Default)]
pub enum Mode {
    #[default]
    Normal,
    Type(Input),
    Delete(Question),
    Leave,
    /// With the first line that is shown.
    Help(usize),
    /// With the selected one.
    Transfers(usize),
}

/// Whether to delete something.
pub struct Question {
    /// Like `the folder trip`.
    what: String,
    paths: Vec<PathBuf>,
    /// The files that are not in a folder.
    known: Counted,
    /// The total, once the peer counted what is in the folders.
    total: Option<Counted>,
    ticket: u64,
    links: bool,
}

impl Question {
    pub fn text(&self) -> String {
        let what = &self.what;
        let Some(total) = self.total else {
            return format!("Delete {what} for good? Counting the files…   Esc: keep");
        };
        let more = if total.more { "more than " } else { "" };
        let files = count(total.files as usize, "file", "files");
        let size = readable_size(total.size);
        let links = if self.links {
            " What links lead to stays."
        } else {
            ""
        };
        format!(
            "Delete {what} with {more}{files} ({size}) for good?{links}   y: delete   Esc: keep"
        )
    }
}

pub struct Input {
    pub purpose: Purpose,
    pub text: String,
    /// How many characters are before the cursor.
    pub cursor: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    Create,
    Rename,
    Find,
    Filter,
}

impl Input {
    fn new(purpose: Purpose) -> Self {
        Self {
            purpose,
            text: String::new(),
            cursor: 0,
        }
    }

    fn edit(&mut self, key: KeyEvent) {
        let place = |cursor| {
            let mut places = self.text.char_indices().map(|(place, _)| place);
            places.nth(cursor).unwrap_or(self.text.len())
        };
        let (before, at) = (place(self.cursor.saturating_sub(1)), place(self.cursor));
        let is_control = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('u') if is_control => {
                self.text.drain(..at);
                self.cursor = 0;
            }
            KeyCode::Char(c) if !is_control => {
                self.text.insert(at, c);
                self.cursor += 1;
            }
            KeyCode::Backspace if self.cursor > 0 => {
                self.text.remove(before);
                self.cursor -= 1;
            }
            KeyCode::Delete if at < self.text.len() => drop(self.text.remove(at)),
            KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right if at < self.text.len() => self.cursor += 1,
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.text.chars().count(),
            _ => {}
        }
    }
}

pub struct View {
    /// The name of the peer.
    pub peer: String,
    pub tabs: [Tab; 2],
    pub active: Side,
    pub preview: Preview,
    pub clipboard: Option<Clipboard>,
    pub transfers: Vec<Transfer>,
    pub mode: Mode,
    /// What to tell the user until the next key.
    pub note: Option<(String, Style)>,
    /// The first of two keys.
    pub first_key: Option<char>,
    find: String,
    /// How many lines of a folder fit on the screen.
    pub rows: usize,
    /// How many changes of the peer's files are not done yet.
    changing: usize,
    last_ticket: u64,
    orders: Vec<Order>,
    pub is_left: bool,
    /// Only if a folder is chosen here to upload into.
    pub picking: Option<Picking>,
}

/// An upload that still needs a folder.
pub struct Picking {
    /// Like `photo.jpg` or `3 items`.
    pub what: String,
    /// The folder, once it is chosen.
    pub folder: Option<PathBuf>,
}

impl View {
    pub fn new(peer: &str, path: PathBuf, here: PathBuf) -> Self {
        let mut view = Self::empty(peer, path, here);
        for side in [Side::Peer, Side::Here] {
            view.load(side);
            view.load_parent(side);
        }
        view
    }

    /// A view of the shared folders of a peer, to choose the folder that this is uploaded into. Nothing of
    /// this device is shown.
    pub fn picking(peer: &str, what: String) -> Self {
        let mut view = Self::empty(peer, PathBuf::new(), PathBuf::new());
        view.picking = Some(Picking { what, folder: None });
        view.load(Side::Peer);
        view
    }

    fn empty(peer: &str, path: PathBuf, here: PathBuf) -> Self {
        Self {
            peer: peer.into(),
            tabs: [Tab::new(Side::Peer, path), Tab::new(Side::Here, here)],
            active: Side::Peer,
            preview: Preview {
                about: None,
                is_old: false,
                ticket: 0,
                content: Content::Details,
                top: 0,
            },
            clipboard: None,
            transfers: Vec::new(),
            mode: Mode::Normal,
            note: None,
            first_key: None,
            find: String::new(),
            rows: 1,
            changing: 0,
            last_ticket: 0,
            orders: Vec::new(),
            is_left: false,
            picking: None,
        }
    }

    pub fn take_orders(&mut self) -> Vec<Order> {
        take(&mut self.orders)
    }

    pub fn tab(&self) -> &Tab {
        &self.tabs[self.active as usize]
    }

    pub fn tab_mut(&mut self) -> &mut Tab {
        &mut self.tabs[self.active as usize]
    }

    fn ticket(&mut self) -> u64 {
        self.last_ticket += 1;
        self.last_ticket
    }

    /// The transfers that are not over yet.
    pub fn active_transfers(&self) -> impl Iterator<Item = &Transfer> {
        let is_active = |t: &&Transfer| matches!(t.state, State::Waiting | State::Running);
        self.transfers.iter().filter(is_active)
    }

    pub fn stop_transfers(&self) {
        for transfer in self.active_transfers() {
            transfer.job.stop.notify_one();
        }
    }

    fn tell(&mut self, text: impl Into<String>) {
        self.note = Some((text.into(), Style::Plain));
    }

    fn warn(&mut self, text: impl Into<String>) {
        self.note = Some((text.into(), Style::Problem));
    }

    /// Lists the open folder. What is shown stays until then.
    fn load(&mut self, side: Side) {
        let ticket = self.ticket();
        let tab = &mut self.tabs[side as usize];
        tab.ticket = ticket;
        let path = tab.path.clone();
        self.orders.push(Order::List { side, path, ticket });
    }

    fn load_parent(&mut self, side: Side) {
        let ticket = self.ticket();
        let tab = &mut self.tabs[side as usize];
        tab.parent_ticket = ticket;
        if let Some(path) = tab.path.parent() {
            let path = path.to_owned();
            self.orders.push(Order::List { side, path, ticket });
        }
    }

    /// Opens another folder. What is known about it already is shown at once.
    fn go(&mut self, side: Side, path: PathBuf) {
        let previewed = take_folder(&mut self.preview, side, &path);
        let tab = &mut self.tabs[side as usize];
        if let Some(item) = tab.selected() {
            let name = item.name.clone();
            tab.places.insert(tab.path.clone(), name);
        }
        let before = std::mem::replace(&mut tab.path, path);
        let (open, parent) = (tab.open.take(), tab.parent.take());
        if tab.path.parent() == Some(&before) {
            tab.open = previewed;
            tab.parent = open;
        } else if before.parent() == Some(&tab.path) {
            tab.open = parent;
            let name = before.file_name().unwrap_or_default();
            tab.places.insert(tab.path.clone(), name.into());
        }
        tab.unmark();
        tab.wanted = None;
        tab.problem = None;
        tab.how.filter.clear();
        if let Some(open) = &mut tab.open {
            open.arrange(&tab.how, tab.places.get(&tab.path).map(OsString::as_os_str));
        }
        self.load(side);
        if self.tabs[side as usize].parent.is_none() {
            self.load_parent(side);
        } else {
            self.arrange_parent(side);
        }
    }

    fn arrange_parent(&mut self, side: Side) {
        let tab = &mut self.tabs[side as usize];
        if let Some(parent) = &mut tab.parent {
            // The folder that is open is always shown there.
            let is_hidden = |name: &OsStr| name.to_string_lossy().starts_with('.');
            let how = Arrangement {
                hidden: tab.how.hidden || tab.path.file_name().is_some_and(is_hidden),
                filter: String::new(),
                ..tab.how.clone()
            };
            parent.arrange(&how, tab.path.file_name());
        }
    }

    fn arrange_preview(&mut self) {
        let how = Arrangement {
            filter: String::new(),
            ..self.tab().how.clone()
        };
        if let Content::Folder(folder) = &mut self.preview.content {
            folder.arrange(&how, None);
        }
    }

    pub fn hear(&mut self, news: News) {
        match news {
            News::Listed { ticket, result } => self.hear_listed(ticket, result),
            News::Previewed { ticket, content } if ticket == self.preview.ticket => {
                self.preview.content = content;
                self.arrange_preview();
            }
            News::Counted { ticket, result } => match (&mut self.mode, result) {
                (Mode::Delete(question), result) if question.ticket == ticket => match result {
                    Ok(counted) => {
                        question.total = Some(Counted {
                            files: question.known.files + counted.files,
                            size: question.known.size + counted.size,
                            more: counted.more,
                        });
                    }
                    Err(problem) => {
                        self.mode = Mode::Normal;
                        self.warn(problem);
                    }
                },
                _ => {}
            },
            News::Changed(result) => {
                self.changing -= 1;
                match result {
                    Ok(done) => self.tell(done),
                    Err(problem) => self.warn(problem),
                }
                self.refresh(Side::Peer);
            }
            News::Started(id) => {
                let state = &mut self.transfers[id].state;
                if *state == State::Waiting {
                    *state = State::Running;
                }
            }
            News::Finished { id, result } => self.hear_finished(id, result),
            News::Previewed { .. } => {}
        }
        self.follow();
    }

    fn hear_listed(&mut self, ticket: u64, result: Result<Folder, Problem>) {
        let is_parent = |tab: &Tab| tab.parent_ticket == ticket;
        let mut tabs = self.tabs.iter_mut();
        let Some(tab) = tabs.find(|tab| tab.ticket == ticket || is_parent(tab)) else {
            return;
        };
        let side = tab.side;
        match result {
            Ok(folder) if is_parent(tab) => {
                tab.parent = Some(folder);
                self.arrange_parent(side);
            }
            Err(_) if is_parent(tab) => {}
            Ok(mut folder) => {
                let name = tab.wanted.take_if(|name| folder.has(name));
                let name = name.or_else(|| tab.selected().map(|item| item.name.clone()));
                let name = name.or_else(|| tab.places.get(&tab.path).cloned());
                if let Some(before) = &tab.open {
                    (folder.selected, folder.top) = (before.selected, before.top);
                }
                folder.arrange(&tab.how, name.as_deref());
                tab.marks.retain(|name| folder.has(name));
                // Its places may have changed.
                tab.range = None;
                tab.problem = None;
                tab.open = Some(folder);
            }
            Err(problem) => {
                let around = tab.path.parent().map(Path::to_owned);
                match around.filter(|_| problem.is_gone) {
                    Some(around) => self.go(side, around),
                    None if tab.open.is_none() => tab.problem = Some(problem.text.clone()),
                    None => {}
                }
                self.warn(problem.text);
            }
        }
    }

    fn hear_finished(&mut self, id: usize, result: Result<String, String>) {
        let transfer = &mut self.transfers[id];
        let (side, target) = match &transfer.job.work {
            Work::Download { to, .. } => (Side::Here, to.clone()),
            Work::Upload { to, .. } => (Side::Peer, to.clone()),
        };
        match result {
            Ok(done) => {
                transfer.state = State::Done(done.clone());
                self.tell(done);
            }
            Err(_) if transfer.state == State::Stopped => {}
            Err(problem) => {
                let note = format!("{}: {problem}", transfer.what);
                transfer.state = State::Failed(problem);
                self.warn(note);
            }
        }
        if self.tabs[side as usize].path == target {
            self.refresh(side);
        }
    }

    /// Loads everything about this side again.
    fn refresh(&mut self, side: Side) {
        self.load(side);
        self.load_parent(side);
        self.preview.is_old = true;
    }

    /// Lets the preview follow the selection.
    fn follow(&mut self) {
        let is_old = take(&mut self.preview.is_old);
        let tab = self.tab();
        let about = tab.selected().map(|item| {
            let path = tab.path.join(&item.name);
            (tab.side, path, item.entry.clone())
        });
        if about == self.preview.about && !is_old {
            return;
        }
        let is_folder = tab.selected().is_some_and(Item::is_folder);
        let ticket = self.ticket();
        let is_same = |(side, path, _): &(Side, PathBuf, Entry)| {
            let before = self.preview.about.as_ref();
            before.is_some_and(|(s, p, _)| (s, p) == (side, path))
        };
        // Otherwise it would flicker when something is loaded again.
        if !about.as_ref().is_some_and(is_same) {
            self.preview.content = Content::Details;
            self.preview.top = 0;
        }
        self.preview.ticket = ticket;
        match &about {
            Some((side, path, entry)) if entry.can_open && (is_folder || entry.size > 0) => {
                if matches!(self.preview.content, Content::Details) {
                    self.preview.content = Content::Waiting;
                }
                self.orders.push(Order::Preview {
                    side: *side,
                    path: path.clone(),
                    is_folder,
                    ticket,
                });
            }
            _ => self.preview.content = Content::Details,
        }
        self.preview.about = about;
    }

    pub fn press(&mut self, key: KeyEvent) {
        self.note = None;
        let is_control = key.modifiers.contains(KeyModifiers::CONTROL);
        if is_control && key.code == KeyCode::Char('c') {
            self.is_left = true;
            return;
        }
        match take(&mut self.mode) {
            Mode::Normal => match key.code {
                KeyCode::Char(c) if is_control => self.press_control(c),
                code => self.press_normal(code),
            },
            Mode::Type(input) => self.press_typing(input, key),
            Mode::Delete(question) => match (key.code, question.total) {
                (KeyCode::Char('y'), Some(_)) => {
                    let requests = question.paths.iter();
                    let requests = requests.map(|path| FileRequest::Delete { path: text(path) });
                    self.change(requests.collect(), format!("Deleted {}", question.what));
                    self.tab_mut().unmark();
                }
                // Only the files are still counted.
                (KeyCode::Char('y'), None) => self.mode = Mode::Delete(question),
                _ => self.tell("Nothing was deleted"),
            },
            Mode::Leave => self.is_left = key.code == KeyCode::Char('y'),
            Mode::Help(top) => match key.code {
                KeyCode::Down | KeyCode::Char('j') => self.mode = Mode::Help(top + 1),
                KeyCode::Up | KeyCode::Char('k') => self.mode = Mode::Help(top.saturating_sub(1)),
                _ => {}
            },
            Mode::Transfers(selected) => self.press_in_transfers(selected, key.code),
        }
        self.follow();
    }

    fn press_control(&mut self, c: char) {
        self.first_key = None;
        let page = self.rows.max(2) - 1;
        let can_mark = self.picking.is_none();
        let tab = self.tab_mut();
        match c {
            'u' => tab.select(|place| place.saturating_sub(page.div_ceil(2))),
            'd' => tab.select(|place| place + page.div_ceil(2)),
            'b' => tab.select(|place| place.saturating_sub(page)),
            'f' => tab.select(|place| place + page),
            'a' | 'r' if can_mark => {
                tab.range = None;
                let Some(open) = &tab.open else {
                    return;
                };
                for item in open.shown() {
                    if c == 'a' || !tab.marks.remove(&item.name) {
                        tab.marks.insert(item.name.clone());
                    }
                }
            }
            _ => {}
        }
    }

    fn press_normal(&mut self, code: KeyCode) {
        match (self.first_key.take(), code) {
            (Some('g'), KeyCode::Char('g')) => return self.tab_mut().select(|_| 0),
            (Some(','), KeyCode::Char(c)) => return self.sort(c),
            // Not a second key after all.
            _ => {}
        }
        if self.picking.is_some() {
            match code {
                KeyCode::Char('p') => return self.pick(),
                KeyCode::Char('P') => {
                    return self.tell(
                        "To replace files that are already there, leave with q and add --force to \
                         the command",
                    );
                }
                // There is nothing to mark, copy, change or switch to.
                KeyCode::Char(
                    'y' | 'Y' | 'x' | 'X' | 'd' | 'D' | 'r' | 'w' | '1' | '2' | ' ' | 'v',
                )
                | KeyCode::Tab
                | KeyCode::BackTab => return,
                _ => {}
            }
        }
        let page = self.rows.max(2) - 1;
        let tab = self.tab_mut();
        match code {
            KeyCode::Up | KeyCode::Char('k') => tab.select(|place| place.saturating_sub(1)),
            KeyCode::Down | KeyCode::Char('j') => tab.select(|place| place + 1),
            KeyCode::PageUp => tab.select(|place| place.saturating_sub(page)),
            KeyCode::PageDown => tab.select(|place| place + page),
            KeyCode::Home => tab.select(|_| 0),
            KeyCode::End | KeyCode::Char('G') => tab.select(|_| usize::MAX),
            KeyCode::Char(c @ ('g' | ',')) => self.first_key = Some(c),
            KeyCode::Char('J') => self.preview.top += 5,
            KeyCode::Char('K') => self.preview.top = self.preview.top.saturating_sub(5),
            KeyCode::Left | KeyCode::Char('h') => {
                if let Some(around) = tab.path.parent() {
                    let (side, around) = (tab.side, around.to_owned());
                    self.go(side, around);
                }
            }
            KeyCode::Right | KeyCode::Char('l') => self.enter(false),
            KeyCode::Enter => self.enter(true),
            KeyCode::Char(' ') => {
                tab.range = None;
                if let Some(name) = tab.selected().map(|item| item.name.clone()) {
                    if !tab.marks.remove(&name) {
                        tab.marks.insert(name);
                    }
                    tab.select(|place| place + 1);
                }
            }
            KeyCode::Char('v') => {
                let start = tab.open.as_ref().map_or(0, |open| open.selected);
                tab.range = match tab.range {
                    Some(_) => None,
                    None => Some((start, tab.marks.clone())),
                };
                tab.select(|place| place);
            }
            KeyCode::Esc => {
                if tab.range.is_none() && tab.marks.is_empty() {
                    tab.how.filter.clear();
                    tab.arrange();
                }
                tab.unmark();
            }
            KeyCode::Char('y') => self.copy(false),
            KeyCode::Char('x') => self.copy(true),
            KeyCode::Char('Y' | 'X') => self.clipboard = None,
            KeyCode::Char('p') => self.paste(false),
            KeyCode::Char('P') => self.paste(true),
            KeyCode::Char('d' | 'D') => self.ask_to_delete(),
            KeyCode::Char('a') => self.ask_for_name(Purpose::Create),
            KeyCode::Char('r') => self.ask_for_name(Purpose::Rename),
            KeyCode::Char('.') => {
                tab.how.hidden = !tab.how.hidden;
                self.arrange_all();
            }
            KeyCode::Char('/') => self.mode = Mode::Type(Input::new(Purpose::Find)),
            KeyCode::Char('f') => {
                let text = tab.how.filter.clone();
                self.mode = Mode::Type(Input {
                    purpose: Purpose::Filter,
                    cursor: text.chars().count(),
                    text,
                });
            }
            KeyCode::Char('n') => self.find_next(false),
            KeyCode::Char('N') => self.find_next(true),
            KeyCode::F(5) => {
                let side = self.active;
                self.refresh(side);
            }
            KeyCode::Char('1') => self.active = Side::Peer,
            KeyCode::Char('2') => self.active = Side::Here,
            KeyCode::Tab | KeyCode::BackTab => self.active = self.other(),
            KeyCode::Char('w') => {
                self.mode = Mode::Transfers(self.transfers.len().saturating_sub(1));
            }
            KeyCode::Char('~') | KeyCode::F(1) => self.mode = Mode::Help(0),
            KeyCode::Char('q') => {
                if self.changing > 0 || self.active_transfers().next().is_some() {
                    self.mode = Mode::Leave;
                } else {
                    self.is_left = true;
                }
            }
            _ => {}
        }
    }

    /// Chooses the open folder to upload into.
    fn pick(&mut self) {
        let tab = self.tab();
        // Only then is it known whether it is read-only.
        let not_loaded = tab.open.is_none().then_some(NOT_LOADED);
        if let Some(reason) = tab.fixed().or(not_loaded) {
            return self.warn(reason);
        }
        let folder = tab.path.clone();
        if let Some(picking) = &mut self.picking {
            picking.folder = Some(folder);
            self.is_left = true;
        }
    }

    fn other(&self) -> Side {
        match self.active {
            Side::Peer => Side::Here,
            Side::Here => Side::Peer,
        }
    }

    /// Applies the settings of the tab to everything that is on the screen.
    fn arrange_all(&mut self) {
        // Its places change.
        self.tab_mut().range = None;
        self.tab_mut().arrange();
        self.arrange_parent(self.active);
        self.arrange_preview();
    }

    fn sort(&mut self, c: char) {
        let sort = match c.to_ascii_lowercase() {
            'a' => Sort::Name,
            'm' => Sort::Modified,
            's' => Sort::Size,
            'e' => Sort::Extension,
            _ => return,
        };
        let how = &mut self.tab_mut().how;
        (how.sort, how.reversed) = (sort, c.is_ascii_uppercase());
        self.arrange_all();
    }

    fn find_next(&mut self, backwards: bool) {
        let text = self.find.clone();
        let open = self.tab_mut().open.as_mut();
        if !text.is_empty() && !open.is_some_and(|open| open.find(&text, backwards)) {
            self.warn(format!("Nothing here has \"{}\" in its name", clean(&text)));
        }
        self.tab_mut().select(|place| place);
    }

    /// Opens the selected folder. With `download`, a file of the peer is downloaded.
    fn enter(&mut self, download: bool) {
        let tab = self.tab();
        let Some(item) = tab.selected() else {
            return;
        };
        let (side, path) = (tab.side, tab.path.join(&item.name));
        let link = item.entry.link.as_ref();
        if !item.entry.can_open {
            let is_mount = tab.path.as_os_str().is_empty();
            self.warn(match link {
                Some(link) => format!("This link can't be opened: {}", clean(&link.target)),
                None if is_mount => {
                    "This shared folder is gone. Maybe its disk is unplugged".into()
                }
                None => "This can't be opened".into(),
            });
        } else if item.is_folder() {
            self.go(side, path);
        } else if download && self.picking.is_some() {
            self.tell("This is a file. To send into the folder that is open, press p");
        } else if download && side == Side::Peer {
            self.download(vec![path], false);
        } else if download {
            self.tell("This is on this device already. To upload it, press y, then 1, then p");
        }
    }

    /// Remembers what to copy or move.
    fn copy(&mut self, is_move: bool) {
        let tab = self.tab();
        if let Some(reason) = tab.fixed().filter(|_| is_move) {
            return self.warn(reason);
        }
        let paths = tab.chosen().into_iter();
        let paths: Vec<_> = paths.map(|item| tab.path.join(&item.name)).collect();
        if paths.is_empty() {
            return;
        }
        let side = tab.side;
        self.clipboard = Some(Clipboard {
            side,
            paths,
            is_move,
        });
        self.tab_mut().unmark();
    }

    fn paste(&mut self, force: bool) {
        let Some(clipboard) = &self.clipboard else {
            return self.tell("Nothing to paste. Press y on something first");
        };
        let (from, to) = (clipboard.side, self.active);
        let (paths, folder) = (clipboard.paths.clone(), self.tab().path.clone());
        let refused = match (from, to) {
            (_, Side::Peer) => self.tab().fixed(),
            (Side::Peer, Side::Here) if clipboard.is_move => {
                Some("Files can't be moved between devices. Copy them with y instead")
            }
            (Side::Here, Side::Here) => Some("Files can't be copied within this device from here"),
            _ => None,
        };
        let refused = refused.or(match (from, to, clipboard.is_move) {
            (Side::Peer, Side::Peer, false) => {
                Some("Files can't be copied within the other device. To move them, use x and p")
            }
            (Side::Peer, Side::Peer, true) if force => {
                Some("Moving never replaces anything. Use p instead of P")
            }
            _ => None,
        });
        if let Some(reason) = refused {
            return self.warn(reason);
        }
        match (from, to) {
            (Side::Peer, Side::Here) => self.download(paths, force),
            (Side::Here, _) => {
                let what = named(&paths);
                let work = Work::Upload { paths, to: folder };
                self.transfer(what, work, force);
            }
            (Side::Peer, Side::Peer) => {
                let done = format!("Moved {}", named(&paths));
                let requests = paths.iter().map(|from| FileRequest::Move {
                    from: text(from),
                    to: text(&folder.join(from.file_name().unwrap_or_default())),
                });
                self.change(requests.collect(), done);
                self.clipboard = None;
            }
        }
    }

    /// Downloads into the folder that is open on this device.
    fn download(&mut self, paths: Vec<PathBuf>, force: bool) {
        let to = self.tabs[Side::Here as usize].path.clone();
        for path in paths {
            let what = named(std::slice::from_ref(&path));
            let to = to.clone();
            self.transfer(what, Work::Download { path, to }, force);
        }
    }

    fn transfer(&mut self, what: String, work: Work, force: bool) {
        let job = Arc::new(Job {
            work,
            force,
            progress: Progress::default(),
            stop: Notify::new(),
        });
        let id = self.transfers.len();
        self.orders.push(Order::Transfer {
            id,
            job: job.clone(),
        });
        self.transfers.push(Transfer {
            what,
            job,
            state: State::Waiting,
        });
    }

    fn change(&mut self, requests: Vec<FileRequest>, done: String) {
        self.changing += 1;
        self.orders.push(Order::Change { requests, done });
    }

    fn ask_to_delete(&mut self) {
        let tab = self.tab();
        if let Some(reason) = tab.fixed() {
            return self.warn(reason);
        }
        let chosen = tab.chosen();
        let is_folder = |item: &&&Item| item.entry.kind == EntryKind::Folder;
        let path = |item: &&Item| tab.path.join(&item.name);
        let paths: Vec<_> = chosen.iter().map(path).collect();
        let folders: Vec<_> = chosen.iter().filter(is_folder).map(path).collect();
        let files = chosen.iter().filter(|item| !is_folder(item));
        let known = files.fold(Counted::default(), |known, item| Counted {
            files: known.files + 1,
            size: known.size + item.entry.size,
            more: false,
        });
        let is_link = |item: &&Item| item.entry.kind == EntryKind::Link;
        let links = chosen.iter().any(is_link);
        let what = match chosen[..] {
            [] => return,
            [item] => {
                let kind = match item.entry.kind {
                    EntryKind::Folder => "the folder ",
                    EntryKind::Link => "the link ",
                    _ => "",
                };
                format!("{kind}{}", clean(&item.entry.name))
            }
            _ => named(&paths),
        };
        let ticket = self.ticket();
        self.mode = Mode::Delete(Question {
            what,
            paths,
            known,
            total: folders.is_empty().then_some(known),
            ticket,
            links,
        });
        if !folders.is_empty() {
            self.orders.push(Order::Count {
                paths: folders,
                ticket,
            });
        }
    }

    fn ask_for_name(&mut self, purpose: Purpose) {
        if let Some(reason) = self.tab().fixed() {
            return self.warn(reason);
        }
        let mut input = Input::new(purpose);
        if purpose == Purpose::Rename {
            let Some(item) = self.tab().selected() else {
                return;
            };
            input.text = item.entry.name.clone();
            // Before the extension, because that rarely changes.
            let stem = Path::new(&input.text).file_stem().unwrap_or_default();
            input.cursor = match item.is_folder() {
                true => input.text.chars().count(),
                false => stem.to_string_lossy().chars().count(),
            };
        }
        self.mode = Mode::Type(input);
    }

    fn press_typing(&mut self, mut input: Input, key: KeyEvent) {
        let (purpose, is_filter) = (input.purpose, input.purpose == Purpose::Filter);
        match key.code {
            KeyCode::Esc => input.text.clear(),
            KeyCode::Enter => {}
            _ => {
                input.edit(key);
                if is_filter {
                    self.filter(&input.text);
                }
                self.mode = Mode::Type(input);
                return;
            }
        }
        match purpose {
            Purpose::Filter => self.filter(&input.text),
            Purpose::Find if !input.text.is_empty() => {
                self.find = input.text;
                self.find_next(false);
            }
            Purpose::Create | Purpose::Rename if !input.text.is_empty() => {
                self.name(purpose, &input.text);
            }
            _ => {}
        }
    }

    fn filter(&mut self, text: &str) {
        let tab = self.tab_mut();
        tab.range = None;
        tab.how.filter = text.into();
        tab.arrange();
    }

    /// Creates a folder with this name, or gives it to the selected item.
    fn name(&mut self, purpose: Purpose, name: &str) {
        if name.contains('/') || matches!(name, "." | "..") {
            return self.warn("That can't be a name");
        }
        let tab = self.tab();
        let (to, shown) = (text(&tab.path.join(name)), clean(name));
        let (request, done) = match (purpose, tab.selected()) {
            (Purpose::Rename, Some(item)) if item.name != name => {
                let from = text(&tab.path.join(&item.name));
                let request = FileRequest::Move { from, to };
                (request, format!("Renamed it to {shown}"))
            }
            (Purpose::Rename, _) => return,
            _ => {
                let request = FileRequest::CreateFolder { path: to };
                (request, format!("Created {shown}"))
            }
        };
        self.tab_mut().wanted = Some(name.into());
        self.change(vec![request], done);
    }

    fn press_in_transfers(&mut self, selected: usize, code: KeyCode) {
        let last = self.transfers.len().saturating_sub(1);
        let selected = match code {
            KeyCode::Down | KeyCode::Char('j') => (selected + 1).min(last),
            KeyCode::Up | KeyCode::Char('k') => selected.saturating_sub(1),
            KeyCode::Char('x') => {
                if let Some(transfer) = self.transfers.get_mut(selected)
                    && matches!(transfer.state, State::Waiting | State::Running)
                {
                    transfer.state = State::Stopped;
                    transfer.job.stop.notify_one();
                }
                selected
            }
            KeyCode::Esc | KeyCode::Char('w' | 'q') => return,
            _ => selected,
        };
        self.mode = Mode::Transfers(selected);
    }
}

/// The folder in the preview, if it is this one.
fn take_folder(preview: &mut Preview, side: Side, path: &Path) -> Option<Folder> {
    let about = preview.about.as_ref();
    about.filter(|(s, p, _)| (*s, &**p) == (side, path))?;
    match std::mem::replace(&mut preview.content, Content::Details) {
        Content::Folder(folder) => Some(folder),
        _ => None,
    }
}

/// A path on the peer. It is made of text only.
pub fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Like `photo.jpg` or `3 items (a, b and 1 more)`.
fn named(paths: &[PathBuf]) -> String {
    let name = |path: &PathBuf| clean(&path.file_name().unwrap_or_default().to_string_lossy());
    match paths {
        [path] => name(path),
        _ => {
            let number = count(paths.len(), "item", "items");
            let names: Vec<_> = paths.iter().take(3).map(name).collect();
            let more = paths.len().saturating_sub(3);
            let more = match more {
                0 => String::new(),
                more => format!(" and {more} more"),
            };
            format!("{number} ({}{more})", names.join(", "))
        }
    }
}

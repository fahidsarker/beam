//! Keys and drawing, without a terminal or a network.

use std::ffi::OsString;
use std::path::PathBuf;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use unicode_width::UnicodeWidthStr;

use super::folder::{Folder, Item};
use super::view::{Content, Job, Mode, News, Order, Problem, Side, View, Work};
use crate::cli::screen::{Span, Style};
use crate::protocol::{Counted, Entry, EntryKind, FileRequest, Link};
use crate::util::now_ms;

/// Keys as text. `^` stands for Ctrl, and `\n`, `\t` and `\x1b` for Enter, Tab and Esc.
pub fn keys(text: &str) -> Vec<KeyEvent> {
    let mut keys = Vec::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        keys.push(match c {
            '^' => KeyEvent::new(KeyCode::Char(chars.next().unwrap()), KeyModifiers::CONTROL),
            '\n' => KeyCode::Enter.into(),
            '\t' => KeyCode::Tab.into(),
            '\x1b' => KeyCode::Esc.into(),
            c => KeyCode::Char(c).into(),
        });
    }
    keys
}

/// The lines on a screen of this size, without their looks.
pub fn screen(view: &mut View, width: usize, height: usize) -> Vec<String> {
    let lines = view.draw(width, height).into_iter();
    let text = |line: Vec<Span>| line.into_iter().map(|span| span.text).collect();
    lines.map(text).collect()
}

/// Like `dir/`, `link@`, or `file=12`, which is its size.
fn item(text: &str) -> Item {
    let (name, kind, size) = match text.split_once('=') {
        Some((name, size)) => (name, EntryKind::File, size.parse().unwrap()),
        None if text.ends_with('/') => (text.trim_end_matches('/'), EntryKind::Folder, 0),
        None if text.ends_with('@') => (text.trim_end_matches('@'), EntryKind::Link, 4),
        None => (text, EntryKind::File, 0),
    };
    let link = (kind == EntryKind::Link).then(|| Link {
        target: "/etc/\x1b[2J\u{202e}hosts".into(),
        is_folder: false,
    });
    Item::from(Entry {
        name: name.into(),
        kind,
        size,
        modified: now_ms() - size as i64 * 60_000,
        mode: 0o640,
        can_open: kind != EntryKind::Link,
        read_only: false,
        link,
    })
}

fn folder(items: &[&str]) -> Folder {
    Folder::new(items.iter().map(|text| item(text)).collect(), false, false)
}

fn press(view: &mut View, text: &str) {
    keys(text).into_iter().for_each(|key| view.press(key));
}

/// Answers a listing of this folder, the last one if there are several.
fn answer(view: &mut View, orders: &[Order], path: &str, result: Result<Folder, Problem>) {
    let ticket = orders.iter().rev().find_map(|order| match order {
        Order::List {
            path: p, ticket, ..
        } if p.as_os_str() == path => Some(*ticket),
        _ => None,
    });
    let ticket = ticket.expect("it was not asked for");
    view.hear(News::Listed { ticket, result });
}

/// A view of `files/dir` on the peer, with these items in it.
fn open(items: &[&str]) -> View {
    let mut view = View::new("a", "files/dir".into(), "/home/me".into());
    let orders = view.take_orders();
    answer(&mut view, &orders, "files", Ok(folder(&["dir/", "other/"])));
    answer(&mut view, &orders, "files/dir", Ok(folder(items)));
    answer(&mut view, &orders, "/home/me", Ok(folder(&["mine=1"])));
    view.draw(100, 10);
    view.take_orders();
    view
}

fn names(view: &View) -> Vec<&str> {
    let open = view.tab().open.as_ref().unwrap();
    open.shown().map(|item| &*item.entry.name).collect()
}

fn selected(view: &View) -> &str {
    &view.tab().selected().unwrap().entry.name
}

fn marked(view: &View) -> Vec<String> {
    let marks = view.tab().marks.iter();
    let mut marks: Vec<_> = marks.map(|name| name.to_str().unwrap().into()).collect();
    marks.sort();
    marks
}

fn note(view: &View) -> &str {
    view.note.as_ref().map_or("", |(note, _)| note)
}

#[test]
fn keys_move_the_selection_and_the_screen_follows() {
    let items: Vec<_> = (0..50).map(|n| format!("{n:02}")).collect();
    let items: Vec<_> = items.iter().map(String::as_str).collect();
    let mut view = open(&items);
    // The screen has space for 8.
    for (pressed, expected) in [
        ("jj", "02"),
        ("k", "01"),
        ("^f", "08"),
        ("^d", "12"),
        ("^u", "08"),
        ("^b", "01"),
        ("kk", "00"),
        ("G", "49"),
        ("j", "49"),
        ("gg", "00"),
        ("gj", "01"),
        ("j", "02"),
    ] {
        press(&mut view, pressed);
        assert_eq!(selected(&view), expected, "{pressed}");
        let shown = screen(&mut view, 100, 10).join("\n");
        assert!(shown.contains(&format!(" {expected} ")), "{shown}");
    }
    for (code, expected) in [
        (KeyCode::Down, "03"),
        (KeyCode::Up, "02"),
        (KeyCode::PageDown, "09"),
        (KeyCode::PageUp, "02"),
        (KeyCode::End, "49"),
        (KeyCode::Home, "00"),
    ] {
        view.press(code.into());
        assert_eq!(selected(&view), expected);
    }
}

#[test]
fn marks_ranges_filters_and_sorting_work_together() {
    let mut view = open(&["b.txt=3", "A.md=1", "dir/", "c.md=2", ".hidden=9"]);
    assert_eq!(names(&view), ["dir", "A.md", "b.txt", "c.md"]);
    press(&mut view, "  ");
    assert_eq!(marked(&view), ["A.md", "dir"]);
    assert_eq!(selected(&view), "b.txt");
    press(&mut view, "^r");
    assert_eq!(marked(&view), ["b.txt", "c.md"]);
    press(&mut view, "\x1bggvjj");
    assert_eq!(marked(&view), ["A.md", "b.txt", "dir"]);
    press(&mut view, "k");
    assert_eq!(marked(&view), ["A.md", "dir"]);
    press(&mut view, "vj^a");
    assert_eq!(marked(&view).len(), 4);
    press(&mut view, "\x1b");
    assert!(marked(&view).is_empty());
    // Hidden files that appear in between are not marked.
    press(&mut view, "ggjv.j");
    assert_eq!(marked(&view), ["A.md"]);
    press(&mut view, ".\x1b/b.txt\n");

    for (pressed, expected) in [
        (",s", ["dir", "A.md", "c.md", "b.txt"]),
        (",S", ["dir", "b.txt", "c.md", "A.md"]),
        (",m", ["dir", "b.txt", "c.md", "A.md"]),
        (",e", ["dir", "A.md", "c.md", "b.txt"]),
        (",A", ["dir", "c.md", "b.txt", "A.md"]),
        (",a", ["dir", "A.md", "b.txt", "c.md"]),
    ] {
        press(&mut view, pressed);
        assert_eq!(names(&view), expected, "{pressed}");
        assert_eq!(selected(&view), "b.txt", "the same one stays selected");
    }
    press(&mut view, ".");
    assert_eq!(names(&view), ["dir", ".hidden", "A.md", "b.txt", "c.md"]);
    press(&mut view, "fMD");
    assert_eq!(names(&view), ["A.md", "c.md"]);
    press(&mut view, "\n");
    assert!(screen(&mut view, 100, 10)[0].contains("filter: MD"));
    press(&mut view, "\x1b/B\n");
    assert_eq!(selected(&view), "b.txt");
    press(&mut view, "/md\n");
    assert_eq!(selected(&view), "c.md");
    press(&mut view, "n");
    assert_eq!(selected(&view), "A.md");
    press(&mut view, "N");
    assert_eq!(selected(&view), "c.md");
    press(&mut view, "/nothing\n");
    assert!(note(&view).contains("nothing"));
}

#[test]
fn every_folder_remembers_what_was_selected() {
    let mut view = open(&["x/", "y/", "z/"]);
    press(&mut view, "jl");
    assert_eq!(view.tab().path, PathBuf::from("files/dir/y"));
    let orders = view.take_orders();
    answer(
        &mut view,
        &orders,
        "files/dir/y",
        Ok(folder(&["1", "2", "3"])),
    );
    press(&mut view, "G");
    // What is known already is shown at once.
    press(&mut view, "h");
    assert_eq!((names(&view).len(), selected(&view)), (3, "y"));
    press(&mut view, "kjl");
    let orders = view.take_orders();
    answer(
        &mut view,
        &orders,
        "files/dir/y",
        Ok(folder(&["1", "2", "3"])),
    );
    assert_eq!(selected(&view), "3");
    // Each tab has its own place.
    press(&mut view, "2");
    assert_eq!(selected(&view), "mine");
    press(&mut view, "\t");
    assert_eq!(selected(&view), "3");
    press(&mut view, "hhhh");
    assert_eq!(view.tab().path, PathBuf::new());
}

#[test]
fn late_answers_change_nothing() {
    let mut view = open(&["x/", "y=1"]);
    view.press(KeyCode::F(5).into());
    let first = view.take_orders();
    view.press(KeyCode::F(5).into());
    let second = view.take_orders();
    answer(&mut view, &second, "files/dir", Ok(folder(&["new"])));
    answer(&mut view, &first, "files/dir", Ok(folder(&["old"])));
    assert_eq!(names(&view), ["new"]);
    // Also one for a folder that was left.
    let third = {
        view.press(KeyCode::F(5).into());
        view.take_orders()
    };
    press(&mut view, "h");
    answer(&mut view, &third, "files/dir", Ok(folder(&["old"])));
    assert_eq!(names(&view), ["dir", "other"]);

    let mut view = open(&["x=1", "y=1"]);
    let preview = |view: &mut View| {
        let orders = view.take_orders();
        orders.iter().rev().find_map(|order| match order {
            Order::Preview { ticket, .. } => Some(*ticket),
            _ => None,
        })
    };
    press(&mut view, "j");
    let y = preview(&mut view).unwrap();
    press(&mut view, "k");
    let x = preview(&mut view).unwrap();
    for (ticket, text) in [(x, "text of x"), (y, "text of y")] {
        let content = Content::text(text);
        view.hear(News::Previewed { ticket, content });
    }
    let shown = screen(&mut view, 100, 10).join("\n");
    assert!(shown.contains("text of x") && !shown.contains("text of y"));
    // The answer about a question that was closed.
    let mut view = open(&["x/", "y=1"]);
    press(&mut view, "d\x1bjd");
    let counted = Counted {
        files: 9,
        ..Counted::default()
    };
    let orders = view.take_orders();
    let ticket = orders.iter().find_map(|order| match order {
        Order::Count { ticket, .. } => Some(*ticket),
        _ => None,
    });
    let ticket = ticket.unwrap();
    view.hear(News::Counted {
        ticket,
        result: Ok(counted),
    });
    let shown = screen(&mut view, 100, 10).join("\n");
    assert!(shown.contains("Delete y with 1 file (1B)"), "{shown}");
}

#[test]
fn a_folder_that_is_gone_leads_to_the_one_around_it() {
    let gone = || {
        Err(Problem {
            text: "it is gone".into(),
            is_gone: true,
        })
    };
    let mut view = View::new("a", "files/dir/sub".into(), "/".into());
    let orders = view.take_orders();
    answer(&mut view, &orders, "files/dir/sub", gone());
    let orders = view.take_orders();
    answer(&mut view, &orders, "files/dir", gone());
    let orders = view.take_orders();
    answer(&mut view, &orders, "files", Ok(folder(&["x"])));
    assert_eq!(view.tab().path, PathBuf::from("files"));
    assert_eq!((names(&view), note(&view)), (vec!["x"], "it is gone"));

    // Without a connection, everything stays, and only the message is new.
    view.press(KeyCode::F(5).into());
    let orders = view.take_orders();
    let problem = Problem {
        text: "can't reach a".into(),
        is_gone: false,
    };
    answer(&mut view, &orders, "files", Err(problem));
    assert_eq!((names(&view), note(&view)), (vec!["x"], "can't reach a"));
}

/// The changes that were ordered.
fn changes(view: &mut View) -> Vec<FileRequest> {
    let orders = view.take_orders().into_iter();
    let changes = orders.filter_map(|order| match order {
        Order::Change { requests, .. } => Some(requests),
        _ => None,
    });
    changes.flatten().collect()
}

fn jobs(view: &mut View) -> Vec<std::sync::Arc<Job>> {
    let orders = view.take_orders().into_iter();
    let jobs = orders.filter_map(|order| match order {
        Order::Transfer { job, .. } => Some(job),
        _ => None,
    });
    jobs.collect()
}

#[test]
fn deleting_always_asks_and_only_y_confirms() {
    let mut view = open(&["dir/", "link@", "x=5", "y=6"]);
    for other in ["\n", "n", "Y", "d", " ", "\x1b", "q"] {
        press(&mut view, "Gd");
        assert!(screen(&mut view, 100, 10)[9].starts_with("Delete y with 1 file (6B) for good?"));
        press(&mut view, other);
        assert!(note(&view).contains("Nothing was deleted"), "{other}");
        assert!(changes(&mut view).is_empty() && !view.is_left);
    }
    // Not before the files are counted.
    press(&mut view, "^ady");
    let orders = view.take_orders();
    let [Order::Count { paths, ticket }] = &orders[..] else {
        panic!("only the folder has to be counted");
    };
    assert_eq!(paths, &[PathBuf::from("files/dir/dir")]);
    let counted = Counted {
        files: 7,
        size: 1000,
        more: true,
    };
    view.hear(News::Counted {
        ticket: *ticket,
        result: Ok(counted),
    });
    let shown = screen(&mut view, 200, 10).pop().unwrap();
    let expected = "Delete 4 items (dir, link, x and 1 more) with more than 10 files (1.0KB) for good? \
                    What links lead to stays.";
    assert!(shown.starts_with(expected), "{shown}");
    press(&mut view, "y");
    let deleted = changes(&mut view);
    assert_eq!(deleted.len(), 4);
    assert!(matches!(&deleted[0], FileRequest::Delete { path } if path == "files/dir/dir"));
}

#[test]
fn what_is_not_possible_is_explained() {
    let mut view = open(&["x=1", "out@"]);
    for (pressed, expected) in [
        ("p", "Nothing to paste"),
        ("yp", "within the other device"),
        ("xP", "never replaces"),
        ("2p", "can't be moved between devices"),
        ("yp", "within this device"),
        ("x", "only be copied"),
        ("d", "only be copied"),
        ("a", "only be copied"),
        ("r", "only be copied"),
        ("\n", "on this device already"),
        ("1\n", "/etc/[2Jhosts"),
        ("hhd", "Open a shared folder first"),
        ("p", "Open a shared folder first"),
        ("a", "Open a shared folder first"),
    ] {
        press(&mut view, pressed);
        if view.tab().path.as_os_str().is_empty() {
            let orders = view.take_orders();
            if !orders.is_empty() {
                answer(&mut view, &orders, "", Ok(folder(&["files/"])));
                press(&mut view, &pressed[pressed.len() - 1..]);
            }
        }
        assert!(note(&view).contains(expected), "{pressed}: {}", note(&view));
        assert!(jobs(&mut view).is_empty());
    }
    let mut view = open(&["x=1"]);
    view.press(KeyCode::F(5).into());
    let orders = view.take_orders();
    let read_only = Folder::new(vec![item("x=1")], false, true);
    answer(&mut view, &orders, "files/dir", Ok(read_only));
    assert!(screen(&mut view, 100, 10)[0].contains("read-only"));
    press(&mut view, "2y1");
    view.take_orders();
    for pressed in ["x", "d", "a", "r", "p", "P"] {
        press(&mut view, pressed);
        assert!(note(&view).contains("read-only"), "{pressed}");
        assert!(view.take_orders().is_empty());
    }
}

#[test]
fn names_can_be_typed_and_edited() {
    let mut view = open(&["photo.jpg=1", "dir/"]);
    let moved = |view: &mut View| match &changes(view)[..] {
        [FileRequest::Move { from, to }] => (from.clone(), to.clone()),
        other => panic!("{other:?}"),
    };
    // The cursor starts before the extension.
    press(&mut view, "jr-2\n");
    let expected = ("files/dir/photo.jpg".into(), "files/dir/photo-2.jpg".into());
    assert_eq!(moved(&mut view), expected);
    press(&mut view, "r^uü漢");
    for code in [KeyCode::Left, KeyCode::Backspace, KeyCode::Delete] {
        view.press(code.into());
    }
    view.press(KeyCode::Home.into());
    press(&mut view, "a");
    view.press(KeyCode::End.into());
    press(&mut view, "z\n");
    assert_eq!(moved(&mut view).1, "files/dir/a.jpgz");
    for unusable in ["r\n", "r\x1b", "a\n", "aa/b\n", "a..\n", "a.\n"] {
        press(&mut view, unusable);
        assert!(changes(&mut view).is_empty(), "{unusable}");
        assert!(matches!(view.mode, Mode::Normal));
    }
    press(&mut view, "anew\n");
    let created = changes(&mut view);
    assert!(
        matches!(&created[..], [FileRequest::CreateFolder { path }] if path == "files/dir/new")
    );
    // It is selected once it is there.
    view.hear(News::Changed(Ok("Created new".into())));
    let orders = view.take_orders();
    answer(
        &mut view,
        &orders,
        "files/dir",
        Ok(folder(&["a", "new/", "z"])),
    );
    assert_eq!((selected(&view), note(&view)), ("new", "Created new"));
}

#[test]
fn transfers_go_to_the_folder_of_the_other_tab() {
    let mut view = open(&["x=1", "y=1", "z=1"]);
    press(&mut view, "  y2P");
    let started = jobs(&mut view);
    let paths = started.iter().map(|job| match &job.work {
        Work::Download { path, to } => (path.to_str().unwrap(), to.to_str().unwrap(), job.force),
        Work::Upload { .. } => panic!("the wrong direction"),
    });
    let here = "/home/me";
    let expected = [("files/dir/x", here, true), ("files/dir/y", here, true)];
    assert_eq!(paths.collect::<Vec<_>>(), expected);
    press(&mut view, "y1p");
    let started = jobs(&mut view);
    let [job] = &started[..] else {
        panic!("one upload for everything");
    };
    let Work::Upload { paths, to } = &job.work else {
        panic!("the wrong direction");
    };
    assert_eq!(paths, &[PathBuf::from("/home/me/mine")]);
    assert_eq!((to, job.force), (&PathBuf::from("files/dir"), false));

    // They are still running, so leaving needs an answer.
    view.hear(News::Started(0));
    press(&mut view, "qn");
    assert!(!view.is_left);
    press(&mut view, "wkkx");
    assert!(screen(&mut view, 100, 10)[1].contains("x: stopped"));
    view.hear(News::Finished {
        id: 0,
        result: Err("stopped. Nothing was saved".into()),
    });
    view.hear(News::Finished {
        id: 1,
        result: Err("no space".into()),
    });
    assert_eq!(note(&view), "y: no space");
    view.hear(News::Finished {
        id: 2,
        result: Ok("Uploaded mine (1B)".into()),
    });
    press(&mut view, "\x1b");
    let orders = view.take_orders();
    let is_refreshed = |order: &Order| matches!(order, Order::List { path, .. } if path.as_os_str() == "files/dir");
    assert!(orders.iter().any(is_refreshed));
    press(&mut view, "q");
    assert!(view.is_left);
}

/// A view to choose a folder for `trip.mp4`, with these mounts.
fn picking(mounts: Folder) -> View {
    let mut view = View::picking("a", "trip.mp4".into());
    let orders = view.take_orders();
    answer(&mut view, &orders, "", Ok(mounts));
    view
}

/// Opens the selected folder, with these items in it.
fn enter(view: &mut View, key: &str, path: &str, inside: Folder) {
    view.take_orders();
    press(view, key);
    assert_eq!(view.tab().path, PathBuf::from(path));
    let orders = view.take_orders();
    answer(view, &orders, path, Ok(inside));
}

fn picked(view: &View) -> Option<&str> {
    let picking = view.picking.as_ref().unwrap();
    picking.folder.as_ref().map(|path| path.to_str().unwrap())
}

fn last_line(view: &mut View) -> String {
    screen(view, 100, 10).pop().unwrap()
}

#[test]
fn p_picks_the_open_folder_and_not_the_highlighted_one() {
    let mut view = picking(folder(&["docs/", "videos/"]));
    let shown = screen(&mut view, 100, 10);
    assert!(
        shown[0].starts_with(" Send trip.mp4 to a  shared folders"),
        "{shown:?}"
    );
    assert!(shown[9].starts_with("Open a shared folder to send into it"));
    press(&mut view, "j");
    enter(&mut view, "l", "videos", folder(&["2026/", "x=1"]));
    assert!(last_line(&mut view).starts_with("p: send into videos   a: new folder   q: cancel"));
    enter(&mut view, "\n", "videos/2026", folder(&["deep/", "y=1"]));
    assert_eq!(selected(&view), "deep");
    assert!(last_line(&mut view).starts_with("p: send into videos/2026   a: new folder"));
    // Neither key downloads or picks anything.
    press(&mut view, "jl");
    assert_eq!(note(&view), "");
    press(&mut view, "\n");
    assert!(note(&view).contains("press p"), "{}", note(&view));
    assert!(
        last_line(&mut view).contains("videos/2026"),
        "also below a note"
    );
    assert!(!view.is_left && jobs(&mut view).is_empty());
    press(&mut view, "kp");
    assert!(view.is_left);
    assert_eq!(picked(&view), Some("videos/2026"));

    // An empty folder is as good as any, and so is one where everything is hidden.
    for inside in [&[][..], &[".hidden"]] {
        let mut view = picking(folder(&["docs/"]));
        enter(&mut view, "l", "docs", folder(inside));
        press(&mut view, "p");
        assert_eq!(picked(&view), Some("docs"));
    }
}

#[test]
fn only_a_loaded_folder_that_can_be_changed_is_picked() {
    let mut view = picking(folder(&["docs/"]));
    let stays = |view: &mut View, key: &str, reason: &str| {
        press(view, key);
        assert!(note(view).contains(reason), "{key}: {}", note(view));
        assert!(!view.is_left && picked(view).is_none());
    };
    stays(&mut view, "p", "Open a shared folder first");
    stays(&mut view, "a", "Open a shared folder first");
    view.take_orders();
    press(&mut view, "l");
    let orders = view.take_orders();
    assert!(last_line(&mut view).starts_with("Loading"));
    stays(&mut view, "p", "isn't loaded yet");
    let problem = Problem {
        text: "can't reach a".into(),
        is_gone: false,
    };
    answer(&mut view, &orders, "docs", Err(problem));
    stays(&mut view, "p", "isn't loaded yet");
    assert!(last_line(&mut view).contains("F5: try again"));
    view.press(KeyCode::F(5).into());
    let orders = view.take_orders();
    let read_only = Folder::new(vec![item("x=1")], false, true);
    answer(&mut view, &orders, "docs", Ok(read_only));
    press(&mut view, "j");
    assert!(last_line(&mut view).starts_with("Nothing can be sent here"));
    stays(&mut view, "p", "read-only");
    stays(&mut view, "a", "read-only");
    // Replacing is up to the command.
    enter(&mut view, "hl", "docs", folder(&["x=1"]));
    stays(&mut view, "P", "--force");
}

#[test]
fn keys_that_are_off_while_picking_do_nothing() {
    let mut view = View::picking("a", "trip.mp4".into());
    let is_here = |order: &Order| matches!(order, Order::List { side, .. } if *side == Side::Here);
    let orders = view.take_orders();
    assert!(!orders.iter().any(is_here));
    answer(&mut view, &orders, "", Ok(folder(&["docs/"])));
    enter(&mut view, "l", "docs", folder(&["dir/", "x=1", "y=1"]));
    let before = screen(&mut view, 100, 10);
    view.take_orders();
    for pressed in [
        "y", "x", "Y", "X", "d", "D", "r", "w", "1", "2", "\t", " ", "v", "^a", "^r",
    ] {
        press(&mut view, pressed);
        assert_eq!(screen(&mut view, 100, 10), before, "{pressed}");
        assert!(matches!(view.mode, Mode::Normal), "{pressed}");
        assert!(view.take_orders().is_empty(), "{pressed}");
        assert!(view.active == Side::Peer && marked(&view).is_empty());
    }
    view.press(KeyCode::BackTab.into());
    assert_eq!(view.active, Side::Peer);
    // These still work.
    press(&mut view, "fy\n");
    assert_eq!(names(&view), ["y"]);
    press(&mut view, "\x1b/x\n");
    assert_eq!(selected(&view), "x");
    press(&mut view, ",A");
    assert_eq!(names(&view), ["dir", "y", "x"]);
    press(&mut view, "~");
    let help = screen(&mut view, 100, 40).join("\n");
    assert!(help.contains("Send into the open folder"), "{help}");
    for other in ["Paste", "Mark", "Rename", "Delete", "transfers", "download"] {
        assert!(!help.contains(other), "{other}: {help}");
    }
    press(&mut view, "\x1b");
    view.press(KeyCode::F(5).into());
    let orders = view.take_orders();
    assert!(!orders.is_empty() && !orders.iter().any(is_here));
}

#[test]
fn a_folder_that_was_created_while_picking_can_be_picked() {
    let mut view = picking(folder(&["docs/"]));
    enter(&mut view, "l", "docs", folder(&["a/", "z=1"]));
    press(&mut view, "anew\n");
    let created = changes(&mut view);
    assert!(matches!(&created[..], [FileRequest::CreateFolder { path }] if path == "docs/new"));
    // Leaving could stop that, so it asks first.
    press(&mut view, "q");
    assert!(last_line(&mut view).contains("Stop it and leave?"));
    press(&mut view, "n");
    assert!(!view.is_left);
    view.hear(News::Changed(Ok("Created new".into())));
    let orders = view.take_orders();
    answer(&mut view, &orders, "docs", Ok(folder(&["a/", "new/", "z"])));
    assert_eq!((selected(&view), note(&view)), ("new", "Created new"));
    assert!(last_line(&mut view).starts_with("p: send into docs   "));
    enter(&mut view, "l", "docs/new", folder(&[]));
    press(&mut view, "p");
    assert_eq!(picked(&view), Some("docs/new"));
}

#[test]
fn leaving_picks_nothing() {
    for pressed in ["q", "^c", "~^c", "aname^c", "fx^c"] {
        let mut view = picking(folder(&["docs/"]));
        enter(&mut view, "l", "docs", folder(&["x=1"]));
        press(&mut view, pressed);
        assert!(view.is_left && picked(&view).is_none(), "{pressed}");
    }
}

#[test]
fn the_end_of_a_long_path_stays_visible_while_picking() {
    let mut view = picking(folder(&["docs/"]));
    enter(&mut view, "l", "docs", folder(&["a long name/"]));
    enter(&mut view, "l", "docs/a long name", folder(&["2026/"]));
    enter(&mut view, "l", "docs/a long name/2026", folder(&[]));
    for (width, expected) in [
        (100, "p: send into docs/a long name/2026   a: new folder"),
        (
            68,
            "p: send into …/2026   a: new folder   q: cancel   ~: help",
        ),
        (28, "p: send into …/2026   a: ne…"),
    ] {
        let shown = screen(&mut view, width, 10).pop().unwrap();
        assert!(shown.starts_with(expected), "{width}: {shown}");
    }
}

#[test]
fn ctrl_c_leaves_from_everywhere() {
    for pressed in ["", "d", "aname", "~", "w", "f", ",", "g"] {
        let mut view = open(&["x=1"]);
        press(&mut view, pressed);
        press(&mut view, "^c");
        assert!(view.is_left, "{pressed}");
    }
}

/// Everything that is on the screen in some state of the view.
fn states() -> Vec<View> {
    let nasty = "a\x1b[2Jb\u{202e}c\u{9b}d\r\n";
    let wide = "漢字かな交じり文".repeat(20);
    let family = "👨‍👩‍👧❤\u{fe0f}e\u{301}".repeat(9);
    let items = [nasty, &wide, &family, "dir/", "link@", "x=123456", "\n"];
    let mut views = vec![View::new("a", PathBuf::new(), "/".into()), open(&[])];
    for keys in [
        "",
        "G",
        "jv",
        "~",
        "~jjjjjjjjjj",
        "w",
        "d",
        "jd",
        "^ad",
        "r",
        "jr",
        "a",
        "f漢",
        "/",
        ",",
        "^ay",
        "2",
        "jjjy2pw",
        "jjjy2pq",
        "p",
    ] {
        let mut view = open(&items);
        press(&mut view, keys);
        views.push(view);
    }
    for content in [
        Content::text(&format!("{nasty}\n\t{wide}\n{family}")),
        Content::Folder(folder(&items)),
        Content::Problem(format!("{nasty} {wide}")),
        Content::Waiting,
    ] {
        let mut view = open(&items);
        view.preview.content = content;
        press(&mut view, "JJ");
        views.push(view);
    }
    let mut view = open(&items);
    view.note = Some((format!("{wide} {nasty} {family}"), Style::Problem));
    views.push(view);
    for what in ["trip.mp4", nasty, &wide, &family] {
        views.push(View::picking("a", what.into()));
        for keys in [
            "",
            "p",
            "P",
            "G\n",
            "~",
            "~jjjjjjjjjj",
            "a",
            "f漢",
            ",",
            "l",
        ] {
            let mut view = View::picking("a", what.into());
            let orders = view.take_orders();
            answer(
                &mut view,
                &orders,
                "",
                Ok(folder(&["dir/", &format!("{wide}/")])),
            );
            let path = if keys == "p" { "dir" } else { &wide };
            let first = if keys == "p" { "l" } else { "Gl" };
            enter(&mut view, first, path, folder(&items));
            press(&mut view, keys);
            views.push(view);
        }
    }
    views
}

#[test]
fn nothing_can_upset_a_screen_of_any_size() {
    for (number, mut view) in states().into_iter().enumerate() {
        let sizes = (0..130).step_by(3).chain([1, 2, 39, 40, 69, 70, 300]);
        for width in sizes {
            for height in 0..13 {
                let lines = screen(&mut view, width, height);
                let shown = format!("{number}: {width}x{height} {lines:?}");
                assert_eq!(lines.len(), if width == 0 { 0 } else { height }, "{shown}");
                assert!(lines.iter().all(|line| line.width() <= width), "{shown}");
                let is_bad = |c: char| c.is_control() || matches!(c, '\u{202a}'..='\u{202e}');
                assert!(!lines.iter().any(|line| line.contains(is_bad)), "{shown}");
            }
        }
    }
}

#[test]
fn columns_disappear_on_narrow_screens() {
    let mut view = open(&["x=1"]);
    view.preview.content = Content::text("the text");
    let mut shown = |width| {
        let lines = screen(&mut view, width, 10).join("\n");
        [" other/", " x ", "the text"].map(|text| lines.contains(text))
    };
    assert_eq!(shown(100), [true, true, true]);
    assert_eq!(shown(60), [false, true, true]);
    assert_eq!(shown(30), [false, true, false]);
}

#[test]
fn details_are_shown_for_what_has_no_preview() {
    let mut view = open(&["link@"]);
    let shown = screen(&mut view, 100, 12).join("\n");
    for expected in [
        "Link",
        "Leads to /etc/[2Jhosts",
        "Can't be opened",
        "lrw-r-----",
    ] {
        assert!(shown.contains(expected), "{shown}");
    }
    let name: OsString = "link".into();
    assert_eq!(view.tab().selected().unwrap().name, name);
    assert_eq!(view.active, Side::Peer);
}

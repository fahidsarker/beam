//! Against real X11 and Wayland desktops without a screen, each only used by one test, and the
//! programs that people use there. Needs `Xvfb`, `xclip`, `sway` and `wl-clipboard`.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use tempfile::TempDir;

use super::*;
use crate::clipboard::{Board, Copied, Formats, UserCopy};
use crate::protocol::Format;

#[derive(Clone, Copy, Debug)]
pub enum Kind {
    X11,
    Wayland,
}

/// A desktop without a screen.
pub struct Screen {
    kind: Kind,
    folder: TempDir,
    display: String,
    running: Child,
}

impl Screen {
    pub fn start(kind: Kind) -> Self {
        let folder = tempfile::tempdir().unwrap();
        match kind {
            Kind::X11 => Self::start_x11(folder),
            Kind::Wayland => Self::start_wayland(folder),
        }
    }

    fn start_x11(folder: TempDir) -> Self {
        let mut running = Command::new("Xvfb")
            .args(["-displayfd", "1", "-screen", "0", "64x64x24"])
            .args(["-nolisten", "tcp"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("these tests need Xvfb");
        let mut number = String::new();
        let mut output = BufReader::new(running.stdout.take().unwrap());
        output.read_line(&mut number).unwrap();
        Self {
            kind: Kind::X11,
            folder,
            display: format!(":{}", number.trim()),
            running,
        }
    }

    fn start_wayland(folder: TempDir) -> Self {
        fs::set_permissions(folder.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let settings = folder.path().join("settings");
        fs::write(&settings, "xwayland disable\n").unwrap();
        let running = Command::new("sway")
            .arg("--config")
            .arg(settings)
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env("XDG_RUNTIME_DIR", folder.path())
            .env("WLR_BACKENDS", "headless")
            .env("WLR_LIBINPUT_NO_DEVICES", "1")
            .env("WLR_RENDERER", "pixman")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("these tests need sway");
        let screen = Self {
            kind: Kind::Wayland,
            folder,
            display: "wayland-1".into(),
            running,
        };
        // The socket is there a little before sway answers.
        until("sway starting", || {
            screen.clipboard().unavailable().is_none()
        });
        screen
    }

    pub fn session(&self) -> Session {
        match self.kind {
            Kind::X11 => Session {
                wayland: None,
                x11: Some(x11::Address {
                    display: self.display.clone(),
                    authority: None,
                }),
            },
            Kind::Wayland => Session {
                wayland: Some(self.folder.path().join(&self.display)),
                x11: None,
            },
        }
    }

    fn clipboard(&self) -> LinuxClipboard {
        clipboard(self.session())
    }

    fn command(&self, x11: &[&str], wayland: &[&str]) -> Command {
        let arguments = match self.kind {
            Kind::X11 => x11,
            Kind::Wayland => wayland,
        };
        let mut command = Command::new(arguments[0]);
        command
            .args(&arguments[1..])
            .env("DISPLAY", &self.display)
            .env("WAYLAND_DISPLAY", &self.display)
            .env("XDG_RUNTIME_DIR", self.folder.path())
            .stderr(Stdio::null());
        command
    }

    /// Copies something like a user does in another program.
    fn copy(&self, kind: &str, data: &[u8]) {
        // These programs can end a little before the desktop knows about the copy.
        let watcher = self.clipboard();
        let before = watcher.change_count();
        let mut command = self.command(
            &["xclip", "-i", "-selection", "clipboard", "-t", kind],
            &["wl-copy", "--type", kind],
        );
        let command = command.stdin(Stdio::piped()).stdout(Stdio::null());
        let mut running = command.spawn().unwrap();
        running.stdin.take().unwrap().write_all(data).unwrap();
        assert!(running.wait().unwrap().success());
        until("change", || watcher.change_count() > before);
    }

    /// Pastes it there.
    fn paste(&self, kind: &str) -> Vec<u8> {
        let mut command = self.command(
            &["xclip", "-o", "-selection", "clipboard", "-t", kind],
            &["wl-paste", "--no-newline", "--type", kind],
        );
        let output = command.output().unwrap();
        assert!(output.status.success(), "{kind} could not be pasted");
        output.stdout
    }

    fn clear(&self) {
        let watcher = self.clipboard();
        let before = watcher.change_count();
        let mut command = self.command(
            &["xclip", "-i", "-selection", "clipboard", "/dev/null"],
            &["wl-copy", "--clear"],
        );
        assert!(command.stdout(Stdio::null()).status().unwrap().success());
        until("change", || watcher.change_count() > before);
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = self.running.kill();
        let _ = self.running.wait();
    }
}

fn clipboard(session: Session) -> LinuxClipboard {
    LinuxClipboard {
        session: Some(session),
        state: Mutex::default(),
    }
}

pub fn until(what: &str, check: impl Fn() -> bool) {
    let start = Instant::now();
    while !check() {
        assert!(start.elapsed() < Duration::from_secs(10), "no {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn read(clipboard: &LinuxClipboard) -> Option<(Content, Option<String>)> {
    match clipboard.read().unwrap() {
        Found::Content { content, tag } => Some((content, tag)),
        Found::Nothing | Found::Skipped(_) => None,
    }
}

fn png(data: Vec<u8>) -> Content {
    Content::Data(Formats::new(vec![(Format::Png, data)]).unwrap())
}

/// Different everywhere, so that a missing piece is noticed.
fn large() -> Vec<u8> {
    let numbers = (0..5_000_000_u32).map(|number| number.wrapping_mul(2_654_435_761));
    numbers.flat_map(u32::to_le_bytes).collect()
}

const TEXT: &str = "text/plain;charset=utf-8";
const FILES: &str = "text/uri-list";

fn copies_by_other_programs_are_understood(kind: Kind) {
    let screen = Screen::start(kind);
    screen.copy(TEXT, b"before");
    let clipboard = screen.clipboard();
    let mut count = clipboard.change_count();
    assert_eq!(clipboard.change_count(), count, "nothing happened yet");
    let mut found = |kind: &str, data: &[u8]| {
        screen.copy(kind, data);
        let before = count;
        count = clipboard.change_count();
        assert!(count > before, "{kind} was not noticed");
        assert_eq!(clipboard.unavailable(), None);
        assert_eq!(clipboard.problem(), None);
        read(&clipboard)
    };
    let text = |text| Some((Content::text(text), None));
    assert_eq!(found(TEXT, "ünïcödé 🎉".as_bytes()), text("ünïcödé 🎉"));
    assert_eq!(found("UTF8_STRING", b"hi"), text("hi"));
    assert_eq!(found("STRING", b"caf\xe9"), text("café"));
    let image = b"\x89PNG\0\xff".to_vec();
    assert_eq!(found("image/png", &image), Some((png(image), None)));
    let files = Content::Files(vec!["/tmp/a b".into(), "/tmp/ü".into()]);
    let list = b"file:///tmp/a%20b\r\nfile:///tmp/%C3%BC\r\n";
    assert_eq!(found(FILES, list), Some((files.clone(), None)));
    let list = b"copy\nfile:///tmp/a%20b\nfile:///tmp/%C3%BC";
    let gnome = "x-special/gnome-copied-files";
    assert_eq!(found(gnome, list), Some((files, None)));
    assert_eq!(found("application/pdf", b"%PDF"), None);
    let large = large();
    assert_eq!(found("image/png", &large), Some((png(large), None)));
}

#[test]
fn copies_by_other_programs_are_understood_on_x11() {
    copies_by_other_programs_are_understood(Kind::X11);
}

#[test]
fn copies_by_other_programs_are_understood_on_wayland() {
    copies_by_other_programs_are_understood(Kind::Wayland);
}

fn everything_written_can_be_pasted(kind: Kind) {
    let screen = Screen::start(kind);
    let clipboard = screen.clipboard();
    let write = |content: &Content| {
        let before = clipboard.change_count();
        clipboard.write(content, "id").unwrap();
        assert_ne!(clipboard.change_count(), before);
        // beam finds its own mark.
        let expected = (content.clone(), Some("id".to_owned()));
        assert_eq!(read(&clipboard), Some(expected));
        assert_eq!(screen.paste("application/x-beam-item"), b"id");
    };
    let formats = vec![
        (Format::Text, "hi ü".into()),
        (Format::Html, "<b>hi ü</b>".into()),
        (Format::Rtf, "{\\rtf1 hi}".into()),
    ];
    write(&Content::Data(Formats::new(formats).unwrap()));
    for name in [TEXT, "UTF8_STRING", "text/plain"] {
        assert_eq!(screen.paste(name), "hi ü".as_bytes(), "{name}");
    }
    assert_eq!(screen.paste("text/html"), "<b>hi ü</b>".as_bytes());
    assert_eq!(screen.paste("application/rtf"), b"{\\rtf1 hi}");

    write(&Content::Files(vec!["/tmp/a b".into()]));
    assert_eq!(screen.paste(FILES), b"file:///tmp/a%20b\r\n");
    let gnome = screen.paste("x-special/gnome-copied-files");
    assert_eq!(gnome, b"copy\nfile:///tmp/a%20b");

    let large = large();
    write(&png(large.clone()));
    assert!(screen.paste("image/png") == large);
    // Another program takes over, and then beam again.
    screen.copy(TEXT, b"theirs");
    assert_eq!(read(&clipboard), Some((Content::text("theirs"), None)));
    write(&Content::text("ours"));
}

#[test]
fn everything_written_can_be_pasted_on_x11() {
    everything_written_can_be_pasted(Kind::X11);
}

#[test]
fn everything_written_can_be_pasted_on_wayland() {
    everything_written_can_be_pasted(Kind::Wayland);
}

fn received_and_private_items_are_not_synced(kind: Kind) {
    let screen = Screen::start(kind);
    screen.copy(TEXT, b"before");
    let (board, mut copies) = Board::new(Box::new(screen.clipboard()));
    board.turn(true);
    let mut next = || {
        board.check(&mut board.lock());
        copies.try_recv().ok().map(|Copied { content, .. }| content)
    };
    assert_eq!(next(), None);
    screen.copy(TEXT, b"mine");
    assert_eq!(next(), Some(Content::text("mine")));
    let expected: Option<UserCopy> = board.user_copy();
    let received = Content::text("theirs");
    assert!(board.write("id", &received, expected).unwrap());
    assert_eq!(next(), None);
    assert_eq!(screen.paste(TEXT), b"theirs");
    assert_eq!(next(), None, "pasting is not copying");
    // Like password managers do.
    screen.copy(formats::PRIVATE, b"secret");
    assert_eq!(next(), None);
    assert!(board.user_copy().is_some(), "it is still there");
    screen.copy(TEXT, b"mine again");
    assert_eq!(next(), Some(Content::text("mine again")));
    if let Kind::Wayland = kind {
        screen.clear();
        assert_eq!(next(), None);
        assert_eq!(board.user_copy(), None);
    }
}

#[test]
fn received_and_private_items_are_not_synced_on_x11() {
    received_and_private_items_are_not_synced(Kind::X11);
}

#[test]
fn received_and_private_items_are_not_synced_on_wayland() {
    received_and_private_items_are_not_synced(Kind::Wayland);
}

/// A program that offers this, like a password manager that copies text and a mark.
struct Offering(Vec<(&'static str, &'static str)>);

impl Desktop for Offering {
    fn changes(&mut self) -> Result<i64> {
        Ok(0)
    }

    fn types(&mut self) -> Result<Vec<String>> {
        Ok(self.0.iter().map(|(kind, _)| kind.to_string()).collect())
    }

    fn get(&mut self, kind: &str) -> Result<Vec<u8>> {
        ensure!(kind != "broken" && !self.0.iter().any(|(kind, _)| *kind == formats::PRIVATE));
        let found = self.0.iter().find(|(name, _)| *name == kind);
        let data = found.unwrap().1;
        ensure!(data != "broken", "it can't be read");
        Ok(data.into())
    }

    fn offer(&mut self, _: Offers) -> Result<()> {
        unreachable!("this only reads")
    }
}

#[test]
fn the_best_type_is_chosen_and_private_items_are_not_even_read() {
    let read = |offered: &[(&'static str, &'static str)]| match formats::read(&mut Offering(
        offered.to_vec(),
    ))
    .unwrap()
    {
        Found::Content { content, .. } => Ok(content),
        Found::Skipped(reason) => Err(reason),
        Found::Nothing => Err("nothing"),
    };
    let private = [(TEXT, "hunter2"), (formats::PRIVATE, "secret")];
    assert_eq!(read(&private), Err("it is marked as private"));
    assert_eq!(read(&[]), Err("nothing"));
    assert_eq!(read(&[(TEXT, ""), ("image/png", "x")]), Err("it is empty"));
    // Files come with their names as text.
    let file = [(TEXT, "a"), (FILES, "file:///a")];
    assert_eq!(read(&file), Ok(Content::Files(vec!["/a".into()])));
    // A link to a website that was copied in a browser is text.
    let url = "https://example.com";
    assert_eq!(read(&[(FILES, url), (TEXT, url)]), Ok(Content::text(url)));
    // Text goes before a picture of it, also if its formatting can't be read.
    let table = [("text/html", "broken"), ("image/png", "x"), ("STRING", "a")];
    assert_eq!(read(&table), Ok(Content::text("a")));
}

#[test]
fn a_desktop_that_starts_later_or_again_is_found() {
    let temp = tempfile::tempdir().unwrap();
    let none = clipboard(Session::default());
    assert_eq!(none.unavailable(), Some(NO_DESKTOP));
    assert!(none.write(&Content::text("x"), "id").is_err());
    assert!(none.read().is_err());

    // The same name leads to another screen after a while.
    let socket = temp.path().join("wayland");
    let session = Session {
        wayland: Some(socket.clone()),
        x11: None,
    };
    let clipboard = clipboard(session);
    assert_eq!(clipboard.unavailable(), Some(NO_DESKTOP));
    let count = clipboard.change_count();
    let point_to = |screen: &Screen| {
        let _ = fs::remove_file(&socket);
        let real = screen.session().wayland.unwrap();
        std::os::unix::fs::symlink(real, &socket).unwrap();
    };
    let first = Screen::start(Kind::Wayland);
    first.copy(TEXT, b"already there");
    point_to(&first);
    assert_eq!(clipboard.unavailable(), None);
    assert_eq!(clipboard.change_count(), count);
    first.copy(TEXT, b"new");
    let count = clipboard.change_count();
    assert_eq!(read(&clipboard), Some((Content::text("new"), None)));
    clipboard.write(&Content::text("ours"), "id").unwrap();
    assert!(clipboard.change_count() > count);

    let count = clipboard.change_count();
    drop(first);
    assert_eq!(clipboard.unavailable(), Some(NO_DESKTOP));
    assert_eq!(clipboard.change_count(), count);
    let second = Screen::start(Kind::Wayland);
    point_to(&second);
    assert_eq!(clipboard.unavailable(), None);
    clipboard.write(&Content::text("ours again"), "id").unwrap();
    assert_eq!(second.paste(TEXT), b"ours again");
}

fn a_desktop_that_hangs_does_not_block_beam(kind: Kind) {
    let screen = Screen::start(kind);
    let clipboard = screen.clipboard();
    // Both connections exist by now.
    clipboard.write(&Content::text("before"), "id").unwrap();
    let send = |signal| {
        // SAFETY: the call takes two numbers.
        let sent = unsafe { libc::kill(screen.running.id() as libc::pid_t, signal) };
        assert_eq!(sent, 0);
    };
    send(libc::SIGSTOP);
    let start = Instant::now();
    assert_eq!(clipboard.unavailable(), Some(NO_DESKTOP));
    assert!(clipboard.write(&Content::text("x"), "id").is_err());
    assert!(start.elapsed() < 5 * ANSWER, "{:?}", start.elapsed());
    send(libc::SIGCONT);
    until("desktop", || clipboard.unavailable().is_none());
    clipboard.write(&Content::text("after"), "id").unwrap();
    assert_eq!(screen.paste(TEXT), b"after");
}

#[test]
fn a_desktop_that_hangs_does_not_block_beam_on_x11() {
    a_desktop_that_hangs_does_not_block_beam(Kind::X11);
}

#[test]
fn a_desktop_that_hangs_does_not_block_beam_on_wayland() {
    a_desktop_that_hangs_does_not_block_beam(Kind::Wayland);
}

#[test]
fn a_desktop_with_a_full_queue_does_not_block_beam() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("wayland");
    let desktop = Socket::new(Domain::UNIX, Type::STREAM, None).unwrap();
    desktop.bind(&SockAddr::unix(&path).unwrap()).unwrap();
    desktop.listen(1).unwrap();
    let waiting: Vec<_> = std::iter::from_fn(|| reach(&path).ok()).collect();
    assert!(!waiting.is_empty());
    let clipboard = clipboard(Session {
        wayland: Some(path),
        x11: None,
    });
    let start = Instant::now();
    assert_eq!(clipboard.unavailable(), Some(NO_DESKTOP));
    assert!(start.elapsed() < ANSWER);
}

#[test]
fn x11_is_used_where_wayland_does_not_let_beam_in() {
    let screen = Screen::start(Kind::X11);
    let session = |x11| Session {
        wayland: Some(Path::new("/no/such/socket").into()),
        x11,
    };
    let clipboard = clipboard(session(screen.session().x11));
    assert_eq!(clipboard.unavailable(), None);
    clipboard.write(&Content::text("x"), "id").unwrap();
    assert_eq!(screen.paste(TEXT), b"x");
}

#[test]
fn a_session_is_found_by_its_variables() {
    let session = |variables: &[(&str, &str)]| {
        Session::new(|name| {
            let found = variables.iter().find(|(known, _)| *known == name);
            found.map(|(_, value)| value.to_string())
        })
    };
    let both = session(&[
        ("XDG_RUNTIME_DIR", "/run/user/7"),
        ("WAYLAND_DISPLAY", "wayland-0"),
        ("DISPLAY", ":1"),
        ("XAUTHORITY", "/run/user/7/auth"),
    ]);
    assert_eq!(both.wayland, Some("/run/user/7/wayland-0".into()));
    let x11 = both.x11.unwrap();
    assert_eq!(x11.display, ":1");
    assert_eq!(x11.authority, Some("/run/user/7/auth".into()));
    let whole = session(&[("WAYLAND_DISPLAY", "/tmp/w"), ("DISPLAY", "")]);
    assert_eq!(whole.wayland, Some("/tmp/w".into()));
    assert!(whole.x11.is_none());

    let listed = "DISPLAY=:2\nXAUTHORITY=$'/home/a b/it\\'s \\\\ ü'\nWAYLAND_DISPLAY=$'/tmp/a b'\n";
    let listed = listed_session(listed);
    assert_eq!(listed.wayland, Some("/tmp/a b".into()));
    let x11 = listed.x11.unwrap();
    assert_eq!(x11.display, ":2");
    assert_eq!(x11.authority, Some(r"/home/a b/it's \ ü".into()));
}

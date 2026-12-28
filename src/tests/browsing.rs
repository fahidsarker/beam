//! `beam browse`, driven by keys between two devices.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::net::TcpListener;
use tokio::time::timeout;

use super::TestDevice;
use super::serving::{Setup, names};
use super::transfers::write;
use super::uploading::writable;
use crate::cli::browse::tests::{keys, screen};
use crate::cli::browse::view::{Content, State, View};
use crate::cli::browse::work::Browser;

struct Browsing {
    browser: Browser,
    setup: Setup,
    /// The folder that is open on this device.
    own: PathBuf,
}

impl Browsing {
    async fn start(path: &str, prepare: impl FnOnce(&Setup, &PathBuf)) -> Self {
        let (setup, own) = writable().await;
        prepare(&setup, &own);
        let browser = open(&setup.b, path, &own);
        let mut browsing = Self {
            browser,
            setup,
            own,
        };
        let is_loaded = |view: &View| view.tabs.iter().all(|tab| tab.open.is_some());
        browsing.until("loading", is_loaded).await;
        browsing
    }

    fn press(&mut self, text: &str) {
        for key in keys(text) {
            self.browser.press(key);
        }
    }

    async fn until(&mut self, what: &str, check: impl Fn(&View) -> bool) {
        while !check(&self.browser.view) {
            let next = timeout(Duration::from_secs(20), self.browser.next()).await;
            next.unwrap_or_else(|_| panic!("{what}: {:#?}", self.screen()));
        }
    }

    /// Waits until this is somewhere on the screen.
    async fn shows(&mut self, text: &str) {
        while !self.screen().iter().any(|line| line.contains(text)) {
            let next = timeout(Duration::from_secs(20), self.browser.next()).await;
            next.unwrap_or_else(|_| panic!("no {text}: {:#?}", self.screen()));
        }
    }

    fn screen(&mut self) -> Vec<String> {
        screen(&mut self.browser.view, 160, 20)
    }

    /// Selects something in the open folder, once it is there.
    async fn select(&mut self, name: &str) {
        let is_there = |view: &View| {
            let open = view.tab().open.as_ref();
            open.is_some_and(|open| open.has(name.as_ref()))
        };
        self.until(name, is_there).await;
        self.press(&format!("/{name}\n"));
        let selected = self.browser.view.tab().selected().unwrap();
        assert_eq!(selected.entry.name, name);
    }
}

fn open(device: &TestDevice, path: &str, here: &Path) -> Browser {
    let (node, client) = (device.node().clone(), device.client().clone());
    Browser::new(node, client, device.peer("a"), path, here)
}

#[tokio::test]
async fn files_are_downloaded_uploaded_moved_and_deleted_with_keys() {
    let mut view = Browsing::start("", |setup, own| {
        fs::create_dir_all(setup.shared.join("trip/deep")).unwrap();
        write(&setup.shared.join("trip"), "photo.jpg", "a photo");
        write(&setup.shared.join("trip/deep"), "x", "x");
        write(own, "mine.txt", "mine");
        fs::create_dir(own.join("album")).unwrap();
        write(&own.join("album"), "song", "la");
    })
    .await;
    let (shared, own) = (view.setup.shared.clone(), view.own.clone());
    view.press("l");
    view.select("trip").await;
    view.press("l");
    view.select("photo.jpg").await;
    view.shows("a photo").await;
    // Enter downloads a file. Marks and pasting do the same for more of them.
    view.press("\n");
    view.shows("Downloaded photo.jpg").await;
    assert_eq!(fs::read(own.join("photo.jpg")).unwrap(), b"a photo");
    view.select("deep").await;
    view.press("y2p");
    view.shows("Downloaded deep").await;
    view.select("deep").await;
    assert_eq!(names(&own.join("deep")), ["x"]);

    view.select("mine.txt").await;
    view.press(" ");
    view.select("album").await;
    view.press(" y1p");
    view.shows("Uploaded").await;
    view.select("album").await;
    assert_eq!(names(&shared.join("trip/album")), ["song"]);
    assert_eq!(fs::read(shared.join("trip/mine.txt")).unwrap(), b"mine");

    view.press("anew folder\n");
    view.shows("Created new folder").await;
    view.select("mine.txt").await;
    view.press("x");
    view.select("new folder").await;
    view.press("l");
    view.until("opening", |view| view.tab().open.is_some())
        .await;
    view.press("p");
    view.shows("Moved mine.txt").await;
    view.select("mine.txt").await;
    view.press("r-2\n");
    view.shows("Renamed").await;
    view.select("mine-2.txt").await;
    assert_eq!(names(&shared.join("trip/new folder")), ["mine-2.txt"]);

    view.press("hh");
    view.select("trip").await;
    view.press("d");
    view.shows("Delete the folder trip with 4 files").await;
    view.press("y");
    view.shows("Deleted the folder trip").await;
    assert!(names(&shared).is_empty());
    view.shows("Nothing here").await;
    // The files of this device are as they were.
    assert_eq!(names(&own), ["album", "deep", "mine.txt", "photo.jpg"]);
}

#[tokio::test]
async fn a_folder_to_send_into_is_picked_and_created_with_keys() {
    let (setup, own) = writable().await;
    fs::create_dir(setup.shared.join("trip")).unwrap();
    let (node, client) = (setup.b.node().clone(), setup.b.client().clone());
    let browser = Browser::picking(node, client, setup.b.peer("a"), "x".into());
    let mut view = Browsing {
        browser,
        setup,
        own,
    };
    view.select("files").await;
    view.press("l");
    view.select("trip").await;
    view.press("\n");
    view.shows("p: send into files/trip ").await;
    view.shows("Nothing here").await;
    view.press("anew\n");
    view.shows("Created new").await;
    view.select("new").await;
    view.press("l");
    view.shows("p: send into files/trip/new ").await;
    view.press("p");
    assert!(view.browser.view.is_left);
    let picking = view.browser.view.picking.as_ref().unwrap();
    assert_eq!(picking.folder, Some(PathBuf::from("files/trip/new")));
    assert_eq!(names(&view.setup.shared.join("trip")), ["new"]);
    // Nothing of this device was looked at.
    assert!(view.browser.view.tabs[1].open.is_none());
}

#[tokio::test]
async fn existing_files_are_only_replaced_with_a_capital_p() {
    let mut view = Browsing::start("files", |setup, own| {
        write(&setup.shared, "a.txt", "theirs");
        write(own, "a.txt", "mine");
        fs::create_dir(setup.shared.join("dir")).unwrap();
        write(&setup.shared.join("dir"), "a.txt", "other");
    })
    .await;
    let (shared, own) = (view.setup.shared.clone(), view.own.clone());
    view.select("a.txt").await;
    view.press("y2p");
    view.shows("paste with P").await;
    assert_eq!(fs::read(own.join("a.txt")).unwrap(), b"mine");
    view.press("y1p");
    view.shows("files/a.txt already exists").await;
    view.shows("paste with P").await;
    assert_eq!(fs::read(shared.join("a.txt")).unwrap(), b"theirs");
    // Moving has no way to replace.
    view.select("a.txt").await;
    view.press("x");
    view.select("dir").await;
    view.press("l");
    view.select("a.txt").await;
    view.press("p");
    view.shows("files/dir/a.txt already exists. Use another name")
        .await;
    assert_eq!(fs::read(shared.join("dir/a.txt")).unwrap(), b"other");

    view.press("hadir\n");
    view.shows("files/dir already exists. Use another name")
        .await;
    view.press("2y1");
    view.select("a.txt").await;
    view.press("P");
    view.shows("Uploaded a.txt").await;
    assert_eq!(fs::read(shared.join("a.txt")).unwrap(), b"mine");
}

#[tokio::test]
async fn read_only_and_missing_mounts_are_marked() {
    let mut view = Browsing::start("", |setup, _| {
        write(&setup.shared, "a.txt", "x");
        symlink("/etc/hosts", setup.shared.join("out")).unwrap();
    })
    .await;
    let usb = view.setup.temp.path().join("usb");
    fs::create_dir(&usb).unwrap();
    view.setup.a.mount("usb", &usb, "").await;
    view.setup.a.mount("files", &view.setup.shared, ":ro").await;
    fs::remove_dir(&usb).unwrap();
    view.browser.press(crossterm::event::KeyCode::F(5).into());
    view.select("usb").await;
    view.shows("unavailable").await;
    view.press("l");
    view.shows("Maybe its disk is unplugged").await;
    view.select("files").await;
    view.press("l");
    view.shows("files  read-only").await;
    view.select("out").await;
    view.shows("Leads to /etc/hosts").await;
    view.press("d");
    view.shows("This shared folder is read-only").await;
}

#[tokio::test]
async fn the_view_survives_changes_and_a_peer_that_goes_away() {
    // A file, and a folder that isn't there: the one around it opens.
    let mut view = Browsing::start("files/dir/a.txt", |setup, _| {
        fs::create_dir(setup.shared.join("dir")).unwrap();
        write(&setup.shared.join("dir"), "a.txt", "x");
        write(&setup.shared.join("dir"), "0.txt", "x");
    })
    .await;
    let at = |view: &Browsing| view.browser.view.tab().path.clone();
    assert_eq!(at(&view), PathBuf::from("files/dir"));
    let selected = view.browser.view.tab().selected().unwrap();
    assert_eq!(selected.entry.name, "a.txt");
    let refresh = |view: &mut Browsing| {
        view.browser.press(crossterm::event::KeyCode::F(5).into());
    };
    fs::rename(view.setup.shared.join("dir"), view.setup.shared.join("new")).unwrap();
    refresh(&mut view);
    view.select("new").await;
    assert_eq!(at(&view), PathBuf::from("files"));

    view.setup.a.stop().await;
    refresh(&mut view);
    view.shows("can't reach a").await;
    view.select("new").await;
    let mut a = view.setup.a;
    a.restart(&[]).await;
    view.setup.b.set_addresses("a", &[&a.address()]);
    view.setup.a = a;
    write(&view.setup.shared, "later.txt", "x");
    refresh(&mut view);
    view.select("later.txt").await;

    view.setup.a.node().db.stop_serving(&["b".into()]).unwrap();
    refresh(&mut view);
    view.shows("beam share resume b").await;
}

#[tokio::test]
async fn a_peer_that_never_answers_blocks_nothing() {
    let mut view = Browsing::start("files", |setup, own| {
        write(&setup.shared, "a.txt", "x");
        write(&setup.shared, "b.txt", "x");
        write(own, "mine.txt", "my text");
    })
    .await;
    // Accepts connections, and that is all.
    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = silent.local_addr().unwrap().to_string();
    view.setup.b.set_addresses("a", &[&address]);
    view.select("a.txt").await;
    view.press("\nj\n");
    let is_running = |view: &View| view.transfers[0].state == State::Running;
    view.until("starting", is_running).await;
    view.press("2");
    view.shows("my text").await;
    view.press("jk1q");
    view.shows("Stop it and leave?").await;
    view.press("\x1bwkx");
    assert_eq!(view.browser.view.transfers[0].state, State::Stopped);
    // The next one starts right away, and stops when the view is closed.
    let is_next = |view: &View| view.transfers[1].state == State::Running;
    view.until("starting", is_next).await;
    let closing = view.browser.close();
    timeout(Duration::from_secs(5), closing).await.unwrap();
    assert_eq!(names(&view.own), ["mine.txt"]);
}

#[tokio::test]
async fn previews_wait_until_the_selection_stays() {
    let mut view = Browsing::start("files", |setup, _| {
        for n in 0..30 {
            write(&setup.shared, &format!("{n:02}"), format!("text {n:02}"));
        }
    })
    .await;
    let previews = |view: &View| matches!(view.preview.content, Content::Text(_));
    view.until("the first preview", previews).await;
    for _ in 0..20 {
        view.press("j");
    }
    view.until("the last preview", previews).await;
    view.shows("text 20").await;
}

//! Images and files, copied or sent by hand.

use std::fs::{self, File, Permissions};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::Result;
use bytes::Bytes;
use tempfile::{TempDir, tempdir};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

use super::memory::{LARGE, measure};
use super::{QUIET, TestDevice, describe, eventually};
use crate::cli::receive::{receive_all, start};
use crate::cli::send::inbox::deliver;
use crate::client::{CallError, Link};
use crate::clipboard::{Content, Formats};
use crate::content::files::contents;
use crate::protocol::{Answer, Format, Offer, Part, Refusal};
use crate::receiving::Options;
use crate::util::now_ms;

impl TestDevice {
    /// Runs `beam receive`. Aborting it closes the command.
    pub async fn receive(&self, options: Options) -> JoinHandle<Result<()>> {
        self.receive_until(options, false).await
    }

    async fn receive_until(&self, options: Options, once: bool) -> JoinHandle<Result<()>> {
        let folder = options.folder.clone();
        let mut connection = start(&self.home, options).await.unwrap();
        tokio::spawn(async move { receive_all(&mut connection, folder.as_deref(), once).await })
    }

    pub async fn send(&self, peer: &str, content: Content) -> Result<Vec<Part>> {
        deliver(self.node().clone(), peer, content, false).await
    }

    pub async fn send_file(&self, peer: &str, path: &Path) -> Result<Vec<Part>> {
        self.send(peer, Content::Files(vec![path.into()])).await
    }

    /// The history, oldest first, like `files report.pdf sent by hand`.
    fn history(&self) -> Vec<String> {
        let entries = self.entries().into_iter().rev();
        let lines = entries.flat_map(|entry| {
            let to = entry.to.iter().map(|to| (&to.status[..], &to.reason));
            let mut results: Vec<_> = to.collect();
            if !entry.own {
                let is_failed = entry.problem.is_some();
                let status = if is_failed { "failed" } else { "received" };
                results.push((status, &entry.problem));
            }
            let line = |(status, reason): (&str, &Option<String>)| {
                let mut words = vec![entry.kind.clone()];
                words.extend(entry.name.clone());
                words.push(status.into());
                words.extend(entry.manual.then(|| "by hand:".into()));
                words.extend(reason.clone());
                words.join(" ")
            };
            results.into_iter().map(line).collect::<Vec<_>>()
        });
        lines.collect()
    }

    /// The files that are on the clipboard.
    pub fn files(&self) -> Vec<PathBuf> {
        match self.clipboard.content() {
            Some(Content::Files(paths)) => paths,
            _ => Vec::new(),
        }
    }
}

pub fn into_folder(folder: &Path) -> Options {
    Options {
        folder: Some(folder.into()),
        clipboard: false,
        from: None,
    }
}

pub fn to_clipboard() -> Options {
    Options {
        folder: None,
        clipboard: true,
        from: None,
    }
}

async fn pair(settings: &[(&str, &str)]) -> (TestDevice, TestDevice, TempDir) {
    let a = TestDevice::start("a", settings).await;
    let b = TestDevice::start("b", settings).await;
    a.pair_with(&b).await;
    (a, b, tempdir().unwrap())
}

pub fn write(folder: &Path, name: &str, content: impl AsRef<[u8]>) -> PathBuf {
    let path = folder.join(name);
    fs::write(&path, content).unwrap();
    path
}

/// A file that is large, but takes no space.
pub fn large(folder: &Path, size: u64) -> PathBuf {
    let path = folder.join("large");
    File::create(&path).unwrap().set_len(size).unwrap();
    path
}

/// A folder like an app: with a program, nested folders and links.
fn app(folder: &Path) -> PathBuf {
    let app = folder.join("Tool.app");
    fs::create_dir_all(app.join("Contents/Versions/A")).unwrap();
    fs::create_dir(app.join("Contents/Empty")).unwrap();
    let program = write(&app, "Contents/Versions/A/tool", "#!/bin/sh");
    fs::set_permissions(&program, Permissions::from_mode(0o755)).unwrap();
    let secret = write(&app, "Contents/secret", "x".repeat(200_000));
    fs::set_permissions(&secret, Permissions::from_mode(0o600)).unwrap();
    symlink("A", app.join("Contents/Versions/Current")).unwrap();
    symlink("Versions/Current/tool", app.join("Contents/tool")).unwrap();
    fs::set_permissions(app.join("Contents/Empty"), Permissions::from_mode(0o555)).unwrap();
    app
}

#[tokio::test]
async fn copied_images_and_formatted_text_arrive() {
    let (a, b, _temp) = pair(&[]).await;
    let formatted = vec![
        (Format::Text, b"hi".to_vec()),
        (Format::Html, b"<b>hi</b>".to_vec()),
        (Format::Rtf, b"{\\rtf1 hi}".to_vec()),
    ];
    let image = vec![(Format::Png, vec![0x89; 300_000])];
    for formats in [formatted, image] {
        let content = Content::Data(Formats::new(formats).unwrap());
        a.clipboard.copy_content(content.clone());
        eventually("receiving", || {
            b.clipboard.content().as_ref() == Some(&content)
        })
        .await;
    }
    sleep(QUIET).await;
    assert!(a.clipboard.written().is_empty());
    eventually("being sent", || a.history() == ["text sent", "image sent"]).await;
}

#[tokio::test]
async fn copied_files_arrive_identical_and_folders_are_noted() {
    let (a, b, temp) = pair(&[]).await;
    let report = write(temp.path(), "report ü.pdf", "x".repeat(300_000));
    let script = write(temp.path(), "run.sh", "#!/bin/sh");
    fs::set_permissions(&script, Permissions::from_mode(0o755)).unwrap();
    let empty = write(temp.path(), "empty", "");
    let folder = app(temp.path());

    a.clipboard.copy_files(std::slice::from_ref(&report));
    eventually("receiving one", || b.files().len() == 1).await;
    assert_eq!(describe(&b.files()[0]), describe(&report));

    let mixed = [empty.clone(), report.clone(), script.clone(), folder];
    a.clipboard.copy_files(&mixed);
    eventually("receiving several", || b.files().len() == 3).await;
    for (received, sent) in b.files().iter().zip([&empty, &report, &script]) {
        assert_eq!(describe(received), describe(sent));
    }
    sleep(QUIET).await;
    assert!(a.clipboard.written().is_empty());
    let expected = [
        "files report ü.pdf sent",
        "files Tool.app skipped folders are only sent by hand, with: beam send",
        "files empty and 2 more sent",
    ];
    assert_eq!(a.history(), expected);
    let expected = [
        "files report ü.pdf received",
        "files empty and 2 more received",
    ];
    assert_eq!(b.history(), expected);
}

#[tokio::test]
async fn files_missed_while_offline_arrive_as_they_were() {
    let (a, mut b, temp) = pair(&[]).await;
    b.stop().await;
    let path = write(temp.path(), "notes.txt", "when copied");
    a.clipboard.copy_files(std::slice::from_ref(&path));
    eventually("noticing the copy", || a.history().len() == 1).await;
    fs::write(&path, "changed later").unwrap();
    b.restart(&[]).await;
    eventually("receiving", || !b.files().is_empty()).await;
    assert_eq!(fs::read(&b.files()[0]).unwrap(), b"when copied");
}

#[tokio::test]
async fn copies_over_a_limit_are_skipped_with_the_reason() {
    let (a, mut b, temp) = pair(&[("max_item_size", "1000B")]).await;
    b.restart(&[("max_item_size", "10B")]).await;
    b.sync(None).await;
    a.clipboard
        .copy_files(&[write(temp.path(), "big", [1; 1001])]);
    eventually("skipping", || a.history().len() == 1).await;
    a.clipboard.copy(&"x".repeat(1001));
    eventually("skipping", || a.history().len() == 2).await;
    a.clipboard
        .copy_files(&[write(temp.path(), "medium", [1; 11])]);
    eventually("being refused", || {
        a.history()
            .last()
            .is_some_and(|line| line.contains("medium skipped"))
    })
    .await;
    let expected = [
        "files big skipped over the 1KB limit",
        "text skipped over the 1KB limit",
        "files medium skipped over the size limit of b (10B)",
    ];
    assert_eq!(a.history(), expected);
    assert!(b.clipboard.written().is_empty());
}

#[tokio::test]
async fn a_folder_sent_by_hand_arrives_identical_and_replaces_nothing() {
    let (a, b, temp) = pair(&[]).await;
    let output = temp.path().join("output");
    fs::create_dir(&output).unwrap();
    let app = app(temp.path());
    let note = write(temp.path(), "note.txt", "mine");
    write(&output, "note.txt", "already there");
    b.clipboard.copy("on the clipboard");
    a.receives("on the clipboard").await;

    let receiving = b.receive(into_folder(&output)).await;
    for _ in 0..2 {
        let content = Content::Files(vec![app.clone(), note.clone()]);
        a.send("b", content).await.unwrap();
    }
    a.send("b", Content::text("some text")).await.unwrap();
    let names: Vec<_> = contents(&output)
        .unwrap()
        .into_iter()
        .map(|path| path.file_name().unwrap().to_str().unwrap().to_owned())
        .collect();
    let expected = [
        "Tool (2).app",
        "Tool.app",
        "note (2).txt",
        "note (3).txt",
        "note.txt",
        "text.txt",
    ];
    assert_eq!(names, expected);
    for name in ["Tool.app", "Tool (2).app"] {
        let received = describe(&output.join(name)).join("\n");
        assert_eq!(
            received.replace(name, "Tool.app"),
            describe(&app).join("\n")
        );
    }
    assert_eq!(fs::read(output.join("note.txt")).unwrap(), b"already there");
    assert_eq!(fs::read(output.join("note (2).txt")).unwrap(), b"mine");
    assert_eq!(fs::read(output.join("text.txt")).unwrap(), b"some text");
    for name in ["note (2).txt", "text.txt"] {
        if cfg!(not(target_os = "macos")) {
            break;
        }
        let marked = Command::new("/usr/bin/xattr")
            .args(["-p", "com.apple.quarantine"])
            .arg(output.join(name))
            .output();
        assert!(marked.unwrap().status.success(), "{name}");
    }

    sleep(QUIET).await;
    assert_eq!(b.clipboard.text(), "on the clipboard");
    assert!(b.clipboard.written().is_empty());
    assert_eq!(a.clipboard.written(), ["on the clipboard"]);
    let by_hand = |device: &TestDevice| {
        let history = device.history();
        let by_hand = history.into_iter().filter(|line| line.contains("hand"));
        by_hand.collect::<Vec<_>>()
    };
    let name = "files Tool.app and 1 more";
    let sent = format!("{name} sent by hand:");
    assert_eq!(by_hand(&a), [&sent, &sent, "text sent by hand:"]);
    let received = format!("{name} received by hand:");
    assert_eq!(
        by_hand(&b),
        [&received, &received, "text received by hand:"]
    );
    receiving.abort();
}

#[tokio::test]
async fn sending_by_hand_needs_a_peer_that_is_receiving() {
    let (a, b, temp) = pair(&[]).await;
    let c = TestDevice::start("c", &[]).await;
    c.pair_with(&b).await;
    let send = async |from: &TestDevice| {
        let result = from.send("b", Content::text("x")).await;
        result.err().map(|error| error.to_string())
    };
    assert!(send(&a).await.unwrap().contains("beam receive"));

    let only_c = Options {
        from: Some("c".into()),
        ..into_folder(temp.path())
    };
    let receiving = b.receive(only_c).await;
    assert!(send(&a).await.unwrap().contains("another device"));
    assert_eq!(send(&c).await, None);
    // One at a time.
    let error = start(&b.home, to_clipboard()).await.err().unwrap();
    assert!(error.to_string().contains("already running"));

    receiving.abort();
    let _ = receiving.await;
    eventually("closing", || b.home.socket().exists()).await;
    sleep(QUIET).await;
    assert!(send(&c).await.unwrap().contains("beam receive"));
    let unknown = Options {
        from: Some("nobody".into()),
        ..to_clipboard()
    };
    let error = start(&b.home, unknown).await.err().unwrap();
    assert!(error.to_string().contains("no peer named nobody"));
    let expected = [
        "text failed by hand: not receiving",
        "text failed by hand: only receiving from another device",
    ];
    assert_eq!(a.history(), expected);
}

#[tokio::test]
async fn receiving_once_ends_after_the_first_success() {
    let (a, b, temp) = pair(&[]).await;
    let output = temp.path().join("output");
    fs::create_dir(&output).unwrap();
    let receiving = b.receive_until(into_folder(&output), true).await;
    fs::set_permissions(&output, Permissions::from_mode(0o500)).unwrap();
    a.send("b", Content::text("fails")).await.unwrap_err();
    fs::set_permissions(&output, Permissions::from_mode(0o700)).unwrap();
    a.send("b", Content::text("works")).await.unwrap();
    receiving.await.unwrap().unwrap();
    assert_eq!(fs::read(output.join("text.txt")).unwrap(), b"works");
    // The background program may need a moment to notice.
    let refused = async {
        loop {
            let error = a.send("b", Content::text("late")).await.unwrap_err();
            if error.to_string().contains("beam receive") {
                break;
            }
        }
    };
    timeout(Duration::from_secs(10), refused).await.unwrap();

    let receiving = b.receive_until(to_clipboard(), true).await;
    a.send("b", Content::text("once more")).await.unwrap();
    b.receives("once more").await;
    receiving.await.unwrap().unwrap();
}

#[tokio::test]
async fn receiving_to_the_clipboard_does_not_send_it_on() {
    let (a, b, temp) = pair(&[]).await;
    let c = TestDevice::start("c", &[]).await;
    b.pair_with(&c).await;
    // Neither matters for something that both people chose to do.
    b.node().db.set_paused(true).unwrap();
    b.machine.set(Some((1, false)), u64::MAX);
    let receiving = b.receive(to_clipboard()).await;
    a.send("b", Content::text("by hand")).await.unwrap();
    b.receives("by hand").await;
    let folder = app(temp.path());
    a.send_file("b", &folder).await.unwrap();
    eventually("receiving the folder", || !b.files().is_empty()).await;
    assert!(b.files()[0].starts_with(b.home.content()));
    assert_eq!(describe(&b.files()[0]), describe(&folder));
    receiving.abort();
    let _ = receiving.await;
    sleep(QUIET).await;

    // With a folder, files go there, and the clipboard points to them.
    let output = temp.path().join("output");
    fs::create_dir(&output).unwrap();
    let options = Options {
        clipboard: true,
        ..into_folder(&output)
    };
    let _receiving = b.receive(options).await;
    let note = write(temp.path(), "note.txt", "x");
    a.send_file("b", &note).await.unwrap();
    let saved = output.join("note.txt");
    eventually("receiving the note", || b.files() == [saved.clone()]).await;
    a.send("b", Content::text("just text")).await.unwrap();
    b.receives("just text").await;
    assert_eq!(contents(&output).unwrap(), [saved]);

    sleep(QUIET).await;
    assert!(a.clipboard.written().is_empty() && c.clipboard.written().is_empty());
    let expected = [
        "text received by hand:",
        "files Tool.app received by hand:",
        "files note.txt received by hand:",
        "text received by hand:",
    ];
    assert_eq!(b.history(), expected);
}

#[tokio::test]
async fn limits_for_sending_by_hand_depend_on_where_it_goes() {
    let (a, b, temp) = pair(&[("max_item_size", "100B"), ("min_free_space", "1MB")]).await;
    let file = write(temp.path(), "file", [1; 101]);
    let output = temp.path().join("output");
    fs::create_dir(&output).unwrap();
    let receiving = b.receive(to_clipboard()).await;
    let error = a.send_file("b", &file).await.unwrap_err().to_string();
    assert!(error.contains("only takes up to 100B"), "{error}");
    receiving.abort();
    let _ = receiving.await;
    sleep(QUIET).await;

    let _receiving = b.receive(into_folder(&output)).await;
    a.send_file("b", &file).await.unwrap();
    b.machine.set(None, 1_000_100);
    let error = a.send_file("b", &file).await.unwrap_err().to_string();
    assert!(error.contains("low disk space"), "{error}");
    b.machine.set(None, 1_000_101);
    a.send_file("b", &file).await.unwrap();
}

#[tokio::test]
async fn a_transfer_that_cannot_be_saved_ends_early_with_the_reason() {
    let (a, b, temp) = pair(&[]).await;
    let output = temp.path().join("output");
    fs::create_dir(&output).unwrap();
    let _receiving = b.receive(into_folder(&output)).await;
    fs::set_permissions(&output, Permissions::from_mode(0o500)).unwrap();
    // Sending all of it would take far too long.
    let file = large(temp.path(), 500_000_000_000);
    let error = a.send_file("b", &file).await.unwrap_err().to_string();
    assert!(
        error.starts_with("b could not save it: can't write to"),
        "{error}"
    );
    fs::set_permissions(&output, Permissions::from_mode(0o700)).unwrap();
    // It goes on receiving.
    a.send("b", Content::text("x")).await.unwrap();
    assert_eq!(contents(&output).unwrap(), [output.join("text.txt")]);

    let file = write(temp.path(), "log", "one");
    fs::set_permissions(&file, Permissions::from_mode(0o0)).unwrap();
    let error = a.send_file("b", &file).await.unwrap_err().to_string();
    assert!(
        error.contains("can't read") && error.contains("log"),
        "{error}"
    );
}

#[tokio::test]
async fn an_interrupted_transfer_leaves_nothing_behind() {
    let (a, b, temp) = pair(&[]).await;
    let output = temp.path().join("output");
    fs::create_dir(&output).unwrap();
    let file = large(temp.path(), 5_000_000_000);
    let left = || contents(&output).unwrap();
    let start_sending = || {
        let (node, file) = (a.node().clone(), file.clone());
        tokio::spawn(async move { deliver(node, "b", Content::Files(vec![file]), false).await })
    };

    // The sender goes away.
    let receiving = b.receive(into_folder(&output)).await;
    let sending = start_sending();
    eventually("starting", || !left().is_empty()).await;
    sending.abort();
    eventually("cleaning up", || left().is_empty()).await;
    eventually("noting it", || b.history().len() == 1).await;
    assert!(b.history()[0].contains("failed by hand: the connection was interrupted"));

    // The receiver stops.
    let sending = start_sending();
    eventually("starting again", || {
        assert!(!sending.is_finished(), "{:?}", b.history());
        !left().is_empty()
    })
    .await;
    receiving.abort();
    let error = sending.await.unwrap().unwrap_err().to_string();
    assert_eq!(error, "b stopped receiving");
    eventually("cleaning up again", || left().is_empty()).await;
    assert_eq!(
        a.history(),
        ["files large failed by hand: it stopped receiving"]
    );

    // The same on the way to the clipboard.
    let file = large(temp.path(), 100_000_000);
    let receiving = b.receive(to_clipboard()).await;
    let sending = {
        let node = a.node().clone();
        tokio::spawn(async move { deliver(node, "b", Content::Files(vec![file]), false).await })
    };
    eventually("starting to the clipboard", || !b.kept().is_empty()).await;
    receiving.abort();
    let error = sending.await.unwrap().unwrap_err().to_string();
    assert_eq!(error, "b stopped receiving");
    eventually("cleaning up the rest", || b.kept().is_empty()).await;
    sleep(QUIET).await;
    assert!(b.clipboard.written().is_empty());
}

#[tokio::test]
async fn damaged_and_malicious_archives_are_refused() {
    let (a, b, temp) = pair(&[]).await;
    let output = temp.path().join("output");
    fs::create_dir(&output).unwrap();
    let _receiving = b.receive(into_folder(&output)).await;
    let mut header = tar::Header::new_gnu();
    header.as_old_mut().name[..4].copy_from_slice(b"../x");
    header.set_entry_type(tar::EntryType::Regular);
    header.set_mode(0o644);
    header.set_mtime(0);
    header.set_size(0);
    header.set_cksum();
    let escaping = [header.as_bytes(), &[0; 1024][..]].concat();
    let peer = a.peer("b");
    for stream in [escaping, vec![7; 2000], Vec::new()] {
        for manual in [false, true] {
            let part = Part {
                entries: 1,
                ..Part::data(Format::Files, 0)
            };
            let offer = Offer::new(now_ms(), vec![part], manual);
            let (answer, address) = a.client().offer(&peer, &offer).await.unwrap();
            assert_eq!(answer, Answer::Accept);
            let content = Bytes::from(stream.clone()).into();
            let result = a
                .client()
                .send_content(&peer, &address, &offer.id, content)
                .await;
            assert!(
                matches!(
                    result,
                    Err(CallError::Refused(
                        Refusal::Invalid(_) | Refusal::Declined(_)
                    ))
                ),
                "{result:?}"
            );
        }
    }
    sleep(QUIET).await;
    assert!(contents(&output).unwrap().is_empty() && b.kept().is_empty());
    assert!(!temp.path().join("x").exists() && !b.home.dir().join("x").exists());
    assert!(b.clipboard.written().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn memory_stays_flat_with_large_files() {
    const MOST: usize = 50_000_000;
    let _alone = LARGE.lock().await;
    let (a, b, temp) = pair(&[]).await;
    let file = large(temp.path(), 100_000_000);
    let used = measure();
    a.clipboard.copy_files(std::slice::from_ref(&file));
    eventually("receiving 100MB", || !b.files().is_empty()).await;
    assert_eq!(fs::metadata(&b.files()[0]).unwrap().len(), 100_000_000);
    assert!(used() < MOST, "{} bytes for 100MB", used());

    let output = temp.path().join("output");
    fs::create_dir(&output).unwrap();
    let _receiving = b.receive(into_folder(&output)).await;
    let file = large(temp.path(), 1_000_000_000);
    let used = measure();
    a.send_file("b", &file).await.unwrap();
    let received = fs::metadata(output.join("large")).unwrap();
    assert_eq!(received.len(), 1_000_000_000);
    assert!(used() < MOST, "{} bytes for 1GB", used());
}

//! Sending into a folder of a peer.

use std::fs::{self, Permissions};
use std::future::pending;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use anyhow::Result;

use super::memory::{LARGE, measure};
use super::proxy::{contains, limit_uploads, lose_a_reply, record_traffic};
use super::requests::Forged;
use super::serving::{Setup, names, pattern, problem, setup};
use super::transfers::{large, write};
use super::{TestDevice, describe, eventually};
use crate::cli::send::Progress;
use crate::cli::{fetch, send};
use crate::client::CallError;
use crate::config::Config;
use crate::content::archive::Archive;
use crate::content::files::contents;
use crate::content::pipe::pipe;
use crate::crypto::stream::Mode;
use crate::node::Node;
use crate::protocol::*;
use crate::serving::Serving;
use crate::util::random;

impl TestDevice {
    /// Runs `beam send <paths> --to a:<folder>`.
    async fn upload(&self, paths: &[&Path], folder: &str, force: bool) -> Result<Vec<String>> {
        let paths: Vec<PathBuf> = paths.iter().map(|path| path.into()).collect();
        let archive = Archive::of(&paths)?;
        let (client, peer) = (self.client(), self.peer("a"));
        let (progress, stop) = (Progress::default(), pending());
        let uploaded = send::folder::send(client, &peer, archive, folder, force, &progress, stop);
        Ok(uploaded.await?.paths)
    }

    async fn upload_problem(&self, path: &Path, folder: &str, force: bool) -> FileProblem {
        let uploaded = self.upload(&[path], folder, force).await;
        problem(uploaded.map_err(|error| error.downcast::<CallError>().unwrap()))
    }
}

/// Like `setup`, but `b` can change what is in the mount. Also returns a folder with files of `b`.
pub async fn writable() -> (Setup, PathBuf) {
    let setup = setup().await;
    setup.a.mount("files", &setup.shared, "").await;
    let own = setup.temp.path().join("own");
    fs::create_dir(&own).unwrap();
    (setup, own)
}

/// An upload whose requests are sent one by one.
pub struct Slow<'a> {
    setup: &'a Setup,
    offer: UploadOffer,
    stream: Vec<u8>,
}

impl<'a> Slow<'a> {
    pub fn new(setup: &'a Setup, path: &Path, folder: &str) -> Self {
        let archive = Archive::of(&[path.into()]).unwrap();
        let mut stream = Vec::new();
        let everything = 0..archive.length();
        archive
            .write(everything, &mut stream, &Default::default())
            .unwrap();
        let items = archive.top_level().map(|(name, is_folder)| UploadItem {
            name: name.to_str().unwrap().into(),
            is_folder,
        });
        let offer = UploadOffer {
            id: hex::encode(random::<16>()),
            folder: folder.into(),
            part: archive.part(),
            items: items.collect(),
            force: false,
        };
        Self {
            setup,
            offer,
            stream,
        }
    }

    async fn ask(&self) -> Result<serde_json::Value, Refusal> {
        let (a, b) = (&self.setup.a, &self.setup.b);
        let request = serde_json::to_vec(&FileRequest::Upload(self.offer.clone())).unwrap();
        let request = Forged::new(FILES).sealed(b, a, &request);
        request.ask(b, a).await.unwrap()
    }

    pub async fn is_accepted(&self) {
        let answer = self.ask().await.unwrap();
        assert!(answer["Ok"]["folder"].is_string(), "{answer}");
    }

    /// Sends the first half as piece 0, or the second half as piece 1.
    pub async fn half(&self, number: u64) -> Result<(), Refusal> {
        self.half_in(number, [Mode::Encrypted; 2]).await
    }

    async fn half_in(&self, number: u64, modes: [Mode; 2]) -> Result<(), Refusal> {
        let (a, b) = (&self.setup.a, &self.setup.b);
        let (first, second) = self.stream.split_at(self.stream.len() / 2);
        let data = if number == 0 { first } else { second };
        let mut piece = Forged::piece(&self.offer.id, number, number == 1);
        [piece.mode, piece.reply_mode] = modes;
        let answer = piece.sealed(b, a, data).ask(b, a).await;
        answer.unwrap().map(drop)
    }
}

/// Waits until this file is being written in the temporary folder that is in `folder`, which it returns.
pub async fn arriving(folder: &Path, file: &str) -> PathBuf {
    let is_there = || {
        let mut inside = contents(folder).unwrap().into_iter();
        inside.find(|path| path.join(file).exists())
    };
    eventually("starting to save", || is_there().is_some()).await;
    is_there().unwrap()
}

#[tokio::test]
async fn files_and_folders_arrive_identical_and_missing_folders_are_created() {
    let (setup, own) = writable().await;
    let (b, shared) = (&setup.b, &setup.shared);
    // The history doesn't list it, on neither side.
    for device in [&setup.a, b] {
        device.node().store.start_history(None).unwrap();
    }
    let file = write(&own, "report.pdf", [7; 200_000]);
    let empty = write(&own, "empty", "");
    let dir = own.join("dir");
    fs::create_dir_all(dir.join("sub/nothing")).unwrap();
    let program = write(&dir, "sub/run", "#!/bin/sh");
    fs::set_permissions(&program, Permissions::from_mode(0o750)).unwrap();
    symlink("sub/run", dir.join("run")).unwrap();
    let all = [&*file, &empty, &dir];
    for (folder, place) in [
        ("files", shared.clone()),
        ("files/new/ü 1", shared.join("new/ü 1")),
        ("files/new/ü 1/deeper", shared.join("new/ü 1/deeper")),
    ] {
        let paths = b.upload(&all, folder, false).await.unwrap();
        let expected = ["report.pdf", "empty", "dir"].map(|name| place.join(name));
        assert_eq!(
            paths,
            expected.each_ref().map(|path| path.to_str().unwrap())
        );
        for (path, original) in expected.iter().zip(all) {
            assert_eq!(describe(path), describe(original));
        }
    }
    assert_eq!(names(shared), ["dir", "empty", "new", "report.pdf"]);
    assert!(setup.a.entries().is_empty() && b.entries().is_empty());

    // A folder can be reached through a link that stays in the mount.
    symlink("new", shared.join("link")).unwrap();
    let paths = b.upload(&[&file], "files/link", false).await.unwrap();
    assert_eq!(Path::new(&paths[0]), shared.join("new/report.pdf"));
}

#[tokio::test]
async fn nothing_is_created_before_everything_arrived() {
    let (setup, own) = writable().await;
    let file = write(&own, "a.txt", [7; 5000]);
    fs::create_dir(setup.shared.join("dir")).unwrap();
    let slow = Slow::new(&setup, &file, "files/dir/new/folder");
    slow.is_accepted().await;
    assert!(names(&setup.shared.join("dir")).is_empty());
    slow.half(0).await.unwrap();
    arriving(&setup.shared.join("dir"), "a.txt").await;
    let there = names(&setup.shared.join("dir"));
    assert!(
        there.len() == 1 && there[0].starts_with(".beam-"),
        "{there:?}"
    );
    slow.half(1).await.unwrap();
    // The reply may have been lost, so it is sent again.
    slow.half(1).await.unwrap();
    assert_eq!(names(&setup.shared.join("dir")), ["new"]);
    assert_eq!(
        fs::read(setup.shared.join("dir/new/folder/a.txt")).unwrap(),
        [7; 5000]
    );
}

#[tokio::test]
async fn an_upload_that_may_not_go_on_leaves_nothing_behind() {
    let (setup, own) = writable().await;
    let (a, shared) = (&setup.a, &setup.shared);
    let file = write(&own, "a.txt", [7; 5000]);
    let elsewhere = setup.temp.path().join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    // What happens after the first piece, or after the offer.
    for start in [true, false] {
        for (change, expected) in [
            ("share pause", FileProblem::NotServed),
            ("share remove", FileProblem::NoMount),
            ("another folder", FileProblem::NoMount),
            ("read-only", FileProblem::ReadOnly),
        ] {
            let slow = Slow::new(&setup, &file, "files/new");
            slow.is_accepted().await;
            if start {
                slow.half(0).await.unwrap();
            }
            match change {
                "share pause" => drop(a.node().db.stop_serving(&[]).unwrap()),
                "share remove" => a.unmount("b", &["files"]).await.unwrap(),
                "another folder" => a.mount("files", &elsewhere, "").await,
                _ => a.mount("files", shared, ":ro").await,
            }
            let result = slow.half(start.into()).await;
            assert_eq!(result, Err(Refusal::Files(expected)), "{change}");
            eventually("cleaning up", || names(shared).is_empty()).await;
            assert!(names(&elsewhere).is_empty());
            a.serve_to("b");
            a.mount("files", shared, "").await;
        }
    }

    // The disk doesn't take the rest.
    let slow = Slow::new(&setup, &own, "files/new");
    slow.is_accepted().await;
    slow.half(0).await.unwrap();
    fs::remove_dir_all(arriving(shared, "own/a.txt").await).unwrap();
    let result = slow.half(1).await;
    assert!(
        matches!(result, Err(Refusal::Files(FileProblem::NotSaved(_)))),
        "{result:?}"
    );
    assert!(names(shared).is_empty());

    // The sender goes away.
    let slow = Slow::new(&setup, &file, "files/new");
    slow.is_accepted().await;
    slow.half(0).await.unwrap();
    arriving(shared, "a.txt").await;
    eventually("cleaning up", || names(shared).is_empty()).await;
    assert_eq!(slow.half(1).await, Err(Refusal::Interrupted));
}

#[tokio::test]
async fn uploads_stay_in_the_own_mounts_and_end_with_them() {
    let (setup, own) = writable().await;
    let (a, b, shared) = (&setup.a, &setup.b, &setup.shared);
    let c = TestDevice::start_plain("c", &[]).await;
    a.pair_with(&c).await;
    a.serve_to("c");
    let other = setup.temp.path().join("other");
    fs::create_dir(&other).unwrap();
    a.mount_for("c", "files", &other, "").await;
    a.mount_for("c", "secret", &other, "").await;
    let file = write(&own, "a.txt", [7; 5000]);
    b.upload(&[&file], "files", false).await.unwrap();
    assert_eq!(
        (names(shared), names(&other).len()),
        (vec!["a.txt".into()], 0)
    );
    c.upload(&[&file], "files/new", false).await.unwrap();
    assert_eq!(names(&other), ["new"]);
    for folder in ["secret", "gone"] {
        let problem = b.upload_problem(&file, folder, false).await;
        assert_eq!(problem, FileProblem::NoMount, "{folder}");
    }

    let start = async || {
        let slow = Slow::new(&setup, &file, "files/slow");
        slow.is_accepted().await;
        slow.half(0).await.unwrap();
        slow
    };
    // Only that of `b` counts, also if `c` has the same folder under this name.
    let slow = start().await;
    a.mount_for("c", "files", shared, "").await;
    a.unmount("c", &["files"]).await.unwrap();
    slow.half(1).await.unwrap();
    assert_eq!(names(&shared.join("slow")), ["a.txt"]);
    fs::remove_dir_all(shared.join("slow")).unwrap();
    a.mount_for("c", "files", shared, "").await;
    let slow = start().await;
    a.unmount("b", &["files"]).await.unwrap();
    let refused = Err(Refusal::Files(FileProblem::NoMount));
    assert_eq!(slow.half(1).await, refused);
    eventually("cleaning up", || names(shared) == ["a.txt"]).await;
}

#[tokio::test]
async fn uploads_that_cannot_work_are_refused_before_anything_is_sent() {
    let setup = setup().await;
    let (a, b, shared) = (&setup.a, &setup.b, &setup.shared);
    let own = setup.temp.path().join("own");
    fs::create_dir_all(own.join("dir")).unwrap();
    let file = write(&own, "a.txt", "12345");
    let problem = async |folder| b.upload_problem(&file, folder, true).await;
    assert_eq!(problem("files/new").await, FileProblem::ReadOnly);
    a.mount("files", shared, "").await;
    write(shared, "file", "x");
    assert_eq!(problem("music").await, FileProblem::NoMount);
    for folder in ["files/file", "files/file/new"] {
        assert_eq!(problem(folder).await, FileProblem::NotAFolder);
    }
    a.machine.set(None, 1_000_000_004);
    assert_eq!(problem("files/new").await, FileProblem::LowSpace);
    a.machine.set(None, 1_000_000_005);
    b.upload(&[&file], "files", false).await.unwrap();

    // An existing name, also if it only differs in case and the disk can't tell those apart.
    let exists = |name: &str| FileProblem::Exists(format!("files/{name}"));
    let again = b.upload_problem(&file, "files", false).await;
    assert_eq!(again, exists("a.txt"));
    let shouted = write(&setup.temp.path().join("own/dir"), "A.TXT", "x");
    if shared.join("A.TXT").exists() {
        let again = b.upload_problem(&shouted, "files", false).await;
        assert_eq!(again, exists("A.TXT"));
    }
    let error = b.upload(&[&file], "files", false).await.unwrap_err();
    let error = fetch::explain(b.node(), &b.peer("a"), error).to_string();
    assert!(
        error.contains("a.txt already exists. Add --force"),
        "{error}"
    );
    a.node().db.stop_serving(&[]).unwrap();
    assert_eq!(problem("files").await, FileProblem::NotServed);
    assert_eq!(names(shared), ["a.txt", "file"]);
}

#[tokio::test]
async fn force_replaces_files_and_merges_folders() {
    let (setup, own) = writable().await;
    let (b, shared) = (&setup.b, &setup.shared);
    for (folder, content) in [(&own, "new"), (shared, "old")] {
        fs::create_dir(folder.join("dir")).unwrap();
        write(folder, "a.txt", content);
        write(folder, "dir/both", content);
        write(folder, &format!("dir/{content}"), content);
    }
    let (file, dir) = (own.join("a.txt"), own.join("dir"));
    let read = |name: &str| fs::read_to_string(shared.join(name)).unwrap();
    b.upload(&[&file, &dir], "files", false).await.unwrap_err();
    assert_eq!(
        (read("a.txt"), read("dir/both")),
        ("old".into(), "old".into())
    );
    b.upload(&[&file, &dir], "files", true).await.unwrap();
    let all = ["a.txt", "dir/both", "dir/new", "dir/old"].map(read);
    assert_eq!(all, ["new", "new", "new", "old"]);

    // A folder never replaces a file, or the other way round. At the top that is clear at once.
    for (path, there) in [(&file, "a.txt"), (&dir, "dir")] {
        let folder = shared.join("files");
        fs::create_dir(&folder).unwrap();
        if path.is_dir() {
            write(&folder, there, "x");
        } else {
            fs::create_dir(folder.join(there)).unwrap();
        }
        let before = describe(&folder);
        match b.upload_problem(path, "files/files", true).await {
            FileProblem::NotSaved(reason) => {
                let start = format!("files/files/{there} is");
                assert!(reason.starts_with(&start), "{reason}");
            }
            problem => panic!("{problem:?}"),
        }
        assert_eq!(describe(&folder), before);
        fs::remove_dir_all(folder).unwrap();
    }
    // Further inside, nothing is changed either.
    fs::remove_file(shared.join("dir/new")).unwrap();
    fs::create_dir(shared.join("dir/new")).unwrap();
    write(shared, "dir/both", "old");
    let problem = b.upload_problem(&dir, "files", true).await;
    assert!(matches!(problem, FileProblem::NotSaved(_)), "{problem:?}");
    assert_eq!(read("dir/both"), "old");
}

#[tokio::test]
async fn the_second_of_two_uploads_at_once_only_replaces_the_first_with_force() {
    let (setup, own) = writable().await;
    let shared = &setup.shared;
    let file = write(&own, "a.txt", [1; 5000]);
    let first = Slow::new(&setup, &file, "files/new");
    write(&own, "a.txt", [2; 5000]);
    let second = Slow::new(&setup, &file, "files/new");
    write(&own, "a.txt", [3; 5000]);
    let mut third = Slow::new(&setup, &file, "files/new");
    third.offer.force = true;
    for slow in [&first, &second, &third] {
        slow.is_accepted().await;
        slow.half(0).await.unwrap();
    }
    first.half(1).await.unwrap();
    let exists = FileProblem::Exists("files/new/a.txt".into());
    assert_eq!(second.half(1).await, Err(Refusal::Files(exists)));
    assert_eq!(fs::read(shared.join("new/a.txt")).unwrap(), [1; 5000]);
    third.half(1).await.unwrap();
    assert_eq!(fs::read(shared.join("new/a.txt")).unwrap(), [3; 5000]);
    assert_eq!(names(shared), ["new"]);
}

#[tokio::test]
async fn nothing_outside_of_a_mount_can_be_written() {
    let (setup, own) = writable().await;
    let shared = &setup.shared;
    let file = write(&own, "a.txt", "x");
    let outside = setup.temp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    symlink("..", shared.join("up")).unwrap();
    symlink("../outside", shared.join("beside")).unwrap();
    symlink("../outside/new", shared.join("nowhere")).unwrap();
    let before = names(shared);
    for (folder, expected) in [
        ("files/..", FileProblem::Outside),
        ("files/../outside", FileProblem::Outside),
        ("files/new/../../outside", FileProblem::Outside),
        ("files//outside", FileProblem::Outside),
        ("files/", FileProblem::Outside),
        ("files/up", FileProblem::Outside),
        ("files/up/outside/new", FileProblem::Outside),
        ("files/beside", FileProblem::Outside),
        // Following it would create the folder there.
        ("files/nowhere", FileProblem::NotFound),
        ("files/nowhere/new", FileProblem::NotFound),
        ("/etc", FileProblem::NoMount),
        ("", FileProblem::NoMount),
    ] {
        let problem = setup.b.upload_problem(&file, folder, true).await;
        assert_eq!(problem, expected, "{folder}");
    }
    let refused = |answer: Result<serde_json::Value, Refusal>| {
        let answer = answer.unwrap();
        assert!(answer["Err"]["not_saved"].is_string(), "{answer}");
    };
    for name in ["../x", "a/b", "a/", "/x", "..", ".", "", ".beam-x"] {
        let mut slow = Slow::new(&setup, &file, "files");
        slow.offer.items[0].name = name.into();
        refused(slow.ask().await);
    }
    refused(Slow::new(&setup, &file, "files/.beam-x/new").ask().await);
    let mut many = Slow::new(&setup, &file, "files");
    many.offer.items = vec![many.offer.items[0].clone(); MAX_UPLOADS + 1];
    refused(many.ask().await);
    // An archive without files, or something else.
    for part in [
        Part::data(Format::Files, 0),
        Part::data(Format::Text, 9),
        Part::data(Format::Unknown, 9),
    ] {
        let mut slow = Slow::new(&setup, &file, "files/new");
        slow.offer.part = part;
        slow.offer.items.clear();
        assert!(matches!(slow.ask().await, Err(Refusal::Invalid(_))));
    }
    let mut bad_id = Slow::new(&setup, &file, "files");
    bad_id.offer.id = "../x".into();
    assert!(matches!(bad_id.ask().await, Err(Refusal::Invalid(_))));

    // Something else than what was announced.
    let mut other = Slow::new(&setup, &file, "files");
    other.offer.items[0].name = "b.txt".into();
    other.is_accepted().await;
    other.half(0).await.unwrap();
    let result = other.half(1).await;
    assert!(
        matches!(&result, Err(Refusal::Files(FileProblem::NotSaved(reason))) if reason.contains("something else")),
        "{result:?}"
    );
    assert_eq!(names(shared), before);
    assert!(names(&outside).is_empty());

    // A folder that becomes a link while something is uploaded to it.
    let dir = shared.join("dir");
    fs::create_dir(&dir).unwrap();
    let slow = Slow::new(&setup, &file, "files/dir");
    slow.is_accepted().await;
    slow.half(0).await.unwrap();
    arriving(&dir, "a.txt").await;
    fs::rename(&dir, shared.join("moved")).unwrap();
    symlink(&outside, &dir).unwrap();
    assert_eq!(
        slow.half(1).await,
        Err(Refusal::Files(FileProblem::Outside))
    );
    assert!(names(&outside).is_empty());
}

#[tokio::test]
async fn beams_own_files_are_never_replaced() {
    let (setup, own) = writable().await;
    let (a, b) = (&setup.a, &setup.b);
    let home = fs::canonicalize(a.home.dir()).unwrap();
    let around = home.parent().unwrap();
    a.mount("around", around, "").await;
    let file = write(&own, "config.toml", "stolen");
    for folder in ["around/home", "around/home/new"] {
        let problem = b.upload_problem(&file, folder, true).await;
        assert_eq!(problem, FileProblem::NotFound);
    }
    let before = fs::read(home.join("config.toml")).unwrap();
    let dir = own.join("home");
    fs::create_dir(&dir).unwrap();
    write(&dir, "config.toml", "stolen");
    let is_refused = |problem: FileProblem| {
        let reason = problem.to_string();
        assert!(reason.contains("belongs to beam itself"), "{reason}");
    };
    // Before anything is sent, and whether or not it could be replaced.
    let mut slow = Slow::new(&setup, &dir, "around");
    for force in [false, true] {
        is_refused(b.upload_problem(&dir, "around", force).await);
        slow.offer.force = force;
        let answer = slow.ask().await.unwrap();
        assert!(answer["Err"]["not_saved"].is_string(), "{answer}");
    }
    assert_eq!(fs::read(home.join("config.toml")).unwrap(), before);
    assert_eq!(names(around), ["home"]);
}

/// It is somewhere in the mount, and can be a link.
#[tokio::test]
async fn a_settings_file_is_not_replaced_even_if_it_changed_meanwhile() {
    let (setup, own) = writable().await;
    let shared = &setup.shared;
    for name in ["dir", "own/dir"] {
        fs::create_dir(setup.temp.path().join(name)).unwrap();
    }
    fs::create_dir(shared.join("dir")).unwrap();
    write(&own.join("dir"), "beam.toml", [b'#'; 5000]);
    let file = shared.join("dir/beam.toml");
    for is_link in [false, true] {
        if is_link {
            let real = setup.temp.path().join("dir/real.toml");
            fs::rename(&file, &real).unwrap();
            symlink(&real, &file).unwrap();
        } else {
            write(shared, "dir/beam.toml", "name = \"a\"\n");
        }
        let home = setup.a.home.clone().with_config(&file).unwrap();
        let add_mount = |name: &str| {
            let mount = format!("b/{name}:{}", shared.display());
            Config::add_mounts(&home, &[mount.parse().unwrap()]).unwrap();
        };
        add_mount("files");
        let serving = Serving::new(&home, Arc::new(Node::open(&home).unwrap()));
        let mut slow = Slow::new(&setup, &own.join("dir"), "files");
        slow.offer.force = true;
        let considered = serving.consider(&setup.a.peer("b"), slow.offer);
        let (upload, _) = considered.map_err(|problem| panic!("{problem}")).unwrap();
        let (writer, stream) = pipe();
        let saving = tokio::task::spawn_blocking(move || serving.save(&upload, stream));
        let rest = slow.stream.split_off(slow.stream.len() / 2);
        writer.send(slow.stream.into()).await.unwrap();
        arriving(shared, "dir/beam.toml").await;
        // Every change of the settings makes a new file.
        add_mount(if is_link { "more" } else { "other" });
        let before = fs::read(&file).unwrap();
        writer.send(rest.into()).await.unwrap();
        writer.finish().await.unwrap();
        let problem = saving.await.unwrap().unwrap_err().to_string();
        assert!(problem.contains("files/dir/beam.toml belongs"), "{problem}");
        assert_eq!(fs::read(&file).unwrap(), before);
        assert_eq!(file.is_symlink(), is_link);
    }
}

#[tokio::test]
async fn names_and_content_of_uploads_are_always_encrypted() {
    let (setup, own) = writable().await;
    let (a, b) = (&setup.a, &setup.b);
    let (address, traffic) = record_traffic(a.address()).await;
    b.set_addresses("a", &[&address]);
    let dir = own.join("private-dir");
    fs::create_dir(&dir).unwrap();
    write(&dir, "private-name", "private-content");
    b.upload(&[&dir], "files/private-new", false).await.unwrap();
    b.upload(&[&dir], "files/private-new", false)
        .await
        .unwrap_err();
    let traffic = std::mem::take(&mut *traffic.lock().unwrap());
    assert!(contains(&traffic, "PUT /v1/clips/"));
    for hidden in ["private", "\"files", "files/", "encryption", "shared"] {
        assert!(!contains(&traffic, hidden), "{hidden}");
    }

    let slow = Slow::new(&setup, &dir, "files");
    slow.is_accepted().await;
    let (hidden, open) = (Mode::Encrypted, Mode::Signed);
    let refused = Err(Refusal::EncryptionRequired);
    for number in [0, 1] {
        for modes in [[open, hidden], [hidden, open], [open, open]] {
            assert_eq!(slow.half_in(number, modes).await, refused);
        }
        slow.half(number).await.unwrap();
    }
    assert!(setup.shared.join("private-dir/private-name").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_large_upload_works_through_a_url_with_flat_memory() {
    let _alone = LARGE.lock().await;
    let (setup, own) = writable().await;
    let (address, lost) = lose_a_reply(setup.a.address()).await;
    setup.b.set_addresses("a", &[&address]);
    // Uploading it twice would fail, because it exists then.
    let file = write(&own, "file", pattern(PIECE + 5_000_000));
    setup.b.upload(&[&file], "files", false).await.unwrap();
    assert!(lost.load(Ordering::SeqCst));
    assert!(fs::read(setup.shared.join("file")).unwrap() == fs::read(file).unwrap());

    let file = large(&own, 500_000_000);
    let used = measure();
    setup.b.upload(&[&file], "files", false).await.unwrap();
    assert!(used() < 50_000_000, "{} bytes for 500MB", used());

    let address = limit_uploads(setup.a.address(), 40_000_000).await;
    let url = format!("http://{address}");
    setup.b.set_addresses("a", &[&url]);
    let file = write(&own, "through a URL", pattern(PIECE * 2 + 5));
    setup.b.upload(&[&file], "files", false).await.unwrap();
    let there = fs::read(setup.shared.join("through a URL")).unwrap();
    assert!(there == fs::read(file).unwrap());
}

#[tokio::test]
async fn many_files_with_long_names_can_be_uploaded_at_once() {
    let (setup, own) = writable().await;
    let files: Vec<_> = (0..=MAX_UPLOADS)
        .map(|n| write(&own, &format!("{n:0>250}"), ""))
        .collect();
    let files: Vec<_> = files.iter().map(|path| &**path).collect();
    let error = setup.b.upload(&files, "files", false).await.unwrap_err();
    assert!(error.to_string().contains("at once"), "{error}");
    let paths = setup.b.upload(&files[1..], "files", false).await.unwrap();
    assert_eq!(paths.len(), MAX_UPLOADS);
    assert_eq!(names(&setup.shared).len(), MAX_UPLOADS);
}

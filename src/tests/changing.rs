//! Moving, creating and deleting in the mounts of a peer.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;

use super::proxy::{contains, record_traffic};
use super::requests::Forged;
use super::serving::{Setup, names, problem};
use super::transfers::write;
use super::uploading::{Slow, arriving, writable};
use super::{TestDevice, describe};
use crate::client::CallError;
use crate::config::Config;
use crate::protocol::*;
use crate::serving::Serving;

fn moving(from: &str, to: &str) -> FileRequest {
    let [from, to] = [from, to].map(str::to_owned);
    FileRequest::Move { from, to }
}

fn creating(path: &str) -> FileRequest {
    FileRequest::CreateFolder { path: path.into() }
}

fn deleting(path: &str) -> FileRequest {
    FileRequest::Delete { path: path.into() }
}

impl TestDevice {
    async fn change(&self, change: FileRequest) -> Result<(), CallError> {
        self.client().change_files(&self.peer("a"), &change).await
    }

    async fn count_files(&self, path: &str) -> Counted {
        let counted = self.client().count_files(&self.peer("a"), path).await;
        counted.unwrap()
    }
}

/// Why something was not changed, in words.
async fn refusal(setup: &Setup, change: FileRequest) -> String {
    match problem(setup.b.change(change).await) {
        FileProblem::NotChanged(reason) => reason,
        problem => panic!("{problem:?}"),
    }
}

#[tokio::test]
async fn files_and_folders_can_be_moved_created_and_deleted() {
    let (setup, _) = writable().await;
    let (b, shared) = (&setup.b, &setup.shared);
    write(shared, "a.txt", "x");
    b.change(creating("files/dir")).await.unwrap();
    b.change(creating("files/dir/sub")).await.unwrap();
    let before = describe(&shared.join("a.txt"));
    b.change(moving("files/a.txt", "files/dir/sub/a.txt"))
        .await
        .unwrap();
    assert_eq!(describe(&shared.join("dir/sub/a.txt")), before);
    b.change(moving("files/dir", "files/Ümläute \"x\""))
        .await
        .unwrap();
    assert_eq!(names(shared), ["Ümläute \"x\""]);
    b.change(deleting("files/Ümläute \"x\"")).await.unwrap();
    assert!(names(shared).is_empty());
}

#[tokio::test]
async fn nothing_is_ever_replaced_by_moving_or_creating() {
    let (setup, _) = writable().await;
    let (b, shared) = (&setup.b, &setup.shared);
    for name in ["dir", "dir/sub", "empty"] {
        fs::create_dir(shared.join(name)).unwrap();
    }
    write(shared, "a.txt", "a");
    write(shared, "b.txt", "b");
    symlink("gone", shared.join("broken")).unwrap();
    fs::hard_link(shared.join("a.txt"), shared.join("same.txt")).unwrap();
    let before = describe(shared);
    for (from, to) in [
        ("a.txt", "b.txt"),
        ("a.txt", "empty"),
        ("dir", "empty"),
        ("dir", "a.txt"),
        ("a.txt", "broken"),
        ("a.txt", "a.txt"),
        // Another name for the same content. Moving would say that it worked and do nothing.
        ("a.txt", "same.txt"),
    ] {
        let to = format!("files/{to}");
        let result = b.change(moving(&format!("files/{from}"), &to)).await;
        assert_eq!(problem(result), FileProblem::Exists(to), "{from}");
    }
    for name in ["a.txt", "dir", "broken"] {
        let path = format!("files/{name}");
        let result = b.change(creating(&path)).await;
        assert_eq!(problem(result), FileProblem::Exists(path));
    }
    for target in ["dir/new", "dir/sub/new", "dir/dir"] {
        let reason = refusal(&setup, moving("files/dir", &format!("files/{target}"))).await;
        assert!(reason.contains("into itself"), "{reason}");
    }
    assert_eq!(describe(shared), before);
}

#[tokio::test]
async fn upper_and_lower_case_can_be_changed() {
    let (setup, _) = writable().await;
    let (b, shared) = (&setup.b, &setup.shared);
    write(shared, "photo.JPG", "x");
    fs::create_dir(shared.join("dir")).unwrap();
    write(&shared.join("dir"), "x", "x");
    for (from, to) in [("photo.JPG", "Photo.jpg"), ("dir", "Dir")] {
        let [from, to] = [from, to].map(|name| format!("files/{name}"));
        b.change(moving(&from, &to)).await.unwrap();
    }
    assert_eq!(names(shared), ["Dir", "Photo.jpg"]);
    assert_eq!(fs::read(shared.join("Dir/x")).unwrap(), b"x");
    // On a Mac, this name exists already, but in another spelling.
    write(shared, "other", "y");
    let result = b.change(moving("files/other", "files/PHOTO.jpg")).await;
    if fs::exists(shared.join("OTHER")).unwrap() {
        let exists = FileProblem::Exists("files/PHOTO.jpg".into());
        assert_eq!(problem(result), exists);
        // Also if both are the same file.
        fs::hard_link(shared.join("Photo.jpg"), shared.join("twin")).unwrap();
        let result = b.change(moving("files/twin", "files/PHOTO.jpg")).await;
        assert_eq!(problem(result), exists);
    } else {
        result.unwrap();
    }
    assert_eq!(fs::read(shared.join("Photo.jpg")).unwrap(), b"x");
}

#[tokio::test]
async fn a_link_is_changed_itself_and_not_what_it_leads_to() {
    let (setup, _) = writable().await;
    let (b, shared) = (&setup.b, &setup.shared);
    let outside = setup.temp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    write(&outside, "x", "x");
    fs::create_dir_all(shared.join("dir/sub")).unwrap();
    write(&shared.join("dir"), "x", "x");
    symlink("dir", shared.join("inside")).unwrap();
    symlink("../outside", shared.join("out")).unwrap();
    symlink("../x", shared.join("dir/sub/up")).unwrap();
    // This one is fine where it is, but leads out of the mount from the new place.
    b.change(moving("files/dir/sub/up", "files/up"))
        .await
        .unwrap();
    write(setup.temp.path(), "x", "secret");
    let opened = b.client().open_file(&b.peer("a"), "files/up").await;
    assert_eq!(problem(opened), FileProblem::Outside);
    let start = b.client().read_start(&b.peer("a"), "files/up").await;
    assert_eq!(problem(start), FileProblem::Outside);
    for link in ["inside", "out", "up"] {
        b.change(deleting(&format!("files/{link}"))).await.unwrap();
    }
    assert_eq!(names(shared), ["dir"]);
    assert_eq!(names(&shared.join("dir")), ["sub", "x"]);
    assert_eq!(names(&outside), ["x"]);

    // A folder with a link in it.
    symlink("../../outside", shared.join("dir/out")).unwrap();
    b.change(deleting("files/dir")).await.unwrap();
    assert_eq!(names(&outside), ["x"]);
}

#[tokio::test]
async fn read_only_mounts_and_mounts_themselves_cannot_be_changed() {
    let (setup, _) = writable().await;
    let (a, b, shared) = (&setup.a, &setup.b, &setup.shared);
    write(shared, "a.txt", "x");
    let other = setup.temp.path().join("other");
    fs::create_dir(&other).unwrap();
    write(&other, "a.txt", "x");
    a.mount("fixed", &other, ":ro").await;
    // Trying whether it can be written to changes its time, so this comes first.
    a.mount("other", &other, "").await;
    let before = (describe(shared), describe(&other));
    for change in [
        deleting("fixed/a.txt"),
        deleting("fixed"),
        creating("fixed/new"),
        moving("fixed/a.txt", "fixed/b.txt"),
        moving("fixed/a.txt", "files/b.txt"),
        moving("files/a.txt", "fixed/b.txt"),
    ] {
        // As a client that doesn't check anything before.
        let request = serde_json::to_vec(&change).unwrap();
        let request = Forged::new(FILES).sealed(b, a, &request);
        let answer = request.ask(b, a).await.unwrap().unwrap();
        assert_eq!(answer["Err"], "read_only", "{change:?}");
    }
    for change in [
        deleting("files"),
        creating("files"),
        moving("files", "files/new"),
        moving("files/a.txt", "files"),
    ] {
        let reason = refusal(&setup, change).await;
        assert!(reason.contains("on the device that shares it"), "{reason}");
    }
    let reason = refusal(&setup, moving("files/a.txt", "other/b.txt")).await;
    assert!(
        reason.contains("from one shared folder to another"),
        "{reason}"
    );
    assert_eq!((describe(shared), describe(&other)), before);

    a.node().db.stop_serving(&["b".into()]).unwrap();
    for change in [deleting("files/a.txt"), creating("files/x"), deleting("x")] {
        assert_eq!(problem(b.change(change).await), FileProblem::NotServed);
    }
}

#[tokio::test]
async fn nothing_in_the_mounts_of_another_peer_can_be_changed() {
    let (setup, _) = writable().await;
    let (a, b, shared) = (&setup.a, &setup.b, &setup.shared);
    let c = TestDevice::start_plain("c", &[]).await;
    a.pair_with(&c).await;
    a.serve_to("c");
    let other = setup.temp.path().join("other");
    fs::create_dir(&other).unwrap();
    write(shared, "a.txt", "x");
    write(&other, "a.txt", "x");
    a.mount_for("c", "files", &other, "").await;
    a.mount_for("c", "secret", &other, "").await;
    let before = (describe(shared), describe(&other));
    for name in ["secret", "gone"] {
        let path = |rest: &str| format!("{name}/{rest}");
        for change in [
            deleting(&path("a.txt")),
            creating(&path("new")),
            moving(&path("a.txt"), &path("b.txt")),
            moving(&path("a.txt"), "files/b.txt"),
            moving("files/a.txt", &path("b.txt")),
        ] {
            let shown = format!("{change:?}");
            let refused = problem(b.change(change).await);
            assert_eq!(refused, FileProblem::NoMount, "{shown}");
        }
    }
    assert_eq!((describe(shared), describe(&other)), before);
    // The same name means the own folder.
    b.change(deleting("files/a.txt")).await.unwrap();
    c.change(creating("files/new")).await.unwrap();
    assert!(names(shared).is_empty());
    assert_eq!(names(&other), ["a.txt", "new"]);
}

#[tokio::test]
async fn nothing_outside_of_a_mount_can_be_changed() {
    let (setup, _) = writable().await;
    let (b, shared) = (&setup.b, &setup.shared);
    let outside = setup.temp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    write(&outside, "x", "x");
    write(shared, "a.txt", "x");
    symlink("../outside", shared.join("beside")).unwrap();
    let before = describe(shared);
    for (path, expected) in [
        ("files/../outside", FileProblem::Outside),
        ("files/..", FileProblem::Outside),
        ("files/", FileProblem::Outside),
        ("files//x", FileProblem::Outside),
        ("files/beside/x", FileProblem::Outside),
        ("files/a.txt/x", FileProblem::NotAFolder),
        ("files/gone/x", FileProblem::NotFound),
        ("/etc/hosts", FileProblem::NoMount),
    ] {
        for change in [
            deleting(path),
            creating(path),
            moving(path, "files/new"),
            moving("files/a.txt", path),
        ] {
            let shown = format!("{change:?}");
            assert_eq!(problem(b.change(change).await), expected, "{shown}");
        }
    }
    let gone = b.change(deleting("files/gone")).await;
    assert_eq!(problem(gone), FileProblem::NotFound);
    for change in [
        creating("files/.beam-x"),
        moving("files/a.txt", "files/.beam-x"),
    ] {
        assert!(refusal(&setup, change).await.contains("names can't start"));
    }
    assert_eq!(describe(shared), before);
    assert_eq!(names(&outside), ["x"]);
}

/// Shares a folder that has beam's own ones somewhere in it, as with a mount of the home folder.
/// `config` and `home` are where the settings file and beam's folder are.
fn share_around(setup: &Setup, home: &Path, config: &Path) -> Serving {
    let home = crate::config::Home::open(Some(home.into())).unwrap();
    let home = home.with_config(config).unwrap();
    let mount = format!("b/files:{}", setup.shared.display());
    Config::add_mounts(&home, &[mount.parse().unwrap()]).unwrap();
    // Its peers and key don't matter here, only its place.
    Serving::new(&home, setup.a.node().clone())
}

#[tokio::test]
async fn beams_own_files_and_the_folders_around_them_stay() {
    let (setup, _) = writable().await;
    let shared = &setup.shared;
    let peer = setup.a.peer("b");
    for folder in ["docs/.config", "links", "real/deep", "dots", "free/sub"] {
        fs::create_dir_all(shared.join(folder)).unwrap();
    }
    write(&shared.join("docs"), "x", "12345");
    write(&shared.join("free"), "x", "x");
    // The settings file is a link to a link, and beam's folder is behind one too.
    symlink("../links/second.toml", shared.join("dots/beam.toml")).unwrap();
    symlink("../real/deep/beam.toml", shared.join("links/second.toml")).unwrap();
    write(&shared.join("real/deep"), "beam.toml", "name = \"a\"\n");
    symlink("docs/.config", shared.join("way")).unwrap();
    let home = shared.join("way/beam");
    let serving = share_around(&setup, &home, &shared.join("dots/beam.toml"));
    write(&home, "device.key", "secret");
    fs::remove_file(shared.join("dots/beam.toml")).ok();
    symlink("../links/second.toml", shared.join("dots/beam.toml")).unwrap();
    let mount = format!(
        "name = \"a\"\nmounts = [\"b/files:{}\"]\n",
        shared.display()
    );
    write(&shared.join("real/deep"), "beam.toml", mount);
    serving.reload().unwrap();

    let before = describe(shared);
    let refused = |path: &str| {
        let moved = serving.move_to(&peer, path, "files/free/new");
        assert_eq!(serving.delete(&peer, path), moved, "{path}");
        let renamed = serving.move_to(&peer, path, "files/new");
        assert_eq!(renamed, moved, "{path}");
        moved.unwrap_err()
    };
    for path in [
        "docs",
        "docs/.config",
        "way",
        "dots",
        "links",
        "links/second.toml",
        "real",
        "real/deep",
    ] {
        let problem = refused(&format!("files/{path}"));
        let FileProblem::NotChanged(reason) = &problem else {
            panic!("{path}: {problem:?}");
        };
        assert!(reason.contains("files of beam itself"), "{reason}");
    }
    // These are never shown, so they don't exist for a peer.
    for path in [
        "docs/.config/beam",
        "docs/.config/beam/device.key",
        "way/beam",
        "dots/beam.toml",
        "real/deep/beam.toml",
    ] {
        assert_eq!(refused(&format!("files/{path}")), FileProblem::NotFound);
    }
    assert_eq!(describe(shared), before);

    // The count doesn't tell either.
    let counted = |files, size| Counted {
        files,
        size,
        more: false,
    };
    assert_eq!(serving.count(&peer, "files/docs"), Ok(counted(1, 5)));
    assert_eq!(serving.count(&peer, "files/real"), Ok(counted(0, 0)));
    serving.move_to(&peer, "files/free", "files/new").unwrap();
    serving.delete(&peer, "files/new").unwrap();
    assert!(home.join("device.key").exists());
}

#[tokio::test]
async fn a_folder_stays_while_something_is_uploaded_into_it() {
    let (setup, own) = writable().await;
    let (b, shared) = (&setup.b, &setup.shared);
    fs::create_dir_all(shared.join("dir/sub")).unwrap();
    let file = write(&own, "a.txt", [1; 5000]);
    let slow = Slow::new(&setup, &file, "files/dir/sub/new");
    slow.is_accepted().await;
    slow.half(0).await.unwrap();
    arriving(&shared.join("dir/sub"), "a.txt").await;
    for change in [
        deleting("files/dir"),
        deleting("files/dir/sub"),
        moving("files/dir", "files/other"),
    ] {
        let reason = refusal(&setup, change).await;
        assert!(reason.contains("being uploaded"), "{reason}");
    }
    slow.half(1).await.unwrap();
    assert!(shared.join("dir/sub/new/a.txt").exists());
    b.change(moving("files/dir", "files/other")).await.unwrap();
    b.change(deleting("files/other")).await.unwrap();
    assert!(names(shared).is_empty());
}

#[tokio::test]
async fn a_deletion_that_fails_says_that_some_of_it_may_be_gone() {
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;
    let (setup, _) = writable().await;
    let locked = setup.shared.join("dir/locked");
    fs::create_dir_all(&locked).unwrap();
    write(&locked, "x", "x");
    fs::set_permissions(&locked, Permissions::from_mode(0o500)).unwrap();
    let reason = refusal(&setup, deleting("files/dir")).await;
    fs::set_permissions(&locked, Permissions::from_mode(0o700)).unwrap();
    assert!(reason.contains("Some of it may be gone"), "{reason}");
    assert!(!reason.contains(setup.shared.to_str().unwrap()), "{reason}");
    assert!(locked.join("x").exists());
}

#[tokio::test]
async fn folders_are_counted_and_the_start_of_texts_is_shown() {
    let (setup, _) = writable().await;
    let (b, shared) = (&setup.b, &setup.shared);
    fs::create_dir_all(shared.join("dir/sub/.beam-x")).unwrap();
    write(&shared.join("dir"), "x", "123");
    write(&shared.join("dir/sub"), "y", "4567");
    write(&shared.join("dir/sub/.beam-x"), "z", "89");
    let expected = Counted {
        files: 2,
        size: 7,
        more: false,
    };
    assert_eq!(b.count_files("files/dir").await, expected);

    let long = "ä".repeat(crate::serving::START);
    write(shared, "long", &long[..]);
    write(shared, "odd", format!("x{long}"));
    write(shared, "empty", "");
    write(shared, "image", [0xff, 0xd8, 0, 1]);
    write(shared, "zero", "a\0b");
    symlink("dir/x", shared.join("link")).unwrap();
    let start = async |name: &str| {
        let path = format!("files/{name}");
        b.client().read_start(&b.peer("a"), &path).await
    };
    let half = "ä".repeat(crate::serving::START / 2);
    assert_eq!(start("long").await.unwrap(), Some(half.clone()));
    // The last character is cut in the middle, and left out.
    let odd = format!("x{}", &half[..half.len() - 2]);
    assert_eq!(start("odd").await.unwrap(), Some(odd));
    assert_eq!(start("empty").await.unwrap(), Some(String::new()));
    assert_eq!(start("link").await.unwrap(), Some("123".into()));
    for name in ["image", "zero"] {
        assert_eq!(start(name).await.unwrap(), None);
    }
    assert_eq!(problem(start("dir").await), FileProblem::Unsupported);
    assert_eq!(problem(start("gone").await), FileProblem::NotFound);
}

#[tokio::test]
async fn names_in_changes_are_always_encrypted() {
    let (setup, _) = writable().await;
    let (a, b) = (&setup.a, &setup.b);
    let (address, traffic) = record_traffic(a.address()).await;
    b.set_addresses("a", &[&address]);
    write(&setup.shared, "private-file", "private-content");
    let peer = b.peer("a");
    let start = b.client().read_start(&peer, "files/private-file");
    start.await.unwrap();
    b.count_files("files/private-file").await;
    b.change(creating("files/private-dir")).await.unwrap();
    b.change(moving(
        "files/private-file",
        "files/private-dir/private-new",
    ))
    .await
    .unwrap();
    b.change(deleting("files/private-dir")).await.unwrap();
    let traffic = std::mem::take(&mut *traffic.lock().unwrap());
    assert!(contains(&traffic, "/v1/files"));
    for hidden in ["private", "files/p", "create_folder", "delete"] {
        assert!(!contains(&traffic, hidden), "{hidden}");
    }
}

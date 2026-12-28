//! `beam share` and `beam fetch`.

use std::fs;
use std::future::pending;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Result;
use tempfile::{TempDir, tempdir};

use super::memory::{LARGE, measure};
use super::proxy::{contains, cut_off, record_traffic};
use super::requests::Forged;
use super::transfers::{large, write};
use super::{TestDevice, describe};
use crate::cli::send::Progress;
use crate::cli::{fetch, share};
use crate::client::{CallError, Folder};
use crate::config::{Config, Mount};
use crate::content::files::contents;
use crate::content::pipe::pipe;
use crate::control::{Ask, Checked};
use crate::crypto::stream::Mode;
use crate::health::Access;
use crate::protocol::*;

impl TestDevice {
    /// Runs `beam share` for `b`.
    pub async fn mount(&self, name: &str, folder: &Path, options: &str) {
        self.mount_for("b", name, folder, options).await;
    }

    pub async fn mount_for(&self, peer: &str, name: &str, folder: &Path, options: &str) {
        let text = format!("{name}:{}{options}", folder.display());
        self.try_mount(peer, &text).await.unwrap();
    }

    pub async fn try_mount(&self, peer: &str, mount: &str) -> Result<()> {
        let to = share::To {
            to: Some(vec![peer.into()]),
            all_peers: false,
        };
        share::add(&self.home, &[mount.into()], to, false).await
    }

    /// Runs `beam share remove`.
    pub async fn unmount(&self, peer: &str, names: &[&str]) -> Result<()> {
        let names: Vec<_> = names.iter().map(|name| name.to_string()).collect();
        let from = share::From {
            from: Some(vec![peer.into()]),
            all_peers: false,
        };
        share::remove(&self.home, &names, from, false).await
    }

    pub fn serve_to(&self, peer: &str) {
        self.node().db.serve_to(&[peer.into()]).unwrap();
    }

    /// Runs `beam fetch a:<path> <folder>`.
    async fn fetch(&self, path: &str, folder: &Path, force: bool) -> Result<fetch::Saved> {
        let (client, peer) = (self.client(), self.peer("a"));
        let (progress, stop) = (Progress::default(), pending());
        fetch::download(client, &peer, path, folder, force, &progress, stop).await
    }

    async fn list(&self, path: &str) -> Result<Folder, CallError> {
        self.client().list_folder(&self.peer("a"), path).await
    }

    /// Why both ways to use a path fail.
    async fn problem(&self, path: &str) -> FileProblem {
        let listed = problem(self.list(path).await);
        let opened = problem(self.client().open_file(&self.peer("a"), path).await);
        assert_eq!(listed, opened, "{path}");
        listed
    }

    async fn names(&self, path: &str) -> Vec<String> {
        let mut entries = self.list(path).await.unwrap().entries;
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        entries.into_iter().map(|entry| entry.name).collect()
    }
}

pub fn problem<T>(result: Result<T, CallError>) -> FileProblem {
    match result {
        Err(CallError::Files(problem)) => problem,
        Err(error) => panic!("{error:?}"),
        Ok(_) => panic!("it worked"),
    }
}

pub struct Setup {
    /// Shares the folder `shared` as `files` with `b`.
    pub a: TestDevice,
    pub b: TestDevice,
    pub temp: TempDir,
    pub shared: PathBuf,
    /// Where `b` saves what it fetches.
    output: PathBuf,
}

pub async fn setup() -> Setup {
    let a = TestDevice::start_plain("a", &[]).await;
    let b = TestDevice::start_plain("b", &[]).await;
    a.pair_with(&b).await;
    let temp = tempdir().unwrap();
    let real = fs::canonicalize(temp.path()).unwrap();
    let [shared, output] = ["shared", "output"].map(|name| real.join(name));
    fs::create_dir(&shared).unwrap();
    // The first one also gives access.
    a.mount("files", &shared, ":ro").await;
    Setup {
        a,
        b,
        temp,
        shared,
        output,
    }
}

#[tokio::test]
async fn files_and_folders_arrive_identical() {
    let setup = setup().await;
    let (b, shared, output) = (&setup.b, &setup.shared, &setup.output);
    write(shared, "report.pdf", [7; 200_000]);
    write(shared, "empty", "");
    write(shared, "Ümläute \"x\".txt", "x");
    let dir = shared.join("dir");
    fs::create_dir_all(dir.join("sub/nothing")).unwrap();
    let program = write(&dir, "sub/run", "#!/bin/sh");
    fs::set_permissions(&program, fs::Permissions::from_mode(0o750)).unwrap();
    symlink("sub/run", dir.join("run")).unwrap();
    symlink("dir/sub/run", shared.join("latest")).unwrap();
    for path in [
        "report.pdf",
        "empty",
        "Ümläute \"x\".txt",
        "dir",
        "dir/sub/run",
    ] {
        let saved = b
            .fetch(&format!("files/{path}"), output, false)
            .await
            .unwrap();
        let name = Path::new(path).file_name().unwrap();
        assert_eq!(saved.paths, [output.join(name)]);
        assert_eq!(saved.left_out, 0);
        assert_eq!(describe(&saved.paths[0]), describe(&shared.join(path)));
    }
    // A link stands for what it leads to.
    b.fetch("files/latest", output, false).await.unwrap();
    assert_eq!(fs::read(output.join("latest")).unwrap(), b"#!/bin/sh");
    assert!(!output.join("latest").is_symlink());
    // The whole mount is a folder with the name of the mount.
    b.fetch("files", output, false).await.unwrap();
    assert_eq!(b.names("files").await, names(&output.join("files")));
    assert_eq!(
        contents(output).unwrap().len(),
        7,
        "nothing else is left there"
    );
}

pub fn names(folder: &Path) -> Vec<String> {
    let paths = contents(folder).unwrap();
    let names = paths.iter().map(|path| path.file_name().unwrap());
    names
        .map(|name| name.to_string_lossy().into_owned())
        .collect()
}

#[tokio::test]
async fn folders_are_listed_with_details() {
    let setup = setup().await;
    let (a, b, shared) = (&setup.a, &setup.b, &setup.shared);
    write(shared, "a.txt", "12345");
    fs::set_permissions(shared.join("a.txt"), fs::Permissions::from_mode(0o640)).unwrap();
    fs::create_dir(shared.join("dir")).unwrap();
    fs::create_dir(shared.join(".beam-x")).unwrap();
    symlink("a.txt", shared.join("inside")).unwrap();
    symlink("/etc/hosts", shared.join("outside")).unwrap();
    symlink("gone", shared.join("broken")).unwrap();
    let _socket = std::os::unix::net::UnixListener::bind(shared.join("socket")).unwrap();
    let listed = b.list("files").await.unwrap();
    assert!(!listed.cut);
    let find = |name: &str| {
        listed
            .entries
            .iter()
            .find(|entry| entry.name == name)
            .unwrap()
    };
    for (name, kind, can_open) in [
        ("a.txt", EntryKind::File, true),
        ("dir", EntryKind::Folder, true),
        ("inside", EntryKind::Link, true),
        ("outside", EntryKind::Link, false),
        ("broken", EntryKind::Link, false),
        ("socket", EntryKind::Other, false),
    ] {
        let entry = find(name);
        assert_eq!((entry.kind, entry.can_open), (kind, can_open), "{name}");
    }
    assert_eq!(listed.entries.len(), 6, "temporary files are left out");
    let file = find("a.txt");
    let modified = fs::metadata(shared.join("a.txt")).unwrap().mtime();
    assert_eq!(
        (file.size, file.mode, file.modified / 1000),
        (5, 0o640, modified)
    );

    // Without a path, it lists the mounts, also one whose disk is unplugged.
    let usb = setup.temp.path().join("usb");
    fs::create_dir(&usb).unwrap();
    a.mount("usb", &usb, "").await;
    fs::remove_dir(&usb).unwrap();
    let mounts = b.list("").await.unwrap().entries;
    let mounts: Vec<_> = mounts
        .iter()
        .map(|m| (&m.name[..], m.can_open, m.read_only))
        .collect();
    assert_eq!(mounts, [("files", true, true), ("usb", false, false)]);
    assert_eq!(b.problem("usb").await, FileProblem::FolderGone);
    assert!(!usb.exists());

    let many = shared.join("many");
    fs::create_dir(&many).unwrap();
    for n in 0..1001 {
        write(&many, &n.to_string(), "");
    }
    let listed = b.list("files/many").await.unwrap();
    assert_eq!((listed.entries.len(), listed.cut), (1000, true));
    fs::remove_file(many.join("0")).unwrap();
    let listed = b.list("files/many").await.unwrap();
    assert_eq!((listed.entries.len(), listed.cut), (1000, false));
}

#[tokio::test]
async fn nothing_outside_of_a_mount_can_be_reached() {
    let setup = setup().await;
    let (b, shared) = (&setup.b, &setup.shared);
    write(setup.temp.path(), "secret", "x");
    write(shared, "a.txt", "x");
    // The same start, but another folder.
    fs::create_dir(setup.temp.path().join("shared-2")).unwrap();
    symlink("..", shared.join("up")).unwrap();
    symlink("../shared-2", shared.join("beside")).unwrap();
    symlink("../secret", shared.join("secret")).unwrap();
    for path in [
        "files/..",
        "files/../secret",
        "files/a.txt/../../secret",
        "files//etc/hosts",
        "files/",
        "files/.",
        "files//a.txt",
        "files/./a.txt",
        "files/up",
        "files/up/secret",
        "files/beside",
        "files/secret",
    ] {
        assert_eq!(b.problem(path).await, FileProblem::Outside, "{path}");
    }
    for path in ["/etc/hosts", "..", "nothing", "nothing/a.txt", "FILES"] {
        assert_eq!(b.problem(path).await, FileProblem::NoMount, "{path}");
    }
    for path in ["files/gone", "files/a.txt/x", "files/\0", "files/a.txt\0"] {
        assert_eq!(b.problem(path).await, FileProblem::NotFound, "{path}");
    }
    let error = problem(b.list("files/a.txt").await);
    assert_eq!(error, FileProblem::NotAFolder);

    // A link in a folder that leads out of it is left out, and the user learns about it.
    fs::create_dir(shared.join("dir")).unwrap();
    symlink("../a.txt", shared.join("dir/link")).unwrap();
    symlink("/etc/hosts", shared.join("dir/hosts")).unwrap();
    write(&shared.join("dir"), "x", "x");
    let saved = b.fetch("files/dir", &setup.output, false).await.unwrap();
    assert_eq!(
        (saved.left_out, names(&setup.output.join("dir"))),
        (2, vec!["x".into()])
    );

    // A folder that becomes a link after the download was opened.
    let (secrets, dir) = (setup.temp.path().join("secrets"), shared.join("dir"));
    fs::create_dir(&secrets).unwrap();
    let copy = write(&secrets, "x", "y");
    let modified = fs::metadata(dir.join("x")).unwrap().modified().unwrap();
    fs::File::open(copy)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    let opened = b
        .client()
        .open_file(&b.peer("a"), "files/dir")
        .await
        .unwrap();
    fs::rename(&dir, shared.join("moved")).unwrap();
    symlink(&secrets, &dir).unwrap();
    let (writer, _reader) = pipe();
    let result = b
        .client()
        .download(&opened, writer, &AtomicU64::new(0))
        .await;
    assert!(matches!(problem(result), FileProblem::Unreadable(_)));
}

#[tokio::test]
async fn beams_own_files_cannot_be_reached_through_a_mount_around_them() {
    let setup = setup().await;
    let (a, b) = (&setup.a, &setup.b);
    let home = fs::canonicalize(a.home.dir()).unwrap();
    let around = home.parent().unwrap();
    write(around, "a.txt", "x");
    symlink("home", around.join("link")).unwrap();
    symlink("home/device.key", around.join("key")).unwrap();
    a.mount("around", around, "").await;
    assert_eq!(b.names("around").await, ["a.txt", "key", "link"]);
    let entries = b.list("around").await.unwrap().entries;
    assert!(
        entries
            .iter()
            .all(|entry| entry.can_open == (entry.name == "a.txt"))
    );
    for path in [
        "home",
        "home/device.key",
        "home/config.toml",
        "link",
        "link/beam.db",
        "key",
    ] {
        assert_eq!(
            b.problem(&format!("around/{path}")).await,
            FileProblem::NotFound,
            "{path}"
        );
    }
    b.fetch("around", &setup.output, false).await.unwrap();
    // The links stay links, which lead nowhere on this device.
    assert_eq!(
        names(&setup.output.join("around")),
        ["a.txt", "key", "link"]
    );
    assert!(setup.output.join("around/key").is_symlink());

    // Neither by hand in the settings nor with the command.
    for folder in [home.clone(), home.join("content")] {
        let mount = format!("own:{}", folder.display());
        let error = a.try_mount("b", &mount).await;
        assert!(
            error
                .unwrap_err()
                .to_string()
                .contains("belongs to beam itself")
        );
        let mount = Mount::parse("b", &mount).unwrap();
        Config::add_mounts(&a.home, &[mount]).unwrap();
        a.ask::<Result<(), String>>(&Ask::Reload).await.unwrap();
        assert_eq!(b.problem("own").await, FileProblem::NotFound);
        let mounts = b.list("").await.unwrap().entries;
        assert!(
            !mounts
                .iter()
                .find(|mount| mount.name == "own")
                .unwrap()
                .can_open
        );
    }
}

#[tokio::test]
async fn a_settings_file_in_a_mount_is_hidden() {
    use crate::node::Node;
    use crate::serving::Serving;
    let setup = setup().await;
    let file = write(&setup.shared, "beam.toml", "name = \"a\"\n");
    write(&setup.shared, "x", "x");
    let home = setup.a.home.clone().with_config(&file).unwrap();
    let mount = format!("b/files:{}", setup.shared.display());
    Config::add_mounts(&home, &[mount.parse().unwrap()]).unwrap();
    let serving = Serving::new(&home, Arc::new(Node::open(&home).unwrap()));
    let peer = setup.a.peer("b");
    let (_, lines) = serving.list(&peer, "files").unwrap();
    assert!(contains(&lines, "\"x\"") && !contains(&lines, "beam.toml"));
    let error = serving.open(&peer, "files/beam.toml").unwrap_err();
    assert_eq!(error, FileProblem::NotFound);
    assert_eq!(serving.open(&peer, "files").unwrap().part.entries, 2);
}

#[tokio::test]
async fn only_served_peers_have_access_and_others_learn_nothing() {
    let setup = setup().await;
    let (a, b) = (&setup.a, &setup.b);
    let c = TestDevice::start_plain("c", &[]).await;
    a.pair_with(&c).await;
    write(&setup.shared, "a.txt", "x");
    let paths = ["", "files", "files/a.txt", "nothing", "../x"];
    let is_refused = async |device: &TestDevice| {
        for path in paths {
            assert_eq!(device.problem(path).await, FileProblem::NotServed, "{path}");
        }
        let error = device.fetch("files/a.txt", &setup.output, false).await;
        let error = error.err().unwrap();
        let error = fetch::explain(device.node(), &device.peer("a"), error).to_string();
        let command = format!("beam share resume {}", device.node().config.name);
        assert!(error.contains(&command), "{error}");
    };
    is_refused(&c).await;
    let opened = b
        .client()
        .open_file(&b.peer("a"), "files/a.txt")
        .await
        .unwrap();
    // The ID alone is not enough.
    let read = serde_json::to_vec(&FileRequest::Read {
        id: opened.opened.id.clone(),
        position: 0,
    })
    .unwrap();
    let refused = |problem| Ok(Ok(serde_json::json!({ "Err": problem })));
    let forged = Forged::new(FILES).sealed(&c, a, &read);
    assert_eq!(forged.ask(&c, a).await, refused("not_served"));
    a.serve_to("c");
    let forged = Forged::new(FILES).sealed(&c, a, &read);
    assert_eq!(forged.ask(&c, a).await, refused("interrupted"));

    // It also ends downloads that are open.
    let read = async || {
        let (writer, _reader) = pipe();
        let received = AtomicU64::new(0);
        b.client().download(&opened, writer, &received).await
    };
    a.node().db.stop_serving(&["b".into()]).unwrap();
    assert_eq!(problem(read().await), FileProblem::NotServed);
    is_refused(b).await;
    a.serve_to("b");
    read().await.unwrap();
    a.unmount("b", &["files"]).await.unwrap();
    assert_eq!(problem(read().await), FileProblem::NoMount);
    assert_eq!(b.problem("files").await, FileProblem::NoMount);

    // The mount of another peer doesn't help, not even with the same name.
    a.mount_for("c", "files", &setup.shared, "").await;
    assert_eq!(problem(read().await), FileProblem::NoMount);
    assert_eq!(b.problem("files").await, FileProblem::NoMount);

    // Pairing again doesn't bring the access back.
    a.node().db.remove_peer("b").unwrap();
    let error = b.list("").await.err().unwrap().to_string();
    assert!(error.contains("isn't paired"), "{error}");
    a.pair_with(b).await;
    is_refused(b).await;
}

#[tokio::test]
async fn names_and_content_are_always_encrypted() {
    let setup = setup().await;
    let (a, b) = (&setup.a, &setup.b);
    // Without it, `b` would ask for replies that can be read.
    let (address, traffic) = record_traffic(a.address()).await;
    b.set_addresses("a", &[&address]);
    let dir = setup.shared.join("private-dir");
    fs::create_dir(&dir).unwrap();
    write(&dir, "private-name", "private-content");
    b.list("files").await.unwrap();
    b.fetch("files/private-dir", &setup.output, false)
        .await
        .unwrap();
    b.list("files/private-dir/private-name")
        .await
        .err()
        .unwrap();
    let traffic = std::mem::take(&mut *traffic.lock().unwrap());
    assert!(contains(&traffic, "/v1/files"));
    for hidden in ["private", "\"files", "files/", "encryption", "entries"] {
        assert!(!contains(&traffic, hidden), "{hidden}");
    }

    let ask = serde_json::to_vec(&FileRequest::List {
        path: "files".into(),
    })
    .unwrap();
    for (mode, reply_mode) in [
        (Mode::Signed, Mode::Encrypted),
        (Mode::Encrypted, Mode::Signed),
        (Mode::Signed, Mode::Signed),
    ] {
        let mut request = Forged::new(FILES);
        (request.mode, request.reply_mode) = (mode, reply_mode);
        let answer = request.sealed(b, a, &ask).ask(b, a).await.unwrap();
        assert_eq!(answer.unwrap_err(), Refusal::EncryptionRequired);
    }
}

#[tokio::test]
async fn without_encryption_there_is_no_access_and_both_sides_say_why() {
    let mut setup = setup().await;
    write(&setup.shared, "a.txt", "x");
    let fetch = async |b: &TestDevice| {
        let error = b.fetch("files/a.txt", &setup.output, false).await;
        let error = error.err().unwrap();
        fetch::explain(b.node(), &b.peer("a"), error).to_string()
    };
    setup.b.restart(&[("encryption", "off")]).await;
    let error = fetch(&setup.b).await;
    assert!(
        error.contains("off on this device") && error.contains("config set"),
        "{error}"
    );
    setup.b.restart(&[("encryption", "on")]).await;

    setup.a.restart(&[("encryption", "off")]).await;
    setup.b.set_addresses("a", &[&setup.a.address()]);
    let error = fetch(&setup.b).await;
    assert!(
        error.contains("off there") && error.contains("beam restart"),
        "{error}"
    );
    // Such a device would accept requests that aren't encrypted, but not these.
    let ask = serde_json::to_vec(&FileRequest::List {
        path: "files".into(),
    })
    .unwrap();
    let mut request = Forged::new(FILES);
    request.mode = Mode::Signed;
    let request = request.sealed(&setup.b, &setup.a, &ask);
    let answer = request.ask(&setup.b, &setup.a).await.unwrap();
    assert_eq!(answer.unwrap_err(), Refusal::EncryptionRequired);

    // The peers are remembered.
    setup.a.restart(&[("encryption", "on")]).await;
    setup.b.set_addresses("a", &[&setup.a.address()]);
    setup
        .b
        .fetch("files/a.txt", &setup.output, false)
        .await
        .unwrap();
}

/// Not the same everywhere, so that a mistake in the order is noticed.
pub fn pattern(size: u64) -> Vec<u8> {
    (0..size).map(|n| (n % 251) as u8).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_download_goes_on_after_the_connection_broke_off() {
    let _alone = LARGE.lock().await;
    let setup = setup().await;
    let file = write(&setup.shared, "file", pattern(PIECE + 5_000_000));
    let cuts = Arc::new(AtomicU64::new(0));
    let count = cuts.clone();
    let cut = move || {
        count.fetch_add(1, Ordering::SeqCst);
    };
    let address = cut_off(setup.a.address(), 10_000_000, cut).await;
    let (address, traffic) = record_traffic(address).await;
    setup.b.set_addresses("a", &[&address]);
    let saved = setup
        .b
        .fetch("files/file", &setup.output, false)
        .await
        .unwrap();
    assert_eq!(cuts.load(Ordering::SeqCst), 1);
    assert!(fs::read(&saved.paths[0]).unwrap() == fs::read(file).unwrap());
    // What arrived before that was not sent again.
    let sent = traffic.lock().unwrap().len() as u64;
    assert!(sent < PIECE + 7_000_000, "{sent}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_that_changes_meanwhile_stops_the_download() {
    let _alone = LARGE.lock().await;
    let setup = setup().await;
    let file = write(&setup.shared, "file", pattern(20_000_000));
    let change = move || fs::write(&file, "something else").unwrap();
    let address = cut_off(setup.a.address(), 5_000_000, change).await;
    setup.b.set_addresses("a", &[&address]);
    let folder = setup.output.join("new");
    let error = setup
        .b
        .fetch("files/file", &folder, false)
        .await
        .err()
        .unwrap();
    let error = error.to_string();
    assert!(error.contains("files/file changed"), "{error}");
    assert!(!setup.output.exists(), "also the folder is gone again");
}

#[tokio::test]
async fn a_peer_that_goes_away_is_given_up() {
    let mut setup = setup().await;
    write(&setup.shared, "a.txt", "x");
    let opened = setup
        .b
        .client()
        .open_file(&setup.b.peer("a"), "files/a.txt")
        .await;
    let opened = opened.unwrap();
    setup.a.stop().await;
    let (writer, _reader) = pipe();
    let received = AtomicU64::new(0);
    let result = setup.b.client().download(&opened, writer, &received).await;
    assert!(
        matches!(result, Err(CallError::Unreachable(_))),
        "{result:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn memory_stays_flat_while_fetching() {
    let _alone = LARGE.lock().await;
    let setup = setup().await;
    large(&setup.shared, 500_000_000);
    let used = measure();
    let saved = setup
        .b
        .fetch("files/large", &setup.output, false)
        .await
        .unwrap();
    assert_eq!(fs::metadata(&saved.paths[0]).unwrap().len(), 500_000_000);
    assert!(used() < 50_000_000, "{} bytes for 500MB", used());
}

#[tokio::test]
async fn existing_files_are_only_replaced_with_force() {
    let setup = setup().await;
    let (b, shared, output) = (&setup.b, &setup.shared, &setup.output);
    write(shared, "a.txt", "new");
    fs::create_dir_all(output.join("dir")).unwrap();
    fs::create_dir(shared.join("dir")).unwrap();
    write(&shared.join("dir"), "x", "new");
    write(&shared.join("dir"), "y", "new");
    write(output, "a.txt", "old");
    write(&output.join("dir"), "x", "old");
    write(&output.join("dir"), "z", "old");
    let read = |name: &str| fs::read_to_string(output.join(name)).unwrap();
    for name in ["a.txt", "dir"] {
        let error = b
            .fetch(&format!("files/{name}"), output, false)
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains("--force"), "{error}");
    }
    assert_eq!((read("a.txt"), read("dir/x")), ("old".into(), "old".into()));
    for name in ["a.txt", "dir"] {
        b.fetch(&format!("files/{name}"), output, true)
            .await
            .unwrap();
    }
    let all = ["a.txt", "dir/x", "dir/y", "dir/z"].map(read);
    assert_eq!(all, ["new", "new", "new", "old"]);

    // Before anything is downloaded.
    fs::remove_file(output.join("a.txt")).unwrap();
    fs::create_dir(output.join("a.txt")).unwrap();
    let error = b.fetch("files/a.txt", output, true).await.err().unwrap();
    assert!(
        error
            .to_string()
            .contains("is a folder, but the new one isn't"),
        "{error}"
    );
}

#[tokio::test]
async fn finished_downloads_are_closed_before_others() {
    let setup = setup().await;
    let (b, peer) = (&setup.b, setup.b.peer("a"));
    write(&setup.shared, "a.txt", "x");
    let open = async || b.client().open_file(&peer, "files/a.txt").await.unwrap();
    let read = async |download| {
        let (writer, _reader) = pipe();
        b.client()
            .download(download, writer, &AtomicU64::new(0))
            .await
    };
    let first = open().await;
    for _ in 0..5 {
        b.fetch("files/a.txt", &setup.output, true).await.unwrap();
    }
    read(&first).await.unwrap();
    // It can be read again, in case the last reply was lost.
    read(&first).await.unwrap();
    let second = open().await;
    for _ in 0..4 {
        open().await;
    }
    for download in [&first, &second] {
        assert_eq!(problem(read(download).await), FileProblem::Interrupted);
    }
}

#[tokio::test]
async fn an_older_beam_is_recognized() {
    let setup = setup().await;
    let router = axum::Router::new();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move { axum::serve(listener, router).await });
    setup.b.set_addresses("a", &[&address]);
    let error = setup.b.list("").await.err().unwrap();
    let error = fetch::explain(setup.b.node(), &setup.b.peer("a"), error).to_string();
    assert!(
        error.contains("too old") && !error.contains("awake"),
        "{error}"
    );
}

#[tokio::test]
async fn the_background_program_checks_every_mount() {
    let setup = setup().await;
    let (a, temp) = (&setup.a, setup.temp.path());
    let locked = temp.join("locked");
    fs::create_dir(&locked).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();
    // Reading is enough if peers can't change anything.
    a.mount("locked", &locked, ":ro").await;
    let writable = format!("locked:{}", locked.display());
    let error = a.try_mount("b", &writable).await.unwrap_err();
    assert!(error.to_string().contains(":ro\" --to b"), "{error}");
    let usb = temp.join("usb");
    fs::create_dir(&usb).unwrap();
    a.mount("usb", &usb, "").await;
    fs::remove_dir(&usb).unwrap();
    let checked: Checked = a.ask(&Ask::Check).await;
    let found: Vec<_> = checked
        .mounts
        .iter()
        .map(|(m, access)| (&m.name[..], *access))
        .collect();
    assert_eq!(
        found,
        [
            ("files", Access::Allowed),
            ("locked", Access::Denied),
            ("usb", Access::Missing)
        ]
    );

    let error = a.try_mount("b", "x:/no/such/folder").await;
    assert!(error.unwrap_err().to_string().contains("has to exist"));
    let error = a.unmount("b", &["usb", "x"]).await;
    assert!(error.unwrap_err().to_string().contains("beam share"));
    assert_eq!(Config::load(&a.home).unwrap().mounts.len(), 3);
}

#[tokio::test]
async fn each_peer_only_has_its_own_mounts() {
    let setup = setup().await;
    let (a, b, shared) = (&setup.a, &setup.b, &setup.shared);
    let c = TestDevice::start_plain("c", &[]).await;
    a.pair_with(&c).await;
    let other = setup.temp.path().join("other");
    fs::create_dir(&other).unwrap();
    write(shared, "b.txt", "for b");
    write(&other, "c.txt", "for c");
    a.mount_for("c", "files", &other, "").await;
    a.mount_for("c", "secret", &other, ":ro").await;
    // Without access, they are of no use.
    a.node().db.stop_serving(&["c".into()]).unwrap();
    for path in ["", "files", "secret", "gone"] {
        assert_eq!(c.problem(path).await, FileProblem::NotServed);
    }
    a.serve_to("c");

    assert_eq!(b.names("").await, ["files"]);
    assert_eq!(c.names("").await, ["files", "secret"]);
    assert_eq!(b.names("files").await, ["b.txt"]);
    assert_eq!(c.names("files").await, ["c.txt"]);
    for (device, name, content) in [(b, "b.txt", "for b"), (&c, "c.txt", "for c")] {
        let output = setup.output.join(name);
        fs::create_dir_all(&output).unwrap();
        let path = format!("files/{name}");
        device.fetch(&path, &output, false).await.unwrap();
        assert_eq!(fs::read_to_string(output.join(name)).unwrap(), content);
    }
    assert_eq!(b.problem("files/c.txt").await, FileProblem::NotFound);
    // It looks exactly like a name that doesn't exist, for every kind of request.
    let at = b.peer("a");
    for path in ["secret", "secret/c.txt", "gone", "gone/c.txt"] {
        assert_eq!(b.problem(path).await, FileProblem::NoMount, "{path}");
        let counted = b.client().count_files(&at, path).await;
        assert_eq!(problem(counted), FileProblem::NoMount, "{path}");
        let start = b.client().read_start(&at, path).await;
        assert_eq!(problem(start), FileProblem::NoMount, "{path}");
    }
}

#[tokio::test]
async fn only_the_first_folder_of_a_peer_gives_access() {
    let setup = setup().await;
    let (a, b) = (&setup.a, &setup.b);
    let c = TestDevice::start_plain("c", &[]).await;
    a.pair_with(&c).await;
    let served = || a.node().db.served().unwrap();
    assert_eq!(served(), ["b"]);
    let pause = |peer: &str| a.node().db.stop_serving(&[peer.into()]).unwrap();
    let share = async |names: &[&str], peers: &[&str]| {
        let folder = setup.shared.display();
        let folders: Vec<_> = names.iter().map(|n| format!("{n}:{folder}:ro")).collect();
        let to = share::To {
            to: Some(peers.iter().map(ToString::to_string).collect()),
            all_peers: false,
        };
        share::add(&a.home, &folders, to, false).await.unwrap();
    };

    // Neither another folder nor replacing the only one ends a pause.
    pause("b");
    a.mount("files", &setup.shared, "").await;
    assert!(served().is_empty());
    // One is new, and one is paused. All of the first folders can be used.
    share(&["x", "y"], &["b", "c"]).await;
    assert_eq!(served(), ["c"]);
    assert_eq!(c.names("").await, ["x", "y"]);
    assert_eq!(b.problem("files").await, FileProblem::NotServed);

    // With access, the next folder can be used at once, also if there was none left.
    share(&["z"], &["c"]).await;
    a.unmount("c", &["x", "y", "z"]).await.unwrap();
    assert!(c.names("").await.is_empty());
    share(&["x"], &["c"]).await;
    assert_eq!(c.names("").await, ["x"]);
}

#[tokio::test]
async fn sharing_gives_no_access_if_it_would_not_work() {
    let a = TestDevice::start_plain("a", &[]).await;
    let b = TestDevice::start_plain("b", &[]).await;
    a.pair_with(&b).await;
    let temp = tempdir().unwrap();
    let folders = [format!("x:{}", temp.path().display())];
    let to = || share::To {
        to: Some(vec!["b".into()]),
        all_peers: false,
    };
    let served = || a.node().db.served().unwrap();

    // The running beam uses another settings file, which it can't be told about.
    let other = a.home.dir().join("other.toml");
    let home = a.home.clone().with_config(&other).unwrap();
    let error = share::add(&home, &folders, to(), false).await;
    let error = error.unwrap_err().to_string();
    assert!(error.contains("Nothing was changed"), "{error}");
    share::add(&home, &folders, to(), true).await.unwrap();
    assert_eq!(Config::load(&home).unwrap().mounts.len(), 1);
    assert!(served().is_empty());

    Config::set(&a.home, "encryption", "off").unwrap();
    share::add(&a.home, &folders, to(), false).await.unwrap();
    assert_eq!(Config::load(&a.home).unwrap().mounts.len(), 1);
    assert!(served().is_empty());
}

#[tokio::test]
async fn unmounting_ends_only_the_downloads_of_that_peer() {
    let setup = setup().await;
    let (a, b) = (&setup.a, &setup.b);
    let c = TestDevice::start_plain("c", &[]).await;
    a.pair_with(&c).await;
    a.serve_to("c");
    write(&setup.shared, "a.txt", "x");
    a.mount_for("c", "files", &setup.shared, ":ro").await;
    let mut open = Vec::new();
    for device in [b, &c] {
        let peer = device.peer("a");
        let opened = device.client().open_file(&peer, "files/a.txt").await;
        open.push((device, opened.unwrap()));
    }
    let read = async |n: usize| {
        let (device, opened) = &open[n];
        let (writer, _reader) = pipe();
        let received = AtomicU64::new(0);
        device.client().download(opened, writer, &received).await
    };
    a.unmount("b", &["files"]).await.unwrap();
    assert_eq!(problem(read(0).await), FileProblem::NoMount);
    read(1).await.unwrap();
    // Back again, and now the other one.
    a.mount("files", &setup.shared, ":ro").await;
    a.unmount("c", &["files"]).await.unwrap();
    read(0).await.unwrap();
    assert_eq!(problem(read(1).await), FileProblem::NoMount);
}

/// Names that are not valid text exist on Linux only.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn names_that_are_not_text_are_listed_and_arrive_with_their_folder() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let setup = setup().await;
    let dir = setup.shared.join("dir");
    fs::create_dir(&dir).unwrap();
    let name = OsStr::from_bytes(b"caf\xe9.txt");
    fs::write(dir.join(name), "x").unwrap();
    let entry = &setup.b.list("files/dir").await.unwrap().entries[0];
    assert!(entry.name.starts_with("caf") && !entry.can_open);
    setup
        .b
        .fetch("files/dir", &setup.output, false)
        .await
        .unwrap();
    assert!(setup.output.join("dir").join(name).exists());
}

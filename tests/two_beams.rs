//! Two real beams on one computer, with their own folders and ports. Clipboard sync stays off, so
//! that the clipboard of this computer isn't touched, and nothing is added to its login items.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::fd::{AsRawFd, FromRawFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

struct Beam {
    home: PathBuf,
    /// Its settings, if they are outside of its folder.
    config: Option<PathBuf>,
    port: u16,
    /// Variables that are different for its programs.
    environment: Vec<(&'static str, String)>,
    running: Option<Child>,
}

impl Beam {
    fn new(folder: &Path, name: &str, config: Option<PathBuf>) -> Self {
        Self::with(folder, name, config, Vec::new())
    }

    fn with(
        folder: &Path,
        name: &str,
        config: Option<PathBuf>,
        environment: Vec<(&'static str, String)>,
    ) -> Self {
        // Free right now, and never the usual one.
        let port = loop {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            if port != 7568 {
                break port;
            }
        };
        let beam = Self {
            home: folder.join(name),
            config,
            port,
            environment,
            running: None,
        };
        for (setting, value) in [
            ("name", name),
            ("listen", "127.0.0.1"),
            ("addresses", "127.0.0.1"),
            ("port", &port.to_string()),
        ] {
            beam.succeeds(&["config", "set", setting, value]);
        }
        beam
    }

    fn command(&self, arguments: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_beam"));
        command.env_remove("BEAM_HOME").env_remove("BEAM_CONFIG");
        command.envs(self.environment.iter().cloned());
        command.arg("--home").arg(&self.home);
        if let Some(config) = &self.config {
            command.arg("--config").arg(config);
        }
        command.args(arguments).stdin(Stdio::null());
        command
    }

    fn succeeds(&self, arguments: &[&str]) -> String {
        let output = self.command(arguments).output().unwrap();
        assert!(output.status.success(), "{arguments:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    fn fails(&self, arguments: &[&str]) -> String {
        let output = self.command(arguments).output().unwrap();
        assert!(!output.status.success(), "{arguments:?}: {output:?}");
        String::from_utf8(output.stderr).unwrap()
    }

    /// Without the option for the settings file.
    fn plain(&self, arguments: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_beam"));
        command
            .env("BEAM_HOME", &self.home)
            .env_remove("BEAM_CONFIG");
        command.args(arguments).stdin(Stdio::null());
        command.output().unwrap()
    }

    /// Runs the background program like the login item does.
    fn run(&mut self) {
        let log = fs::File::create(self.home.join("beam.log")).unwrap();
        let running = self.command(&["daemon"]).stderr(log).spawn().unwrap();
        self.running = Some(running);
        let start = Instant::now();
        while !self.succeeds(&["status"]).contains("is running") {
            assert!(start.elapsed() < Duration::from_secs(10), "{}", self.log());
            sleep(Duration::from_millis(50));
        }
    }

    fn stop(&mut self) {
        if let Some(mut running) = self.running.take() {
            running.kill().unwrap();
            running.wait().unwrap();
        }
    }

    fn log(&self) -> String {
        fs::read_to_string(self.home.join("beam.log")).unwrap()
    }
}

impl Drop for Beam {
    fn drop(&mut self) {
        self.stop();
    }
}

fn pair(a: &Beam, b: &Beam) {
    // The command can be used as it is shown.
    let answer = pair_as(a, b, "b");
    assert!(answer.contains("Paired with b"), "{answer}");
}

/// Pairs like `b` says, but `a` can choose another name for it.
fn pair_as(a: &Beam, b: &Beam, name: &str) -> String {
    let mut showing = b.command(&["pair"]).stdout(Stdio::piped()).spawn().unwrap();
    let mut shown = BufReader::new(showing.stdout.take().unwrap());
    let command = loop {
        let mut line = String::new();
        assert!(shown.read_line(&mut line).unwrap() > 0, "no code was shown");
        if let Some(command) = line.trim().strip_prefix("beam pair ") {
            break command.to_owned();
        }
    };
    let shown_command: Vec<_> = command.split(' ').collect();
    let [own, address, code] = shown_command[..] else {
        panic!("{command}");
    };
    assert!(b.home.ends_with(own));
    assert_eq!(address, format!("127.0.0.1:{}", b.port));
    let answer = a.succeeds(&["pair", name, address, code]);
    let mut rest = String::new();
    shown.read_to_string(&mut rest).unwrap();
    assert!(rest.contains("Paired with a"), "{rest}");
    assert!(showing.wait().unwrap().success());
    answer
}

#[test]
fn a_name_that_another_peer_has_is_not_taken_away() {
    let temp = tempfile::tempdir().unwrap();
    let a = Beam::new(temp.path(), "a", None);
    let mut b = Beam::new(temp.path(), "b", None);
    let mut c = Beam::new(temp.path(), "c", None);
    b.run();
    c.run();
    pair_as(&a, &b, "office");
    let answer = pair_as(&a, &c, "office");
    assert!(
        answer.contains("already have a peer named office"),
        "{answer}"
    );
    assert!(answer.contains("beam peers rename c <name>"), "{answer}");
    let peers: serde_json::Value = serde_json::from_str(&a.succeeds(&["peers", "--json"])).unwrap();
    for (peer, name, device) in [(0, "c", &c), (1, "office", &b)] {
        assert_eq!(peers[peer]["name"], name);
        let address = format!("127.0.0.1:{}", device.port);
        assert_eq!(peers[peer]["addresses"][0], address);
    }
}

#[test]
fn two_beams_on_one_computer_send_to_each_other() {
    let temp = tempfile::tempdir().unwrap();
    let mut a = Beam::new(temp.path(), "a", None);
    let config = temp.path().join("dotfiles/b.toml");
    let mut b = Beam::new(temp.path(), "b", Some(config.clone()));
    a.run();
    b.run();
    pair(&a, &b);
    // Again, with a name that this peer already has.
    pair(&a, &b);
    let mirror = format!("http://127.0.0.1:{}", b.port);
    let answer = a.succeeds(&["peers", "addresses", "b", "--add", &mirror]);
    assert!(answer.contains(&mirror), "{answer}");
    assert!(a.succeeds(&["peers"]).contains(&mirror));
    let own = format!("127.0.0.1:{}", a.port);
    let error = a.fails(&["peers", "addresses", "b", "--add", &own]);
    assert!(error.contains("nothing was added"), "{error}");
    let known = a.succeeds(&["peers"]);
    assert!(known.contains(&mirror) && !known.contains(&own), "{known}");

    // The command ends, and then files arrive without it.
    let inbox = temp.path().join("inbox");
    let inbox_text = inbox.to_str().unwrap();
    let file = temp.path().join("quarterly-report.pdf");
    fs::write(&file, vec![7; 300_000]).unwrap();
    let file = file.to_str().unwrap();
    assert!(
        a.fails(&["send", file, "--to", "b"])
            .contains("beam inbox on <folder> --from a\n")
    );
    let answer = b.succeeds(&["inbox", "on", inbox_text, "--from", "a"]);
    assert!(answer.contains("Always receiving from a"), "{answer}");
    assert!(answer.contains("It can."), "{answer}");
    assert!(
        a.succeeds(&["send", file, "--to", "b"])
            .contains("Sent quarterly-report.pdf")
    );
    let received = inbox.join("quarterly-report.pdf");
    assert_eq!(fs::read(&received).unwrap(), vec![7; 300_000]);

    // Also after a restart, now with a history.
    b.stop();
    b.succeeds(&["clip", "history", "on"]);
    b.run();
    a.succeeds(&["send", "--text", "some secret words", "--to", "b"]);
    assert_eq!(
        fs::read(inbox.join("text.txt")).unwrap(),
        b"some secret words"
    );
    let history = b.succeeds(&["clip", "history"]);
    assert!(history.contains("from a"), "{history}");
    assert!(history.contains("some secret words"), "{history}");
    assert!(
        a.succeeds(&["clip", "history"])
            .contains("There is no history")
    );

    let status: serde_json::Value =
        serde_json::from_str(&b.succeeds(&["status", "--json"])).unwrap();
    assert_eq!(status["running"]["port"], b.port);
    assert_eq!(status["running"]["config"], config.to_str().unwrap());
    assert_eq!(status["approvals"][0]["peer"], "a");
    assert_eq!(status["clipboard"]["on"], false);

    let answer = b.succeeds(&["inbox", "off", "a"]);
    assert!(answer.contains("only accepted while"), "{answer}");
    assert!(
        a.fails(&["send", file, "--to", "b"])
            .contains("isn't receiving")
    );
    // Only files can go into a folder instead.
    assert!(
        a.fails(&["send", file, "--to", "b"])
            .contains("write --to b:\n")
    );
    assert!(
        !a.fails(&["send", "--text", "x", "--to", "b"])
            .contains("b:")
    );

    // Neither names nor content end up in a log.
    for beam in [&a, &b] {
        let log = beam.log();
        assert!(log.contains("is running"), "{log}");
        assert!(
            !log.contains("quarterly") && !log.contains("secret"),
            "{log}"
        );
        assert!(!log.contains("text.txt"), "{log}");
    }
}

#[test]
fn a_peer_lists_and_fetches_what_is_shared_with_it() {
    let temp = tempfile::tempdir().unwrap();
    let mut a = Beam::new(temp.path(), "a", None);
    let mut b = Beam::new(temp.path(), "b", None);
    a.run();
    b.run();
    pair(&a, &b);
    // Only the device with the folder needs its background program.
    b.stop();
    let pictures = temp.path().join("pictures");
    fs::create_dir_all(pictures.join("2026")).unwrap();
    fs::write(pictures.join("secret-photo.jpg"), vec![7; 300_000]).unwrap();
    fs::write(pictures.join("2026/x.jpg"), "x").unwrap();
    let output = temp.path().join("output");
    let output = output.to_str().unwrap();

    let hint = "beam share <name>:<folder> --to b";
    let error = b.fails(&["ls", "a"]);
    assert!(
        error.contains("beam share resume b\n") && error.contains(hint),
        "{error}"
    );
    // One command is enough, without a restart.
    let mount = format!("images:{}:ro", pictures.display());
    let answer = a.succeeds(&["share", &mount, "--to", "b"]);
    assert!(answer.contains("b can use images now.\n"), "{answer}");
    assert!(answer.contains("It can use images."), "{answer}");
    let listed = b.succeeds(&["ls", "a"]);
    assert!(listed.contains("images/ (read-only)"), "{listed}");
    for same in ["a:", "a:/", "a:."] {
        assert_eq!(b.succeeds(&["ls", same]), listed);
    }
    let listed = b.succeeds(&["ls", "a:images"]);
    assert!(
        listed.contains("300.0KB") && listed.contains("2026/"),
        "{listed}"
    );
    assert_eq!(b.succeeds(&["ls", "a:images/"]), listed);
    let error = b.fails(&["ls", "a:images/secret-photo.jpg"]);
    assert!(error.contains("isn't a folder"), "{error}");

    let answer = b.succeeds(&["fetch", "a:images/secret-photo.jpg", output]);
    assert!(
        answer.contains("Fetched secret-photo.jpg (300.0KB) from a"),
        "{answer}"
    );
    let fetched = Path::new(output).join("secret-photo.jpg");
    assert_eq!(fs::read(&fetched).unwrap(), vec![7; 300_000]);
    let again = ["fetch", "a:images/secret-photo.jpg", output, "--force"];
    assert!(b.fails(&again[..3]).contains("Add --force"));
    fs::write(&fetched, "old").unwrap();
    b.succeeds(&again);
    assert_eq!(fs::read(&fetched).unwrap(), vec![7; 300_000]);
    // It never lists.
    let error = b.fails(&["fetch", "a:images/2026/", output]);
    assert!(error.contains("beam fetch a:images/2026\n"), "{error}");
    assert!(error.contains("beam ls a:images/2026\n"), "{error}");
    for from in ["a", "a:"] {
        assert!(b.fails(&["fetch", from]).contains("beam ls a\n"));
    }
    // Into the current folder, if none is named.
    let here = temp.path().join("here");
    fs::create_dir(&here).unwrap();
    let fetching = b
        .command(&["fetch", "a:images/2026"])
        .current_dir(&here)
        .output();
    assert!(fetching.unwrap().status.success());
    assert_eq!(fs::read(here.join("2026/x.jpg")).unwrap(), b"x");
    assert!(
        b.fails(&["fetch", "a:images/gone"])
            .contains("no such file")
    );
    assert!(b.fails(&["fetch", "a:music/x"]).contains("beam ls a\n"));

    let log = a.log();
    assert!(log.contains("b is downloading something"), "{log}");
    for hidden in ["images", "photo", "x.jpg", "pictures"] {
        assert!(!log.contains(hidden), "{log}");
    }

    // Its disk is unplugged.
    let elsewhere = temp.path().join("elsewhere");
    fs::rename(&pictures, &elsewhere).unwrap();
    assert!(b.succeeds(&["ls", "a"]).contains("unavailable"));
    assert!(!pictures.exists());
    fs::rename(&elsewhere, &pictures).unwrap();

    // It is still there after a restart, and ends at once.
    a.stop();
    a.run();
    b.succeeds(&["ls", "a:images"]);
    let answer = a.succeeds(&["share", "pause"]);
    assert!(
        answer.contains("b can't use your shared folders"),
        "{answer}"
    );
    let is_refused = || {
        let error = b.fails(&["ls", "a:images"]);
        assert!(error.contains("beam share resume b\n"), "{error}");
    };
    is_refused();
    // Another folder doesn't end the pause.
    let more = format!("more:{}", pictures.display());
    let answer = a.succeeds(&["share", &more, "--to", "b"]);
    assert!(answer.contains("beam share resume b\n"), "{answer}");
    assert!(!answer.contains("can use more now"), "{answer}");
    is_refused();
    a.succeeds(&["share", "resume", "b"]);
    b.succeeds(&["ls", "a:images"]);
    // With access, it says what can be done with a folder.
    let answer = a.succeeds(&["share", &more, "--to", "b"]);
    let warning = "b can use more now. That includes changing and deleting files in more";
    assert!(answer.contains(warning), "{answer}");
    a.succeeds(&["share", "remove", "images", "--from", "b"]);
    let listed = b.succeeds(&["ls", "a"]);
    assert!(
        listed.contains("more/") && !listed.contains("images"),
        "{listed}"
    );
    a.succeeds(&["share", "remove", "more", "--from", "b"]);
    assert!(b.succeeds(&["ls", "a"]).contains(hint));
}

#[test]
fn shared_folders_belong_to_one_peer_and_follow_its_name() {
    let temp = tempfile::tempdir().unwrap();
    let real = fs::canonicalize(temp.path()).unwrap();
    let [mut a, mut b, mut c] = ["a", "b", "c"].map(|name| Beam::new(&real, name, None));
    a.run();
    b.run();
    c.run();
    pair_as(&a, &b, "laptop");
    pair_as(&a, &c, "phone");
    let [first, second, music] = ["first", "second", "music"].map(|name| {
        let folder = real.join(name);
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join(format!("{name}.txt")), name).unwrap();
        folder.display().to_string()
    });
    let [images, others] = [&first, &second].map(|folder| format!("images:{folder}"));
    a.succeeds(&["share", &images, "--to", "laptop"]);
    a.succeeds(&["share", &others, "--to", "phone"]);
    let list = a.succeeds(&["share"]);
    assert!(list.contains("Access: laptop, phone\n"), "{list}");
    assert!(b.succeeds(&["ls", "a:images"]).contains("first.txt"));
    assert!(c.succeeds(&["ls", "a:images"]).contains("second.txt"));

    // For everyone who is paired now. It is tried only once.
    a.succeeds(&["share", &format!("music:{first}"), "--to", "phone"]);
    let answer = a.succeeds(&["share", &format!("music:{music}:ro"), "--to", "--all-peers"]);
    let shown = format!("Shared music: {music} (read-only), for laptop, phone\n");
    assert!(answer.contains(&shown), "{answer}");
    let before = format!("Before, it was music: {first}, for phone\n");
    assert!(answer.contains(&before), "{answer}");
    assert_eq!(answer.matches("It can use music.").count(), 1, "{answer}");
    let mut d = Beam::new(&real, "d", None);
    d.run();
    pair_as(&a, &d, "tablet");
    let answer = a.succeeds(&["share", "resume", "tablet"]);
    assert!(
        answer.contains("Nothing is shared with tablet yet"),
        "{answer}"
    );
    assert!(d.succeeds(&["ls", "a"]).contains("shares no folders with"));
    let error = d.fails(&["ls", "a:music"]);
    assert!(error.contains("no such shared folder"), "{error}");

    // One line in `doctor`, too.
    let output = a.command(&["doctor"]).output().unwrap();
    let found = String::from_utf8(output.stdout).unwrap();
    let line = format!("Shared folder music: {music} (read-only), for laptop, phone: works");
    assert!(found.contains(&line), "{found}");

    // A name can only be taken over without folders for a device that is gone.
    let settings = a.home.join("config.toml");
    let text = fs::read_to_string(&settings).unwrap();
    let left = text.replace("mounts = [", &format!("mounts = [\"gone/x:{first}\", "));
    fs::write(&settings, &left).unwrap();
    let error = a.fails(&["peers", "rename", "laptop", "gone"]);
    assert!(error.contains("beam share remove x --from gone"), "{error}");
    assert!(a.succeeds(&["peers"]).contains("laptop"));
    assert_eq!(fs::read_to_string(&settings).unwrap(), left);
    let output = a.command(&["doctor"]).output().unwrap();
    let found = String::from_utf8(output.stdout).unwrap();
    assert!(found.contains("PROBLEM  Shared with gone"), "{found}");
    // Neither can a new device, with or without choosing the name.
    let mut gone = Beam::new(&real, "gone", None);
    gone.run();
    let answer = pair_as(&a, &gone, "gone");
    assert!(
        answer.contains("beam share remove x --from gone"),
        "{answer}"
    );
    assert!(answer.contains("Paired with gone-2"), "{answer}");
    a.succeeds(&["share", "remove", "x", "--from", "gone"]);
    a.succeeds(&["peers", "rename", "gone-2", "gone"]);

    // The folders follow a new name at once, also when pairing again.
    a.succeeds(&["peers", "rename", "laptop", "work"]);
    assert!(b.succeeds(&["ls", "a:images"]).contains("first.txt"));
    pair_as(&a, &b, "office");
    assert!(b.succeeds(&["ls", "a:images"]).contains("first.txt"));
    let list = a.succeeds(&["share"]);
    assert!(
        list.contains(&format!("images: {first}, for office\n")),
        "{list}"
    );
    assert!(!list.contains("laptop") && !list.contains("work"), "{list}");

    let answer = a.succeeds(&["share", "remove", "images", "--from", "office"]);
    assert!(
        answer.contains("office can't use images any more"),
        "{answer}"
    );
    assert!(
        b.fails(&["ls", "a:images"])
            .contains("no such shared folder")
    );
    assert!(c.succeeds(&["ls", "a:images"]).contains("second.txt"));

    // Another device with the name gets nothing.
    a.succeeds(&["peers", "remove", "phone"]);
    let list = a.succeeds(&["share"]);
    assert!(
        !list.contains("phone") && !list.contains("images"),
        "{list}"
    );
    a.succeeds(&["peers", "rename", "tablet", "phone"]);
    assert!(d.succeeds(&["ls", "a"]).contains("shares no folders with"));
}

#[test]
fn renaming_and_removing_a_peer_mind_which_settings_are_in_use() {
    let temp = tempfile::tempdir().unwrap();
    let real = fs::canonicalize(temp.path()).unwrap();
    let config = real.join("beam.toml");
    let mut a = Beam::new(&real, "a", Some(config.clone()));
    let mut b = Beam::new(&real, "b", None);
    a.run();
    b.run();
    pair_as(&a, &b, "laptop");
    let shared = real.join("shared");
    fs::create_dir(&shared).unwrap();
    let mount = format!("files:{}", shared.display());
    a.succeeds(&["share", &mount, "--to", "laptop"]);

    let error = a.plain(&["peers", "rename", "laptop", "work"]);
    let error = String::from_utf8(error.stderr).unwrap();
    assert!(error.contains("Nothing was changed"), "{error}");
    assert!(a.succeeds(&["peers"]).contains("laptop"));
    let error = a.plain(&["pair", "laptop"]);
    let error = String::from_utf8(error.stderr).unwrap();
    assert!(error.contains("Nothing was changed"), "{error}");
    // Unpairing always works, and says what is left in both files.
    let usual = a.home.join("config.toml");
    fs::write(&usual, "mounts = [\"laptop/old:/x\"]\n").unwrap();
    let removed = a.plain(&["peers", "remove", "laptop"]);
    assert!(!removed.status.success());
    let error = String::from_utf8(removed.stderr).unwrap();
    for (file, name) in [(&config, "files"), (&usual, "old")] {
        let file = file.display();
        let hint = format!("beam --config {file} share remove {name} --from laptop");
        assert!(error.contains(&hint), "{error}");
    }
    assert!(a.succeeds(&["peers"]).contains("no peers yet"));
    a.succeeds(&["share", "remove", "files", "--from", "laptop"]);
    assert!(a.succeeds(&["share"]).contains("Nothing is shared yet"));
}

#[test]
fn stopping_a_download_leaves_nothing_behind() {
    let temp = tempfile::tempdir().unwrap();
    let mut a = Beam::new(temp.path(), "a", None);
    let mut b = Beam::new(temp.path(), "b", None);
    a.run();
    b.run();
    pair(&a, &b);
    let shared = temp.path().join("shared");
    fs::create_dir(&shared).unwrap();
    let large = fs::File::create(shared.join("large")).unwrap();
    large.set_len(50_000_000_000).unwrap();
    a.succeeds(&[
        "share",
        &format!("files:{}:ro", shared.display()),
        "--to",
        "b",
    ]);
    let output = temp.path().join("output");
    let mut fetching = b.command(&["fetch", "a:files/large", output.to_str().unwrap()]);
    let fetching = fetching.stderr(Stdio::piped()).spawn().unwrap();
    until_it_arrives(temp.path());
    let id = fetching.id().to_string();
    let stopped = Command::new("kill").args(["-INT", &id]).status().unwrap();
    assert!(stopped.success());
    let stopped = fetching.wait_with_output().unwrap();
    assert!(!stopped.status.success());
    let error = String::from_utf8(stopped.stderr).unwrap();
    assert!(error.contains("Nothing was saved"), "{error}");
    assert!(!output.exists() && !is_arriving(temp.path()));
}

/// Whether something in this folder is not complete yet.
fn is_arriving(folder: &Path) -> bool {
    let mut names = fs::read_dir(folder)
        .unwrap()
        .map(|e| e.unwrap().file_name());
    names.any(|name| name.to_str().unwrap().starts_with(".beam-"))
}

fn until_it_arrives(folder: &Path) {
    let start = Instant::now();
    while !is_arriving(folder) {
        assert!(start.elapsed() < Duration::from_secs(10), "it didn't start");
        sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_peer_uploads_files_into_a_shared_folder() {
    let temp = tempfile::tempdir().unwrap();
    let real = fs::canonicalize(temp.path()).unwrap();
    let mut a = Beam::new(&real, "a", None);
    let mut b = Beam::new(&real, "b", None);
    a.run();
    b.run();
    pair(&a, &b);
    // Only the device with the folders needs its background program, and no `beam receive`.
    b.stop();
    let [images, videos, docs, own] = ["images", "videos", "docs", "own"].map(|n| real.join(n));
    for folder in [&images, &videos, &docs, &own] {
        fs::create_dir(folder).unwrap();
    }
    fs::create_dir(docs.join("work")).unwrap();
    fs::write(docs.join("work/doc.pdf"), "old").unwrap();
    let [image, video, doc] = ["image2.jpg", "secret-video.mp4", "doc.pdf"].map(|name| {
        fs::write(own.join(name), format!("new {name}")).unwrap();
        own.join(name).to_str().unwrap().to_owned()
    });
    let mounts = [
        format!("images:{}:ro", images.display()),
        format!("videos:{}", videos.display()),
        format!("docs:{}", docs.display()),
    ];
    a.succeeds(&["share", &mounts[0], &mounts[1], &mounts[2], "--to", "b"]);

    let error = b.fails(&["send", &image, "--to", "a:images/path/to"]);
    assert!(error.contains("read-only"), "{error}");
    let answer = b.succeeds(&["send", &video, "--to", "a:videos/path/to/"]);
    let place = videos.join("path/to/secret-video.mp4");
    let shown = format!("(20B) to a:\n  {}\n", place.display());
    assert!(answer.contains(&shown), "{answer}");
    assert_eq!(fs::read(&place).unwrap(), b"new secret-video.mp4");
    let error = b.fails(&["send", &doc, "--to", "a:docs/work"]);
    assert!(
        error.contains("docs/work/doc.pdf already exists. Add --force"),
        "{error}"
    );
    assert_eq!(fs::read(docs.join("work/doc.pdf")).unwrap(), b"old");
    b.succeeds(&["send", &doc, "--to", "a:docs/work", "--force"]);
    assert_eq!(fs::read(docs.join("work/doc.pdf")).unwrap(), b"new doc.pdf");
    // Several at once, and folders.
    let own = own.to_str().unwrap();
    let answer = b.succeeds(&["send", own, &image, "--to", "a:docs"]);
    assert!(answer.contains(docs.join("image2.jpg").to_str().unwrap()));
    assert_eq!(fs::read_dir(docs.join("own")).unwrap().count(), 3);
    assert_eq!(fs::read_dir(&images).unwrap().count(), 0);

    for (to, expected) in [
        ("a:", "needs a terminal"),
        ("a:", "beam ls a\n"),
        ("a:/", "needs a terminal"),
        ("a:.", "needs a terminal"),
        ("a", "beam receive <folder>\n"),
        ("a:music", "beam ls a\n"),
        ("a:docs/../x", ".."),
        ("docs", "no peer named"),
        ("c:docs", "beam peers"),
    ] {
        let error = b.fails(&["send", &doc, "--to", to]);
        assert!(error.contains(expected), "{to}: {error}");
    }
    let log = a.log();
    assert!(log.contains("b is uploading something"), "{log}");
    for hidden in ["docs", "videos", "secret", "doc.pdf"] {
        assert!(!log.contains(hidden), "{log}");
    }
    a.succeeds(&["share", "pause"]);
    let error = b.fails(&["send", &image, "--to", "a:docs/new"]);
    assert!(error.contains("beam share resume b\n"), "{error}");
    assert!(error.contains("only --to a."), "{error}");
}

#[test]
fn only_the_device_or_the_folder_gets_what_is_sent() {
    let temp = tempfile::tempdir().unwrap();
    let real = fs::canonicalize(temp.path()).unwrap();
    let (a, b, shared) = with_folder(&real);
    a.succeeds(&["share", &format!("files:{}", shared.display()), "--to", "b"]);
    let inbox = real.join("inbox");
    fs::create_dir(&inbox).unwrap();
    let file = real.join("photo.jpg");
    fs::write(&file, "x").unwrap();
    let file = file.to_str().unwrap();
    let names = |folder: &Path| {
        let entries = fs::read_dir(folder).unwrap();
        let mut names: Vec<_> = entries.map(|entry| entry.unwrap().file_name()).collect();
        names.sort();
        names
    };
    // Every one is run while `beam receive` is open, and stops it if it gets there.
    let receive = || {
        // Without a folder, it is the current one.
        let mut command = a.command(&["receive", "--once"]);
        command.current_dir(&inbox);
        let mut receiving = command.stdout(Stdio::piped()).spawn().unwrap();
        let mut shown = BufReader::new(receiving.stdout.take().unwrap());
        let mut line = String::new();
        while !line.contains("Ctrl+C") {
            line.clear();
            assert!(shown.read_line(&mut line).unwrap() > 0, "it isn't open");
            if let Some(folder) = line.strip_prefix("Receiving into ") {
                assert_eq!(folder.trim(), inbox.to_str().unwrap());
            }
            if let Some((_, command)) = line.split_once("run: beam ") {
                assert_eq!(command.trim(), "send <files or folders> --to a");
            }
        }
        (receiving, shown)
    };
    let (mut receiving, _shown) = receive();
    let answer = b.succeeds(&["send", file, "--to", "a:files"]);
    let place = shared.join("photo.jpg");
    assert!(answer.contains(place.to_str().unwrap()), "{answer}");
    assert_eq!(names(&shared), ["photo.jpg"]);
    assert!(names(&inbox).is_empty());
    fs::remove_file(place).unwrap();

    let answer = b.succeeds(&["send", file, "--to", "a"]);
    assert_eq!(answer, "Sent photo.jpg (1B) to a.\n");
    assert!(receiving.wait().unwrap().success());
    assert_eq!(names(&inbox), ["photo.jpg"]);

    let (mut receiving, _shown) = receive();
    b.succeeds(&["send", "--to", "a", "--text", "hello"]);
    assert!(receiving.wait().unwrap().success());
    assert_eq!(fs::read(inbox.join("text.txt")).unwrap(), b"hello");
    assert!(names(&shared).is_empty());
}

#[test]
fn stopping_an_upload_leaves_nothing_behind() {
    let temp = tempfile::tempdir().unwrap();
    let mut a = Beam::new(temp.path(), "a", None);
    let mut b = Beam::new(temp.path(), "b", None);
    a.succeeds(&["config", "set", "min_free_space", "0B"]);
    a.run();
    b.run();
    pair(&a, &b);
    let shared = temp.path().join("shared");
    fs::create_dir(&shared).unwrap();
    // Too large to be done before it is stopped, but it takes no space here.
    let file = temp.path().join("large");
    let large = fs::File::create(&file).unwrap();
    large.set_len(5_000_000_000).unwrap();
    a.succeeds(&["share", &format!("files:{}", shared.display()), "--to", "b"]);
    // First the command is stopped, then the device that it uploads to.
    for stop_the_command in [true, false] {
        let mut uploading = b.command(&["send", file.to_str().unwrap(), "--to", "a:files/new"]);
        let mut uploading = uploading.stderr(Stdio::null()).spawn().unwrap();
        until_it_arrives(&shared);
        let (signal, id) = match &a.running {
            Some(running) if !stop_the_command => ("-TERM", running.id()),
            _ => ("-INT", uploading.id()),
        };
        let id = id.to_string();
        let stopped = Command::new("kill").args([signal, &id]).status().unwrap();
        assert!(stopped.success());
        assert!(!uploading.wait().unwrap().success());
        let start = Instant::now();
        let is_done = |a: &mut Beam| {
            let has_ended = a.running.as_mut().unwrap().try_wait().unwrap().is_some();
            fs::read_dir(&shared).unwrap().count() == 0 && has_ended != stop_the_command
        };
        while !is_done(&mut a) {
            assert!(start.elapsed() < Duration::from_secs(10), "it goes on");
            sleep(Duration::from_millis(50));
        }
    }
}

/// Runs a command in a terminal of its own.
struct Terminal {
    running: Child,
    ours: fs::File,
    /// Kept open, because its settings are gone with the last one that uses it.
    theirs: fs::File,
    shown: String,
}

impl Terminal {
    fn run(mut command: Command) -> Self {
        let (mut ours, mut theirs) = (0, 0);
        let mut size = libc::winsize {
            ws_row: 20,
            ws_col: 100,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let none = std::ptr::null_mut;
        // SAFETY: the two numbers and the size are valid, and the others may be missing.
        let result =
            unsafe { libc::openpty(&mut ours, &mut theirs, none(), none().cast(), &raw mut size) };
        assert_eq!(result, 0);
        // SAFETY: both were just opened, and nothing else uses them.
        let [ours, theirs] = [ours, theirs].map(|file| unsafe { fs::File::from_raw_fd(file) });
        let stdio = || Stdio::from(theirs.try_clone().unwrap());
        command.stdin(stdio()).stdout(stdio()).stderr(stdio());
        Self {
            running: command.spawn().unwrap(),
            ours,
            theirs,
            shown: String::new(),
        }
    }

    /// Reads until this was shown.
    fn shows(&mut self, text: &str) {
        let start = Instant::now();
        while !self.shown.contains(text) {
            assert!(start.elapsed() < Duration::from_secs(10), "{}", self.shown);
            let mut ready = libc::pollfd {
                fd: self.ours.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // Reading alone would wait forever if nothing more is shown.
            // SAFETY: there is one entry, and its file is open.
            if unsafe { libc::poll(&mut ready, 1, 1000) } == 0 {
                continue;
            }
            let mut data = [0; 4096];
            let count = self.ours.read(&mut data).unwrap();
            self.shown += &String::from_utf8_lossy(&data[..count]);
        }
    }

    fn types(&mut self, text: &str) {
        self.ours.write_all(text.as_bytes()).unwrap();
    }

    /// How much was typed that nothing has read yet.
    fn waiting(&self) -> usize {
        let mut count: libc::c_int = 0;
        // SAFETY: the file is open, and the call only fills in the number.
        let result = unsafe { libc::ioctl(self.theirs.as_raw_fd(), libc::FIONREAD, &mut count) };
        assert_eq!(result, 0);
        count as usize
    }

    /// Its settings, without the note that there may be something to read again.
    fn settings(&self) -> [libc::tcflag_t; 4] {
        // SAFETY: all of it is numbers, so zeros are valid, and the call fills it in.
        let settings = unsafe {
            let mut settings = std::mem::zeroed::<libc::termios>();
            assert_eq!(libc::tcgetattr(self.theirs.as_raw_fd(), &mut settings), 0);
            settings
        };
        [
            settings.c_iflag,
            settings.c_oflag,
            settings.c_cflag,
            settings.c_lflag & !libc::PENDIN,
        ]
    }
}

#[test]
fn a_peer_can_be_browsed_in_a_terminal_that_is_as_before_afterwards() {
    let temp = tempfile::tempdir().unwrap();
    let [mut a, mut b] = ["a", "b"].map(|name| Beam::new(temp.path(), name, None));
    a.run();
    b.run();
    pair(&a, &b);
    let shared = temp.path().join("shared");
    fs::create_dir(&shared).unwrap();
    fs::write(shared.join("notes.txt"), "the text in it").unwrap();
    a.succeeds(&["share", &format!("files:{}", shared.display()), "--to", "b"]);
    // `beam` alone has the option after the name.
    let short = |place: &str| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_beam"));
        command.env_remove("BEAM_HOME").env_remove("BEAM_CONFIG");
        command.arg(place).arg("--home").arg(&b.home);
        command
    };
    let error = short("a").stdin(Stdio::null()).output().unwrap().stderr;
    let error = String::from_utf8(error).unwrap();
    assert!(error.contains("beam ls a\n"), "{error}");

    for (place, end) in [
        ("a", "q"),
        ("a:files", "\x03"),
        ("a:files/notes.txt", "kill"),
    ] {
        let mut terminal = Terminal::run(short(place));
        terminal.shows("\x1b[?1049h");
        if place == "a" {
            terminal.shows("files/");
            terminal.types("l");
        }
        terminal.shows("the text in it");
        let during = terminal.settings();
        if end == "kill" {
            let id = terminal.running.id().to_string();
            assert!(Command::new("kill").arg(id).status().unwrap().success());
        } else {
            terminal.types(end);
        }
        terminal.shows("\x1b[?1049l");
        assert!(terminal.running.wait().unwrap().success());
        assert!(terminal.shown.contains("\x1b[?25h"), "the cursor is back");
        let after = terminal.settings();
        assert_ne!(during, after);
        let untouched = Terminal::run(Command::new("true"));
        assert_eq!(after, untouched.settings(), "{end}");
    }

    // A command wins over a peer with the same name, which `beam browse` still finds.
    b.succeeds(&["peers", "rename", "a", "status"]);
    assert!(b.succeeds(&["status"]).contains("Clipboard:"));
    let error = b.fails(&["browse", "status"]);
    assert!(error.contains("beam ls status\n"), "{error}");
}

/// Two paired devices, and a folder of `a` that isn't shared yet.
fn with_folder(folder: &Path) -> (Beam, Beam, PathBuf) {
    let [mut a, mut b] = ["a", "b"].map(|name| Beam::new(folder, name, None));
    a.succeeds(&["config", "set", "min_free_space", "0B"]);
    a.run();
    b.run();
    pair(&a, &b);
    b.stop();
    let shared = folder.join("shared");
    fs::create_dir(&shared).unwrap();
    (a, b, shared)
}

#[test]
fn a_folder_to_send_into_is_picked_in_the_terminal() {
    let temp = tempfile::tempdir().unwrap();
    let real = fs::canonicalize(temp.path()).unwrap();
    let (a, b, shared) = with_folder(&real);
    fs::create_dir_all(shared.join("2026")).unwrap();
    a.succeeds(&["share", &format!("files:{}", shared.display()), "--to", "b"]);
    let file = real.join("trip.mp4");
    fs::write(&file, "new").unwrap();
    let file = file.to_str().unwrap();
    let send = |more: &[&str]| {
        let arguments = [&["send", file, "--to"], more].concat();
        Terminal::run(b.command(&arguments))
    };
    let untouched = Terminal::run(Command::new("true")).settings();
    let place = shared.join("2026/trip.mp4");

    // Leaving sends nothing, and is a failure.
    for end in ["q", "\x03", "kill"] {
        let mut terminal = send(&["a:"]);
        terminal.shows("Send trip.mp4 to a");
        terminal.shows("files/");
        terminal.types("l");
        terminal.shows("2026/");
        if end == "kill" {
            let id = terminal.running.id().to_string();
            assert!(Command::new("kill").arg(id).status().unwrap().success());
        } else {
            terminal.types(end);
        }
        terminal.shows("nothing was sent");
        assert!(!terminal.running.wait().unwrap().success(), "{end}");
        assert_eq!(terminal.settings(), untouched, "{end}");
        assert_eq!(fs::read_dir(shared.join("2026")).unwrap().count(), 0);
    }

    // The end is the same as with a typed folder.
    let typed = b.succeeds(&["send", file, "--to", "a:files/2026"]);
    fs::remove_file(&place).unwrap();
    let pick = |mut terminal: Terminal| {
        terminal.shows("files/");
        terminal.types("l");
        terminal.shows("2026/");
        terminal.types("l");
        terminal.shows("send into files/2026");
        terminal.types("p");
        terminal.shows("\x1b[?1049l");
        terminal
    };
    let mut terminal = pick(send(&["a:"]));
    let path = format!("  {}\r\n", place.display());
    terminal.shows(&path);
    assert!(terminal.running.wait().unwrap().success());
    assert_eq!(terminal.settings(), untouched);
    let (_, after) = terminal.shown.split_once("\x1b[?1049l").unwrap();
    assert!(after.contains(&typed.replace('\n', "\r\n")), "{after:?}");
    assert_eq!(fs::read(&place).unwrap(), b"new");

    // An existing file is only replaced with the option.
    fs::write(&place, "old").unwrap();
    let mut terminal = pick(send(&["a:"]));
    terminal.shows("files/2026/trip.mp4 already exists. Add --force");
    assert!(!terminal.running.wait().unwrap().success());
    assert_eq!(fs::read(&place).unwrap(), b"old");
    let mut terminal = pick(send(&["a:", "--force"]));
    terminal.shows(&path);
    assert!(terminal.running.wait().unwrap().success());
    assert_eq!(fs::read(&place).unwrap(), b"new");
}

#[test]
fn what_is_wrong_is_said_before_a_folder_is_picked() {
    let temp = tempfile::tempdir().unwrap();
    let (a, b, _) = with_folder(temp.path());
    let file = temp.path().join("x");
    let file = file.to_str().unwrap();
    // The file comes before the terminal, which this command doesn't have.
    assert!(
        b.fails(&["send", file, "--to", "a:"])
            .contains("can't read")
    );
    fs::write(file, "x").unwrap();
    let error = b.fails(&["send", file, "--to", "a:"]);
    assert!(error.contains("needs a terminal"), "{error}");
    let fails = |expected: &str| {
        let mut terminal = Terminal::run(b.command(&["send", file, "--to", "a:"]));
        terminal.shows(expected);
        // What works without a shared folder.
        terminal.shows("only --to a.");
        assert!(!terminal.running.wait().unwrap().success());
        assert!(!terminal.shown.contains("\x1b[?1049h"), "it wasn't opened");
    };
    fails("beam share resume b");
    a.succeeds(&["share", "resume", "b"]);
    fails("beam share videos:~/Movies --to b");
}

#[test]
fn stopping_an_upload_into_a_picked_folder_leaves_nothing_behind() {
    let temp = tempfile::tempdir().unwrap();
    let (a, b, shared) = with_folder(temp.path());
    a.succeeds(&["share", &format!("files:{}", shared.display()), "--to", "b"]);
    let file = temp.path().join("large");
    let large = fs::File::create(&file).unwrap();
    large.set_len(5_000_000_000).unwrap();
    let mut terminal = Terminal::run(b.command(&["send", file.to_str().unwrap(), "--to", "a:"]));
    terminal.shows("files/");
    terminal.types("l");
    terminal.shows("send into files");
    terminal.types("p");
    terminal.shows("\x1b[?1049l");
    until_it_arrives(&shared);
    // What is typed now is for whatever comes after the command.
    terminal.types("typed\n");
    let id = terminal.running.id().to_string();
    let stopped = Command::new("kill").args(["-INT", &id]).status().unwrap();
    assert!(stopped.success());
    terminal.shows("Nothing was saved");
    assert!(!terminal.running.wait().unwrap().success());
    assert_eq!(terminal.waiting(), "typed\n".len());
    let start = Instant::now();
    while fs::read_dir(&shared).unwrap().count() > 0 {
        assert!(start.elapsed() < Duration::from_secs(10), "it goes on");
        sleep(Duration::from_millis(50));
    }
}

/// A device with two peers. The second one shares a folder as `files`, and the first one is off.
fn with_two_peers(folder: &Path) -> (Beam, Beam, PathBuf) {
    let [a, mut b, mut c] = ["a", "b", "c"].map(|name| Beam::new(folder, name, None));
    c.succeeds(&["config", "set", "min_free_space", "0B"]);
    b.run();
    c.run();
    pair_as(&a, &b, "b");
    pair_as(&a, &c, "c");
    b.stop();
    let shared = folder.join("shared");
    fs::create_dir(&shared).unwrap();
    c.succeeds(&["share", &format!("files:{}", shared.display()), "--to", "a"]);
    (a, c, shared)
}

fn signal(terminal: &Terminal, signal: &str) {
    let id = terminal.running.id().to_string();
    let sent = Command::new("kill").args([signal, &id]).status().unwrap();
    assert!(sent.success());
}

#[test]
fn a_peer_to_send_to_is_picked_in_the_terminal() {
    let temp = tempfile::tempdir().unwrap();
    let real = fs::canonicalize(temp.path()).unwrap();
    let (a, c, shared) = with_two_peers(&real);
    let file = real.join("trip.mp4");
    fs::write(&file, "new").unwrap();
    let file = file.to_str().unwrap();
    let untouched = Terminal::run(Command::new("true")).settings();
    let send = |more: &[&str]| {
        let mut terminal = Terminal::run(a.command(&[&["send"], more].concat()));
        terminal.shows("c  last seen: just now");
        terminal
    };
    let fails = |mut terminal: Terminal, expected: &str| {
        terminal.shows(expected);
        assert!(!terminal.running.wait().unwrap().success(), "{expected}");
        assert_eq!(terminal.settings(), untouched, "{expected}");
        terminal.shown
    };

    for end in ["q", "\x03", "kill"] {
        let mut terminal = send(&[file]);
        terminal.shows("Send trip.mp4 to");
        match end {
            "kill" => signal(&terminal, "-TERM"),
            _ => terminal.types(end),
        }
        fails(terminal, "no peer was chosen, so nothing was sent");
    }
    // The first one is off.
    let mut terminal = send(&[file]);
    terminal.types("\r");
    fails(terminal, "can't reach b");
    // A signal in the second view counts too. Both that view and the command may be the first to
    // notice it, so it says that nothing was sent, or saved.
    let mut terminal = send(&[file]);
    terminal.types("jl");
    terminal.shows("files/");
    signal(&terminal, "-INT");
    fails(terminal, "othing was s");
    assert_eq!(fs::read_dir(&shared).unwrap().count(), 0);

    let mut terminal = send(&[file]);
    terminal.types("jl");
    terminal.shows("Send trip.mp4 to c");
    terminal.shows("files/");
    terminal.types("l");
    terminal.shows("send into files");
    terminal.types("p");
    terminal.shows("Sent trip.mp4 (3B) to c:");
    assert!(terminal.running.wait().unwrap().success());
    assert_eq!(terminal.settings(), untouched);
    assert_eq!(fs::read(shared.join("trip.mp4")).unwrap(), b"new");

    // Enter sends to the device, which decides where it goes.
    let mut terminal = send(&[file]);
    terminal.types("j\r");
    fails(terminal, "write --to c:");
    let inbox = real.join("inbox");
    c.succeeds(&["inbox", "on", inbox.to_str().unwrap(), "--from", "a"]);
    for (arguments, title, keys, sent) in [
        (&[file][..], "Send trip.mp4 to", "j\r", "trip.mp4"),
        // There is no folder to open for text.
        (&["--text", "hello"], "Send the text to", "jl\r", "text"),
    ] {
        let mut terminal = send(arguments);
        terminal.shows(title);
        terminal.types(keys);
        terminal.shows(&format!("Sent {sent} "));
        assert!(terminal.running.wait().unwrap().success());
        assert_eq!(terminal.settings(), untouched);
        assert_eq!(terminal.shown.matches("\x1b[?1049h").count(), 1);
    }
    assert_eq!(fs::read(inbox.join("trip.mp4")).unwrap(), b"new");
    assert_eq!(fs::read(inbox.join("text.txt")).unwrap(), b"hello");

    // Only something in a folder can be replaced, so Enter opens them too.
    let place = shared.join("trip.mp4");
    fs::write(&place, "old").unwrap();
    let mut terminal = send(&[file, "--force"]);
    terminal.types("j\r");
    terminal.shows("files/");
    terminal.types("l");
    terminal.shows("send into files");
    terminal.types("p");
    terminal.shows("Sent trip.mp4 (3B) to c:");
    assert!(terminal.running.wait().unwrap().success());
    assert_eq!(fs::read(&place).unwrap(), b"new");
    assert_eq!(fs::read_dir(&inbox).unwrap().count(), 2);

    for arguments in [&["send", file][..], &["send", "--text", "x"]] {
        let error = a.fails(arguments);
        assert!(error.contains("like --to b\nYour peers: b, c"), "{error}");
    }
    let error = a.fails(&["send", file, "--force"]);
    assert!(error.contains("like --to b:\n"), "{error}");
    c.succeeds(&["share", "pause"]);
    let mut terminal = send(&[file]);
    terminal.types("jl");
    let shown = fails(terminal, "only --to c.");
    assert!(shown.contains("beam share resume a"), "{shown}");
}

#[test]
fn a_single_peer_is_not_asked_for() {
    let temp = tempfile::tempdir().unwrap();
    let real = fs::canonicalize(temp.path()).unwrap();
    let (a, b, shared) = with_folder(&real);
    a.succeeds(&["share", &format!("files:{}", shared.display()), "--to", "b"]);
    let inbox = real.join("inbox");
    a.succeeds(&["inbox", "on", inbox.to_str().unwrap(), "--from", "b"]);
    let file = real.join("trip.mp4");
    fs::write(&file, "new").unwrap();
    let file = file.to_str().unwrap();

    // It needs no terminal, and never goes into a shared folder.
    let answer = b.succeeds(&["send", file]);
    assert_eq!(answer, "Sent trip.mp4 (3B) to a.\n");
    assert_eq!(fs::read(inbox.join("trip.mp4")).unwrap(), b"new");
    assert_eq!(fs::read_dir(&shared).unwrap().count(), 0);
    b.succeeds(&["send", "--text", "hello"]);
    assert_eq!(fs::read(inbox.join("text.txt")).unwrap(), b"hello");

    // Something can only be replaced in a folder.
    let place = shared.join("trip.mp4");
    fs::write(&place, "old").unwrap();
    let mut terminal = Terminal::run(b.command(&["send", file, "--force"]));
    terminal.shows("Send trip.mp4 to a");
    terminal.shows("files/");
    terminal.types("l");
    terminal.shows("send into files");
    terminal.types("p");
    terminal.shows("Sent trip.mp4 (3B) to a:");
    assert!(terminal.running.wait().unwrap().success());
    assert!(!terminal.shown.contains("last seen"));
    assert_eq!(fs::read(&place).unwrap(), b"new");

    for (arguments, expected) in [
        (&["send", file, "--force"][..], "--to a:videos"),
        // The clipboard is never sent by accident.
        (&["send"], "beam send --clipboard\n"),
        (&["send", "--to", "a"], "beam send --clipboard --to a\n"),
        (&["send", file, "a"], "Write it after --to, like --to a\n"),
        (&["send", "a", file], "like --to a\n"),
        (&["send", file, "a:files/new"], "like --to a:files/new\n"),
        (&["send", file, "x"], "can't read x"),
    ] {
        let error = b.fails(arguments);
        assert!(error.contains(expected), "{arguments:?}: {error}");
    }
}

#[test]
fn everything_after_the_list_of_peers_can_be_stopped() {
    let temp = tempfile::tempdir().unwrap();
    let real = fs::canonicalize(temp.path()).unwrap();
    let (a, c, _) = with_two_peers(&real);
    let inbox = real.join("inbox");
    c.succeeds(&["inbox", "on", inbox.to_str().unwrap(), "--from", "a"]);
    let file = real.join("large");
    let large = fs::File::create(&file).unwrap();
    large.set_len(5_000_000_000).unwrap();
    let send = |keys: &str| {
        let mut terminal = Terminal::run(a.command(&["send", file.to_str().unwrap()]));
        terminal.shows("c  last seen");
        terminal.types(keys);
        terminal.shows("\x1b[?1049l");
        terminal
    };
    let stop = |mut terminal: Terminal| {
        // What is typed now is for whatever comes after the command.
        terminal.types("typed\n");
        signal(&terminal, "-INT");
        terminal.shows("stopped. Nothing was saved");
        assert!(!terminal.running.wait().unwrap().success());
        assert_eq!(terminal.waiting(), "typed\n".len());
    };
    let terminal = send("j\r");
    until_it_arrives(&inbox);
    stop(terminal);
    let start = Instant::now();
    while fs::read_dir(&inbox).unwrap().count() > 0 {
        assert!(start.elapsed() < Duration::from_secs(10), "it goes on");
        sleep(Duration::from_millis(50));
    }

    // Now it never answers: not for the list of its folders, and not for an offer.
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = silent.local_addr().unwrap().to_string();
    a.succeeds(&["peers", "addresses", "c", &address]);
    for keys in ["jl", "j\r"] {
        let terminal = send(keys);
        let _connection = silent.accept().unwrap();
        stop(terminal);
    }
}

#[test]
fn forgetting_the_settings_file_of_a_running_beam_is_explained() {
    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("other.toml");
    let mut beam = Beam::new(temp.path(), "a", Some(config.clone()));
    beam.run();
    let before = fs::read_to_string(&config).unwrap();
    let hint = format!("--config {}", config.display());
    let error = |output: &Output| String::from_utf8(output.stderr.clone()).unwrap();

    for command in [&["status"][..], &["config"], &["peers", "--json"]] {
        let output = beam.plain(command);
        assert!(output.status.success(), "{output:?}");
        assert!(error(&output).contains(&hint), "{output:?}");
        // Nothing to say if it is the same file.
        let same = beam.command(command).output().unwrap();
        assert!(same.stderr.is_empty(), "{same:?}");
    }
    let output = beam.plain(&["config", "set", "port", "7001"]);
    assert!(!output.status.success() && error(&output).contains(&hint));
    // On purpose, with an explanation.
    let own = beam.home.join("config.toml");
    let own = own.to_str().unwrap();
    let output = beam.plain(&["--config", own, "config", "set", "port", "7001"]);
    let answer = String::from_utf8(output.stdout).unwrap();
    assert!(
        answer.contains(&format!("beam --config {own} restart")),
        "{answer}"
    );
    assert!(fs::read_to_string(own).unwrap().contains("port = 7001"));
    assert_eq!(fs::read_to_string(&config).unwrap(), before);

    let output = beam.plain(&["doctor", "--json"]);
    let findings: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let settings = &findings[0];
    assert_eq!(
        (&settings["check"], &settings["ok"]),
        (&"Settings".into(), &false.into())
    );
    assert!(settings["fix"].as_str().unwrap().contains(&hint));
}

/// On Linux, desktops can run without a screen, and the background program doesn't need systemd.
#[cfg(target_os = "linux")]
mod linux {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    /// Variables that keep beam away from the desktop and the systemd of whoever runs the tests.
    fn nothing(folder: &Path) -> Vec<(&'static str, String)> {
        let folder = folder.display().to_string();
        vec![
            ("DISPLAY", String::new()),
            ("WAYLAND_DISPLAY", String::new()),
            ("DBUS_SESSION_BUS_ADDRESS", "unix:path=/no/such/bus".into()),
            ("XDG_RUNTIME_DIR", folder.clone()),
            ("XDG_CONFIG_HOME", folder),
        ]
    }

    /// Stops a beam that runs on its own, also if the test fails.
    struct Started(Beam);

    impl Drop for Started {
        fn drop(&mut self) {
            let _ = self.0.command(&["stop"]).output();
        }
    }

    #[test]
    fn beam_runs_without_systemd_and_without_a_desktop() {
        let temp = tempfile::tempdir().unwrap();
        let [a, mut b] = ["a", "b"].map(|name| {
            let mut environment = nothing(temp.path());
            // The option wins, also in the background program.
            environment.push(("BEAM_CONFIG", "/no/such/folder/beam.toml".into()));
            let config = temp.path().join(name).join("config.toml");
            Started(Beam::with(temp.path(), name, Some(config), environment))
        });
        for beam in [&a.0, &b.0] {
            let answer = beam.succeeds(&["start"]);
            assert!(answer.contains("won't start when you log in"), "{answer}");
            assert!(beam.succeeds(&["start"]).contains("already running"));
            let log = fs::metadata(beam.home.join("beam.log")).unwrap();
            assert_eq!(log.permissions().mode() & 0o777, 0o600);
        }
        let (a, b) = (&a.0, &mut b.0);
        pair(a, b);

        let reason = "no desktop session is running here";
        for command in [
            &["clip", "on"][..],
            &["receive", "--clipboard"],
            &["inbox", "on", "--clipboard", "--from", "a"],
            &["send", "--clipboard", "--to", "a"],
            // Before anything else is asked.
            &["send", "--clipboard"],
        ] {
            assert!(b.fails(command).contains(reason), "{command:?}");
        }
        let inbox = temp.path().join("inbox");
        b.succeeds(&["inbox", "on", inbox.to_str().unwrap(), "--from", "a"]);
        a.succeeds(&["send", "--text", "hello", "--to", "b"]);
        assert_eq!(fs::read(inbox.join("text.txt")).unwrap(), b"hello");

        let port = TcpListener::bind("127.0.0.1:0").unwrap();
        let taken = port.local_addr().unwrap().port().to_string();
        let error = b.fails(&["restart", "--port", &taken]);
        assert!(error.contains("two_beams"), "names this test: {error}");
        assert!(b.succeeds(&["status"]).contains("is running"));
        drop(port);
        b.succeeds(&["restart", "--port", &taken]);
        let status: serde_json::Value =
            serde_json::from_str(&b.succeeds(&["status", "--json"])).unwrap();
        assert_eq!(status["running"]["port"].to_string(), taken);

        // The other one is not affected.
        assert!(b.succeeds(&["stop"]).contains("beam is stopped"));
        assert!(b.succeeds(&["status"]).contains("isn't running"));
        assert!(b.succeeds(&["stop"]).contains("isn't running"));
        assert!(a.succeeds(&["status"]).contains("is running"));
        a.succeeds(&["uninstall", "--yes"]);
        assert!(!a.home.exists());
    }

    /// An X11 desktop of its own.
    struct Screen {
        display: String,
        running: Child,
    }

    impl Screen {
        fn start() -> Self {
            let mut running = Command::new("Xvfb")
                .args(["-displayfd", "1", "-nolisten", "tcp"])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .expect("this test needs Xvfb");
            let mut number = String::new();
            let mut output = BufReader::new(running.stdout.take().unwrap());
            output.read_line(&mut number).unwrap();
            let display = format!(":{}", number.trim());
            Self { display, running }
        }

        fn xclip(&self, arguments: &[&str]) -> Command {
            let mut command = Command::new("xclip");
            command.args(["-selection", "clipboard"]).args(arguments);
            command.env("DISPLAY", &self.display).stderr(Stdio::null());
            command
        }

        fn copy(&self, text: &str) {
            let mut command = self.xclip(&["-i"]);
            let command = command.stdin(Stdio::piped()).stdout(Stdio::null());
            let mut running = command.spawn().unwrap();
            let mut input = running.stdin.take().unwrap();
            input.write_all(text.as_bytes()).unwrap();
            drop(input);
            assert!(running.wait().unwrap().success());
        }

        fn paste(&self) -> String {
            let output = self.xclip(&["-o"]).output().unwrap();
            String::from_utf8(output.stdout).unwrap()
        }
    }

    impl Drop for Screen {
        fn drop(&mut self) {
            let _ = self.running.kill();
            let _ = self.running.wait();
        }
    }

    fn until(what: &str, check: impl Fn() -> bool) {
        let start = Instant::now();
        while !check() {
            assert!(start.elapsed() < Duration::from_secs(10), "no {what}");
            sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn a_copy_in_one_program_can_be_pasted_on_another_desktop() {
        let temp = tempfile::tempdir().unwrap();
        let screens = [Screen::start(), Screen::start()];
        let [mut a, mut b] = [("a", &screens[0]), ("b", &screens[1])].map(|(name, screen)| {
            let mut environment = nothing(temp.path());
            environment[0].1 = screen.display.clone();
            Beam::with(temp.path(), name, None, environment)
        });
        a.run();
        b.run();
        pair(&a, &b);
        screens[0].copy("copied before");
        // By hand, it only needs to be received.
        let inbox = temp.path().join("inbox");
        b.succeeds(&["inbox", "on", inbox.to_str().unwrap(), "--from", "a"]);
        let answer = a.succeeds(&["send", "--clipboard", "--to", "b"]);
        assert!(answer.contains("to b."), "{answer}");
        assert_eq!(fs::read(inbox.join("text.txt")).unwrap(), b"copied before");
        b.succeeds(&["inbox", "off", "a"]);
        for beam in [&a, &b] {
            beam.succeeds(&["clip", "on"]);
        }
        for (beam, peer) in [(&a, "b"), (&b, "a")] {
            until("answer from the peer", || {
                let shown = beam.succeeds(&["clip"]);
                shown.contains(&format!("With:       {peer}"))
            });
        }
        for (from, to, text) in [(0, 1, "from a ü"), (1, 0, "from b"), (0, 1, "again")] {
            screens[from].copy(text);
            until("copy on the other desktop", || screens[to].paste() == text);
        }
        assert_eq!(screens[0].paste(), "again");
    }
}

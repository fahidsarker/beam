//! Two real beams on one computer, with their own folders and ports. Clipboard sync stays off, so
//! that the clipboard of this computer isn't touched, and nothing is added to its login items.

use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

struct Beam {
    home: PathBuf,
    /// Its settings, if they are outside of its folder.
    config: Option<PathBuf>,
    port: u16,
    running: Option<Child>,
}

impl Beam {
    fn new(folder: &Path, name: &str, config: Option<PathBuf>) -> Self {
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
    let mut showing = b.command(&["pair"]).stdout(Stdio::piped()).spawn().unwrap();
    let mut shown = BufReader::new(showing.stdout.take().unwrap());
    let command = loop {
        let mut line = String::new();
        assert!(shown.read_line(&mut line).unwrap() > 0, "no code was shown");
        if let Some(command) = line.trim().strip_prefix("beam pair ") {
            break command.to_owned();
        }
    };
    let (address, code) = command.split_once(' ').unwrap();
    assert_eq!(address, format!("127.0.0.1:{}", b.port));
    assert!(
        a.succeeds(&["pair", address, code])
            .contains("Paired with b")
    );
    let mut rest = String::new();
    shown.read_to_string(&mut rest).unwrap();
    assert!(rest.contains("Paired with a"), "{rest}");
    assert!(showing.wait().unwrap().success());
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

    // The command ends, and then files arrive without it.
    let inbox = temp.path().join("inbox");
    let inbox_text = inbox.to_str().unwrap();
    let file = temp.path().join("quarterly-report.pdf");
    fs::write(&file, vec![7; 300_000]).unwrap();
    let file = file.to_str().unwrap();
    assert!(
        a.fails(&["send", "b", file])
            .contains("--auto-approve-from a")
    );
    let answer = b.succeeds(&["receive", inbox_text, "--auto-approve-from=a"]);
    assert!(answer.contains("Always receiving from a"), "{answer}");
    assert!(answer.contains("It can."), "{answer}");
    assert!(
        a.succeeds(&["send", "b", file])
            .contains("Sent quarterly-report.pdf")
    );
    let received = inbox.join("quarterly-report.pdf");
    assert_eq!(fs::read(&received).unwrap(), vec![7; 300_000]);

    // Also after a restart, now with a history.
    b.stop();
    b.succeeds(&["history", "on"]);
    b.run();
    a.succeeds(&["send", "b", "--text", "some secret words"]);
    assert_eq!(
        fs::read(inbox.join("text.txt")).unwrap(),
        b"some secret words"
    );
    let history = b.succeeds(&["history"]);
    assert!(history.contains("from a"), "{history}");
    assert!(history.contains("some secret words"), "{history}");
    assert!(a.succeeds(&["history"]).contains("There is no history"));

    let status: serde_json::Value =
        serde_json::from_str(&b.succeeds(&["status", "--json"])).unwrap();
    assert_eq!(status["running"]["port"], b.port);
    assert_eq!(status["running"]["config"], config.to_str().unwrap());
    assert_eq!(status["approvals"][0]["peer"], "a");
    assert_eq!(status["clipboard"]["on"], false);

    let answer = b.succeeds(&["receive", "--stop-from", "a"]);
    assert!(answer.contains("only accepted while"), "{answer}");
    assert!(a.fails(&["send", "b", file]).contains("isn't receiving"));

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

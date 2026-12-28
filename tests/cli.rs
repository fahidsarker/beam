//! The commands that work without the background program, run as a user would.

use std::path::Path;
use std::process::{Command, Output, Stdio};

fn command(home: &Path, arguments: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_beam"));
    command
        .env("BEAM_HOME", home)
        .env_remove("BEAM_CONFIG")
        .args(arguments)
        .stdin(Stdio::null());
    command
}

fn beam(home: &Path, arguments: &[&str]) -> Output {
    command(home, arguments).output().unwrap()
}

fn succeeds(home: &Path, arguments: &[&str]) -> String {
    let output = beam(home, arguments);
    assert!(output.status.success(), "{arguments:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn fails(home: &Path, arguments: &[&str]) -> String {
    let output = beam(home, arguments);
    assert!(!output.status.success(), "{arguments:?}: {output:?}");
    String::from_utf8(output.stderr).unwrap()
}

#[test]
fn reading_works_while_beam_is_stopped() {
    let temp = tempfile::tempdir().unwrap();
    let home = &temp.path().join("home");
    assert!(succeeds(home, &["status"]).contains("beam isn't running. Start it with"));
    assert!(succeeds(home, &["peers"]).contains("no peers yet"));
    assert!(succeeds(home, &["config"]).contains("port = 7568"));
    assert_eq!(succeeds(home, &["config", "get", "unsent_days"]), "7\n");
    // Both are off until the user turns them on.
    let status = succeeds(home, &["status"]);
    assert!(status.contains("not synced. Turn that on with: beam clip on"));
    assert!(status.contains("History:    off\n"), "{status}");
}

#[test]
fn settings_can_be_changed_and_mistakes_are_explained() {
    let temp = tempfile::tempdir().unwrap();
    let home = &temp.path().join("home");
    assert_eq!(
        succeeds(home, &["config", "set", "port", "7000"]),
        "Saved.\n"
    );
    succeeds(
        home,
        &["config", "set", "addresses", "10.0.0.1", "mac.local"],
    );
    assert_eq!(succeeds(home, &["config", "get", "port"]), "7000\n");
    let addresses = succeeds(home, &["config", "get", "addresses"]);
    assert_eq!(addresses, "10.0.0.1, mac.local\n");
    // There is no other limit that it has to fit into.
    succeeds(home, &["config", "set", "max_item_size", "10GB"]);
    assert!(fails(home, &["config", "get", "prot"]).contains("no setting called"));

    std::fs::write(home.join("config.toml"), "colour = \"red\"").unwrap();
    let error = fails(home, &["config"]);
    assert!(
        error.contains("config.toml") && error.contains("colour"),
        "{error}"
    );
}

#[test]
fn errors_say_what_to_do_next() {
    let temp = tempfile::tempdir().unwrap();
    let home = &temp.path().join("home");
    assert!(fails(home, &["pair"]).contains("beam start"));
    assert!(fails(home, &["logs"]).contains("beam start"));
    assert!(fails(home, &["peers", "remove", "nobody"]).contains("beam peers"));
    let error = fails(home, &["pair", "mac", "127.0.0.1:1", "1234-5678"]);
    assert!(error.contains("can't reach 127.0.0.1:1"), "{error}");
    assert!(error.contains("Connection refused"), "{error}");
}

#[test]
fn clipboard_sync_can_be_changed_while_beam_is_stopped() {
    let temp = tempfile::tempdir().unwrap();
    let home = &temp.path().join("home");
    for command in ["pause", "sync"] {
        assert!(fails(home, &["clip", command]).contains("beam clip on"));
    }
    assert!(succeeds(home, &["clip", "on"]).contains("beam start"));
    assert!(succeeds(home, &["clip"]).contains("Clipboard:  synced"));
    assert!(fails(home, &["clip", "sync", "nobody"]).contains("beam peers"));
    assert!(fails(home, &["clip", "sync"]).contains("beam start"));

    assert!(succeeds(home, &["clip", "pause"]).contains("not sent later either"));
    assert!(succeeds(home, &["status"]).contains("paused"));
    assert!(fails(home, &["clip", "sync"]).contains("beam clip resume"));
    assert!(succeeds(home, &["clip", "resume"]).contains("Syncing again"));
    assert!(!succeeds(home, &["status"]).contains("paused"));
    assert!(fails(home, &["clip", "resume"]).contains("isn't paused"));
    succeeds(home, &["clip", "history", "on"]);
    assert!(succeeds(home, &["clip", "pause"]).contains("sent afterwards"));
    assert!(succeeds(home, &["clip", "off"]).contains("isn't synced any more"));

    std::fs::write(home.join("content/stray"), "left over").unwrap();
    assert!(succeeds(home, &["cleanup"]).contains("removed 1 stray file."));
    assert!(!home.join("content/stray").exists());
}

#[test]
fn the_history_can_be_changed_while_beam_is_stopped() {
    let temp = tempfile::tempdir().unwrap();
    let home = &temp.path().join("home");
    assert!(succeeds(home, &["clip", "history"]).contains("beam clip history on"));
    assert!(succeeds(home, &["clip", "history", "on"]).contains("up to 250MB"));
    assert!(succeeds(home, &["clip", "history"]).contains("Nothing to show yet"));
    assert!(
        succeeds(home, &["clip", "history", "--status", "waiting"]).contains("Nothing to show yet")
    );
    assert!(fails(home, &["clip", "history", "--peer", "nobody"]).contains("beam peers"));
    assert!(succeeds(home, &["clip", "history", "on", "--size", "1GB"]).contains("up to 1GB"));
    // Turning it on again keeps the size.
    assert!(succeeds(home, &["clip", "history", "on"]).contains("up to 1GB"));
    assert!(
        fails(home, &["clip", "history", "on", "--size", "0B"]).contains("beam clip history off")
    );
    assert!(succeeds(home, &["status"]).contains("on, 0 entries, 0B of 1GB"));
    // The options are only for listing.
    let error = fails(home, &["clip", "history", "on", "--peer", "x"]);
    assert!(error.contains("unexpected argument '--peer'"), "{error}");
    let error = fails(home, &["clip", "history", "--peer", "x", "on"]);
    assert!(error.contains("cannot be used"), "{error}");
    assert!(fails(home, &["clip", "history", "clear"]).contains("--yes"));
    assert!(succeeds(home, &["clip", "history", "clear", "--yes"]).contains("Deleted 0 entries"));
    assert!(succeeds(home, &["clip", "history", "off"]).contains("Nothing new is kept"));
}

#[test]
fn ports_that_cannot_be_used_change_nothing() {
    let temp = tempfile::tempdir().unwrap();
    let home = &temp.path().join("home");
    succeeds(home, &["config", "set", "port", "7000"]);
    let before = std::fs::read_to_string(home.join("config.toml")).unwrap();
    for command in ["start", "restart", "setup"] {
        for port in ["0", "65536", "x"] {
            assert!(fails(home, &[command, "--port", port]).contains("--port"));
        }
    }
    let after = std::fs::read_to_string(home.join("config.toml")).unwrap();
    assert_eq!(after, before);
}

#[test]
fn the_settings_file_can_be_chosen() {
    let temp = tempfile::tempdir().unwrap();
    let home = &temp.path().join("home");
    let file = |name: &str| temp.path().join(name).to_str().unwrap().to_owned();
    let (option, variable) = (file("new/folder/option.toml"), file("variable.toml"));
    let run = |arguments: &[&str]| {
        let output = command(home, arguments)
            .env("BEAM_CONFIG", &variable)
            // For relative paths.
            .current_dir(temp.path())
            .output()
            .unwrap();
        (
            output.status.success(),
            String::from_utf8(output.stdout).unwrap(),
            String::from_utf8(output.stderr).unwrap(),
        )
    };
    assert!(run(&["config", "set", "port", "7001"]).0);
    // The option wins, wherever it is.
    assert!(run(&["config", "set", "port", "7002", "--config", &option]).0);
    assert_eq!(run(&["config", "get", "port"]).1, "7001\n");
    let relative = "new/folder/option.toml";
    assert_eq!(
        run(&["--config", relative, "config", "get", "port"]).1,
        "7002\n"
    );
    assert!(run(&["config"]).1.contains(&variable));
    assert!(run(&["status"]).1.contains(&variable));
    assert!(!home.join("config.toml").exists());

    let (worked, _, error) = run(&["--config", temp.path().to_str().unwrap(), "status"]);
    assert!(!worked && error.contains("is a folder"), "{error}");
}

#[test]
fn lists_can_be_printed_as_json() {
    let temp = tempfile::tempdir().unwrap();
    let home = &temp.path().join("home");
    let json = |arguments: &[&str]| -> serde_json::Value {
        serde_json::from_str(&succeeds(home, arguments)).unwrap()
    };
    let status = json(&["status", "--json"]);
    assert!(status["running"].is_null() && status["peers"].as_array().unwrap().is_empty());
    assert_eq!(json(&["config", "--json"])["port"], 7568);
    assert_eq!(json(&["peers", "--json"]), serde_json::json!([]));
    assert_eq!(json(&["clip", "history", "--json"]), serde_json::json!([]));
    let approvals = json(&["receive", "--list", "--json"]);
    assert_eq!(approvals, serde_json::json!([]));

    // Without the background program there are problems, which is an error, but still JSON.
    let output = beam(home, &["doctor", "--json"]);
    assert!(!output.status.success());
    let findings: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let findings = findings.as_array().unwrap();
    let mut fixes = findings
        .iter()
        .filter_map(|finding| finding["fix"].as_str());
    assert!(fixes.any(|fix| fix.contains("beam start")));
}

#[test]
fn sending_and_receiving_explain_what_is_missing() {
    let temp = tempfile::tempdir().unwrap();
    let home = &temp.path().join("home");
    let output = temp.path().join("output");
    assert!(fails(home, &["receive", output.to_str().unwrap()]).contains("beam start"));
    assert!(fails(home, &["receive"]).contains("FOLDER"));
    let approve = "--auto-approve-from=nobody";
    let inbox = output.to_str().unwrap();
    assert!(fails(home, &["receive", inbox, approve]).contains("no peer named nobody"));
    for extra in ["--once", "--from=x", "--list", "--stop-from=x"] {
        assert!(fails(home, &["receive", inbox, approve, extra]).contains("cannot be used"));
    }
    assert!(succeeds(home, &["receive", "--list"]).contains("--auto-approve-from"));
    assert!(fails(home, &["receive", "--stop-from", "nobody"]).contains("beam peers"));
    let folder = temp.path().to_str().unwrap();
    for (arguments, expected) in [
        // Without --to, what to send comes first, and then who gets it.
        (&["send"][..], "add --to <peer>"),
        (&["send", "--inbox"], "add --to <peer>"),
        (&["send", "photo.jpg"], "can't read photo.jpg"),
        (&["send", "photo.jpg", "--inbox"], "can't read photo.jpg"),
        (&["send", folder], "beam pair"),
        (&["send", folder, "--inbox"], "beam pair"),
        (&["send", "--text", "y"], "beam pair"),
        (&["send", "photo.jpg", "--to", "nobody"], "beam peers"),
        (&["send", "photo.jpg", "--to", "nobody:x"], "beam peers"),
        (
            &["send", "photo.jpg", "--to=nobody", "--inbox"],
            "beam peers",
        ),
        (&["send", "--to", "nobody"], "beam peers"),
        (&["send", "--text", "y", "--to", "nobody"], "beam peers"),
        (&["send", "file", "--to=x", "--text", "y"], "cannot be used"),
        (
            &["send", "file", "--to=x", "--inbox", "--force"],
            "cannot be used",
        ),
        // Only files can go into a folder.
        (
            &["send", "file", "--to", "x:docs", "--inbox"],
            "only --to x, or leave out --inbox",
        ),
        (
            &["send", "file", "--to", "x:", "--inbox"],
            "only --to x, or leave out --inbox",
        ),
        (&["send", "--to", "x:docs"], "the clipboard goes to `beam"),
        (&["send", "--to", "x:"], "only --to x, or name the files"),
        (
            &["send", "--text", "y", "--to", "x:docs"],
            "text goes to `beam receive`",
        ),
        (&["send", "--to", "x", "--force"], "Name the files"),
    ] {
        let error = fails(home, arguments);
        assert!(error.contains(expected), "{arguments:?}: {error}");
    }
}

#[test]
fn commands_that_moved_are_gone() {
    let temp = tempfile::tempdir().unwrap();
    let home = &temp.path().join("home");
    for (arguments, suggestion) in [
        (&["upload", "photo.jpg", "x:docs"][..], None),
        (&["history"], None),
        (&["history", "on"], None),
        (&["clipboard", "on"], Some("Did you mean `beam clip`?")),
    ] {
        let error = fails(home, arguments);
        let gone = format!("no command or peer called \"{}\"", arguments[0]);
        assert!(error.contains(&gone), "{arguments:?}: {error}");
        match suggestion {
            Some(suggestion) => assert!(error.contains(suggestion), "{arguments:?}: {error}"),
            None => assert!(!error.contains("Did you mean"), "{arguments:?}: {error}"),
        }
    }
    // None of them turned anything on.
    let status = succeeds(home, &["status"]);
    assert!(status.contains("not synced"), "{status}");
    assert!(status.contains("History:    off\n"), "{status}");
}

#[test]
fn folders_can_be_shared_while_beam_is_stopped() {
    let temp = tempfile::tempdir().unwrap();
    let real = std::fs::canonicalize(temp.path()).unwrap();
    let home = &real.join("home");
    let folder = real.join("My Pictures: new");
    std::fs::create_dir(&folder).unwrap();
    let mount = format!("images:{}", folder.display());
    let read_only = format!("{mount}:ro");
    assert!(succeeds(home, &["mount"]).contains("beam mount <name>:<folder>"));
    let answer = succeeds(home, &["mount", &read_only]);
    assert!(answer.contains("My Pictures: new (read-only)"), "{answer}");
    assert!(answer.contains("beam serve on <peer>"), "{answer}");
    assert!(answer.contains("beam start"), "{answer}");
    let answer = succeeds(home, &["mount", &mount]);
    assert!(answer.contains("Before, it was") && answer.contains("(read-only)"));
    let list = succeeds(home, &["config", "get", "mounts"]);
    assert_eq!(list, format!("{mount}\n"));

    // The same files are reachable in two ways.
    std::fs::create_dir(folder.join("inside")).unwrap();
    let inside = format!("inside:{}/inside:ro", folder.display());
    let answer = succeeds(home, &["mount", &inside]);
    assert!(answer.contains("have files in common"), "{answer}");
    let around = format!("all:{}", real.display());
    let output = command(home, &["mount", &around])
        .env("HOME", &folder)
        .output();
    let answer = String::from_utf8(output.unwrap().stdout).unwrap();
    assert!(
        answer.contains("whole home folder") && answer.contains(".zshrc"),
        "{answer}"
    );

    let status = succeeds(home, &["status"]);
    assert!(status.contains("Mounts:     images: "), "{status}");
    assert!(status.contains("Serving:    off. Choose"), "{status}");
    let status: serde_json::Value =
        serde_json::from_str(&succeeds(home, &["status", "--json"])).unwrap();
    assert_eq!(status["mounts"][1]["name"], "inside");
    assert_eq!(status["mounts"][1]["read_only"], true);
    let nobody = serde_json::json!({ "on": false, "peers": [] });
    assert_eq!(status["serving"], nobody);

    let before = std::fs::read_to_string(home.join("config.toml")).unwrap();
    for (arguments, expected) in [
        (&["mount", "images"][..], "Write it like"),
        (&["mount", "x:/no/such/folder"], "has to exist"),
        (&["mount", &mount, &read_only], "twice"),
        (
            &["mount", &format!("x:{}", home.display())],
            "belongs to beam",
        ),
        (&["unmount", "images", "x"], "no mount called x"),
        (&["unmount"], "NAME"),
        (&["config", "set", "mounts", &mount], "beam mount"),
        (&["serve", "on"], "beam pair"),
        (&["serve", "on", "nobody"], "beam peers"),
        (&["serve", "off", "nobody"], "beam peers"),
        (&["fetch", "photo.jpg"], "laptop:images/photo.jpg"),
        (&["fetch", "nobody:images"], "beam peers"),
        (&["browse", "nobody"], "beam peers"),
        (&["nobody"], "no command or peer called \"nobody\""),
        (&["nobody:images/2026"], "beam peers"),
        (&["fetc", "a:images"], "Did you mean `beam fetch`?"),
    ] {
        let error = fails(home, arguments);
        assert!(error.contains(expected), "{arguments:?}: {error}");
    }
    assert_eq!(
        std::fs::read_to_string(home.join("config.toml")).unwrap(),
        before
    );

    succeeds(home, &["unmount", "all", "images"]);
    assert!(succeeds(home, &["mount"]).starts_with("inside: "));
    succeeds(home, &["config", "set", "encryption", "off"]);
    assert!(fails(home, &["serve", "on", "nobody"]).contains("beam config set encryption on"));
    for command in ["status", "serve", "mount"] {
        let answer = succeeds(home, &[command]);
        assert!(answer.contains("File access needs encryption"), "{answer}");
    }
}

#[test]
fn completions_know_the_commands() {
    let temp = tempfile::tempdir().unwrap();
    let home = &temp.path().join("home");
    for shell in ["zsh", "bash", "fish"] {
        let script = succeeds(home, &["completions", shell]);
        assert!(script.contains("receive") && !script.contains("upload"));
    }
    // Asking for them must not set anything up, and neither must a typo.
    assert!(fails(home, &["fetc"]).contains("beam fetch"));
    assert!(!home.exists());
}

#[test]
fn setup_and_uninstall_need_an_answer() {
    let temp = tempfile::tempdir().unwrap();
    let home = &temp.path().join("home");
    assert!(fails(home, &["setup"]).contains("beam setup"));
    assert!(fails(home, &["uninstall"]).contains("--yes"));
    assert!(home.join("config.toml").exists());
}

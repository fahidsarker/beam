//! The commands that work without the background program, run as a user would.

use std::path::Path;
use std::process::{Command, Output};

fn ipclip(home: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ipclip"))
        .env("IPCLIP_HOME", home)
        .args(arguments)
        .output()
        .unwrap()
}

fn succeeds(home: &Path, arguments: &[&str]) -> String {
    let output = ipclip(home, arguments);
    assert!(output.status.success(), "{arguments:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn fails(home: &Path, arguments: &[&str]) -> String {
    let output = ipclip(home, arguments);
    assert!(!output.status.success(), "{arguments:?}: {output:?}");
    String::from_utf8(output.stderr).unwrap()
}

#[test]
fn reading_works_while_ipclip_is_stopped() {
    let temp = tempfile::tempdir().unwrap();
    let home = &temp.path().join("home");
    assert!(succeeds(home, &["status"]).contains("ipclip isn't running. Start it with"));
    assert!(succeeds(home, &["peers"]).contains("no peers yet"));
    assert!(succeeds(home, &["config"]).contains("port = 7568"));
    assert_eq!(succeeds(home, &["config", "get", "cache_size"]), "250MB\n");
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
    assert!(fails(home, &["config", "set", "max_item_size", "1GB"]).contains("cache_size"));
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
    assert!(fails(home, &["pair"]).contains("ipclip start"));
    assert!(fails(home, &["logs"]).contains("ipclip start"));
    assert!(fails(home, &["peers", "remove", "nobody"]).contains("ipclip peers"));
    let error = fails(home, &["pair", "127.0.0.1:1", "1234-5678"]);
    assert!(error.contains("can't reach 127.0.0.1:1"), "{error}");
    assert!(error.contains("Connection refused"), "{error}");
}

#[test]
fn syncing_can_be_paused_and_cleaned_up_while_ipclip_is_stopped() {
    let temp = tempfile::tempdir().unwrap();
    let home = &temp.path().join("home");
    assert!(succeeds(home, &["syncs"]).contains("Nothing to show yet"));
    assert!(succeeds(home, &["syncs", "--status", "waiting"]).contains("Nothing to show yet"));
    assert!(fails(home, &["syncs", "--peer", "nobody"]).contains("ipclip peers"));
    assert!(succeeds(home, &["syncs", "clear"]).contains("Deleted 0 entries"));
    assert!(fails(home, &["sync", "nobody"]).contains("ipclip peers"));
    assert!(fails(home, &["sync", "--all"]).contains("ipclip start"));
    assert!(fails(home, &["sync"]).contains("<PEER>"));

    assert!(succeeds(home, &["pause"]).contains("ipclip resume"));
    assert!(succeeds(home, &["status"]).contains("paused"));
    assert!(fails(home, &["sync", "--all"]).contains("ipclip resume"));
    assert!(succeeds(home, &["resume"]).contains("Syncing again"));
    assert!(!succeeds(home, &["status"]).contains("paused"));
    assert!(fails(home, &["resume"]).contains("isn't paused"));

    std::fs::write(home.join("cache/stray"), "left over").unwrap();
    assert!(succeeds(home, &["cleanup"]).contains("1 stray file,"));
    assert!(!home.join("cache/stray").exists());
}

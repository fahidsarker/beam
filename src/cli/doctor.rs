//! `doctor`: finds what keeps beam from working, and says how to fix it.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Result, bail};
use serde::Serialize;

use super::background::{SET_CLOCK, check_port, clock_warning};
use super::config::is_same;
use super::{print_json, share};
use crate::client::Client;
use crate::config::{Config, Home, Mount};
use crate::control::{self, Ask, Checked, ClipboardChecked, Connection, Contacted, Status};
use crate::db::Peer;
use crate::health::{Access, Firewall, firewall};
use crate::net::is_url;
use crate::node::Node;
use crate::words;

#[derive(Debug, Serialize)]
struct Finding {
    check: String,
    ok: bool,
    detail: String,
    /// What to do about it.
    fix: Option<String>,
}

impl Finding {
    fn good(check: &str, detail: impl Into<String>) -> Self {
        Self {
            check: check.into(),
            ok: true,
            detail: detail.into(),
            fix: None,
        }
    }

    fn bad(check: &str, detail: impl Into<String>, fix: impl Into<String>) -> Self {
        Self {
            check: check.into(),
            ok: false,
            detail: detail.into(),
            fix: Some(fix.into()),
        }
    }
}

pub async fn run(home: &Home, json: bool) -> Result<()> {
    if !json {
        println!("{}\n", words::CHECKING);
    }
    let findings = examine(home).await?;
    if json {
        print_json(&findings)?;
    } else {
        for finding in &findings {
            let mark = if finding.ok { "ok     " } else { "PROBLEM" };
            println!("{mark}  {}: {}", finding.check, finding.detail);
            if let Some(fix) = &finding.fix {
                println!("         {fix}");
            }
        }
    }
    match findings.iter().filter(|finding| !finding.ok).count() {
        0 => Ok(()),
        1 => bail!("1 problem found"),
        count => bail!("{count} problems found"),
    }
}

async fn examine(home: &Home) -> Result<Vec<Finding>> {
    let config = match Config::load(home) {
        Ok(config) => config,
        Err(error) => {
            let fix = "Correct the file, then run `beam doctor` again.";
            return Ok(vec![Finding::bad("Settings", format!("{error:#}"), fix)]);
        }
    };
    let running = control::status(home).await?;
    let file = home.config().display().to_string();
    let other = running.iter().map(|running| &running.config);
    let mut other = other.filter(|used| !is_same(used, home.config()));
    let mut findings = vec![match other.next() {
        None => Finding::good("Settings", file),
        Some(used) => Finding::bad(
            "Settings",
            format!(
                "this command uses {file}, but the running beam uses {}",
                used.display()
            ),
            format!("Add this to your commands: --config {}", used.display()),
        ),
    }];
    findings.push(match &running {
        Some(Status { pid, version, .. }) if version == env!("CARGO_PKG_VERSION") => {
            Finding::good("Background program", format!("running (process {pid})"))
        }
        Some(Status { version, .. }) => Finding::bad(
            "Background program",
            format!("version {version} is still running"),
            "Run: beam restart",
        ),
        None => Finding::bad("Background program", "not running", "Run: beam start"),
    });
    findings.push(if let Some(running) = &running {
        // It is in use by beam itself.
        Finding::good("Port", running.port.to_string())
    } else {
        match check_port(&config, "start") {
            Ok(()) => Finding::good("Port", format!("{} is free", config.port)),
            Err(error) => Finding::bad(
                "Port",
                format!("{} can't be used", config.port),
                format!("{error:#}"),
            ),
        }
    });
    let port = running.as_ref().map_or(config.port, |running| running.port);
    findings.push(match firewall(&std::env::current_exe()?, port) {
        Firewall::Open => Finding::good("Firewall", "doesn't block beam"),
        Firewall::On(note) => Finding::good("Firewall", note),
        Firewall::Blocks { problem, fix } => Finding::bad("Firewall", problem, fix),
    });
    if running.is_some() {
        let checked: Checked = ask(home, &Ask::Check).await?;
        if let Some(clipboard) = checked.clipboard {
            findings.extend(permissions(clipboard));
        }
        findings.extend(checked.approved.into_iter().map(approved_folder));
        findings.extend(shared_folders(&checked.mounts));
        let contacted: Vec<Contacted> = ask(home, &Ask::Sync { peer: None }).await?;
        findings.extend(contacted.into_iter().map(connection));
    }
    let node = Arc::new(Node::open(home)?);
    let peers = node.db.peers()?;
    findings.extend(urls(&node, &peers).await?);
    if peers.is_empty() {
        let fix = "Run: beam pair";
        findings.push(Finding::bad("Peers", "no device is paired yet", fix));
    }
    findings.extend(shared_with_nobody(home, &config.mounts, &peers));
    for peer in &peers {
        if let Some(warning) = clock_warning(peer) {
            findings.push(Finding::bad("Clock", warning, format!("{SET_CLOCK}.")));
        }
    }
    Ok(findings)
}

async fn ask<T: serde::de::DeserializeOwned>(home: &Home, question: &Ask) -> Result<T> {
    let Some(mut connection) = Connection::open(home).await? else {
        bail!("beam just stopped. See why with: beam logs");
    };
    connection.send(question).await?;
    connection.receive().await
}

/// Whether beam answers at the URLs of this device and its peers.
async fn urls(node: &Arc<Node>, peers: &[Peer]) -> Result<Vec<Finding>> {
    let client = Client::new(node.clone())?;
    let own = node
        .addresses()?
        .into_iter()
        .map(|url| (url, "this device"));
    let theirs = peers.iter().flat_map(|peer| {
        let addresses = peer.addresses.iter().cloned();
        addresses.map(|url| (url, peer.name.as_str()))
    });
    let urls = own.chain(theirs).filter(|(address, _)| is_url(address));
    let checks = urls.map(|(url, device)| {
        let client = &client;
        async move {
            let check = format!("URL of {device}");
            match client.probe(&url).await {
                Ok(()) => Finding::good(&check, format!("{url} works")),
                Err(error) => Finding::bad(
                    &check,
                    format!("{url}: {error:#}"),
                    "Check that the tunnel or proxy is running and leads to beam's port on that \
                     device.",
                ),
            }
        }
    });
    Ok(futures_util::future::join_all(checks).await)
}

fn approved_folder((folder, access): (PathBuf, Access)) -> Finding {
    let check = format!("Inbox {}", folder.display());
    match access {
        Access::Allowed => Finding::good(&check, "works"),
        Access::Missing => Finding::bad(
            &check,
            "the folder is gone, so nothing is accepted",
            "Connect the disk it is on, or choose another folder with: beam inbox on <folder> \
             --from <peer>",
        ),
        Access::Denied => Finding::bad(
            &check,
            "beam may not save files there",
            format!("{}, or choose another folder.", words::ALLOW_FOLDER),
        ),
        Access::Waiting => Finding::bad(&check, words::FOLDER_WAITING, words::ANSWER_FOLDER),
    }
}

/// Each folder is there once, also if several peers have it.
fn shared_folders(checked: &[(Mount, Access)]) -> Vec<Finding> {
    let folders = share::by_folder(checked.iter().map(|(mount, _)| mount));
    let findings = folders.into_iter().filter_map(|(mount, peers)| {
        let (_, access) = checked.iter().find(|(checked, _)| checked == mount)?;
        Some(shared_folder(mount, &peers, *access))
    });
    findings.collect()
}

fn shared_folder(mount: &Mount, peers: &[String], access: Access) -> Finding {
    let check = format!("Shared folder {}", share::describe(mount, peers));
    match access {
        Access::Allowed => Finding::good(&check, "works"),
        Access::Missing => Finding::bad(
            &check,
            "the folder is gone, so peers can't use it",
            format!(
                "Connect the disk it is on, or run: beam share remove {} --from {}",
                mount.name,
                peers.join(" ")
            ),
        ),
        Access::Denied => Finding::bad(
            &check,
            "beam may not use it",
            format!("{}.", share::how_to_allow(mount, peers)),
        ),
        Access::Waiting => Finding::bad(&check, words::FOLDER_WAITING, words::ANSWER_FOLDER),
    }
}

/// Folders for names that no peer has, like after a typo in the settings file.
fn shared_with_nobody(home: &Home, mounts: &[Mount], peers: &[Peer]) -> Vec<Finding> {
    let mut unknown: Vec<(&str, Vec<&str>)> = Vec::new();
    for mount in mounts {
        if peers.iter().any(|peer| peer.name == mount.peer) {
            continue;
        }
        match unknown.iter_mut().find(|(peer, _)| *peer == mount.peer) {
            Some((_, names)) => names.push(&mount.name),
            None => unknown.push((&mount.peer, vec![&mount.name])),
        }
    }
    let findings = unknown.into_iter().map(|(peer, names)| {
        Finding::bad(
            &format!("Shared with {peer}"),
            format!(
                "you have no peer with this name, so nobody can use {}",
                names.join(", ")
            ),
            format!(
                "Correct the name in {} and run `beam restart`, or run: beam share remove {} \
                 --from {peer}",
                home.config().display(),
                names.join(" ")
            ),
        )
    });
    findings.collect()
}

fn permissions(checked: ClipboardChecked) -> Vec<Finding> {
    let mut findings = vec![match checked.problem {
        None => Finding::good("Clipboard", "can be read"),
        Some(problem) => Finding::bad("Clipboard", problem, words::ALLOW_CLIPBOARD),
    }];
    for (folder, access) in checked.folders {
        let check = format!("Files in {}", folder.display());
        findings.push(match access {
            Access::Allowed => Finding::good(&check, "can be read"),
            // `beam` can't know why, but there is nothing to copy there either way.
            Access::Denied | Access::Missing => Finding::bad(
                &check,
                "can't be read, so files copied there are not synced",
                format!(
                    "{}. You can still send files by hand with `beam send`.",
                    words::ALLOW_FOLDER
                ),
            ),
            Access::Waiting => Finding::bad(&check, words::FOLDER_WAITING, words::ANSWER_FOLDER),
        });
    }
    findings
}

fn connection(contacted: Contacted) -> Finding {
    let check = format!("Connection to {}", contacted.name);
    let Some(problem) = contacted.problem else {
        return Finding::good(&check, "works");
    };
    // Also what macOS answers when a program may not use the local network.
    let fix = if problem.contains("No route to host") {
        words::NO_ROUTE
    } else if problem.contains("isn't paired") {
        "Pair the two devices again with: beam pair"
    } else {
        "Check that the other device is awake, on the same network or Tailscale, and that \
         `beam status` there says it is running."
    };
    Finding::bad(&check, problem, fix)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::TestDevice;

    fn find<'a>(findings: &'a [Finding], check: &str) -> &'a Finding {
        let mut matching = findings
            .iter()
            .filter(|finding| finding.check.contains(check));
        matching
            .next()
            .unwrap_or_else(|| panic!("{check} was not checked"))
    }

    #[tokio::test]
    async fn problems_come_with_a_fix() {
        let a = TestDevice::start("a", &[]).await;
        let mut b = TestDevice::start("b", &[("retry_delays_seconds", "600")]).await;
        let findings = examine(&a.home).await.unwrap();
        assert!(find(&findings, "Background").ok);
        assert!(find(&findings, "Clipboard").ok);
        // The fake computer has one folder that can be read and one that can't.
        assert!(find(&findings, "Files in /usr").ok);
        assert!(!find(&findings, "Files in /no/such/folder").ok);
        assert!(!find(&findings, "Peers").ok);

        a.pair_with(&b).await;
        assert!(find(&examine(&a.home).await.unwrap(), "Connection to b").ok);
        b.stop().await;
        a.node().db.seen(a.peer("b").id, 600_000, 0).unwrap();
        let findings = examine(&a.home).await.unwrap();
        for check in ["Connection to b", "Clock"] {
            let finding = find(&findings, check);
            assert!(!finding.ok && finding.fix.is_some(), "{finding:?}");
        }
        let findings = examine(&b.home).await.unwrap();
        assert_eq!(find(&findings, "Background").detail, "not running");
    }

    #[test]
    fn a_network_that_does_not_let_beam_through_is_recognized() {
        let finding = connection(Contacted {
            name: "b".into(),
            problem: Some("can't reach it (10.0.0.2:7568: No route to host (os error 65))".into()),
        });
        assert_eq!(finding.fix.unwrap(), words::NO_ROUTE);
    }
}

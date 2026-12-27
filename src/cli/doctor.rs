//! `doctor`: finds what keeps ipclip from working, and says how to fix it.

use anyhow::{Result, bail};
use serde::Serialize;

use super::background::{check_port, clock_warning};
use super::print_json;
use crate::config::{Config, Home};
use crate::control::{self, Ask, Checked, Connection, Contacted, Status};
use crate::db::Db;
use crate::health::Access;
use crate::health::macos::firewall_problem;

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
        println!("Checking. macOS may ask you to allow something.\n");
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
            let fix = "Correct the file, then run `ipclip doctor` again.";
            return Ok(vec![Finding::bad("Settings", format!("{error:#}"), fix)]);
        }
    };
    let mut findings = vec![Finding::good("Settings", home.config().to_string_lossy())];
    let running = control::status(home).await?;
    findings.push(match &running {
        Some(Status { pid, version, .. }) if version == env!("CARGO_PKG_VERSION") => {
            Finding::good("Background program", format!("running (process {pid})"))
        }
        Some(Status { version, .. }) => Finding::bad(
            "Background program",
            format!("version {version} is still running"),
            "Run: ipclip restart",
        ),
        None => Finding::bad("Background program", "not running", "Run: ipclip start"),
    });
    findings.push(if running.is_some() {
        // It is in use by ipclip itself.
        Finding::good("Port", config.port.to_string())
    } else {
        match check_port(&config) {
            Ok(()) => Finding::good("Port", format!("{} is free", config.port)),
            Err(error) => Finding::bad(
                "Port",
                format!("{} can't be used", config.port),
                format!("{error:#}"),
            ),
        }
    });
    findings.push(match firewall_problem(&std::env::current_exe()?) {
        None => Finding::good("Firewall", "doesn't block ipclip"),
        Some(problem) => Finding::bad(
            "Firewall",
            problem,
            "Open System Settings > Network > Firewall > Options, turn off \"Block all incoming \
             connections\", and allow incoming connections for ipclip.",
        ),
    });
    if running.is_some() {
        let checked: Checked = ask(home, &Ask::Check).await?;
        findings.extend(permissions(checked));
        let contacted: Vec<Contacted> = ask(home, &Ask::Sync { peer: None }).await?;
        findings.extend(contacted.into_iter().map(connection));
    }
    let peers = Db::open(home)?.peers()?;
    if peers.is_empty() {
        let fix = "Run: ipclip pair";
        findings.push(Finding::bad("Peers", "no device is paired yet", fix));
    }
    for peer in &peers {
        if let Some(warning) = clock_warning(peer) {
            let fix = "Turn on \"Set time and date automatically\" in System Settings on both.";
            findings.push(Finding::bad("Clock", warning, fix));
        }
    }
    Ok(findings)
}

async fn ask<T: serde::de::DeserializeOwned>(home: &Home, question: &Ask) -> Result<T> {
    let Some(mut connection) = Connection::open(home).await? else {
        bail!("ipclip just stopped. See why with: ipclip logs");
    };
    connection.send(question).await?;
    connection.receive().await
}

fn permissions(checked: Checked) -> Vec<Finding> {
    let mut findings = vec![match checked.clipboard_problem {
        None => Finding::good("Clipboard", "can be read"),
        Some(problem) => Finding::bad(
            "Clipboard",
            problem,
            "Open System Settings > Privacy & Security > Paste from Other Apps, and allow ipclip.",
        ),
    }];
    for (folder, access) in checked.folders {
        let check = format!("Files in {}", folder.display());
        findings.push(match access {
            Access::Allowed => Finding::good(&check, "can be read"),
            Access::Denied => Finding::bad(
                &check,
                "can't be read, so files copied there are not synced",
                "Open System Settings > Privacy & Security > Files & Folders, and allow the folder \
                 for ipclip. You can still send files by hand with `ipclip send`.",
            ),
            Access::Waiting => Finding::bad(
                &check,
                "macOS is asking whether ipclip may read them",
                "Click Allow in the window that macOS shows, then run `ipclip doctor` again.",
            ),
        });
    }
    findings
}

fn connection(contacted: Contacted) -> Finding {
    let check = format!("Connection to {}", contacted.name);
    let Some(problem) = contacted.problem else {
        return Finding::good(&check, "works");
    };
    // What macOS answers when a program may not use the local network.
    let fix = if problem.contains("No route to host") {
        "Open System Settings > Privacy & Security > Local Network, and allow ipclip. Also check \
         that the other device is awake and on the same network."
    } else if problem.contains("isn't paired") {
        "Pair the two devices again with: ipclip pair"
    } else {
        "Check that the other device is awake, on the same network or Tailscale, and that \
         `ipclip status` there says it is running."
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
        a.node().db.seen(a.peer("b").id, true, 600_000, 0).unwrap();
        let findings = examine(&a.home).await.unwrap();
        for check in ["Connection to b", "Clock"] {
            let finding = find(&findings, check);
            assert!(!finding.ok && finding.fix.is_some(), "{finding:?}");
        }
        let findings = examine(&b.home).await.unwrap();
        assert_eq!(find(&findings, "Background").detail, "not running");
    }

    #[test]
    fn a_missing_local_network_permission_is_recognized() {
        let finding = connection(Contacted {
            name: "b".into(),
            problem: Some("can't reach it (10.0.0.2:7568: No route to host (os error 65))".into()),
        });
        assert!(finding.fix.unwrap().contains("Local Network"));
    }
}

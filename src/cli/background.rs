//! `start`, `stop`, `restart`, `status` and `logs`.

use std::fs;
use std::io::ErrorKind;
use std::net::TcpListener;
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::json;
use tokio::time::sleep;

use super::peers::as_json;
use super::{ago, print_json};
use crate::config::{Config, Home};
use crate::control;
use crate::db::{Db, Peer};
use crate::service::Service;
use crate::util;

/// Clocks further apart than this can put items from two devices in the wrong order.
const CLOCK_WARNING_MS: i64 = 30_000;

pub async fn start(home: &Home, service: &impl Service) -> Result<()> {
    let config = Config::load(home)?;
    if let Some(running) = control::status(home).await? {
        println!("ipclip is already running (process {}).", running.pid);
        return Ok(());
    }
    check_port(&config)?;
    // Otherwise macOS creates the log, readable by everyone.
    util::private_file(&home.log())?;
    service.start()?;
    for _ in 0..100 {
        // An error means it is still starting, or stopped while answering.
        if let Ok(Some(_)) = control::status(home).await {
            println!("ipclip is running, and will start when you log in.");
            if Db::open(home)?.peers()?.is_empty() {
                println!("Next, pair another device with: ipclip pair");
            }
            return Ok(());
        }
        sleep(Duration::from_millis(100)).await;
    }
    let log = fs::read_to_string(home.log()).unwrap_or_default();
    let last = log.lines().last().unwrap_or("it left no message");
    // Without this, macOS would keep trying.
    service.stop()?;
    bail!("ipclip did not start: {last}\nSee more with: ipclip logs");
}

pub async fn stop(home: &Home, service: &impl Service) -> Result<()> {
    if halt(home, service).await? {
        println!("ipclip is stopped, and won't start when you log in.");
    } else {
        println!("ipclip isn't running.");
    }
    Ok(())
}

/// Stops the background program. Returns whether it was set up.
pub async fn halt(home: &Home, service: &impl Service) -> Result<bool> {
    let was_set_up = service.stop()?;
    if let Some(running) = control::status(home).await? {
        bail!(
            "ipclip is still running (process {}), because it was started by hand. Stop it where \
             it was started",
            running.pid
        );
    }
    Ok(was_set_up)
}

pub async fn restart(home: &Home, service: &impl Service) -> Result<()> {
    // Find mistakes in the settings while the old copy is still running.
    Config::load(home)?;
    halt(home, service).await?;
    start(home, service).await
}

/// Explains a port conflict here, where the user sees it, instead of in the log.
pub fn check_port(config: &Config) -> Result<()> {
    let port = config.port;
    match TcpListener::bind((config.listen, port)) {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == ErrorKind::AddrInUse => {
            let owner = port_owner(port).unwrap_or_else(|| "another program".into());
            let next = if port == u16::MAX { port - 1 } else { port + 1 };
            bail!(
                "port {port} is already used by {owner}. Choose another port on both devices with \
                 `ipclip config set port {next}`, then run `ipclip start`"
            )
        }
        Err(error) => Err(error).with_context(|| {
            format!(
                "can't listen on {} port {port}. Check `ipclip config`",
                config.listen
            )
        }),
    }
}

/// The name and process ID of the program listening on a port, if macOS tells us.
fn port_owner(port: u16) -> Option<String> {
    let output = Command::new("/usr/sbin/lsof")
        .args(["-nP", "-sTCP:LISTEN", "-Fpc"])
        .arg(format!("-iTCP:{port}"))
        .output()
        .ok()?;
    let output = String::from_utf8(output.stdout).ok()?;
    let field = |name| output.lines().find_map(|line| line.strip_prefix(name));
    Some(format!("{} (process {})", field('c')?, field('p')?))
}

pub async fn status(home: &Home, json: bool) -> Result<()> {
    let config = Config::load(home)?;
    let running = control::status(home).await?;
    let db = Db::open(home)?;
    if json {
        let peers = db.peers()?;
        let peers: Result<Vec<_>> = peers.iter().map(|peer| as_json(&db, peer)).collect();
        return print_json(&json!({
            "name": config.name,
            "running": running,
            "encryption": config.encryption,
            "paused": db.paused()?,
            "peers": peers?,
        }));
    }
    match running {
        Some(running) => {
            println!(
                "ipclip {} is running (process {})",
                running.version, running.pid
            );
            println!("Addresses:  {}", running.addresses.join(", "));
        }
        None => println!("ipclip isn't running. Start it with: ipclip start"),
    }
    println!("Name:       {}", config.name);
    println!(
        "Encryption: {}",
        if config.encryption { "on" } else { "off" }
    );
    if db.paused()? {
        println!("Syncing:    paused. Continue with: ipclip resume");
    }
    let peers = db.peers()?;
    if peers.is_empty() {
        println!("Peers:      none yet. Add one with: ipclip pair");
    }
    for (n, peer) in peers.iter().enumerate() {
        let label = if n == 0 { "Peers:" } else { "" };
        let unsent = match db.unsent(peer.id)? {
            0 => String::new(),
            count => format!(", {count} to send"),
        };
        println!(
            "{label:<11} {} (seen {}{unsent})",
            peer.name,
            ago(peer.last_seen)
        );
    }
    for warning in peers.iter().filter_map(clock_warning) {
        println!("\nWarning: {warning}");
    }
    Ok(())
}

pub fn clock_warning(peer: &Peer) -> Option<String> {
    let offset = peer.clock_offset_ms;
    if offset.saturating_abs() <= CLOCK_WARNING_MS {
        return None;
    }
    let seconds = offset.saturating_abs() / 1000;
    let difference = match seconds {
        ..120 => format!("{seconds} seconds"),
        _ => format!("{} minutes", seconds / 60),
    };
    let direction = if offset > 0 { "ahead of" } else { "behind" };
    Some(format!(
        "the clock of {} is {difference} {direction} this one. Items may arrive in the wrong \
         order, or not at all above 10 minutes. Turn on \"Set time and date automatically\" in \
         System Settings on both",
        peer.name
    ))
}

pub fn logs(home: &Home, follow: bool, lines: u32) -> Result<()> {
    if !home.log().exists() {
        bail!("there's no log yet. Start ipclip with: ipclip start");
    }
    let mut tail = Command::new("/usr/bin/tail");
    tail.args(["-n", &lines.to_string()]);
    if follow {
        tail.arg("-F");
    }
    tail.arg(home.log())
        .status()
        .context("can't show the log")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    #[derive(Default)]
    struct FakeService {
        starts: Cell<u32>,
        stops: Cell<u32>,
        /// Lets `start` succeed, with a program that hangs up on every command.
        broken_program: Option<Home>,
    }

    impl Service for FakeService {
        fn start(&self) -> Result<()> {
            self.starts.set(self.starts.get() + 1);
            let Some(home) = &self.broken_program else {
                bail!("not in tests");
            };
            let listener = std::os::unix::net::UnixListener::bind(home.socket())?;
            std::thread::spawn(move || listener.incoming().for_each(drop));
            Ok(())
        }

        fn stop(&self) -> Result<bool> {
            self.stops.set(self.stops.get() + 1);
            Ok(false)
        }
    }

    #[tokio::test]
    async fn a_port_conflict_is_explained_before_anything_starts() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home::open(Some(temp.path().join("home"))).unwrap();
        let other = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = other.local_addr().unwrap().port();
        Config::set(&home, "listen", "127.0.0.1").unwrap();
        Config::set(&home, "port", &port.to_string()).unwrap();
        let service = FakeService::default();
        let error = start(&home, &service).await.unwrap_err().to_string();
        let pid = std::process::id();
        assert!(
            error.contains(&format!("port {port} is already used by")),
            "{error}"
        );
        assert!(error.contains(&format!("(process {pid})")), "{error}");
        assert!(error.contains("on both devices"), "{error}");
        assert_eq!(service.starts.get(), 0);

        drop(other);
        assert!(start(&home, &service).await.is_err());
        assert_eq!(service.starts.get(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_program_that_fails_to_start_is_not_left_behind() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home::open(Some(temp.path().join("home"))).unwrap();
        Config::set(&home, "listen", "127.0.0.1").unwrap();
        let free = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = free.local_addr().unwrap().port().to_string();
        drop(free);
        Config::set(&home, "port", &port).unwrap();
        let service = FakeService {
            broken_program: Some(home.clone()),
            ..FakeService::default()
        };
        let error = start(&home, &service).await.unwrap_err().to_string();
        assert!(error.contains("did not start"), "{error}");
        assert_eq!(service.stops.get(), 1);
    }

    #[test]
    fn large_clock_differences_are_reported() {
        let warning = |clock_offset_ms| {
            clock_warning(&Peer {
                id: 1,
                key: [0; 32],
                name: "mac".into(),
                encryption: true,
                max_item_size: 1,
                auto_addresses: true,
                clock_offset_ms,
                last_seen: None,
                addresses: Vec::new(),
            })
        };
        assert_eq!(warning(5_000), None);
        assert!(warning(45_000).unwrap().contains("45 seconds ahead of"));
        assert!(warning(-300_000).unwrap().contains("5 minutes behind"));
    }
}

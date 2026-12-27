//! `start`, `stop`, `restart`, `status` and `logs`.

use std::fs;
use std::io::ErrorKind;
use std::net::TcpListener;
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::json;
use tokio::time::sleep;

use super::config::{is_same, other_file};
use super::peers::as_json;
use super::receive::describe_approval;
use super::{ago, count, print_json, readable_size};
use crate::config::{Config, Home, Size};
use crate::control;
use crate::db::Peer;
use crate::node::Node;
use crate::service::Service;
use crate::util;

/// Clocks further apart than this can put items from two devices in the wrong order.
const CLOCK_WARNING_MS: i64 = 30_000;

/// `port` is saved in the settings, if it can be used.
pub async fn start(home: &Home, service: &impl Service, port: Option<u16>) -> Result<()> {
    let config = Config::load(home)?;
    if let Some(running) = control::status(home).await? {
        let (pid, used) = (running.pid, running.config.display());
        if !is_same(&running.config, home.config()) {
            let file = home.config().display();
            bail!(
                "beam is already running (process {pid}), with the settings in {used}. Add this to \
                 your commands: --config {used}\nTo use {file} instead, run: \
                 beam --config {file} restart"
            );
        }
        if let Some(port) = port.filter(|port| *port != running.port) {
            bail!(
                "beam is already running (process {pid}) on port {}. To change that, run: \
                 beam restart --port {port}",
                running.port
            );
        }
        println!("beam is already running (process {pid}).");
        return Ok(());
    }
    let config = Config {
        port: port.unwrap_or(config.port),
        ..config
    };
    check_port(&config, "start")?;
    if port.is_some() {
        Config::set(home, "port", &config.port.to_string())?;
    }
    // Otherwise macOS creates the log, readable by everyone.
    util::private_file(&home.log())?;
    service.start()?;
    for _ in 0..100 {
        // An error means it is still starting, or stopped while answering.
        if let Ok(Some(_)) = control::status(home).await {
            println!("beam is running, and will start when you log in.");
            if Node::open(home)?.db.peers()?.is_empty() {
                println!("Next, pair another device with: beam pair");
            }
            return Ok(());
        }
        sleep(Duration::from_millis(100)).await;
    }
    let log = fs::read_to_string(home.log()).unwrap_or_default();
    let last = log.lines().last().unwrap_or("it left no message");
    // Without this, macOS would keep trying.
    service.stop()?;
    bail!("beam did not start: {last}\nSee more with: beam logs");
}

pub async fn stop(home: &Home, service: &impl Service) -> Result<()> {
    if halt(home, service).await? {
        println!("beam is stopped, and won't start when you log in.");
    } else {
        println!("beam isn't running.");
    }
    Ok(())
}

/// Stops the background program. Returns whether it was set up.
pub async fn halt(home: &Home, service: &impl Service) -> Result<bool> {
    let was_set_up = service.stop()?;
    if let Some(running) = control::status(home).await? {
        bail!(
            "beam is still running (process {}), because it was started by hand. Stop it where \
             it was started",
            running.pid
        );
    }
    Ok(was_set_up)
}

/// `port` is saved in the settings, if it can be used. `chosen` is set if the user named the settings
/// file.
pub async fn restart(
    home: &Home,
    service: &impl Service,
    port: Option<u16>,
    chosen: bool,
) -> Result<()> {
    if !chosen && let Some(used) = other_file(home).await? {
        let (used, file) = (used.display(), home.config().display());
        bail!(
            "the running beam uses the settings in {used}. To restart it with them, run: \
             beam --config {used} restart\nTo use {file} instead, run: beam --config {file} restart"
        );
    }
    // Find mistakes in the settings, and a port that is taken, while the old copy is still running.
    let before = Config::load(home)?;
    let config = Config {
        port: port.unwrap_or(before.port),
        ..before.clone()
    };
    check_new_port(home, &config).await?;
    let save = |port: u16| Config::set(home, "port", &port.to_string());
    if config.port != before.port {
        save(config.port)?;
    }
    if let Err(error) = halt(home, service).await {
        // It keeps running on the old port.
        if config.port != before.port {
            save(before.port)?;
        }
        return Err(error);
    }
    start(home, service, None).await
}

/// Checks the port, unless the running program is the one that uses it.
pub async fn check_new_port(home: &Home, config: &Config) -> Result<()> {
    match control::status(home).await? {
        Some(running) if running.port == config.port => Ok(()),
        Some(_) => check_port(config, "restart"),
        None => check_port(config, "start"),
    }
}

/// Explains a port conflict here, where the user sees it, instead of in the log. `command` is what
/// to run with another port.
pub fn check_port(config: &Config, command: &str) -> Result<()> {
    let port = config.port;
    match TcpListener::bind((config.listen, port)) {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == ErrorKind::AddrInUse => {
            let owner = port_owner(port).unwrap_or_else(|| "another program".into());
            let next = if port == u16::MAX { port - 1 } else { port + 1 };
            bail!(
                "port {port} is already used by {owner}. Choose another one with: \
                 beam {command} --port {next}"
            )
        }
        Err(error) => Err(error).with_context(|| {
            format!(
                "can't listen on {} port {port}. Choose a port with `beam {command} --port \
                 <number>`, or check `beam config`",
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
    let running = control::status(home).await?;
    let node = Node::open(home)?;
    let (config, db) = (&node.config, &node.db);
    let switches = db.switches()?;
    let (entries, used) = node.store.history_use()?;
    let approvals = db.approvals()?;
    if json {
        let peers = db.peers()?;
        let peers: Result<Vec<_>> = peers.iter().map(|peer| as_json(db, peer)).collect();
        return print_json(&json!({
            "name": config.name,
            "running": running,
            "encryption": config.encryption,
            "config": home.config(),
            "clipboard": { "on": switches.clipboard, "paused": switches.paused },
            "history": {
                "on": switches.history,
                "size": Size(switches.history_size),
                "entries": entries,
                "bytes": used,
            },
            "approvals": approvals,
            "peers": peers?,
        }));
    }
    match running {
        Some(running) => {
            println!(
                "beam {} is running (process {})",
                running.version, running.pid
            );
            println!("Addresses:  {}", running.addresses.join(", "));
        }
        None => println!("beam isn't running. Start it with: beam start"),
    }
    println!("Name:       {}", config.name);
    println!(
        "Encryption: {}",
        if config.encryption { "on" } else { "off" }
    );
    println!("Settings:   {}", home.config().display());
    println!("Clipboard:  {}", super::clipboard::state(&switches));
    let kept = count(entries as usize, "entry", "entries");
    let used = readable_size(used);
    println!(
        "History:    {}",
        match (switches.history, entries) {
            (true, _) => format!("on, {kept}, {used} of {}", Size(switches.history_size)),
            (false, 0) => "off".into(),
            (false, _) => format!("off, but {kept} ({used}) are still there. See: beam history"),
        }
    );
    for (n, approval) in approvals.iter().enumerate() {
        let label = if n == 0 { "Receiving:" } else { "" };
        println!("{label:<11} {}", describe_approval(approval));
    }
    let peers = db.peers()?;
    if peers.is_empty() {
        println!("Peers:      none yet. Add one with: beam pair");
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
        bail!("there's no log yet. Start beam with: beam start");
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

    use crate::tests::TestDevice;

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
        let error = start(&home, &service, None).await.unwrap_err().to_string();
        let pid = std::process::id();
        assert!(
            error.contains(&format!("port {port} is already used by")),
            "{error}"
        );
        assert!(error.contains(&format!("(process {pid})")), "{error}");
        let next = format!(
            "beam start --port {}",
            if port == u16::MAX { port - 1 } else { port + 1 }
        );
        assert!(error.contains(&next), "{error}");
        assert_eq!(service.starts.get(), 0);

        drop(other);
        assert!(start(&home, &service, None).await.is_err());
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
        let error = start(&home, &service, None).await.unwrap_err().to_string();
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
                clipboard: false,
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

    fn free_port() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    }

    #[tokio::test]
    async fn a_new_port_is_saved_only_if_it_is_free() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home::open(Some(temp.path().join("home"))).unwrap();
        Config::set(&home, "listen", "127.0.0.1").unwrap();
        let taken = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = taken.local_addr().unwrap().port();
        let service = FakeService::default();
        let before = fs::read_to_string(home.config()).unwrap();
        for restarting in [false, true] {
            let result = if restarting {
                restart(&home, &service, Some(port), false).await
            } else {
                start(&home, &service, Some(port)).await
            };
            let error = result.unwrap_err().to_string();
            assert!(error.contains("already used"), "{error}");
        }
        assert_eq!(fs::read_to_string(home.config()).unwrap(), before);
        assert_eq!((service.starts.get(), service.stops.get()), (0, 0));

        let free = free_port();
        // The fake service can't start anything, which is enough to see what it would use.
        assert!(start(&home, &service, Some(free)).await.is_err());
        assert_eq!(service.starts.get(), 1);
        assert_eq!(Config::load(&home).unwrap().port, free);
    }

    #[tokio::test]
    async fn the_port_of_a_running_beam_only_changes_with_a_restart() {
        let device = TestDevice::start("a", &[]).await;
        let (home, port) = (&device.home, device.node().port);
        Config::set(home, "port", &port.to_string()).unwrap();
        let service = FakeService::default();
        start(home, &service, Some(port)).await.unwrap();
        let other = free_port();
        let error = start(home, &service, Some(other)).await.unwrap_err();
        let expected = format!("beam restart --port {other}");
        assert!(error.to_string().contains(&expected), "{error}");

        // Its own port is not a conflict, but another program's is.
        let config = Config::load(home).unwrap();
        check_new_port(home, &config).await.unwrap();
        let taken = TcpListener::bind("127.0.0.1:0").unwrap();
        let conflict = taken.local_addr().unwrap().port();
        let error = restart(home, &service, Some(conflict), false).await;
        let error = error.unwrap_err().to_string();
        assert!(error.contains("beam restart --port"), "{error}");
        assert_eq!(service.stops.get(), 0);
        // A beam that can't be stopped keeps running on the port in its settings.
        let error = restart(home, &service, Some(other), false).await;
        assert!(error.unwrap_err().to_string().contains("still running"));
        assert_eq!(service.stops.get(), 1);
        assert_eq!(Config::load(home).unwrap().port, port);
        assert!(control::status(home).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn another_settings_file_than_the_running_one_is_explained() {
        let device = TestDevice::start("a", &[]).await;
        let used = device.home.config().display().to_string();
        let file = device.home.dir().join("other.toml");
        let home = device.home.clone().with_config(&file).unwrap();
        Config::set(&home, "listen", "127.0.0.1").unwrap();
        Config::set(&home, "port", &free_port().to_string()).unwrap();
        let service = FakeService::default();
        let switch = format!("beam --config {} restart", file.display());
        for error in [
            start(&home, &service, None).await.unwrap_err(),
            restart(&home, &service, None, false).await.unwrap_err(),
        ] {
            let error = error.to_string();
            assert!(error.contains(&used) && error.contains(&switch), "{error}");
        }
        assert_eq!(service.stops.get(), 0);
        // With the option, the user wants to switch. The fake service can't stop the old one.
        let error = restart(&home, &service, None, true).await.unwrap_err();
        assert!(error.to_string().contains("still running"), "{error}");
        assert_eq!(service.stops.get(), 1);
    }
}

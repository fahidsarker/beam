//! `setup`: asks for everything a new device needs.

use std::io::{self, Write, stdout};

use anyhow::{Result, bail};

use super::{background, clipboard, pair};
use crate::config::{Config, Home};
use crate::control;
use crate::net;
use crate::node::Node;
use crate::service::Service;

const AUTOMATIC: &str = "auto";
const NONE: &str = "none";

/// Asks the questions. `port` is saved first, if it can be used. `read` returns one line of input,
/// which is empty at the end.
pub async fn run(
    home: &Home,
    service: &impl Service,
    port: Option<u16>,
    read: impl FnMut() -> io::Result<String>,
) -> Result<()> {
    let mut questions = Questions { read };
    let before = Config::load(home)?;
    if let Some(port) = port {
        let config = Config {
            port,
            ..before.clone()
        };
        background::check_new_port(home, &config).await?;
        Config::set(home, "port", &port.to_string())?;
    }
    println!("Press Enter to keep the answer in brackets.\n");

    println!("What other devices will call this one: lowercase letters, digits and dashes.");
    questions.set(home, "name", "Name", &before.name)?;

    let found = net::own_addresses(
        &Config {
            addresses: Vec::new(),
            public_urls: Vec::new(),
            ..before.clone()
        },
        port.unwrap_or(before.port),
    )?;
    let found = if found.is_empty() {
        "none right now".into()
    } else {
        found.join(", ")
    };
    println!(
        "\nWhere other devices can reach this one, best first. \"{AUTOMATIC}\" keeps track of"
    );
    println!("the local network and Tailscale by itself (now: {found}).");
    let current = match before.addresses.join(" ") {
        none if none.is_empty() => AUTOMATIC.into(),
        addresses => addresses,
    };
    questions.set(home, "addresses", "Addresses", &current)?;

    println!("\nIf you run a tunnel or proxy that leads to beam, its URL, like");
    println!("https://beam.example.com. Other devices use it when they are not on your network.");
    let current = match before.public_urls.join(" ") {
        none if none.is_empty() => NONE.into(),
        urls => urls,
    };
    questions.set(home, "public_urls", "Public URLs", &current)?;

    println!("\nEncryption keeps others on the network from reading what is sent to this device.");
    let encryption = questions.yes("Turn encryption on?", before.encryption)?;
    Config::set(home, "encryption", if encryption { "on" } else { "off" })?;

    println!("\nbeam can also sync what you copy with your paired devices that have this on too.");
    let node = Node::open(home)?;
    let is_on = node.db.switches()?.clipboard;
    let clipboard = questions.yes("Sync the clipboard?", is_on)?;
    if clipboard != is_on {
        match clipboard::ensure_available(home).await {
            Err(reason) if clipboard => println!("It stays off, because {reason}."),
            _ => drop(clipboard::switch(home, &node, clipboard).await?),
        }
    }

    println!();
    if control::status(home).await?.is_some() {
        if Config::load(home)? != before {
            println!("Restarting beam, so it uses the new settings.");
            background::restart(home, service, None, true).await?;
        }
    } else if questions.yes("Start beam now, and at every login?", true)? {
        background::start(home, service, None).await?;
    } else {
        println!("Start it later with `beam start`, then pair a device with `beam pair`.");
        return Ok(());
    }

    println!();
    let is_first = node.db.peers()?.is_empty();
    if questions.yes("Pair another device now?", is_first)? {
        println!("beam has to be set up on the other device too.");
        if questions.yes("Does it already show a pairing code?", false)? {
            questions.join(home).await?;
        } else {
            pair::host(home, None, true).await?;
        }
        println!("\nDone. To send something, run this on the device that gets it:");
        println!("  beam receive <folder>");
        println!("and this on the other one:");
        println!("  beam send <files or folders> --to <its name> --inbox");
    } else {
        println!("Pair one later with: beam pair");
    }
    println!("If something doesn't work, run: beam doctor");
    Ok(())
}

struct Questions<R> {
    read: R,
}

impl<R: FnMut() -> io::Result<String>> Questions<R> {
    fn ask(&mut self, question: &str) -> Result<String> {
        print!("{question}: ");
        stdout().flush()?;
        let line = (self.read)()?;
        if line.is_empty() {
            println!();
            bail!("setup needs an answer. Continue in a terminal with: beam setup");
        }
        Ok(line.trim().to_owned())
    }

    /// Changes a setting, asking again until the answer can be used.
    fn set(&mut self, home: &Home, setting: &str, question: &str, current: &str) -> Result<()> {
        loop {
            let answer = self.ask(&format!("{question} [{current}]"))?;
            let answer = if answer.is_empty() { current } else { &answer };
            let value = match (setting, answer) {
                ("addresses", AUTOMATIC) | ("public_urls", NONE) => "",
                _ => answer,
            };
            match Config::set(home, setting, value) {
                Ok(()) => return Ok(()),
                Err(error) => println!("{error:#}"),
            }
        }
    }

    fn yes(&mut self, question: &str, default: bool) -> Result<bool> {
        let choices = if default { "Y/n" } else { "y/N" };
        loop {
            let answer = self.ask(&format!("{question} [{choices}]"))?;
            match answer.to_lowercase().as_str() {
                "" => return Ok(default),
                "y" | "yes" => return Ok(true),
                "n" | "no" => return Ok(false),
                _ => println!("Answer y or n."),
            }
        }
    }

    async fn join(&mut self, home: &Home) -> Result<()> {
        loop {
            let address = self.ask("Address shown there")?;
            let code = self.ask("Code shown there")?;
            match pair::join(home, &address, &code, None, true).await {
                Ok(()) => return Ok(()),
                Err(error) => println!("{error:#}\n"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{NoService, TestDevice, close, free_port};

    fn answers(answers: &[&str]) -> impl FnMut() -> io::Result<String> {
        let mut answers: Vec<_> = answers
            .iter()
            .rev()
            .map(|line| format!("{line}\n"))
            .collect();
        move || Ok(answers.pop().unwrap_or_default())
    }

    #[tokio::test]
    async fn answers_are_saved_and_mistakes_can_be_corrected() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home::open(Some(temp.path().join("home"))).unwrap();
        let read = answers(&[
            "Work Mac",
            "work-mac",
            "a b/",
            "10.0.0.2 mac.local",
            "https://example.com/path",
            "https://beam.example.com",
            "maybe",
            "n",
            "y",
            "n",
        ]);
        run(&home, &NoService, None, read).await.unwrap();
        let clipboard = || Node::open(&home).unwrap().db.switches().unwrap().clipboard;
        assert!(clipboard());
        let config = Config::load(&home).unwrap();
        assert_eq!(config.name, "work-mac");
        assert_eq!(config.addresses, ["10.0.0.2", "mac.local"]);
        assert_eq!(config.public_urls, ["https://beam.example.com"]);
        assert!(!config.encryption);

        // Pressing Enter changes nothing, and `auto` goes back to finding the addresses.
        let read = answers(&["", "", "", "", "", "n"]);
        run(&home, &NoService, None, read).await.unwrap();
        assert_eq!(Config::load(&home).unwrap(), config);
        assert!(clipboard());
        let read = answers(&["", "auto", "none", "y", "n", "n"]);
        run(&home, &NoService, None, read).await.unwrap();
        assert!(!clipboard());
        let config = Config::load(&home).unwrap();
        assert!(config.addresses.is_empty() && config.encryption);
        assert!(config.public_urls.is_empty());

        let error = run(&home, &NoService, None, answers(&[""]))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("beam setup"), "{error}");
    }

    #[tokio::test]
    async fn setup_is_enough_to_start_sending_and_syncing() {
        let a = TestDevice::start("a", &[]).await;
        let b = TestDevice::start("b", &[]).await;
        let (_connection, code) = b.show_code().await;
        let address = b.address();
        // After a wrong code, it asks again.
        let mut pairing = vec!["", "", "", "", "", "y", "y"];
        pairing.extend([&address[..], "0000-0000", &address, &code]);
        let read = answers(&pairing);
        run(&a.home, &NoService, None, read).await.unwrap();
        a.clipboard.copy("hello");
        b.receives("hello").await;
    }

    #[tokio::test]
    async fn a_port_is_checked_before_anything_is_asked() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home::open(Some(temp.path().join("home"))).unwrap();
        Config::set(&home, "listen", "127.0.0.1").unwrap();
        let port = free_port();
        let other = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
        let try_port = || run(&home, &NoService, Some(port), answers(&[]));
        let error = try_port().await.unwrap_err().to_string();
        assert!(error.contains("already used"), "{error}");
        assert_ne!(Config::load(&home).unwrap().port, port);
        close(other);
        let error = try_port().await.unwrap_err().to_string();
        assert!(error.contains("needs an answer"), "{error}");
        assert_eq!(Config::load(&home).unwrap().port, port);
    }
}

//! `setup`: asks for everything a new device needs.

use std::io::{self, Write, stdout};

use anyhow::{Result, bail};

use super::{background, pair};
use crate::config::{Config, Home};
use crate::control;
use crate::db::Db;
use crate::net;
use crate::service::Service;

const AUTOMATIC: &str = "auto";

/// Asks the questions. `read` returns one line of input, which is empty at the end.
pub async fn run(
    home: &Home,
    service: &impl Service,
    read: impl FnMut() -> io::Result<String>,
) -> Result<()> {
    let mut questions = Questions { read };
    let before = Config::load(home)?;
    println!("Press Enter to keep the answer in brackets.\n");

    println!("What other devices will call this one: lowercase letters, digits and dashes.");
    questions.set(home, "name", "Name", &before.name)?;

    let found = net::own_addresses(
        &Config {
            addresses: Vec::new(),
            ..before.clone()
        },
        before.port,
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

    println!("\nEncryption keeps others on the network from reading what is sent to this device.");
    let encryption = questions.yes("Turn encryption on?", before.encryption)?;
    Config::set(home, "encryption", if encryption { "on" } else { "off" })?;

    println!();
    if control::status(home).await?.is_some() {
        if Config::load(home)? != before {
            println!("Restarting ipclip, so it uses the new settings.");
            background::restart(home, service).await?;
        }
    } else if questions.yes("Start ipclip now, and at every login?", true)? {
        background::start(home, service).await?;
    } else {
        println!("Start it later with `ipclip start`, then pair a device with `ipclip pair`.");
        return Ok(());
    }

    println!();
    let is_first = Db::open(home)?.peers()?.is_empty();
    if questions.yes("Pair another device now?", is_first)? {
        println!("ipclip has to be set up on the other device too.");
        if questions.yes("Does it already show a pairing code?", false)? {
            questions.join(home).await?;
        } else {
            pair::host(home, None).await?;
        }
        println!("\nDone. Copy something on one device and paste it on the other.");
    } else {
        println!("Pair one later with: ipclip pair");
    }
    println!("If something doesn't work, run: ipclip doctor");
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
            bail!("setup needs an answer. Continue in a terminal with: ipclip setup");
        }
        Ok(line.trim().to_owned())
    }

    /// Changes a setting, asking again until the answer can be used.
    fn set(&mut self, home: &Home, setting: &str, question: &str, current: &str) -> Result<()> {
        loop {
            let answer = self.ask(&format!("{question} [{current}]"))?;
            let answer = if answer.is_empty() { current } else { &answer };
            let value = if answer == AUTOMATIC && setting == "addresses" {
                ""
            } else {
                answer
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
            match pair::join(home, &address, &code, None).await {
                Ok(()) => return Ok(()),
                Err(error) => println!("{error:#}\n"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{NoService, TestDevice};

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
            "maybe",
            "n",
            "n",
        ]);
        run(&home, &NoService, read).await.unwrap();
        let config = Config::load(&home).unwrap();
        assert_eq!(config.name, "work-mac");
        assert_eq!(config.addresses, ["10.0.0.2", "mac.local"]);
        assert!(!config.encryption);

        // Pressing Enter changes nothing, and `auto` goes back to finding the addresses.
        run(&home, &NoService, answers(&["", "", "", "n"]))
            .await
            .unwrap();
        assert_eq!(Config::load(&home).unwrap(), config);
        run(&home, &NoService, answers(&["", "auto", "y", "n"]))
            .await
            .unwrap();
        let config = Config::load(&home).unwrap();
        assert!(config.addresses.is_empty() && config.encryption);

        let error = run(&home, &NoService, answers(&[""])).await.unwrap_err();
        assert!(error.to_string().contains("ipclip setup"), "{error}");
    }

    #[tokio::test]
    async fn setup_is_enough_to_start_syncing() {
        let a = TestDevice::start("a", &[]).await;
        let b = TestDevice::start("b", &[]).await;
        let (_connection, code) = b.show_code().await;
        let address = b.address();
        // After a wrong code, it asks again.
        let pairing = ["", "", "", "y", "y", &address, "0000-0000", &address, &code];
        run(&a.home, &NoService, answers(&pairing)).await.unwrap();
        a.clipboard.copy("hello");
        b.receives("hello").await;
    }
}

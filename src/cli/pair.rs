//! `pair`

use std::io::{IsTerminal, Write, stdin, stdout};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};

use super::config::refuse_other_file;
use super::peers::rename;
use crate::client::Client;
use crate::config::{Config, Home, check_name};
use crate::control::{Ask, Code, Connection, status};
use crate::db::{Db, Saved};
use crate::net;
use crate::node::Node;

/// Shows a code and waits for the other device to use it. `chosen` is set if the user named the
/// settings file.
pub async fn host(home: &Home, name: Option<String>, chosen: bool) -> Result<()> {
    let db = Db::open(home)?;
    check(home, name.as_deref(), chosen).await?;
    let mut connection = Connection::open(home)
        .await?
        .context("beam isn't running. Start it with `beam start`, then try again")?;
    connection.send(&Ask::Pair).await?;
    let shown: Code = connection.receive().await?;
    println!("Pairing code: {}", shown.code);
    println!("It works once, for 5 minutes, while this command is open.\n");
    println!("On the other device, run this. You can choose another name for this one:");
    let own = Config::load(home)?.name;
    match shown.addresses.split_first() {
        Some((first, others)) => {
            println!("  beam pair {own} {first} {}", shown.code);
            if !others.is_empty() {
                println!("\nIf that address doesn't work, try: {}", others.join(", "));
            }
        }
        None => println!("  beam pair {own} <this device's address> {}", shown.code),
    }
    println!("\nWaiting for the other device...");
    let result: Result<Saved, String> = connection.receive().await?;
    let saved = result.map_err(|reason| anyhow!("{reason}. Try again with: beam pair"))?;
    finish(home, &db, saved, name, chosen).await
}

/// Uses a code shown on the other device.
pub async fn join(
    home: &Home,
    address: &str,
    code: &str,
    name: Option<String>,
    chosen: bool,
) -> Result<()> {
    let node = Arc::new(Node::open(home)?);
    check(home, name.as_deref(), chosen).await?;
    let address = net::normalize(address, node.config.port)?;
    let saved = Client::new(node.clone())?.pair(&address, code).await?;
    finish(home, &node.db, saved, name, chosen).await?;
    if status(home).await?.is_none() {
        println!("beam isn't running here yet. Start it with: beam start");
    }
    Ok(())
}

/// Finds problems with a name before a code is spent, or before it is used.
async fn check(home: &Home, name: Option<&str>, chosen: bool) -> Result<()> {
    let Some(name) = name else {
        return Ok(());
    };
    check_name(name)?;
    // A device that was paired before keeps its shared folders under the new name, so they may change.
    refuse_other_file(home, chosen).await
}

async fn finish(
    home: &Home,
    db: &Db,
    saved: Saved,
    name: Option<String>,
    chosen: bool,
) -> Result<()> {
    let mut current = saved.name;
    let mut problem = saved.name_taken.then(|| {
        "You already have a peer with this device's name, or shared folders for one".to_owned()
    });
    if let Some(name) = name {
        // Only fails if another peer has the name, or left shared folders there. Pairing the same one again is
        // fine.
        problem = match rename(home, db, &current, &name).await {
            Ok(()) => {
                current = name;
                None
            }
            Err(error) => Some(format!("The other device is paired, but {error:#}")),
        };
    }
    if let Some(problem) = problem {
        println!("{problem}.");
        if stdin().is_terminal() {
            current = ask_name(home, db, current, chosen).await?;
        } else {
            println!("Rename it with: beam peers rename {current} <name>");
        }
    }
    println!("Paired with {current}.");
    Ok(())
}

/// Asks until the name can be used. Pressing Enter keeps the current one.
async fn ask_name(home: &Home, db: &Db, current: String, chosen: bool) -> Result<String> {
    loop {
        print!("Name for the new one [{current}]: ");
        stdout().flush()?;
        let mut line = String::new();
        stdin().read_line(&mut line)?;
        let name = line.trim();
        if name.is_empty() {
            return Ok(current);
        }
        let renamed = async {
            check(home, Some(name), chosen).await?;
            rename(home, db, &current, name).await
        };
        match renamed.await {
            Ok(()) => return Ok(name.to_owned()),
            Err(error) => println!("{error:#}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::TestDevice;

    async fn use_code(joiner: &TestDevice, host: &TestDevice, name: &str) -> Result<()> {
        let (_connection, code) = host.show_code().await;
        join(
            &joiner.home,
            &host.address(),
            &code,
            Some(name.into()),
            false,
        )
        .await
    }

    #[tokio::test]
    async fn pairing_again_can_keep_or_change_the_name() {
        let a = TestDevice::start("a", &[]).await;
        let b = TestDevice::start("b", &[]).await;
        let names = || {
            let peers = a.node().db.peers().unwrap().into_iter();
            peers.map(|peer| peer.name).collect::<Vec<_>>()
        };
        assert!(use_code(&a, &b, "Not a name").await.is_err());
        assert!(names().is_empty());
        for name in ["work", "work", "office"] {
            use_code(&a, &b, name).await.unwrap();
            assert_eq!(names(), [name]);
        }
    }
}

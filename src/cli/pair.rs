//! `pair`

use std::io::{IsTerminal, Write, stdin, stdout};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, ensure};

use crate::client::Client;
use crate::config::{Home, check_name};
use crate::control::{Ask, Code, Connection, status};
use crate::db::{Db, Saved};
use crate::net;
use crate::node::Node;

/// Shows a code and waits for the other device to use it.
pub async fn host(home: &Home, name: Option<String>) -> Result<()> {
    let db = Db::open(home)?;
    check_free(&db, name.as_deref())?;
    let mut connection = Connection::open(home)
        .await?
        .context("ipclip isn't running. Start it with `ipclip start`, then try again")?;
    connection.send(&Ask::Pair).await?;
    let shown: Code = connection.receive().await?;
    println!("Pairing code: {}", shown.code);
    println!("It works once, for 5 minutes, while this command is open.\n");
    println!("On the other device, run:");
    match shown.addresses.split_first() {
        Some((first, others)) => {
            println!("  ipclip pair {first} {}", shown.code);
            if !others.is_empty() {
                println!("\nIf that address doesn't work, try: {}", others.join(", "));
            }
        }
        None => println!("  ipclip pair <this device's address> {}", shown.code),
    }
    println!("\nWaiting for the other device...");
    let result: Result<Saved, String> = connection.receive().await?;
    let saved = result.map_err(|reason| anyhow!("{reason}. Try again with: ipclip pair"))?;
    finish(&db, saved, name)
}

/// Uses a code shown on the other device.
pub async fn join(home: &Home, address: &str, code: &str, name: Option<String>) -> Result<()> {
    let node = Arc::new(Node::open(home)?);
    check_free(&node.db, name.as_deref())?;
    let address = net::normalize(address, node.config.port)?;
    let saved = Client::new(node.clone())?.pair(&address, code).await?;
    finish(&node.db, saved, name)?;
    if status(home).await?.is_none() {
        println!("ipclip isn't running here yet. Start it with: ipclip start");
    }
    Ok(())
}

/// Finds a problem with `--name` before the code is spent.
fn check_free(db: &Db, name: Option<&str>) -> Result<()> {
    if let Some(name) = name {
        check_name(name)?;
        ensure!(
            db.peers()?.iter().all(|peer| peer.name != name),
            "you already have a peer named {name}. Choose another name"
        );
    }
    Ok(())
}

fn finish(db: &Db, saved: Saved, name: Option<String>) -> Result<()> {
    let mut current = saved.name;
    if let Some(name) = name {
        db.rename_peer(&current, &name)?;
        current = name;
    } else if saved.name_taken {
        println!("You already have a peer with this device's name.");
        if stdin().is_terminal() {
            current = ask_name(db, current)?;
        } else {
            println!("Rename it with: ipclip peers rename {current} <name>");
        }
    }
    println!("Paired with {current}.");
    Ok(())
}

/// Asks until the name can be used. Pressing Enter keeps the current one.
fn ask_name(db: &Db, current: String) -> Result<String> {
    loop {
        print!("Name for the new one [{current}]: ");
        stdout().flush()?;
        let mut line = String::new();
        stdin().read_line(&mut line)?;
        let name = line.trim();
        if name.is_empty() {
            return Ok(current);
        }
        match db.rename_peer(&current, name) {
            Ok(()) => return Ok(name.to_owned()),
            Err(error) => println!("{error:#}"),
        }
    }
}

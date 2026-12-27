//! `uninstall`

use std::fs;
use std::io::{self, ErrorKind, IsTerminal, Write, stdin, stdout};
use std::path::Path;

use anyhow::{Context, Result, ensure};

use super::background::halt;
use crate::cache;
use crate::config::Home;
use crate::service::Service;

/// Stops ipclip and removes everything it stored.
pub async fn run(home: &Home, service: &impl Service, yes: bool) -> Result<()> {
    let folder = home.dir().display();
    if !yes {
        println!("This stops ipclip and deletes its settings, paired devices and history in");
        println!("{folder}. Files you received stay where you saved them.");
        ensure!(
            stdin().is_terminal(),
            "add --yes to do this without being asked"
        );
        print!("Continue? [y/N]: ");
        stdout().flush()?;
        let mut answer = String::new();
        stdin().read_line(&mut answer)?;
        if !matches!(answer.trim(), "y" | "Y" | "yes") {
            println!("Nothing was changed.");
            return Ok(());
        }
    }
    halt(home, service).await?;
    remove_data(home).with_context(|| format!("can't delete everything in {folder}"))?;
    println!("Removed ipclip's data, and it won't start at login any more.");
    println!("Your other devices still list this one. Remove it there with `ipclip peers remove`.");
    let program = std::env::current_exe()?;
    println!(
        "To finish, delete the program itself: {}",
        program.display()
    );
    Ok(())
}

/// Only removes what ipclip created, in case the folder has something else in it.
fn remove_data(home: &Home) -> io::Result<()> {
    let database = home.database();
    let extra = |suffix| database.with_extension(format!("db{suffix}"));
    for file in [
        home.config(),
        database.clone(),
        extra("-wal"),
        extra("-shm"),
        home.device_key(),
        home.socket(),
        home.log(),
    ] {
        ignore_missing(fs::remove_file(file))?;
    }
    cache::remove(&home.cache())?;
    remove_if_empty(home.dir())
}

fn remove_if_empty(folder: &Path) -> io::Result<()> {
    match fs::remove_dir(folder) {
        Err(error) if error.kind() == ErrorKind::DirectoryNotEmpty => Ok(()),
        result => ignore_missing(result),
    }
}

fn ignore_missing(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::Node;
    use crate::tests::NoService;

    #[tokio::test]
    async fn everything_ipclip_made_is_removed_and_nothing_else() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("home");
        for keep_other in [false, true] {
            let home = Home::open(Some(dir.clone())).unwrap();
            // Keeps the database open, so its extra files are there too.
            let _node = Node::open(&home).unwrap();
            fs::write(home.log(), "x").unwrap();
            fs::create_dir(home.cache().join("item")).unwrap();
            if keep_other {
                fs::write(dir.join("mine.txt"), "x").unwrap();
            }
            run(&home, &NoService, true).await.unwrap();
            if keep_other {
                let left: Vec<_> = fs::read_dir(&dir).unwrap().collect();
                assert_eq!(left.len(), 1, "{left:?}");
            } else {
                assert!(!dir.exists());
            }
        }
    }
}

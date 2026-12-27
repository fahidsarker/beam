//! `uninstall`

use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use super::background::halt;
use super::confirm;
use crate::config::Home;
use crate::control;
use crate::service::Service;
use crate::store;

/// Stops beam and removes everything it stored.
pub async fn run(home: &Home, service: &impl Service, yes: bool) -> Result<()> {
    let folder = home.dir().display();
    if !yes {
        println!("This stops beam and deletes its settings, paired devices and history in");
        println!("{folder}. Files you received stay where you saved them.");
        if !confirm()? {
            return Ok(());
        }
    }
    let mut configs = vec![home.config().to_owned()];
    configs.extend(control::status(home).await?.map(|running| running.config));
    halt(home, service).await?;
    let kept = kept_settings(home, &configs);
    remove_data(home, &configs).with_context(|| format!("can't delete everything in {folder}"))?;
    println!("Removed beam's data, and it won't start at login any more.");
    for file in kept {
        println!("Its settings in {} are still there.", file.display());
    }
    println!("Your other devices still list this one. Remove it there with `beam peers remove`.");
    let program = std::env::current_exe()?;
    println!(
        "To finish, delete the program itself: {}",
        program.display()
    );
    Ok(())
}

/// The settings files that are outside of beam's own folder. They may be shared or belong to a
/// collection, so they are left alone.
fn kept_settings(home: &Home, configs: &[PathBuf]) -> Vec<PathBuf> {
    let mut kept: Vec<PathBuf> = Vec::new();
    for config in configs {
        // A link in the folder is removed, but not what it leads to.
        let Ok(file) = fs::canonicalize(config) else {
            continue;
        };
        if !is_inside(home, &file) && !kept.contains(&file) {
            kept.push(file);
        }
    }
    kept
}

/// Whether something really is in beam's own folder, and not only through a link.
fn is_inside(home: &Home, path: &Path) -> bool {
    let real = |path: &Path| fs::canonicalize(path).ok();
    real(path)
        .zip(real(home.dir()))
        .is_some_and(|(path, home)| path.starts_with(home))
}

/// Only removes what beam created, in case the folder has something else in it.
fn remove_data(home: &Home, configs: &[PathBuf]) -> io::Result<()> {
    let database = home.database();
    let extra = |suffix| database.with_extension(format!("db{suffix}"));
    for config in configs {
        // The settings can be a link that leads out of the folder. Then only the link goes.
        if config
            .parent()
            .is_some_and(|folder| is_inside(home, folder))
        {
            ignore_missing(fs::remove_file(config))?;
        }
    }
    for file in [
        home.dir().join("config.toml"),
        database.clone(),
        extra("-wal"),
        extra("-shm"),
        home.device_key(),
        home.socket(),
        home.log(),
    ] {
        ignore_missing(fs::remove_file(file))?;
    }
    store::remove(&home.content())?;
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
    async fn everything_beam_made_is_removed_and_nothing_else() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("home");
        for keep_other in [false, true] {
            let home = Home::open(Some(dir.clone())).unwrap();
            // Keeps the database open, so its extra files are there too.
            let _node = Node::open(&home).unwrap();
            fs::write(home.log(), "x").unwrap();
            fs::create_dir(home.content().join("item")).unwrap();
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

    #[tokio::test]
    async fn settings_outside_the_folder_are_left_alone() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("dotfiles.toml");
        let home = Home::open(Some(temp.path().join("home"))).unwrap();
        let other = home.clone().with_config(&file).unwrap();
        drop(Node::open(&other).unwrap());
        run(&other, &NoService, true).await.unwrap();
        assert!(file.exists() && !home.dir().exists());

        // Also in a folder that a link in beam's folder leads to.
        let home = Home::open(Some(temp.path().join("home"))).unwrap();
        let link = home.dir().join("dotfiles");
        std::os::unix::fs::symlink(temp.path(), &link).unwrap();
        let linked = home.with_config(&link.join("dotfiles.toml")).unwrap();
        run(&linked, &NoService, true).await.unwrap();
        assert!(file.exists() && link.exists());
        fs::remove_file(link).unwrap();

        // Also behind a link in the folder. The link itself goes.
        let home = Home::open(Some(temp.path().join("home"))).unwrap();
        std::os::unix::fs::symlink(&file, home.config()).unwrap();
        let real = fs::canonicalize(&file).unwrap();
        assert_eq!(kept_settings(&home, &[home.config().to_owned()]), [real]);
        run(&home, &NoService, true).await.unwrap();
        assert!(file.exists() && !home.dir().exists());
    }
}

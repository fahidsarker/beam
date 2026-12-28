//! `config`, and telling when the running program uses another settings file.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::Subcommand;

use super::print_json;
use crate::config::{Config, Home};
use crate::control;

#[derive(Subcommand)]
pub enum Action {
    /// List all settings
    #[command(hide = true)]
    List,
    /// Show one setting
    Get { setting: String },
    /// Change one setting
    Set {
        setting: String,
        #[arg(required = true)]
        value: Vec<String>,
    },
}

/// `chosen` is set if the user named the settings file.
pub async fn run(home: &Home, action: Option<Action>, json: bool, chosen: bool) -> Result<()> {
    match action.unwrap_or(Action::List) {
        Action::List if json => print_json(&Config::load(home)?)?,
        Action::List => {
            for (setting, value) in Config::load(home)?.entries()? {
                println!("{setting} = {value}");
            }
            println!("\nStored in {}", home.config().display());
        }
        Action::Get { setting } => {
            let entries = Config::load(home)?.entries()?;
            let (_, value) = entries
                .into_iter()
                .find(|(key, _)| *key == setting)
                .with_context(|| {
                    format!("there's no setting called \"{setting}\". See: beam config")
                })?;
            println!("{value}");
        }
        Action::Set { setting, value } => {
            refuse_other_file(home, chosen).await?;
            Config::set(home, &setting, &value.join(" "))?;
            print!("Saved.");
            if let Some(note) = unused(home).await? {
                print!(" {note}");
            } else if control::status(home).await?.is_some() {
                print!(" Use it now with: beam restart");
            }
            println!();
        }
    }
    Ok(())
}

/// The settings file of the running program, if it is another one than in `home`.
pub async fn other_file(home: &Home) -> Result<Option<PathBuf>> {
    let running = control::status(home).await?;
    Ok(running
        .map(|running| running.config)
        .filter(|used| !is_same(used, home.config())))
}

/// Says so if the running program doesn't use the settings that were just changed.
pub async fn unused(home: &Home) -> Result<Option<String>> {
    let file = home.config().display();
    Ok(other_file(home).await?.map(|used| {
        format!(
            "The running beam uses {} though. To use {file} instead, run: beam --config {file} \
             restart",
            used.display()
        )
    }))
}

pub fn is_same(a: &Path, b: &Path) -> bool {
    let real = |path: &Path| fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    a == b || real(a) == real(b)
}

/// Says so if the running program uses another settings file than this command.
pub async fn note_other_file(home: &Home) {
    // If it can't be asked, the command itself will notice.
    if let Ok(Some(used)) = other_file(home).await {
        let used = used.display();
        eprintln!(
            "Note: the running beam uses the settings in {used}, but this command uses {}. Add \
             this to use the same ones: --config {used}\n",
            home.config().display()
        );
    }
}

/// Keeps a command from changing a file that the running program doesn't use, unless the user named
/// that file.
pub async fn refuse_other_file(home: &Home, chosen: bool) -> Result<()> {
    if !chosen && let Some(used) = other_file(home).await? {
        bail!(
            "the running beam uses the settings in {used}, not {}. Nothing was changed. Try again \
             with: --config {used}",
            home.config().display(),
            used = used.display()
        );
    }
    Ok(())
}

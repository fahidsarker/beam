//! `config`

use anyhow::{Context, Result};
use clap::Subcommand;

use super::print_json;
use crate::config::{Config, Home};
use crate::control;

#[derive(Subcommand)]
pub enum Action {
    /// List all settings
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

pub async fn run(home: &Home, action: Option<Action>, json: bool) -> Result<()> {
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
                    format!("there's no setting called \"{setting}\". See: ipclip config")
                })?;
            println!("{value}");
        }
        Action::Set { setting, value } => {
            Config::set(home, &setting, &value.join(" "))?;
            print!("Saved.");
            if control::status(home).await?.is_some() {
                print!(" Use it now with: ipclip restart");
            }
            println!();
        }
    }
    Ok(())
}

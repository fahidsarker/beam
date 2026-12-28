//! `receive`. The background program talks to the other device; this command saves the files, so
//! they can go wherever the terminal may write.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use clap::Args;
use tokio::signal::unix::{SignalKind, signal};

use super::readable_size;
use crate::config::{Config, Home};
use crate::content::files;
use crate::content::pipe::pipe;
use crate::control::{Ask, Connection, News, Saving};
use crate::protocol::{Part, kind, name};
use crate::receiving::{Arrived, Options};

#[derive(Args)]
pub struct Receive {
    /// Where to save what arrives, instead of the current folder. Existing files are never replaced
    folder: Option<PathBuf>,
    /// Put what arrives on the clipboard. If you name a folder too, files are saved there. If not,
    /// the limit for copied items applies
    #[arg(long)]
    clipboard: bool,
    /// Stop after one transfer
    #[arg(long)]
    once: bool,
    /// Only accept items from this peer
    #[arg(long, value_name = "NAME")]
    from: Option<String>,
}

pub async fn run(home: &Home, receive: Receive) -> Result<()> {
    let folder = match receive.folder {
        None if !receive.clipboard => Some(PathBuf::from(".")),
        folder => folder,
    };
    let folder = folder.as_deref().map(open_folder).transpose()?;
    let options = Options {
        folder: folder.clone(),
        clipboard: receive.clipboard,
        from: receive.from,
    };
    let mut connection = start(home, options).await?;

    match &folder {
        Some(folder) => println!("Receiving into {}", folder.display()),
        None => println!("Receiving to the clipboard"),
    }
    let own_name = Config::load(home)?.name;
    println!("On the other device, run: beam send <files or folders> --to {own_name}");
    println!("Press Ctrl+C to stop.\n");
    tokio::select! {
        result = receive_all(&mut connection, folder.as_deref(), receive.once) => result,
        // Returning, instead of being killed, removes what arrived only partly.
        result = interrupted() => {
            result?;
            println!("\nStopped receiving.");
            Ok(())
        }
    }
}

/// Makes the background program accept items while the connection is open.
pub async fn start(home: &Home, options: Options) -> Result<Connection> {
    let mut connection = Connection::open(home)
        .await?
        .context("beam isn't running. Start it with `beam start`, then try again")?;
    connection.send(&Ask::Receive(options)).await?;
    let started: Result<(), String> = connection.receive().await?;
    started.map_err(|reason| anyhow!(reason))?;
    Ok(connection)
}

pub fn open_folder(folder: &Path) -> Result<PathBuf> {
    fs::create_dir_all(folder)
        .and_then(|()| fs::canonicalize(folder))
        .with_context(|| format!("can't use {} as a folder", folder.display()))
}

/// Returns when the user wants to stop, for example with Ctrl+C.
pub async fn interrupted() -> Result<()> {
    let mut hangup = signal(SignalKind::hangup())?;
    let mut terminate = signal(SignalKind::terminate())?;
    tokio::select! {
        result = tokio::signal::ctrl_c() => result?,
        _ = hangup.recv() => {}
        _ = terminate.recv() => {}
    }
    Ok(())
}

pub async fn receive_all(
    connection: &mut Connection,
    folder: Option<&Path>,
    once: bool,
) -> Result<()> {
    loop {
        let (from, parts, place) = match connection.receive().await? {
            News::Handled(Arrived {
                from,
                parts,
                problem,
            }) => (from, parts, problem.map_or(Ok(Vec::new()), Err)),
            News::ToSave { from, parts } => {
                let folder = folder.context("there is no folder to save it in")?;
                println!("Receiving {} from {from}...", describe(&parts));
                let saving = save(connection, folder, parts.clone()).await?;
                (from, parts, saving)
            }
        };
        let item = describe(&parts);
        match place {
            Ok(paths) => {
                println!("Received {item} from {from}");
                for path in paths {
                    println!("  {}", path.display());
                }
                if once {
                    return Ok(());
                }
            }
            Err(problem) => eprintln!("Did not receive {item} from {from}: {problem}"),
        }
    }
}

/// Saves something while it arrives, and tells the background program how that went.
async fn save(connection: &mut Connection, folder: &Path, parts: Vec<Part>) -> Result<Saving> {
    let (writer, reader) = pipe();
    let mut writer = Some(writer);
    let folder = folder.to_owned();
    let saving = tokio::task::spawn_blocking(move || {
        files::save(reader, &parts, &folder).map_err(|error| format!("{error:#}"))
    });
    let mut saving = Some(saving);
    let mut early = None;
    loop {
        let piece = connection.receive_piece().await?;
        if piece.is_empty() {
            break;
        }
        if let Some(open) = &writer
            && open.send(piece).await.is_err()
            && let Some(saving) = saving.take()
        {
            // It failed, so the rest doesn't have to be sent.
            writer = None;
            let result = saving.await?;
            connection.send(&result).await?;
            early = Some(result);
        }
    }
    let complete: Result<(), String> = connection.receive().await?;
    if let Some(result) = early {
        return Ok(result);
    }
    if let (Ok(()), Some(writer)) = (&complete, writer) {
        // If this fails, `saving` says why.
        let _ = writer.finish().await;
    }
    let mut result = match saving {
        Some(saving) => saving.await?,
        None => Err("it could not be saved".into()),
    };
    if let Err(reason) = complete {
        result = Err(reason);
    }
    connection.send(&result).await?;
    Ok(result)
}

/// Like `report.pdf (1.2MB)`.
pub fn describe(parts: &[Part]) -> String {
    let size = parts.iter().map(|part| part.size).sum();
    let what = name(parts).unwrap_or_else(|| kind(parts));
    format!("{what} ({})", readable_size(size))
}

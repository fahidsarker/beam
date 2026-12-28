//! `browse`: a view of the shared folders of a peer and of this device, with the keys of yazi. Talks to the
//! peer directly, without the background program.

mod draw;
mod folder;
#[cfg(test)]
pub(crate) mod tests;
pub(crate) mod view;
pub(crate) mod work;

use std::env::current_dir;
use std::io::{IsTerminal, stdin, stdout};
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, ensure};
use clap::Args;
use crossterm::event::{Event, KeyEventKind};
use tokio::time::sleep;

use self::view::text;
use self::work::Browser;
use super::fetch::plain;
use super::receive::interrupted;
use super::screen::{Keys, Screen};
use crate::client::Client;
use crate::config::Home;
use crate::db::Peer;
use crate::node::Node;

#[derive(Args)]
pub struct Browse {
    /// The peer, and where to start, like laptop or laptop:images/2026
    #[arg(value_name = "PEER[:PATH]")]
    place: String,
}

/// How often to show the progress of transfers.
const REDRAW: Duration = Duration::from_millis(250);

pub async fn run(home: &Home, Browse { place }: Browse) -> Result<()> {
    let (name, path) = place.split_once(':').unwrap_or((&place, ""));
    let node = Arc::new(Node::open(home)?);
    let peer = node.db.peer_named(name)?;
    let path = plain(path)?;
    ensure!(
        stdin().is_terminal() && stdout().is_terminal(),
        "this needs a terminal. To list what {name} has, run: beam ls {name}"
    );
    let client = Arc::new(Client::new(node.clone())?);
    let mut browser = Browser::new(node, client, peer, &path, &current_dir()?);
    let result = show(&mut browser).await;
    browser.close().await;
    result
}

/// Lets the user choose the folder of a peer that `what` is uploaded into. Returns nothing if they
/// left without choosing one.
pub async fn pick(
    node: Arc<Node>,
    client: Arc<Client>,
    peer: Peer,
    what: String,
) -> Result<Option<String>> {
    let mut browser = Browser::picking(node, client, peer, what);
    let result = show(&mut browser).await;
    let picking = browser.view.picking.take();
    browser.close().await;
    result?;
    let folder = picking.and_then(|picking| picking.folder);
    Ok(folder.map(|folder| text(&folder)))
}

/// Shows the view until the user leaves it. The terminal is as before after that.
async fn show(browser: &mut Browser) -> Result<()> {
    let screen = Screen::open()?;
    // Dropped before the screen, so that nothing else takes what is typed afterwards.
    let (_keys, mut events) = Keys::read();
    let mut stop = pin!(interrupted());
    while !browser.view.is_left {
        let (width, height) = screen.size()?;
        screen.show(&browser.view.draw(width, height))?;
        let is_moving = browser.view.active_transfers().next().is_some();
        tokio::select! {
            Some(event) = events.recv() => {
                let mut event = Some(event);
                // Drawing can be slower than a key that is held down.
                while let Some(next) = event
                    && !browser.view.is_left
                {
                    if let Event::Key(key) = next?
                        && key.kind != KeyEventKind::Release
                    {
                        browser.press(key);
                    }
                    event = events.try_recv().ok();
                }
            }
            () = browser.next() => {}
            () = sleep(REDRAW), if is_moving => {}
            result = &mut stop => return result,
        }
    }
    Ok(())
}

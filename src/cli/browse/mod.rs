//! `browse`: a view of the mounts of a peer and of this device, with the keys of yazi. Talks to the
//! peer directly, without the background program.

mod draw;
mod folder;
#[cfg(test)]
pub(crate) mod tests;
pub(crate) mod view;
pub(crate) mod work;

use std::env::current_dir;
use std::io::{self, IsTerminal, stdin, stdout};
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Result, ensure};
use clap::Args;
use crossterm::event::{Event, KeyEventKind, poll, read};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tokio::time::sleep;

use self::view::text;
use self::work::Browser;
use super::fetch::plain;
use super::receive::interrupted;
use super::screen::Screen;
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
/// How long it can take until no more keys are read.
const LAST_KEY: Duration = Duration::from_millis(50);

pub async fn run(home: &Home, Browse { place }: Browse) -> Result<()> {
    let (name, path) = place.split_once(':').unwrap_or((&place, ""));
    let node = Arc::new(Node::open(home)?);
    let peer = node.db.peer_named(name)?;
    let path = plain(path)?;
    ensure!(
        stdin().is_terminal() && stdout().is_terminal(),
        "this needs a terminal. To list what {name} has, run: beam fetch {name}:"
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

/// Reads what is typed until it is dropped.
struct Keys {
    is_over: Arc<AtomicBool>,
    reading: Option<JoinHandle<()>>,
}

impl Keys {
    fn read() -> (Self, UnboundedReceiver<io::Result<Event>>) {
        let (sender, events) = unbounded_channel();
        let is_over = Arc::new(AtomicBool::new(false));
        let ends = is_over.clone();
        let reading = thread::spawn(move || {
            while !ends.load(Ordering::Relaxed) {
                let event = match poll(LAST_KEY) {
                    Ok(false) => continue,
                    Ok(true) => read(),
                    Err(error) => Err(error),
                };
                // After an error, there is nothing more to read.
                let is_last = event.is_err();
                if sender.send(event).is_err() || is_last {
                    break;
                }
            }
        });
        let reading = Some(reading);
        (Self { is_over, reading }, events)
    }
}

impl Drop for Keys {
    fn drop(&mut self) {
        self.is_over.store(true, Ordering::Relaxed);
        if let Some(reading) = self.reading.take() {
            let _ = reading.join();
        }
    }
}

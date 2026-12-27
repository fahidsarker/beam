//! The clipboard of a Linux desktop. The background program can start before the desktop does, and
//! run without one, so this looks for a session whenever it needs one.

mod formats;
#[cfg(test)]
mod tests;
mod wayland;
mod x11;

use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Result, bail, ensure};
use socket2::{Domain, SockAddr, Socket, Type};

use super::{Clipboard, Content, Found};
use wayland::Wayland;
use x11::X11;

const NO_DESKTOP: &str = "no desktop session is running here";
const BLOCKED: &str = "this desktop doesn't let background programs use it";
const PARTLY: &str = "this desktop doesn't let background programs use it directly, so some copies \
                      can be missed";

/// How long to wait before looking for a desktop session again.
const RETRY: Duration = Duration::from_secs(if cfg!(test) { 0 } else { 5 });

/// How long the desktop may take to answer, and another program to hand over the next part of what was
/// copied in it.
const ANSWER: Duration = Duration::from_secs(3);

/// Content with the names of its type.
type Offers = Vec<(&'static str, Arc<Vec<u8>>)>;

/// A connection to a desktop. It fails if the session ended.
trait Desktop: Send {
    /// How often the clipboard changed since the last call.
    fn changes(&mut self) -> Result<i64>;
    /// The types that the content can be read as. Empty if there is no content.
    fn types(&mut self) -> Result<Vec<String>>;
    fn get(&mut self, kind: &str) -> Result<Vec<u8>>;
    /// Replaces the clipboard. The content is handed over when a program asks for it, so it is only
    /// there while beam runs.
    fn offer(&mut self, offers: Offers) -> Result<()>;
}

#[derive(Default)]
pub struct LinuxClipboard {
    /// Another desktop than the one of the user, for tests.
    session: Option<Session>,
    state: Mutex<State>,
}

struct State {
    connected: Option<Connected>,
    /// Never goes back, also when another session begins.
    changes: i64,
    /// Why nothing is connected.
    problem: &'static str,
    next_try: Option<Instant>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            connected: None,
            changes: 0,
            problem: NO_DESKTOP,
            next_try: None,
        }
    }
}

struct Connected {
    desktop: Box<dyn Desktop>,
    problem: Option<&'static str>,
}

impl LinuxClipboard {
    /// Connects if that is needed, and counts the changes.
    fn refresh(&self) -> MutexGuard<'_, State> {
        let mut state = self.lock();
        if let Some(connected) = &mut state.connected {
            match connected.desktop.changes() {
                Ok(changes) => {
                    state.changes += changes;
                    return state;
                }
                Err(error) => {
                    tracing::info!("the desktop session ended: {error:#}");
                    state.connected = None;
                }
            }
        }
        if state.next_try.is_some_and(|time| Instant::now() < time) {
            return state;
        }
        // What is on the clipboard already doesn't count as a change.
        match self.connect() {
            Ok(connected) => state.connected = Some(connected),
            Err(problem) => {
                state.problem = problem;
                state.next_try = Some(Instant::now() + RETRY);
            }
        }
        state
    }

    fn connect(&self) -> Result<Connected, &'static str> {
        if let Some(session) = &self.session {
            return connect([session.clone()]);
        }
        // Only asks systemd if that is needed.
        let sessions = [own_session, session_of_systemd];
        connect(sessions.into_iter().map(|session| session()))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Clipboard for LinuxClipboard {
    fn unavailable(&self) -> Option<&'static str> {
        let state = self.refresh();
        state.connected.is_none().then_some(state.problem)
    }

    fn problem(&self) -> Option<&'static str> {
        self.lock().connected.as_ref()?.problem
    }

    fn change_count(&self) -> i64 {
        self.refresh().changes
    }

    fn read(&self) -> Result<Found> {
        // On Wayland, what is there now is only known after that.
        let mut state = self.refresh();
        match &mut state.connected {
            Some(connected) => formats::read(&mut *connected.desktop),
            None => bail!(state.problem),
        }
    }

    fn write(&self, content: &Content, tag: &str) -> Result<()> {
        let mut state = self.refresh();
        match &mut state.connected {
            Some(connected) => connected.desktop.offer(formats::offers(content, tag)),
            None => bail!(state.problem),
        }
    }
}

/// How to reach a desktop session.
#[derive(Clone, Debug, Default)]
struct Session {
    /// The socket of a Wayland desktop.
    wayland: Option<PathBuf>,
    /// Wayland desktops often have this too, for older programs.
    x11: Option<x11::Address>,
}

impl Session {
    fn new(variable: impl Fn(&str) -> Option<String>) -> Self {
        let variable = |name| variable(name).filter(|value| !value.is_empty());
        let runtime = variable("XDG_RUNTIME_DIR").unwrap_or_else(|| {
            // SAFETY: getuid has no requirements and can't fail.
            format!("/run/user/{}", unsafe { libc::getuid() })
        });
        Self {
            // It can also be a whole path, which replaces the folder.
            wayland: variable("WAYLAND_DISPLAY").map(|name| PathBuf::from(runtime).join(name)),
            x11: variable("DISPLAY").map(|display| x11::Address {
                display,
                authority: variable("XAUTHORITY").map(PathBuf::from).or_else(|| {
                    let home = std::env::home_dir()?;
                    Some(home.join(".Xauthority"))
                }),
            }),
        }
    }
}

fn own_session() -> Session {
    Session::new(|name| std::env::var(name).ok())
}

/// The session that the desktop told systemd about, maybe after beam was started.
fn session_of_systemd() -> Session {
    let mut command = Command::new("systemctl");
    let output = command.args(["--user", "show-environment"]).output();
    let text = output.map_or(Vec::new(), |output| output.stdout);
    listed_session(&String::from_utf8_lossy(&text))
}

fn listed_session(variables: &str) -> Session {
    Session::new(|name| {
        let mut lines = variables.lines();
        let value = lines.find_map(|line| line.strip_prefix(name)?.strip_prefix('='))?;
        // Unusual values are written like for a shell: $'it\'s'
        let quoted = value.strip_prefix("$'");
        let Some(quoted) = quoted.and_then(|value| value.strip_suffix('\'')) else {
            return Some(value.to_owned());
        };
        let mut letters = quoted.chars();
        let next = || match letters.next()? {
            '\\' => letters.next(),
            letter => Some(letter),
        };
        Some(std::iter::from_fn(next).collect())
    })
}

/// Whether a desktop session seems to be there.
pub fn has_desktop() -> bool {
    [own_session, session_of_systemd].iter().any(|session| {
        let session = session();
        session.wayland.is_some() || session.x11.is_some()
    })
}

/// Connects to the first desktop that can be used, or says why there is none.
fn connect(sessions: impl IntoIterator<Item = Session>) -> Result<Connected, &'static str> {
    let mut is_blocked = false;
    for session in sessions {
        if let Some(socket) = &session.wayland {
            match Wayland::connect(socket) {
                Ok(Some(desktop)) => {
                    let (desktop, problem) = (Box::new(desktop), None);
                    return Ok(Connected { desktop, problem });
                }
                Ok(None) => is_blocked = true,
                Err(error) => tracing::debug!("can't use {}: {error:#}", socket.display()),
            }
        }
        if let Some(address) = session.x11 {
            match X11::connect(address) {
                Ok(desktop) => {
                    let (desktop, problem) = (Box::new(desktop), is_blocked.then_some(PARTLY));
                    return Ok(Connected { desktop, problem });
                }
                Err(error) => tracing::debug!("can't use X11: {error:#}"),
            }
        }
    }
    Err(if is_blocked { BLOCKED } else { NO_DESKTOP })
}

/// Fails at once if a desktop that hangs has too many programs waiting. The standard library would
/// wait for it.
fn reach(path: &Path) -> std::io::Result<UnixStream> {
    let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
    socket.set_nonblocking(true)?;
    socket.connect(&SockAddr::unix(path)?)?;
    socket.set_nonblocking(false)?;
    Ok(OwnedFd::from(socket).into())
}

/// Does something that needs answers from a desktop. One that hangs would never give them, so this
/// ends the connection after a while, which makes the work fail. The socket must stay open until then.
fn limited<T>(socket: RawFd, work: impl FnOnce() -> T) -> T {
    let (done, is_done) = channel::<()>();
    thread::scope(|scope| {
        scope.spawn(move || {
            if is_done.recv_timeout(ANSWER) == Err(RecvTimeoutError::Timeout) {
                // SAFETY: the call takes two numbers.
                unsafe { libc::shutdown(socket, libc::SHUT_RDWR) };
            }
        });
        let result = work();
        drop(done);
        result
    })
}

/// Waits until there is something to read.
fn wait_for(file: &impl AsRawFd) -> Result<()> {
    let mut wait = libc::pollfd {
        fd: file.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: there is one entry, as announced, and its file stays open.
    let ready = unsafe { libc::poll(&mut wait, 1, ANSWER.as_millis() as i32) };
    ensure!(ready > 0, "the program it was copied in doesn't answer");
    Ok(())
}

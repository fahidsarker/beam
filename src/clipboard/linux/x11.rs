//! The clipboard of an X11 desktop. One connection watches and reads it. A second one, with its
//! own thread, hands out what beam put there.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::net::{TcpStream, ToSocketAddrs};
use std::os::fd::{AsFd, AsRawFd};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use x11rb::connection::Connection;
use x11rb::errors::ConnectionError;
use x11rb::protocol::Event;
use x11rb::protocol::xfixes::{self, SelectionEventMask};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ConnectionExt, CreateWindowAux, EventMask, PropMode,
    Property, PropertyNotifyEvent, SELECTION_NOTIFY_EVENT, SelectionNotifyEvent,
    SelectionRequestEvent, Window, WindowClass,
};
use x11rb::reexports::x11rb_protocol::parse_display::{ConnectAddress, parse_display};
use x11rb::reexports::x11rb_protocol::xauth::Family;
use x11rb::rust_connection::{DefaultStream, RustConnection};
use x11rb::wrapper::ConnectionExt as _;
use x11rb::{COPY_DEPTH_FROM_PARENT, COPY_FROM_PARENT, CURRENT_TIME, NONE};

use super::{ANSWER, Desktop, Offers, limited, reach, wait_for};

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        CLIPBOARD,
        INCR,
        TARGETS,
    }
}

/// Larger content is handed over in pieces of this size, which every server accepts.
const PIECE: usize = 200_000;

/// When to forget a program that doesn't fetch the next piece.
const ABANDONED: Duration = Duration::from_secs(if cfg!(test) { 3 } else { 60 });

/// How to reach a desktop, like the variables `DISPLAY` and `XAUTHORITY` say.
#[derive(Clone, Debug)]
pub struct Address {
    pub display: String,
    pub authority: Option<PathBuf>,
}

pub struct X11 {
    address: Address,
    link: Link,
    changes: i64,
    /// Used for the names of the answers, so that a late one isn't mistaken for the next.
    requests: u8,
    /// Set once beam put something on the clipboard.
    owner: Option<Owner>,
}

/// A connection with a window, which others need to know who they are talking to.
struct Link {
    server: RustConnection,
    window: Window,
    atoms: Atoms,
}

/// Like `DefaultStream::connect`, but doesn't wait longer than a desktop may take.
fn open_stream(place: &ConnectAddress) -> io::Result<(DefaultStream, (Family, Vec<u8>))> {
    match place {
        ConnectAddress::Socket(path) => DefaultStream::from_unix_stream(reach(path.as_ref())?),
        ConnectAddress::Hostname(host, port) => {
            let mut result = Err(io::ErrorKind::NotFound.into());
            for address in (*host, *port).to_socket_addrs()? {
                result = TcpStream::connect_timeout(&address, ANSWER);
                if result.is_ok() {
                    break;
                }
            }
            DefaultStream::from_tcp_stream(result?)
        }
        _ => Err(io::ErrorKind::Unsupported.into()),
    }
}

impl Link {
    fn open(address: &Address) -> Result<Self> {
        let display = parse_display(Some(&address.display))?;
        let mut streams = display
            .connect_instruction()
            .filter_map(|place| open_stream(&place).ok());
        let (stream, (family, host)) = streams.next().context("nothing answers there")?;
        let authority = address.authority.as_deref();
        let cookie = authority
            .and_then(|file| read_cookie(file, family, &host, display.display))
            .unwrap_or_default();
        let name = if cookie.is_empty() { "" } else { COOKIE };
        let screen = usize::from(display.screen);
        // Its own, because the stream is closed early if connecting fails.
        let socket = stream.as_fd().try_clone_to_owned()?;
        limited(socket.as_raw_fd(), || {
            let name = name.into();
            let server =
                RustConnection::connect_to_stream_with_auth_info(stream, screen, name, cookie)?;
            Self::new(server, screen)
        })
    }

    fn new(server: RustConnection, screen: usize) -> Result<Self> {
        let window = server.generate_id()?;
        server
            .create_window(
                COPY_DEPTH_FROM_PARENT,
                window,
                server.setup().roots[screen].root,
                0,
                0,
                1,
                1,
                0,
                WindowClass::INPUT_ONLY,
                COPY_FROM_PARENT,
                &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
            )?
            .check()?;
        let atoms = Atoms::new(&server)?.reply()?;
        Ok(Self {
            server,
            window,
            atoms,
        })
    }

    /// Everything that waits for the server goes through this.
    fn ask<T>(&self, question: impl FnOnce(&RustConnection) -> Result<T>) -> Result<T> {
        let socket = self.server.stream().as_raw_fd();
        limited(socket, || question(&self.server))
    }

    fn atom(&self, name: &str) -> Result<Atom> {
        self.ask(|server| Ok(server.intern_atom(false, name.as_bytes())?.reply()?.atom))
    }

    fn owner(&self) -> Result<Window> {
        let clipboard = self.atoms.CLIPBOARD;
        self.ask(|server| Ok(server.get_selection_owner(clipboard)?.reply()?.owner))
    }
}

impl X11 {
    pub fn connect(address: Address) -> Result<Self> {
        let link = Link::open(&address)?;
        let every_change = SelectionEventMask::SET_SELECTION_OWNER
            | SelectionEventMask::SELECTION_WINDOW_DESTROY
            | SelectionEventMask::SELECTION_CLIENT_CLOSE;
        let clipboard = link.atoms.CLIPBOARD;
        link.ask(|server| {
            xfixes::query_version(server, 5, 0)?.reply()?;
            let window = link.window;
            xfixes::select_selection_input(server, window, clipboard, every_change)?.check()?;
            Ok(())
        })?;
        Ok(Self {
            address,
            link,
            changes: 0,
            requests: 0,
            owner: None,
        })
    }

    /// The next event, except for changes of the clipboard, which are counted.
    fn next_event(&mut self) -> Result<Option<Event>> {
        while let Some(event) = self.link.server.poll_for_event()? {
            match event {
                Event::XfixesSelectionNotify(_) => self.changes += 1,
                event => return Ok(Some(event)),
            }
        }
        Ok(None)
    }

    fn wait_until<T>(&mut self, find: impl Fn(Event) -> Option<T>) -> Result<T> {
        self.link.server.flush()?;
        let start = Instant::now();
        loop {
            while let Some(event) = self.next_event()? {
                if let Some(found) = find(event) {
                    return Ok(found);
                }
            }
            // Other events must not keep this going forever.
            ensure!(start.elapsed() < ANSWER, "it takes too long to read");
            wait_for(self.link.server.stream())?;
        }
    }

    /// Asks the program that owns the clipboard for its content as one type.
    fn fetch(&mut self, target: Atom) -> Result<Vec<u8>> {
        self.requests = self.requests.wrapping_add(1);
        let property = self.link.atom(&format!("BEAM_{}", self.requests))?;
        let Link { window, atoms, .. } = self.link;
        self.link.server.convert_selection(
            window,
            atoms.CLIPBOARD,
            target,
            property,
            CURRENT_TIME,
        )?;
        let is_there = self.wait_until(|event| match event {
            Event::SelectionNotify(event) if event.target == target => match event.property {
                NONE => Some(false),
                other => (other == property).then_some(true),
            },
            _ => None,
        })?;
        ensure!(
            is_there,
            "the program it was copied in doesn't hand it over"
        );
        let (kind, mut data) = self.take(property)?;
        if kind != atoms.INCR {
            return Ok(data);
        }
        data.clear();
        // Taking a piece away asks for the next one. The last one is empty.
        loop {
            self.wait_until(|event| match event {
                Event::PropertyNotify(event) => {
                    (event.atom == property && event.state == Property::NEW_VALUE).then_some(())
                }
                _ => None,
            })?;
            let (_, piece) = self.take(property)?;
            if piece.is_empty() {
                return Ok(data);
            }
            data.extend(piece);
        }
    }

    /// Reads and removes something that was handed over. Returns its type too.
    fn take(&self, property: Atom) -> Result<(Atom, Vec<u8>)> {
        let (window, any) = (self.link.window, AtomEnum::ANY);
        self.link.ask(|server| {
            let reply = server.get_property(true, window, property, any, 0, u32::MAX)?;
            let reply = reply.reply()?;
            Ok((reply.type_, reply.value))
        })
    }
}

impl Desktop for X11 {
    fn changes(&mut self) -> Result<i64> {
        // Everything that happened before the answer is known after it.
        self.link
            .ask(|server| Ok(server.get_input_focus()?.reply()?))?;
        while self.next_event()?.is_some() {}
        Ok(std::mem::take(&mut self.changes))
    }

    fn types(&mut self) -> Result<Vec<String>> {
        if self.link.owner()? == NONE {
            return Ok(Vec::new());
        }
        let atoms = self.fetch(self.link.atoms.TARGETS)?;
        let (atoms, _) = atoms.as_chunks::<4>();
        self.link.ask(|server| {
            let names = atoms.iter().filter_map(|atom| {
                let name = server.get_atom_name(Atom::from_ne_bytes(*atom)).ok()?;
                Some(String::from_utf8_lossy(&name.reply().ok()?.name).into_owned())
            });
            Ok(names.collect())
        })
    }

    fn get(&mut self, kind: &str) -> Result<Vec<u8>> {
        let target = self.link.atom(kind)?;
        self.fetch(target)
    }

    fn offer(&mut self, offers: Offers) -> Result<()> {
        if let Some(owner) = &self.owner
            && owner.offer(&offers).is_ok()
        {
            return Ok(());
        }
        self.owner
            .insert(Owner::start(&self.address)?)
            .offer(&offers)
    }
}

type Content = Vec<(Atom, Arc<Vec<u8>>)>;

/// Owns the clipboard while something of beam's is on it.
struct Owner {
    link: Arc<Link>,
    /// Empty if another program owns the clipboard.
    content: Arc<Mutex<Content>>,
}

fn lock(content: &Mutex<Content>) -> MutexGuard<'_, Content> {
    content.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Owner {
    fn start(address: &Address) -> Result<Self> {
        let link = Arc::new(Link::open(address)?);
        let content = Arc::default();
        let mut server = Server {
            link: link.clone(),
            content: Arc::clone(&content),
            transfers: HashMap::new(),
        };
        // It ends with the desktop session.
        thread::spawn(move || {
            while let Ok(event) = server.next_event() {
                if server.handle(event).is_err() {
                    break;
                }
            }
        });
        Ok(Self { link, content })
    }

    fn offer(&self, offers: &Offers) -> Result<()> {
        let new = offers
            .iter()
            .map(|(name, data)| Ok((self.link.atom(name)?, data.clone())))
            .collect::<Result<_>>()?;
        // Nobody gets an answer until the new content is there.
        let mut content = lock(&self.content);
        let Link {
            server,
            window,
            atoms,
        } = &*self.link;
        server.set_selection_owner(*window, atoms.CLIPBOARD, CURRENT_TIME)?;
        if self.link.owner()? != *window {
            bail!("another program took the clipboard");
        }
        *content = new;
        Ok(())
    }
}

/// Answers programs that paste what beam put on the clipboard.
struct Server {
    link: Arc<Link>,
    content: Arc<Mutex<Content>>,
    /// Large content on its way, by the window and property where the next piece goes.
    transfers: HashMap<(Window, Atom), Transfer>,
}

struct Transfer {
    kind: Atom,
    data: Arc<Vec<u8>>,
    sent: usize,
    at: Instant,
}

impl Server {
    fn next_event(&mut self) -> Result<Event, ConnectionError> {
        let server = &self.link.server;
        while !self.transfers.is_empty() {
            if let Some(event) = server.poll_for_event()? {
                return Ok(event);
            }
            // It gives up after a while. If the connection ended, the next look says so.
            let _ = wait_for(server.stream());
            self.transfers
                .retain(|_, transfer| transfer.at.elapsed() < ABANDONED);
        }
        server.wait_for_event()
    }

    /// Only fails if the connection does. Errors about windows that are gone arrive as events.
    fn handle(&mut self, event: Event) -> Result<()> {
        match event {
            Event::SelectionRequest(request) => self.answer(&request)?,
            Event::SelectionClear(_) => {
                let mut content = lock(&self.content);
                // beam can have put something else there in the meantime.
                if self.link.owner()? != self.link.window {
                    content.clear();
                }
            }
            Event::PropertyNotify(event) if event.state == Property::DELETE => {
                self.send_piece(&event)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn answer(&mut self, request: &SelectionRequestEvent) -> Result<(), ConnectionError> {
        let Link { server, atoms, .. } = &*self.link;
        let (window, kind) = (request.requestor, request.target);
        // Very old programs don't name a property.
        let property = match request.property {
            NONE => kind,
            property => property,
        };
        let content = lock(&self.content).clone();
        let data = content.iter().find(|(offered, _)| *offered == kind);
        let replace = PropMode::REPLACE;
        let mut answered = property;
        if kind == atoms.TARGETS {
            let mut kinds = vec![atoms.TARGETS];
            kinds.extend(content.iter().map(|(kind, _)| kind));
            server.change_property32(replace, window, property, AtomEnum::ATOM, &kinds)?;
        } else if let Some((_, data)) = data {
            if data.len() <= PIECE {
                server.change_property8(replace, window, property, kind, data)?;
            } else {
                let notice =
                    ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE);
                server.change_window_attributes(window, &notice)?;
                let size = [data.len() as u32];
                server.change_property32(replace, window, property, atoms.INCR, &size)?;
                let transfer = Transfer {
                    kind,
                    data: data.clone(),
                    sent: 0,
                    at: Instant::now(),
                };
                self.transfers.insert((window, property), transfer);
            }
        } else {
            answered = NONE;
        }
        let answer = SelectionNotifyEvent {
            response_type: SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: request.time,
            requestor: window,
            selection: request.selection,
            target: kind,
            property: answered,
        };
        server.send_event(false, window, EventMask::NO_EVENT, answer)?;
        server.flush()
    }

    /// Sends the next piece after the last one was taken away.
    fn send_piece(&mut self, taken: &PropertyNotifyEvent) -> Result<(), ConnectionError> {
        let key = (taken.window, taken.atom);
        let Some(transfer) = self.transfers.get_mut(&key) else {
            return Ok(());
        };
        let end = transfer.data.len().min(transfer.sent + PIECE);
        let piece = &transfer.data[transfer.sent..end];
        let server = &self.link.server;
        server.change_property8(PropMode::REPLACE, key.0, key.1, transfer.kind, piece)?;
        transfer.at = Instant::now();
        transfer.sent = end;
        if piece.is_empty() {
            self.transfers.remove(&key);
        }
        server.flush()
    }
}

/// The only kind of password for a display that is in common use.
const COOKIE: &str = "MIT-MAGIC-COOKIE-1";

/// Finds the password for a display in a file like `~/.Xauthority`. The library would only look for
/// it where the environment of beam says, but the desktop can have started later.
fn read_cookie(file: &Path, family: Family, host: &[u8], display: u16) -> Option<Vec<u8>> {
    let file = fs::read(file).ok()?;
    let display = display.to_string();
    let mut rest = &file[..];
    while let Some(((kind, [address, number, name, cookie]), after)) = read_entry(rest) {
        rest = after;
        // The file can be shared with other computers.
        let is_host = kind == Family::WILD || (kind == family && address == host);
        let is_display = number.is_empty() || number == display.as_bytes();
        if is_host && is_display && name == COOKIE.as_bytes() {
            return Some(cookie.to_vec());
        }
    }
    None
}

/// The kind of address, then the address, the display number, and the name and value of the
/// password.
type Entry<'a> = (Family, [&'a [u8]; 4]);

/// The first entry of the file, and what comes after it.
fn read_entry(data: &[u8]) -> Option<(Entry<'_>, &[u8])> {
    let (family, mut rest) = data.split_first_chunk::<2>()?;
    let mut fields = [&[][..]; 4];
    for field in &mut fields {
        let (size, after) = rest.split_first_chunk::<2>()?;
        (*field, rest) = after.split_at_checked(u16::from_be_bytes(*size).into())?;
    }
    Some(((u16::from_be_bytes(*family).into(), fields), rest))
}

#[cfg(test)]
mod tests {
    use super::super::tests::{Kind, Screen, until};
    use super::*;

    #[test]
    fn the_password_of_this_display_is_found() {
        let entry = |family: u16, address: &[u8], number: &str, name: &str, cookie: &str| {
            let mut entry = family.to_be_bytes().to_vec();
            for field in [
                address,
                number.as_bytes(),
                name.as_bytes(),
                cookie.as_bytes(),
            ] {
                entry.extend((field.len() as u16).to_be_bytes());
                entry.extend(field);
            }
            entry
        };
        let file = tempfile::NamedTempFile::new().unwrap();
        let find = |entries: &[Vec<u8>], family, host: &[u8], display| {
            fs::write(file.path(), entries.concat()).unwrap();
            let cookie = read_cookie(file.path(), family, host, display);
            cookie.map(|cookie| String::from_utf8(cookie).unwrap())
        };
        let (local, remote) = (Family::LOCAL, Family::INTERNET);
        let address = [10, 0, 0, 2];
        let entries = [
            entry(256, b"elsewhere", "1", COOKIE, "theirs"),
            entry(256, b"here", "1", "OTHER-1", "other kind"),
            entry(256, b"here", "1", COOKIE, "ours"),
            entry(0, &address, "1", COOKIE, "remote"),
            entry(65535, b"", "", COOKIE, "any"),
        ];
        assert_eq!(find(&entries, local, b"here", 1).as_deref(), Some("ours"));
        let found = find(&entries, remote, &address, 1);
        assert_eq!(found.as_deref(), Some("remote"));
        assert_eq!(find(&entries, local, b"here", 2).as_deref(), Some("any"));
        assert_eq!(find(&entries[..2], local, b"here", 1), None);
        assert_eq!(find(&[b"\x01\0\0".to_vec()], local, b"here", 1), None);
        let missing = Path::new("/no/such/file");
        assert_eq!(read_cookie(missing, local, b"here", 1), None);
    }

    #[test]
    fn content_is_forgotten_when_the_program_that_pastes_it_stops_in_the_middle() {
        let screen = Screen::start(Kind::X11);
        let connect = || X11::connect(screen.session().x11.unwrap()).unwrap();
        let mut owner = connect();
        let data = Arc::new(vec![b'x'; 3 * PIECE]);
        owner.offer(vec![("text/plain", data.clone())]).unwrap();

        let mut other = connect();
        let target = other.link.atom("text/plain").unwrap();
        let Link { window, atoms, .. } = other.link;
        let server = &other.link.server;
        let convert =
            server.convert_selection(window, atoms.CLIPBOARD, target, target, CURRENT_TIME);
        convert.unwrap();
        let begun = other.wait_until(|event| match event {
            Event::SelectionNotify(event) => Some(event.property == target),
            _ => None,
        });
        assert!(begun.unwrap());
        owner.offer(vec![("text/plain", Arc::default())]).unwrap();
        assert_eq!(Arc::strong_count(&data), 2, "still on its way");
        // Its window stays open.
        until("cleanup", || Arc::strong_count(&data) == 1);
        drop(other);
    }
}

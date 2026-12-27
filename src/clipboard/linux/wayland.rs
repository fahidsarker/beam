//! The clipboard of a Wayland desktop. Only programs with a window may use it, unless the desktop
//! has the "data control" protocol. There are two versions of that, which work the same.
//!
//! One connection watches and reads the clipboard. A second one, with its own thread, hands out what
//! beam put there.

use std::fs::File;
use std::io::{PipeReader, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::thread;

use anyhow::Result;
use wayland_client::Connection;

use super::{Desktop, Offers, limited, reach, wait_for};

pub struct Wayland {
    path: PathBuf,
    /// Where the watcher is connected.
    socket: UnixStream,
    watcher: Box<dyn Watcher>,
    /// Set once beam put something on the clipboard.
    owner: Option<Box<dyn Owner>>,
}

/// Sees what is on the clipboard.
trait Watcher: Send {
    fn changes(&mut self) -> Result<i64>;
    fn types(&self) -> Vec<String>;
    fn get(&self, kind: &str) -> Result<Vec<u8>>;
    /// Uses the same protocol.
    fn start_owner(&self, connection: Connection) -> Result<Box<dyn Owner>>;
}

/// Owns the clipboard while something of beam's is on it.
trait Owner: Send {
    fn offer(&self, offers: Offers) -> Result<()>;
}

impl Wayland {
    /// Returns `None` if the desktop doesn't let programs like beam use the clipboard.
    pub fn connect(path: &Path) -> Result<Option<Self>> {
        for connect in [ext::watch, wlr::watch] {
            let (socket, watcher) = open(path, connect)?;
            if let Some(watcher) = watcher {
                return Ok(Some(Self {
                    path: path.to_owned(),
                    socket,
                    watcher,
                    owner: None,
                }));
            }
        }
        Ok(None)
    }
}

impl Desktop for Wayland {
    fn changes(&mut self) -> Result<i64> {
        limited(self.socket.as_raw_fd(), || self.watcher.changes())
    }

    fn types(&mut self) -> Result<Vec<String>> {
        Ok(self.watcher.types())
    }

    fn get(&mut self, kind: &str) -> Result<Vec<u8>> {
        self.watcher.get(kind)
    }

    fn offer(&mut self, offers: Offers) -> Result<()> {
        if let Some(owner) = &self.owner
            && owner.offer(offers.clone()).is_ok()
        {
            return Ok(());
        }
        let (_, owner) = open(&self.path, |connection| {
            self.watcher.start_owner(connection)
        })?;
        self.owner.insert(owner).offer(offers)
    }
}

/// Connects, and lets `begin` do what comes first. Returns the socket too.
fn open<T>(path: &Path, begin: impl FnOnce(Connection) -> Result<T>) -> Result<(UnixStream, T)> {
    let socket = reach(path)?;
    let connection = Connection::from_socket(socket.try_clone()?)?;
    let begun = limited(socket.as_raw_fd(), || begin(connection))?;
    Ok((socket, begun))
}

/// The types that something on the clipboard has. They arrive one by one.
#[derive(Default)]
struct Types(Mutex<Vec<String>>);

impl Types {
    fn add(&self, kind: String) {
        let mut types = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        types.push(kind);
    }

    fn list(&self) -> Vec<String> {
        let types = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        types.clone()
    }
}

fn read_all(mut pipe: PipeReader) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    let mut buffer = vec![0; 65_536];
    loop {
        wait_for(&pipe)?;
        match pipe.read(&mut buffer)? {
            0 => return Ok(data),
            count => data.extend(&buffer[..count]),
        }
    }
}

/// Hands over content to a program that pastes it. It can be slow, so this doesn't wait for it.
fn hand_over(offers: &Offers, kind: &str, to: OwnedFd) {
    let Some((_, data)) = offers.iter().find(|(name, _)| *name == kind) else {
        return;
    };
    let data = data.clone();
    // SAFETY: the file is open. Some programs share a pipe that doesn't wait, but this can.
    unsafe { libc::fcntl(to.as_raw_fd(), libc::F_SETFL, 0) };
    thread::spawn(move || {
        // It fails if the other program changes its mind.
        let _ = File::from(to).write_all(&data);
    });
}

/// Both versions of the protocol have the same requests and events, but nothing in common that code
/// could use for both.
macro_rules! data_control {
    (
        $name:ident, $($path:ident)::+,
        $manager:ident::$Manager:ident, $device:ident::$Device:ident,
        $offer:ident::$Offer:ident, $source:ident::$Source:ident
    ) => {
        mod $name {
            use std::io::pipe;
            use std::os::fd::AsFd;
            use std::sync::mpsc::{Sender, channel};
            use std::thread;

            use anyhow::{Context, Result, ensure};
            use $($path)::+::$device::{
                $Device as Device, EVT_DATA_OFFER_OPCODE, Event as DeviceEvent,
            };
            use $($path)::+::$manager::$Manager as Manager;
            use $($path)::+::$offer::{$Offer as Offer, Event as OfferEvent};
            use $($path)::+::$source::{$Source as Source, Event as SourceEvent};
            use wayland_client::globals::{BindError, GlobalListContents, registry_queue_init};
            use wayland_client::protocol::wl_callback::{self, WlCallback};
            use wayland_client::protocol::wl_registry::{self, WlRegistry};
            use wayland_client::protocol::wl_seat::WlSeat;
            use wayland_client::{
                Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop,
                event_created_child,
            };

            use super::super::{ANSWER, Offers};
            use super::{Types, hand_over, read_all};

            #[derive(Default)]
            struct State {
                content: Option<Offer>,
                changes: i64,
                /// The desktop took the clipboard away from beam.
                is_over: bool,
            }

            impl Dispatch<WlRegistry, GlobalListContents> for State {
                fn event(
                    _: &mut Self,
                    _: &WlRegistry,
                    _: wl_registry::Event,
                    _: &GlobalListContents,
                    _: &Connection,
                    _: &QueueHandle<Self>,
                ) {
                }
            }

            delegate_noop!(State: ignore WlSeat);
            delegate_noop!(State: ignore Manager);

            impl Dispatch<Device, ()> for State {
                fn event(
                    state: &mut Self,
                    _: &Device,
                    event: DeviceEvent,
                    (): &(),
                    _: &Connection,
                    _: &QueueHandle<Self>,
                ) {
                    match event {
                        DeviceEvent::Selection { id } => {
                            state.changes += 1;
                            if let Some(before) = std::mem::replace(&mut state.content, id) {
                                before.destroy();
                            }
                        }
                        // What is selected with the mouse is not for beam.
                        DeviceEvent::PrimarySelection { id: Some(offer) } => offer.destroy(),
                        DeviceEvent::Finished => state.is_over = true,
                        _ => {}
                    }
                }

                event_created_child!(State, Device, [
                    EVT_DATA_OFFER_OPCODE => (Offer, Types::default()),
                ]);
            }

            impl Dispatch<Offer, Types> for State {
                fn event(
                    _: &mut Self,
                    _: &Offer,
                    event: OfferEvent,
                    types: &Types,
                    _: &Connection,
                    _: &QueueHandle<Self>,
                ) {
                    if let OfferEvent::Offer { mime_type } = event {
                        types.add(mime_type);
                    }
                }
            }

            impl Dispatch<Source, Offers> for State {
                fn event(
                    _: &mut Self,
                    source: &Source,
                    event: SourceEvent,
                    offers: &Offers,
                    _: &Connection,
                    _: &QueueHandle<Self>,
                ) {
                    match event {
                        SourceEvent::Send { mime_type, fd } => hand_over(offers, &mime_type, fd),
                        // Another program copied something.
                        SourceEvent::Cancelled => source.destroy(),
                        _ => {}
                    }
                }
            }

            impl Dispatch<WlCallback, Sender<()>> for State {
                fn event(
                    _: &mut Self,
                    _: &WlCallback,
                    _: wl_callback::Event,
                    answer: &Sender<()>,
                    _: &Connection,
                    _: &QueueHandle<Self>,
                ) {
                    // Nobody may be waiting any more.
                    let _ = answer.send(());
                }
            }

            struct Link {
                connection: Connection,
                queue: EventQueue<State>,
                state: State,
                manager: Manager,
                device: Device,
            }

            fn link(connection: Connection) -> Result<Option<Link>> {
                let (globals, mut queue) = registry_queue_init::<State>(&connection)?;
                let handle = queue.handle();
                let manager: Manager = match globals.bind(&handle, 1..=1, ()) {
                    Err(BindError::NotPresent) => return Ok(None),
                    manager => manager?,
                };
                let seat: WlSeat = globals.bind(&handle, 1..=1, ())?;
                let device = manager.get_data_device(&seat, &handle, ());
                let mut state = State::default();
                // The desktop starts by saying what is on the clipboard now.
                queue.roundtrip(&mut state)?;
                state.changes = 0;
                Ok(Some(Link {
                    connection,
                    queue,
                    state,
                    manager,
                    device,
                }))
            }

            pub fn watch(connection: Connection) -> Result<Option<Box<dyn super::Watcher>>> {
                Ok(link(connection)?.map(|link| Box::new(link) as _))
            }

            impl super::Watcher for Link {
                fn changes(&mut self) -> Result<i64> {
                    self.queue.roundtrip(&mut self.state)?;
                    ensure!(!self.state.is_over, "it can't be used any more");
                    Ok(std::mem::take(&mut self.state.changes))
                }

                fn types(&self) -> Vec<String> {
                    let types = self.state.content.as_ref().and_then(Proxy::data::<Types>);
                    types.map_or(Vec::new(), Types::list)
                }

                fn get(&self, kind: &str) -> Result<Vec<u8>> {
                    let content = self.state.content.as_ref().context("it is gone")?;
                    let (reader, writer) = pipe()?;
                    content.receive(kind.to_owned(), writer.as_fd());
                    self.connection.flush()?;
                    // The end is only seen once nobody can write any more.
                    drop(writer);
                    read_all(reader)
                }

                fn start_owner(&self, connection: Connection) -> Result<Box<dyn super::Owner>> {
                    let link = link(connection)?.context("it can't be used any more")?;
                    let (mut queue, mut state) = (link.queue, link.state);
                    let owner = Owner {
                        connection: link.connection,
                        handle: queue.handle(),
                        manager: link.manager,
                        device: link.device,
                    };
                    // It ends with the desktop session.
                    thread::spawn(move || {
                        while !state.is_over && queue.blocking_dispatch(&mut state).is_ok() {}
                    });
                    Ok(Box::new(owner))
                }
            }

            struct Owner {
                connection: Connection,
                handle: QueueHandle<State>,
                manager: Manager,
                device: Device,
            }

            impl super::Owner for Owner {
                fn offer(&self, offers: Offers) -> Result<()> {
                    let types: Vec<_> = offers.iter().map(|(name, _)| *name).collect();
                    let source = self.manager.create_data_source(&self.handle, offers);
                    for name in types {
                        source.offer(name.to_owned());
                    }
                    self.device.set_selection(Some(&source));
                    // Once this is answered, the watcher sees the change. Only the thread may
                    // read the answer: with two readers, one could wait forever for what the
                    // other one got.
                    let (answer, answered) = channel();
                    self.connection.display().sync(&self.handle, answer);
                    self.connection.flush()?;
                    answered
                        .recv_timeout(ANSWER)
                        .context("the desktop doesn't answer")
                }
            }
        }
    };
}

data_control!(
    ext,
    wayland_protocols::ext::data_control::v1::client,
    ext_data_control_manager_v1::ExtDataControlManagerV1,
    ext_data_control_device_v1::ExtDataControlDeviceV1,
    ext_data_control_offer_v1::ExtDataControlOfferV1,
    ext_data_control_source_v1::ExtDataControlSourceV1
);

data_control!(
    wlr,
    wayland_protocols_wlr::data_control::v1::client,
    zwlr_data_control_manager_v1::ZwlrDataControlManagerV1,
    zwlr_data_control_device_v1::ZwlrDataControlDeviceV1,
    zwlr_data_control_offer_v1::ZwlrDataControlOfferV1,
    zwlr_data_control_source_v1::ZwlrDataControlSourceV1
);

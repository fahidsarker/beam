//! Mounts: folders that the peers chosen with `beam serve` may use.

use std::collections::HashMap;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::ops::Range;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock, RwLockReadGuard};
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::Result;
use tokio::time::sleep;

use crate::config::{Config, Home, Mount};
use crate::content::archive::Archive;
use crate::content::files::TEMPORARY;
use crate::db::Peer;
use crate::node::Node;
use crate::protocol::{Entry, EntryKind, FileProblem, Listing, Opened, PIECE};
use crate::util::random;

/// The most entries of a folder that are listed, and how many bytes they may take.
const MAX_ENTRIES: usize = if cfg!(test) { 1000 } else { 100_000 };
pub const MAX_LISTING: usize = 32 << 20;

/// How long a download stays open after its last piece.
const DOWNLOAD_LIFETIME: Duration = Duration::from_secs(10 * 60);
/// How many downloads a peer can have open.
const MAX_DOWNLOADS: usize = 4;

pub struct Serving {
    home: Home,
    node: Arc<Node>,
    mounts: Mutex<Vec<Mount>>,
    /// Reading files shares this, and changing them takes it alone. A path is checked and used while
    /// holding it, so that no peer can put a link in between. It is never held while waiting for the
    /// network.
    disk: RwLock<()>,
    downloads: Mutex<HashMap<String, Arc<Download>>>,
}

/// A file or folder that a peer is downloading.
struct Download {
    peer: i64,
    mount: Mount,
    root: PathBuf,
    archive: Archive,
    /// Why the rest can't be read, if so.
    problem: OnceLock<FileProblem>,
    used: Mutex<Used>,
}

/// Sorted by what can be closed first.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Used {
    /// Whether the end was not read yet.
    unfinished: bool,
    at: Instant,
}

impl Download {
    fn used(&self) -> MutexGuard<'_, Used> {
        self.used.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Something in a mount.
struct Place {
    mount: Mount,
    /// The real folder of the mount.
    root: PathBuf,
    /// Where it really is, which is always inside the root.
    path: PathBuf,
    /// Its own name, or that of the mount.
    name: String,
}

impl Serving {
    pub fn new(home: &Home, node: Arc<Node>) -> Self {
        Self {
            home: home.clone(),
            mounts: Mutex::new(node.config.mounts.clone()),
            node,
            disk: RwLock::default(),
            downloads: Mutex::default(),
        }
    }

    /// Uses the mounts that are in the settings now.
    pub fn reload(&self) -> Result<()> {
        *self.locked_mounts() = Config::load(&self.home)?.mounts;
        Ok(())
    }

    pub fn mounts(&self) -> Vec<Mount> {
        self.locked_mounts().clone()
    }

    fn locked_mounts(&self) -> MutexGuard<'_, Vec<Mount>> {
        self.mounts.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn reading(&self) -> RwLockReadGuard<'_, ()> {
        self.disk.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn downloads(&self) -> MutexGuard<'_, HashMap<String, Arc<Download>>> {
        self.downloads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Checked for every request, so that `beam serve off` applies at once.
    fn check_access(&self, peer: &Peer) -> Result<(), FileProblem> {
        if !self.node.config.encryption {
            return Err(FileProblem::EncryptionOff);
        }
        match self.node.db.is_served(peer.id) {
            Ok(true) => Ok(()),
            Ok(false) => Err(FileProblem::NotServed),
            Err(error) => {
                tracing::error!("can't look up who has access: {error:#}");
                Err(FileProblem::Failed)
            }
        }
    }

    fn find(&self, own: &Own, path: &str) -> Result<Place, FileProblem> {
        let (name, inside) = match path.split_once('/') {
            Some((name, inside)) => (name, Some(inside)),
            None => (path, None),
        };
        let mounts = self.mounts();
        let mount = mounts.into_iter().find(|mount| mount.name == name);
        let mount = mount.ok_or(FileProblem::NoMount)?;
        let is_plain = |part| {
            let mut parts = Path::new(part).components();
            matches!(
                (parts.next(), parts.next()),
                (Some(Component::Normal(_)), None)
            )
        };
        if !inside.is_none_or(|inside| inside.split('/').all(is_plain)) {
            return Err(FileProblem::Outside);
        }
        let root = mount_root(&mount)?;
        // The last part, which can be the name of the mount.
        let name = path.rsplit('/').next().unwrap_or(path);
        let path =
            check(own, &root, &root.join(inside.unwrap_or_default())).map_err(|problem| {
                match problem {
                    FileProblem::Unreadable(reason) => {
                        FileProblem::Unreadable(format!("can't read {path}: {reason}"))
                    }
                    problem => problem,
                }
            })?;
        Ok(Place {
            name: name.into(),
            mount,
            root,
            path,
        })
    }

    /// Lists a folder, or the mounts. The entries are JSON, one per line.
    pub fn list(&self, peer: &Peer, path: &str) -> Result<(Listing, Vec<u8>), FileProblem> {
        self.check_access(peer)?;
        let _reading = self.reading();
        let own = Own::of(&self.home);
        let mut lines = Vec::new();
        let mut add = |entry: &Entry| {
            serde_json::to_writer(&mut lines, entry)
                .expect("entries can always be written as JSON");
            lines.push(b'\n');
            lines.len()
        };
        if path.is_empty() {
            for mount in self.mounts() {
                add(&describe_mount(&own, mount));
            }
            return Ok((Listing { cut: false }, lines));
        }
        let place = self.find(&own, path)?;
        let entries = fs::read_dir(&place.path).map_err(|error| match error.kind() {
            ErrorKind::NotADirectory => FileProblem::NotAFolder,
            _ => FileProblem::Unreadable(format!("can't read {path}: {error}")),
        })?;
        let mut count = 0;
        for entry in entries.flatten() {
            let path = entry.path();
            // It may be gone already.
            let Ok(details) = fs::symlink_metadata(&path) else {
                continue;
            };
            if own.hides(&path, &details) {
                continue;
            }
            if count == MAX_ENTRIES {
                return Ok((Listing { cut: true }, lines));
            }
            count += 1;
            let kind = kind(&details);
            let name = entry.file_name();
            // Otherwise a request can't name it.
            let is_text = name.to_str().is_some();
            let can_open = is_text
                && match kind {
                    EntryKind::Folder | EntryKind::File => true,
                    EntryKind::Link => check(&own, &place.root, &path).is_ok(),
                    EntryKind::Other => false,
                };
            let name = name.to_string_lossy().into_owned();
            if add(&describe(name, &details, can_open)) > MAX_LISTING - MAX_ENTRY {
                return Ok((Listing { cut: true }, lines));
            }
        }
        Ok((Listing { cut: false }, lines))
    }

    /// Prepares a download. The files in it are read later, and have to stay the same until then.
    pub fn open(&self, peer: &Peer, path: &str) -> Result<Opened, FileProblem> {
        self.check_access(peer)?;
        let _reading = self.reading();
        let own = Own::of(&self.home);
        let place = self.find(&own, path)?;
        let is_hidden = |path: &Path, details: &Metadata| own.hides(path, details);
        let name = place.name.clone().into();
        let archive = Archive::for_peer(&place.path, name, &is_hidden)
            .map_err(|error| unreadable(&place.mount, &place.root, &error))?;
        if archive.is_empty() {
            return Err(FileProblem::Unsupported);
        }
        let opened = Opened {
            id: hex::encode(random::<16>()),
            part: archive.part(),
            length: archive.length(),
            is_folder: place.path.is_dir(),
            left_out: archive.left_out.len() as u64,
        };
        let download = Download {
            peer: peer.id,
            mount: place.mount,
            root: place.root,
            archive,
            problem: OnceLock::new(),
            used: Mutex::new(Used {
                unfinished: true,
                at: Instant::now(),
            }),
        };
        let mut downloads = self.downloads();
        let theirs = || downloads.iter().filter(|(_, open)| open.peer == peer.id);
        if theirs().count() >= MAX_DOWNLOADS {
            let first = theirs().min_by_key(|(_, open)| *open.used());
            if let Some(id) = first.map(|(id, _)| id.clone()) {
                downloads.remove(&id);
            }
        }
        downloads.insert(opened.id.clone(), Arc::new(download));
        Ok(opened)
    }

    /// Finds the next piece of a download.
    pub fn read(
        self: &Arc<Self>,
        peer: &Peer,
        id: &str,
        position: u64,
    ) -> Result<Piece, FileProblem> {
        self.check_access(peer)?;
        let download = self.downloads().get(id).cloned();
        let download = download
            .filter(|download| download.peer == peer.id)
            .ok_or(FileProblem::Interrupted)?;
        let is_there = |mount: &Mount| {
            (&mount.name, &mount.folder) == (&download.mount.name, &download.mount.folder)
        };
        if !self.locked_mounts().iter().any(is_there) {
            return Err(FileProblem::NoMount);
        }
        if let Some(problem) = download.problem.get() {
            return Err(problem.clone());
        }
        download.used().at = Instant::now();
        let length = download.archive.length();
        let start = position.min(length);
        Ok(Piece {
            range: start..length.min(start.saturating_add(PIECE)),
            download,
            serving: self.clone(),
        })
    }

    /// Closes the downloads that nobody continued.
    pub async fn close_old(self: Arc<Self>) -> Result<()> {
        loop {
            sleep(DOWNLOAD_LIFETIME / 10).await;
            self.downloads()
                .retain(|_, download| download.used().at.elapsed() < DOWNLOAD_LIFETIME);
        }
    }

    /// Opens a file of a download. Since it was listed, a link may have taken its place, or that of a
    /// folder around it.
    fn open_file(&self, root: &Path, path: &Path) -> io::Result<File> {
        let _reading = self.reading();
        match check(&Own::of(&self.home), root, path) {
            Ok(real) if real == path => OpenOptions::new()
                .read(true)
                // Never waits for a program at the other end of a pipe.
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path),
            _ => Err(ErrorKind::NotFound.into()),
        }
    }
}

/// Up to 32MB of a download.
pub struct Piece {
    serving: Arc<Serving>,
    download: Arc<Download>,
    range: Range<u64>,
}

impl Piece {
    /// Writes it, reading the files only now. Has to be called from blocking code.
    pub fn write(self, out: &mut dyn Write) -> Result<()> {
        let Self {
            serving,
            download,
            range,
        } = self;
        let is_last = range.end == download.archive.length();
        let open = |path: &Path| serving.open_file(&download.root, path);
        let written = download
            .archive
            .write_with(range, out, &AtomicU64::new(0), open);
        if let Err(error) = &written {
            let cause = error.downcast_ref().map(io::Error::kind);
            // Otherwise only the connection broke, and the peer can try again.
            if cause != Some(ErrorKind::BrokenPipe) {
                let problem = unreadable(&download.mount, &download.root, error);
                let _ = download.problem.set(problem);
            }
        }
        let mut used = download.used();
        used.at = Instant::now();
        used.unfinished &= written.is_err() || !is_last;
        written
    }
}

/// More than one entry of a listing can take.
const MAX_ENTRY: usize = 4 * 1024;

/// What no peer may see or reach, whichever way leads there: beam's own folder, which has its key,
/// and its settings file.
struct Own(Vec<(u64, u64)>);

impl Own {
    fn of(home: &Home) -> Self {
        let paths = [home.dir(), home.config()].into_iter();
        let details = paths.filter_map(|path| fs::metadata(path).ok());
        Self(details.map(|details| identity(&details)).collect())
    }

    fn is(&self, details: &Metadata) -> bool {
        self.0.contains(&identity(details))
    }

    /// Whether to leave this out of a folder. That is also what is still arriving.
    fn hides(&self, path: &Path, details: &Metadata) -> bool {
        self.is(details)
            || path
                .file_name()
                .is_some_and(|name| is_temporary(name.as_bytes()))
    }
}

/// The same for all paths that lead to a file, however they are written.
fn identity(details: &Metadata) -> (u64, u64) {
    (details.dev(), details.ino())
}

fn is_temporary(name: &[u8]) -> bool {
    name.starts_with(TEMPORARY.as_bytes())
}

/// Every path has to pass this before it is used. Returns where it really is, if that is inside the
/// real folder `root` and not beam's own.
fn check(own: &Own, root: &Path, path: &Path) -> Result<PathBuf, FileProblem> {
    let real = fs::canonicalize(path).map_err(|error| match error.kind() {
        ErrorKind::PermissionDenied => FileProblem::Unreadable(error.to_string()),
        _ => FileProblem::NotFound,
    })?;
    let inside = real.strip_prefix(root).map_err(|_| FileProblem::Outside)?;
    let is_own = |path: &Path| fs::symlink_metadata(path).is_ok_and(|details| own.is(&details));
    if inside.iter().any(|name| is_temporary(name.as_bytes())) || real.ancestors().any(is_own) {
        return Err(FileProblem::NotFound);
    }
    Ok(real)
}

/// The real folder of a mount.
fn mount_root(mount: &Mount) -> Result<PathBuf, FileProblem> {
    let root = fs::canonicalize(&mount.folder);
    root.ok()
        .filter(|root| root.is_dir())
        .ok_or(FileProblem::FolderGone)
}

fn kind(details: &Metadata) -> EntryKind {
    if details.is_dir() {
        EntryKind::Folder
    } else if details.is_file() {
        EntryKind::File
    } else if details.is_symlink() {
        EntryKind::Link
    } else {
        EntryKind::Other
    }
}

fn describe(name: String, details: &Metadata, can_open: bool) -> Entry {
    let modified = details.modified().ok();
    let modified = modified.and_then(|time| time.duration_since(UNIX_EPOCH).ok());
    Entry {
        name,
        kind: kind(details),
        size: details.len(),
        modified: modified.map_or(0, |time| time.as_millis() as i64),
        mode: details.mode() & 0o7777,
        can_open,
        read_only: false,
    }
}

fn describe_mount(own: &Own, mount: Mount) -> Entry {
    let found = mount_root(&mount).and_then(|root| {
        check(own, &root, &root)?;
        fs::metadata(&root).map_err(|_| FileProblem::FolderGone)
    });
    let entry = match found {
        Ok(details) => describe(mount.name, &details, true),
        Err(_) => Entry {
            name: mount.name,
            kind: EntryKind::Folder,
            size: 0,
            modified: 0,
            mode: 0,
            can_open: false,
            read_only: false,
        },
    };
    Entry {
        read_only: !mount.writable,
        ..entry
    }
}

/// Explains an error about a file, with its path in the mount instead of the one on this device.
fn unreadable(mount: &Mount, root: &Path, error: &anyhow::Error) -> FileProblem {
    let text = format!("{error:#}");
    FileProblem::Unreadable(match root.to_str() {
        None | Some("/") => text,
        Some(root) => text.replace(root, &mount.name),
    })
}

//! Mounts: folders that the peers chosen with `beam serve` may use.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::ops::Range;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::{
    Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard,
};
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::Result;
use tokio::time::sleep;

use crate::config::{Config, Home, Mount};
use crate::content::archive::Archive;
use crate::content::files::{Arriving, TEMPORARY, belongs_to_beam, check_name_is_free};
use crate::content::pipe::PipeReader;
use crate::db::Peer;
use crate::node::Node;
use crate::protocol::{
    Entry, EntryKind, FileProblem, Listing, MAX_UPLOADS, Opened, PIECE, UploadOffer,
};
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

/// Something that a peer uploads, for as long as it may do that.
pub struct Upload {
    peer: Peer,
    mount: Mount,
    offer: UploadOffer,
}

/// The folder that something is uploaded to.
pub struct Target {
    mount: Mount,
    /// The real folder of the mount.
    root: PathBuf,
    /// Where the folder really is, or will be.
    pub folder: PathBuf,
    /// The closest folder around it that exists, or the folder itself.
    pub existing: PathBuf,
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

    fn changing(&self) -> RwLockWriteGuard<'_, ()> {
        self.disk.write().unwrap_or_else(PoisonError::into_inner)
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

    /// Splits a path into the mount, its real folder, and the path in it, which can't lead upwards.
    fn locate<'a>(&self, path: &'a str) -> Result<(Mount, PathBuf, Option<&'a str>), FileProblem> {
        let (name, inside) = match path.split_once('/') {
            Some((name, inside)) => (name, Some(inside)),
            None => (path, None),
        };
        let mounts = self.mounts();
        let mount = mounts.into_iter().find(|mount| mount.name == name);
        let mount = mount.ok_or(FileProblem::NoMount)?;
        if !inside.is_none_or(|inside| inside.split('/').all(is_plain)) {
            return Err(FileProblem::Outside);
        }
        let root = mount_root(&mount)?;
        Ok((mount, root, inside))
    }

    fn find(&self, own: &Own, path: &str) -> Result<Place, FileProblem> {
        let (mount, root, inside) = self.locate(path)?;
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
        self.current(&download.mount)?;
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

    /// The settings of a mount now, if it is still the same folder.
    fn current(&self, mount: &Mount) -> Result<Mount, FileProblem> {
        let is_same = |now: &&Mount| (&now.name, &now.folder) == (&mount.name, &mount.folder);
        let mounts = self.locked_mounts();
        let now = mounts.iter().find(is_same).cloned();
        now.ok_or(FileProblem::NoMount)
    }

    /// Finds out whether a peer may upload something, and where it would go. Changes nothing.
    pub fn consider(
        &self,
        peer: &Peer,
        offer: UploadOffer,
    ) -> Result<(Upload, Target), FileProblem> {
        self.check_access(peer)?;
        let _reading = self.reading();
        let target = self.find_target(&Own::of(&self.home), &offer)?;
        let upload = Upload {
            peer: peer.clone(),
            mount: target.mount.clone(),
            offer,
        };
        Ok((upload, target))
    }

    /// Checked for every piece of an upload, so that `beam serve off` and `beam unmount` end it.
    pub fn check_upload(&self, upload: &Upload) -> Result<(), FileProblem> {
        self.check_access(&upload.peer)?;
        writable(&self.current(&upload.mount)?)
    }

    /// Saves an upload while it arrives. Until all of it is there, it stays in a temporary folder.
    /// Has to be called from blocking code.
    pub fn save(&self, upload: &Upload, stream: PipeReader) -> Result<(), FileProblem> {
        let find = |own: &Own| {
            self.check_upload(upload)?;
            self.find_target(own, &upload.offer)
        };
        let (arriving, target) = {
            let _changing = self.changing();
            let target = find(&Own::of(&self.home))?;
            (Arriving::near(&target.existing), target)
        };
        let not_saved = |target: &Target, error| {
            FileProblem::NotSaved(explain(&target.mount, &target.root, &error))
        };
        let names = upload.offer.items.iter();
        let names: Vec<_> = names.map(|item| OsString::from(&item.name)).collect();
        let arrived = arriving
            .and_then(|arriving| arriving.receive(stream, &upload.offer.part, &names))
            .map_err(|error| not_saved(&target, error))?;
        // Much may have changed since then, also which file has the settings.
        let _changing = self.changing();
        let own = Own::of(&self.home);
        let target = find(&own)?;
        let is_hidden = |path: &Path, details: &Metadata| own.hides(path, details);
        let put = arrived.put(&target.folder, upload.offer.force, &is_hidden);
        put.map(drop).map_err(|error| not_saved(&target, error))
    }

    /// Finds the folder for an upload, and makes sure that the names are free there.
    fn find_target(&self, own: &Own, offer: &UploadOffer) -> Result<Target, FileProblem> {
        let (mount, root, inside) = self.locate(&offer.folder)?;
        writable(&mount)?;
        let names = offer.items.iter().map(|item| &*item.name);
        if offer.items.len() > MAX_UPLOADS || !names.clone().all(is_plain) {
            return Err(FileProblem::NotSaved("the names are not valid".into()));
        }
        let mut folders = inside.into_iter().flat_map(|inside| inside.split('/'));
        if folders
            .clone()
            .chain(names)
            .any(|name| is_temporary(name.as_bytes()))
        {
            let reason = format!("names can't start with {TEMPORARY}, which beam uses itself");
            return Err(FileProblem::NotSaved(reason));
        }
        let mut folder = check(own, &root, &root)?;
        let mut existing = folder.clone();
        for name in folders.by_ref() {
            folder.push(name);
            // A link that leads nowhere is there too, and is not followed.
            let details = fs::symlink_metadata(&folder);
            if details.is_err_and(|error| error.kind() == ErrorKind::NotFound) {
                break;
            }
            folder = check(own, &root, &folder)?;
            if !folder.is_dir() {
                return Err(FileProblem::NotAFolder);
            }
            existing.clone_from(&folder);
        }
        // Nothing can be in a folder that is missing.
        folder.extend(folders);
        for item in &offer.items {
            let place = folder.join(&item.name);
            if let Ok(there) = place.symlink_metadata() {
                let shown = format!("{}/{}", offer.folder, item.name);
                if own.hides(&place, &there) {
                    return Err(FileProblem::NotSaved(belongs_to_beam(shown)));
                }
                if !offer.force {
                    return Err(FileProblem::Exists(shown));
                }
            }
            check_name_is_free(&place, item.is_folder, offer.force)
                .map_err(|error| FileProblem::NotSaved(explain(&mount, &root, &error)))?;
        }
        Ok(Target {
            mount,
            root,
            folder,
            existing,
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
        // The settings file can be a link, which nobody may replace either.
        let details = paths.flat_map(|path| [fs::metadata(path), fs::symlink_metadata(path)]);
        let details = details.flatten();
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

/// Whether this is the name of one file or folder, and not a path that leads somewhere else.
fn is_plain(name: &str) -> bool {
    let first = Path::new(name).components().next();
    !name.contains('/') && matches!(first, Some(Component::Normal(_)))
}

fn writable(mount: &Mount) -> Result<(), FileProblem> {
    if mount.writable {
        Ok(())
    } else {
        Err(FileProblem::ReadOnly)
    }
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

fn unreadable(mount: &Mount, root: &Path, error: &anyhow::Error) -> FileProblem {
    FileProblem::Unreadable(explain(mount, root, error))
}

/// Explains an error about a file, with its path in the mount instead of the one on this device.
fn explain(mount: &Mount, root: &Path, error: &anyhow::Error) -> String {
    let text = format!("{error:#}");
    match root.to_str() {
        None | Some("/") => text,
        Some(root) => text.replace(root, &mount.name),
    }
}

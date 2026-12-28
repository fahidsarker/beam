//! Mounts: folders that peers may use. Each one is for one peer, which also needs access from
//! `beam share`.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::ops::Range;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirEntryExt, MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::{
    Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard,
};
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use tokio::time::sleep;

use crate::config::{Config, Home, Mount};
use crate::content::archive::Archive;
use crate::content::files::{Arriving, TEMPORARY, belongs_to_beam, check_name_is_free};
use crate::content::pipe::PipeReader;
use crate::content::rename_new;
use crate::db::Peer;
use crate::node::Node;
use crate::protocol::{
    Counted, Entry, EntryKind, FileProblem, Link, Listing, MAX_UPLOADS, Opened, PIECE, UploadOffer,
};
use crate::util::random;

/// The most entries of a folder that are listed, and how many bytes they may take.
pub const MAX_ENTRIES: usize = if cfg!(test) { 1000 } else { 100_000 };
pub const MAX_LISTING: usize = 32 << 20;

/// How much of a file is read to show its start.
pub const START: usize = 64 * 1024;
/// How long counting files may take.
const COUNTING: Duration = Duration::from_secs(2);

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
    /// The folders in which uploads are arriving. Moving one away would leave something behind.
    arriving: Mutex<Vec<PathBuf>>,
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
            arriving: Mutex::default(),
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

    /// Checked for every request, so that `beam share pause` applies at once.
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

    fn mounts_of(&self, peer: &Peer) -> Vec<Mount> {
        let mut mounts = self.mounts();
        mounts.retain(|mount| mount.peer == peer.name);
        mounts
    }

    /// Splits a path into the peer's mount, its real folder, and the path in it, which can't lead
    /// upwards. The mount of another peer is like one that doesn't exist.
    fn locate<'a>(
        &self,
        peer: &Peer,
        path: &'a str,
    ) -> Result<(Mount, PathBuf, Option<&'a str>), FileProblem> {
        let (name, inside) = match path.split_once('/') {
            Some((name, inside)) => (name, Some(inside)),
            None => (path, None),
        };
        let mut mounts = self.mounts_of(peer).into_iter();
        let mount = mounts.find(|mount| mount.name == name);
        let mount = mount.ok_or(FileProblem::NoMount)?;
        if !inside.is_none_or(|inside| inside.split('/').all(is_plain)) {
            return Err(FileProblem::Outside);
        }
        let root = mount_root(&mount)?;
        Ok((mount, root, inside))
    }

    fn find(&self, own: &Own, peer: &Peer, path: &str) -> Result<Place, FileProblem> {
        let (mount, root, inside) = self.locate(peer, path)?;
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

    /// Lists a folder, or the peer's mounts. The entries are JSON, one per line.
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
            for mount in self.mounts_of(peer) {
                add(&describe_mount(&own, mount));
            }
            let listing = Listing {
                cut: false,
                read_only: false,
            };
            return Ok((listing, lines));
        }
        let place = self.find(&own, peer, path)?;
        let mut listing = Listing {
            cut: false,
            read_only: !place.mount.writable,
        };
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
                listing.cut = true;
                break;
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
            if add(&describe(&path, &details, can_open)) > MAX_LISTING - MAX_ENTRY {
                listing.cut = true;
                break;
            }
        }
        Ok((listing, lines))
    }

    /// Counts what is in a file or folder, without what is hidden there.
    pub fn count(&self, peer: &Peer, path: &str) -> Result<Counted, FileProblem> {
        self.check_access(peer)?;
        let _reading = self.reading();
        let own = Own::of(&self.home);
        let place = self.find(&own, peer, path)?;
        Ok(count(&own, &place.path, Instant::now() + COUNTING))
    }

    /// The start of a file, if it is text.
    pub fn start(&self, peer: &Peer, path: &str) -> Result<Option<String>, FileProblem> {
        self.check_access(peer)?;
        let _reading = self.reading();
        let place = self.find(&Own::of(&self.home), peer, path)?;
        if !place.path.is_file() {
            return Err(FileProblem::Unsupported);
        }
        start_of(&place.path)
            .with_context(|| format!("can't read {path}"))
            .map_err(|error| unreadable(&place.mount, &place.root, &error))
    }

    /// Finds something to change. If it is a link, that means the link itself. It doesn't have to
    /// exist, but the folder around it does.
    fn find_to_change(&self, own: &Own, peer: &Peer, path: &str) -> Result<Place, FileProblem> {
        let (mount, root, inside) = self.locate(peer, path)?;
        writable(&mount)?;
        let Some(inside) = inside else {
            let reason = "a shared folder can only be changed on the device that shares it";
            return Err(FileProblem::NotChanged(reason.into()));
        };
        let (folder, name) = inside.rsplit_once('/').unwrap_or(("", inside));
        if is_temporary(name.as_bytes()) {
            return Err(FileProblem::NotChanged(taken_by_beam()));
        }
        let folder = check(own, &root, &root.join(folder))?;
        if !folder.is_dir() {
            return Err(FileProblem::NotAFolder);
        }
        Ok(Place {
            path: folder.join(name),
            name: name.into(),
            mount,
            root,
        })
    }

    /// Finds something to move or delete. Neither works with beam's own files, or a folder that they
    /// are in.
    fn find_to_remove(
        &self,
        own: &Own,
        peer: &Peer,
        path: &str,
    ) -> Result<(Place, Metadata), FileProblem> {
        let place = self.find_to_change(own, peer, path)?;
        let details = fs::symlink_metadata(&place.path).map_err(|_| FileProblem::NotFound)?;
        if own.is(&details) {
            return Err(FileProblem::NotFound);
        }
        let refuse = |reason: &str| Err(FileProblem::NotChanged(format!("{path} {reason}")));
        if own.is_on_the_way(&self.home, &details) {
            return refuse("has files of beam itself in it, so it can't be moved or deleted");
        }
        let arriving = self.arriving();
        if arriving.iter().any(|folder| is_in(folder, &details)) {
            return refuse(
                "is in use, because something is being uploaded into it. Try again later",
            );
        }
        Ok((place, details))
    }

    /// Moves or renames something within its mount. Nothing is ever replaced.
    pub fn move_to(&self, peer: &Peer, from: &str, to: &str) -> Result<(), FileProblem> {
        let _changing = self.changing();
        self.check_access(peer)?;
        let own = Own::of(&self.home);
        let (old, details) = self.find_to_remove(&own, peer, from)?;
        let new = self.find_to_change(&own, peer, to)?;
        if old.mount.name != new.mount.name {
            let reason = "nothing can be moved from one shared folder to another";
            return Err(FileProblem::NotChanged(reason.into()));
        }
        if is_in(new.path.parent().unwrap_or(&new.path), &details) {
            let reason = format!("{from} can't be moved into itself");
            return Err(FileProblem::NotChanged(reason));
        }
        // Some systems would say that this worked.
        if old.path == new.path {
            return Err(FileProblem::Exists(to.into()));
        }
        let moved = match rename_new(&old.path, &new.path) {
            // Some disks see the new name as the old one.
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                if !is_same_name(&old.path, &new.path, &details) {
                    return Err(FileProblem::Exists(to.into()));
                }
                fs::rename(&old.path, &new.path)
            }
            moved => moved,
        };
        not_changed(moved, &old, format!("can't move {from}"))
    }

    pub fn create_folder(&self, peer: &Peer, path: &str) -> Result<(), FileProblem> {
        let _changing = self.changing();
        self.check_access(peer)?;
        let place = self.find_to_change(&Own::of(&self.home), peer, path)?;
        match fs::create_dir(&place.path) {
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                Err(FileProblem::Exists(path.into()))
            }
            created => not_changed(created, &place, format!("can't create {path}")),
        }
    }

    /// Deletes something for good.
    pub fn delete(&self, peer: &Peer, path: &str) -> Result<(), FileProblem> {
        let _changing = self.changing();
        self.check_access(peer)?;
        let (place, details) = self.find_to_remove(&Own::of(&self.home), peer, path)?;
        if details.is_dir() {
            let problem = format!("can't delete all of {path}. Some of it may be gone");
            not_changed(fs::remove_dir_all(&place.path), &place, problem)
        } else {
            let problem = format!("can't delete {path}");
            not_changed(fs::remove_file(&place.path), &place, problem)
        }
    }

    fn arriving(&self) -> MutexGuard<'_, Vec<PathBuf>> {
        self.arriving.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Prepares a download. The files in it are read later, and have to stay the same until then.
    pub fn open(&self, peer: &Peer, path: &str) -> Result<Opened, FileProblem> {
        self.check_access(peer)?;
        let _reading = self.reading();
        let own = Own::of(&self.home);
        let place = self.find(&own, peer, path)?;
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
        self.current(peer, &download.mount)?;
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

    /// The settings of a peer's mount now, if it is still the same folder.
    fn current(&self, peer: &Peer, mount: &Mount) -> Result<Mount, FileProblem> {
        let is_same = |now: &&Mount| now.is(&peer.name, &mount.name) && now.folder == mount.folder;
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
        let target = self.find_target(&Own::of(&self.home), peer, &offer)?;
        let upload = Upload {
            peer: peer.clone(),
            mount: target.mount.clone(),
            offer,
        };
        Ok((upload, target))
    }

    /// Checked for every piece of an upload, so that `beam share pause` and `beam share remove` end it.
    pub fn check_upload(&self, upload: &Upload) -> Result<(), FileProblem> {
        self.check_access(&upload.peer)?;
        writable(&self.current(&upload.peer, &upload.mount)?)
    }

    /// Saves an upload while it arrives. Until all of it is there, it stays in a temporary folder.
    /// Has to be called from blocking code.
    pub fn save(&self, upload: &Upload, stream: PipeReader) -> Result<(), FileProblem> {
        let find = |own: &Own| {
            self.check_upload(upload)?;
            self.find_target(own, &upload.peer, &upload.offer)
        };
        // Outlives the temporary folder.
        let _in_use;
        let (arriving, target) = {
            let _changing = self.changing();
            let target = find(&Own::of(&self.home))?;
            _in_use = InUse::new(self, &target.existing);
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
    fn find_target(
        &self,
        own: &Own,
        peer: &Peer,
        offer: &UploadOffer,
    ) -> Result<Target, FileProblem> {
        let (mount, root, inside) = self.locate(peer, &offer.folder)?;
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
            return Err(FileProblem::NotSaved(taken_by_beam()));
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
            Ok(real) if real == path => open_real(path),
            _ => Err(ErrorKind::NotFound.into()),
        }
    }
}

/// Marks a folder in which an upload is arriving, until it is dropped.
struct InUse<'a> {
    serving: &'a Serving,
    folder: PathBuf,
}

impl<'a> InUse<'a> {
    fn new(serving: &'a Serving, folder: &Path) -> Self {
        let folder = folder.to_owned();
        serving.arriving().push(folder.clone());
        Self { serving, folder }
    }
}

impl Drop for InUse<'_> {
    fn drop(&mut self) {
        let mut arriving = self.serving.arriving();
        if let Some(place) = arriving.iter().position(|folder| *folder == self.folder) {
            arriving.swap_remove(place);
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
const MAX_ENTRY: usize = 32 * 1024;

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

    /// Whether beam would lose its files without this: a folder around them, or a link that leads
    /// there.
    fn is_on_the_way(&self, home: &Home, details: &Metadata) -> bool {
        let mut way = HashSet::new();
        for path in [home.dir(), home.config()] {
            add_way(path, &mut way);
        }
        way.contains(&identity(details))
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

/// Adds a path, everything around it, and where the links in it lead.
fn add_way(path: &Path, way: &mut HashSet<(u64, u64)>) {
    for place in path.ancestors() {
        let Ok(details) = fs::symlink_metadata(place) else {
            continue;
        };
        let is_new = way.insert(identity(&details));
        if is_new && let (Ok(target), Some(folder)) = (fs::read_link(place), place.parent()) {
            add_way(&folder.join(target), way);
        }
    }
}

/// Whether a path is this file or folder, or inside of it.
fn is_in(path: &Path, details: &Metadata) -> bool {
    path.ancestors()
        .filter_map(|around| fs::symlink_metadata(around).ok())
        .any(|around| identity(&around) == identity(details))
}

/// Whether two different names mean the same file, as `a` and `A` do on most Macs. Then the second one
/// only seems to exist. Two names of a file with hard links are not the same.
fn is_same_name(old: &Path, new: &Path, details: &Metadata) -> bool {
    let is_there = fs::symlink_metadata(new).is_ok_and(|new| identity(&new) == identity(details));
    let Some(folder) = old
        .parent()
        .filter(|_| old.parent() == new.parent() && is_there)
    else {
        return false;
    };
    let Ok(entries) = fs::read_dir(folder) else {
        return false;
    };
    let names = entries
        .flatten()
        .filter(|entry| entry.ino() == details.ino());
    let names: Vec<_> = names.map(|entry| entry.path()).collect();
    names.len() == 1 && names[0] != new
}

fn taken_by_beam() -> String {
    format!("names can't start with {TEMPORARY}, which beam uses itself")
}

fn not_changed(result: io::Result<()>, place: &Place, problem: String) -> Result<(), FileProblem> {
    result.map_err(|error| {
        let error = anyhow!(error).context(problem);
        FileProblem::NotChanged(explain(&place.mount, &place.root, &error))
    })
}

/// Counts the files in a folder until this time, without following links.
fn count(own: &Own, path: &Path, until: Instant) -> Counted {
    let mut counted = Counted::default();
    let mut left = vec![path.to_owned()];
    while let Some(path) = left.pop() {
        if Instant::now() >= until {
            counted.more = true;
            break;
        }
        let Ok(details) = fs::symlink_metadata(&path) else {
            continue;
        };
        if own.hides(&path, &details) {
            continue;
        }
        if !details.is_dir() {
            counted.files += 1;
            counted.size += details.len();
            continue;
        }
        match fs::read_dir(&path) {
            Ok(entries) => left.extend(entries.flatten().map(|entry| entry.path())),
            Err(_) => counted.more = true,
        }
    }
    counted
}

/// Opens a file whose path was checked.
fn open_real(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        // Never waits for a program at the other end of a pipe.
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

/// The start of a file, if it is text.
pub fn start_of(path: &Path) -> io::Result<Option<String>> {
    let mut start = Vec::new();
    open_real(path)?
        .take(START as u64)
        .read_to_end(&mut start)?;
    // The last character may be cut.
    let end = match str::from_utf8(&start) {
        Err(error) if error.error_len().is_some() => return Ok(None),
        Err(error) => error.valid_up_to(),
        Ok(_) => start.len(),
    };
    start.truncate(end);
    Ok(String::from_utf8(start)
        .ok()
        .filter(|text| !text.contains('\0')))
}

/// Whether this is the name of one file or folder, and not a path that leads somewhere else.
pub fn is_plain(name: &str) -> bool {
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

pub fn is_temporary(name: &[u8]) -> bool {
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

/// Describes something in a folder. A link can only be opened if what it leads to was checked.
pub fn describe(path: &Path, details: &Metadata, can_open: bool) -> Entry {
    let modified = details.modified().ok();
    let modified = modified.and_then(|time| time.duration_since(UNIX_EPOCH).ok());
    let name = path.file_name().unwrap_or(path.as_os_str());
    let link = details.is_symlink().then(|| Link {
        target: fs::read_link(path)
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        is_folder: can_open && path.is_dir(),
    });
    Entry {
        name: name.to_string_lossy().into_owned(),
        kind: kind(details),
        size: details.len(),
        modified: modified.map_or(0, |time| time.as_millis() as i64),
        mode: details.mode() & 0o7777,
        can_open,
        read_only: false,
        link,
    }
}

fn describe_mount(own: &Own, mount: Mount) -> Entry {
    let found = mount_root(&mount).and_then(|root| {
        check(own, &root, &root)?;
        let details = fs::metadata(&root).map_err(|_| FileProblem::FolderGone)?;
        Ok(describe(&root, &details, true))
    });
    let entry = found.unwrap_or(Entry {
        name: String::new(),
        kind: EntryKind::Folder,
        size: 0,
        modified: 0,
        mode: 0,
        can_open: false,
        read_only: false,
        link: None,
    });
    Entry {
        name: mount.name,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_another_spelling_of_a_name_is_the_same_file() {
        let temp = tempfile::tempdir().unwrap();
        let path = |name: &str| temp.path().join(name);
        fs::write(path("a"), "x").unwrap();
        fs::write(path("b"), "x").unwrap();
        fs::create_dir(path("dir")).unwrap();
        let is_same = |old: &str, new: &str| {
            let details = fs::symlink_metadata(path(old)).unwrap();
            is_same_name(&path(old), &path(new), &details)
        };
        let ignores_case = path("A").exists();
        assert_eq!(is_same("a", "A"), ignores_case);
        assert_eq!(is_same("dir", "DIR"), ignores_case);
        for new in ["a", "b", "B", "new", "dir"] {
            assert!(!is_same("a", new), "{new}");
        }
        fs::hard_link(path("a"), path("twin")).unwrap();
        for (old, new) in [("a", "twin"), ("a", "TWIN"), ("twin", "A"), ("a", "A")] {
            assert!(!is_same(old, new), "{new}");
        }
        fs::hard_link(path("b"), path("dir/b")).unwrap();
        assert!(!is_same("b", "dir/b"));
    }

    #[test]
    fn counting_stops_in_time() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("a"), "x").unwrap();
        let count = |until| count(&Own(Vec::new()), temp.path(), until);
        let all = count(Instant::now() + COUNTING);
        assert_eq!((all.files, all.size, all.more), (1, 1, false));
        assert!(count(Instant::now()).more);
    }
}

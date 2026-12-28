//! Files and folders as one tar stream. A peer that sends something else than it announced, or
//! tries to write outside of the target folder, is refused.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, DirBuilder, File, Metadata, OpenOptions, Permissions};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write, empty};
use std::ops::Range;
use std::os::unix::fs::{
    DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink,
};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use tar::{Builder, EntryType, Header};

use super::files::numbered;
use super::system::quarantine;
use crate::crypto::stream::CHUNK;
use crate::protocol::{Format, Part};

/// Tar streams are made of blocks of this size.
const BLOCK: usize = 512;

/// Files and folders to send. They are listed once, so that what is sent is what was announced.
pub struct Archive {
    entries: Vec<Source>,
    size: u64,
    /// The names of the files and folders that were asked for.
    names: Vec<OsString>,
    /// What can't be sent, like sockets.
    pub left_out: Vec<PathBuf>,
    /// Where each entry starts in the stream, and at the end, where the last one stops.
    starts: Vec<u64>,
}

struct Source {
    path: PathBuf,
    /// Where it goes in the target folder.
    name: PathBuf,
    kind: Kind,
    size: u64,
    mode: u32,
    modified: SystemTime,
}

enum Kind {
    File,
    Folder,
    Link(PathBuf),
}

/// Says what in a folder nobody may know about.
pub type IsHidden<'a> = &'a dyn Fn(&Path, &Metadata) -> bool;

impl Archive {
    /// Lists these files and folders, with everything in the folders.
    pub fn of(paths: &[PathBuf]) -> Result<Self> {
        let mut archive = Self::empty();
        // Without telling upper and lower case apart, because the other device may not.
        let mut taken = HashSet::new();
        for path in paths {
            let cant_read = || format!("can't read {}", path.display());
            // A link that is sent by itself stands for what it points to.
            let details = fs::metadata(path).with_context(cant_read)?;
            let name = match path.file_name() {
                Some(name) => name.to_owned(),
                // Like `.` or `..`.
                None => fs::canonicalize(path)
                    .with_context(cant_read)?
                    .file_name()
                    .with_context(|| format!("{} can't be sent as a whole", path.display()))?
                    .to_owned(),
            };
            let name = (1..)
                .map(|number| numbered(&name, number))
                .find(|name| taken.insert(name.to_string_lossy().to_lowercase()))
                .expect("there are more numbers than files");
            let before = archive.entries.len();
            archive.add(path, PathBuf::from(&name), &details, None)?;
            if archive.entries.len() > before {
                archive.names.push(name);
            }
        }
        archive.complete()
    }

    /// Lists one file or folder for a peer that asked for it. Links that lead out of the folder are
    /// left out, because the peer can't do anything about them.
    pub fn for_peer(path: &Path, name: OsString, is_hidden: IsHidden) -> Result<Self> {
        let mut archive = Self::empty();
        let details =
            fs::metadata(path).with_context(|| format!("can't read {}", path.display()))?;
        archive.add(path, PathBuf::from(&name), &details, Some(is_hidden))?;
        archive.names.push(name);
        archive.complete()
    }

    fn empty() -> Self {
        Self {
            entries: Vec::new(),
            size: 0,
            names: Vec::new(),
            left_out: Vec::new(),
            starts: Vec::new(),
        }
    }

    /// Finds out where each entry goes in the stream.
    fn complete(mut self) -> Result<Self> {
        let mut position = 0;
        self.starts.push(position);
        for source in &self.entries {
            position += source.header()?.len() as u64 + source.size.next_multiple_of(BLOCK as u64);
            self.starts.push(position);
        }
        Ok(self)
    }

    fn add(
        &mut self,
        path: &Path,
        name: PathBuf,
        details: &Metadata,
        for_peer: Option<IsHidden>,
    ) -> Result<()> {
        if for_peer.is_some_and(|is_hidden| is_hidden(path, details)) {
            return Ok(());
        }
        let kind = details.file_type();
        if kind.is_socket() || kind.is_fifo() || kind.is_block_device() || kind.is_char_device() {
            self.left_out.push(path.to_owned());
            return Ok(());
        }
        let cant_read = || format!("can't read {}", path.display());
        let kind = if kind.is_dir() {
            Kind::Folder
        } else if kind.is_symlink() {
            let target = fs::read_link(path).with_context(cant_read)?;
            if for_peer.is_some() && !stays_inside(&name, &target) {
                self.left_out.push(path.to_owned());
                return Ok(());
            }
            ensure!(
                stays_inside(&name, &target),
                "{} is a link to {}, which is outside of the folder. Remove the link, or send \
                 what it points to by itself",
                path.display(),
                target.display()
            );
            Kind::Link(target)
        } else {
            Kind::File
        };
        let is_folder = matches!(kind, Kind::Folder);
        let size = match kind {
            Kind::File => details.len(),
            _ => 0,
        };
        self.size += size;
        self.entries.push(Source {
            path: path.to_owned(),
            name: name.clone(),
            kind,
            size,
            mode: details.mode() & 0o777,
            modified: details.modified()?,
        });
        if is_folder {
            let mut inside: Vec<_> = fs::read_dir(path)
                .and_then(|entries| entries.collect::<io::Result<_>>())
                .with_context(cant_read)?;
            inside.sort_by_key(fs::DirEntry::file_name);
            for entry in inside {
                let path = entry.path();
                let details = fs::symlink_metadata(&path)
                    .with_context(|| format!("can't read {}", path.display()))?;
                self.add(&path, name.join(entry.file_name()), &details, for_peer)?;
            }
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The names of the files and folders that were asked for, and whether each one is a folder.
    pub fn top_level(&self) -> impl Iterator<Item = (&Path, bool)> {
        let is_top = |source: &&Source| source.name.components().count() == 1;
        let sources = self.entries.iter().filter(is_top);
        sources.map(|source| (&*source.name, matches!(source.kind, Kind::Folder)))
    }

    /// What to announce to the other device.
    pub fn part(&self) -> Part {
        Part {
            name: Some(label(&self.names)),
            entries: self.entries.len() as u64,
            ..Part::data(Format::Files, self.size)
        }
    }

    /// The length of the stream.
    pub fn length(&self) -> u64 {
        self.end() + END.len() as u64
    }

    /// Where the entries end.
    fn end(&self) -> u64 {
        *self
            .starts
            .last()
            .expect("there is always one more start than entries")
    }

    /// Writes this part of the stream. `sent` follows the position in the stream. Fails if a file
    /// is not the same any more.
    pub fn write(&self, range: Range<u64>, out: impl Write, sent: &AtomicU64) -> Result<()> {
        self.write_with(range, out, sent, |path| File::open(path))
    }

    /// Like [`Archive::write`], but `open` opens the files.
    pub fn write_with(
        &self,
        range: Range<u64>,
        out: impl Write,
        sent: &AtomicU64,
        open: impl Fn(&Path) -> io::Result<File>,
    ) -> Result<()> {
        sent.store(range.start, Ordering::Relaxed);
        // The last entry that starts before the range does.
        let first = self.starts.partition_point(|start| *start <= range.start) - 1;
        let mut out = Window {
            out,
            sent,
            position: 0,
            range,
        };
        for (source, start) in self.entries.iter().zip(&self.starts).skip(first) {
            if *start >= out.range.end {
                return Ok(());
            }
            out.position = *start;
            out.write(&source.header()?)?;
            if matches!(source.kind, Kind::File) {
                source.write(&mut out, &open)?;
                let padding = source.size.next_multiple_of(BLOCK as u64) - source.size;
                out.write(&END[..padding as usize])?;
            }
        }
        out.position = self.end();
        out.write(&END)?;
        Ok(())
    }
}

/// What a tar stream ends with. Files are also filled up to the next block with zeros.
const END: [u8; 2 * BLOCK] = [0; 2 * BLOCK];

/// Passes on only a part of what is written to it.
struct Window<'a, W> {
    out: W,
    sent: &'a AtomicU64,
    /// Where the next byte belongs in the whole stream.
    position: u64,
    range: Range<u64>,
}

impl<W: Write> Window<'_, W> {
    /// Which of the next `length` bytes are wanted.
    fn wanted(&self, length: u64) -> Range<u64> {
        let end = self.range.end.saturating_sub(self.position).min(length);
        self.range.start.saturating_sub(self.position).min(end)..end
    }

    fn write(&mut self, data: &[u8]) -> io::Result<()> {
        let wanted = self.wanted(data.len() as u64);
        self.position += data.len() as u64;
        self.pass_on(&data[wanted.start as usize..wanted.end as usize])
    }

    fn pass_on(&mut self, data: &[u8]) -> io::Result<()> {
        self.out.write_all(data)?;
        self.sent.fetch_add(data.len() as u64, Ordering::Relaxed);
        Ok(())
    }
}

impl Source {
    /// Its description in the stream, which comes before its content.
    fn header(&self) -> Result<Vec<u8>> {
        let mut tar = Builder::new(Vec::new());
        let mut header = Header::new_gnu();
        header.set_mode(self.mode);
        let modified = self.modified.duration_since(UNIX_EPOCH);
        header.set_mtime(modified.map_or(0, |time| time.as_secs()));
        header.set_size(self.size);
        if let Kind::Link(target) = &self.kind {
            header.set_entry_type(EntryType::Symlink);
            tar.append_link(&mut header, &self.name, target)?;
        } else {
            if matches!(self.kind, Kind::Folder) {
                header.set_entry_type(EntryType::Directory);
            }
            tar.append_data(&mut header, &self.name, empty())?;
        }
        // Without the end that `into_inner` would add.
        Ok(std::mem::take(tar.get_mut()))
    }

    /// Writes the content of a file, as far as it is wanted.
    fn write(
        &self,
        out: &mut Window<impl Write>,
        open: impl Fn(&Path) -> io::Result<File>,
    ) -> Result<()> {
        let wanted = out.wanted(self.size);
        out.position += self.size;
        if wanted.is_empty() && self.size > 0 {
            return Ok(());
        }
        let path = self.path.display();
        let cant_read = || format!("can't read {path}");
        let changed = || format!("{path} changed while it was being sent. Try again");
        let mut file = open(&self.path).with_context(cant_read)?;
        ensure!(self.is_same(&file)?, changed());
        file.seek(SeekFrom::Start(wanted.start))?;
        let mut left = wanted.end - wanted.start;
        let mut buffer = vec![0; CHUNK.min(left as usize)];
        while left > 0 {
            let size = buffer.len().min(left as usize);
            let count = file.read(&mut buffer[..size]).with_context(cant_read)?;
            ensure!(count > 0, changed());
            out.pass_on(&buffer[..count])?;
            left -= count as u64;
        }
        ensure!(self.is_same(&file)?, changed());
        Ok(())
    }

    fn is_same(&self, file: &File) -> io::Result<bool> {
        let now = file.metadata()?;
        Ok(now.is_file() && now.len() == self.size && now.modified()? == self.modified)
    }
}

/// What to call several files, like `a.txt and 2 more`.
pub fn label(names: &[OsString]) -> String {
    let first = names.first().map(|name| name.to_string_lossy());
    let first = first.unwrap_or_default();
    match names.len() {
        0 | 1 => first.into_owned(),
        count => format!("{first} and {} more", count - 1),
    }
}

/// Why a stream could not be unpacked.
#[derive(Debug)]
pub enum Problem {
    /// The stream itself is wrong, so trying again is pointless.
    Invalid(String),
    /// This device could not save it.
    Local(io::Error),
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Invalid(reason) => f.write_str(reason),
            Self::Local(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for Problem {}

impl Problem {
    fn saving(error: io::Error, name: &Path) -> Self {
        let name = name.display();
        match error.kind() {
            // The folder was empty, so the stream has the name twice, at least to this disk.
            ErrorKind::AlreadyExists => Self::Invalid(format!(
                "it has two files with the same name, as far as this device can tell: {name}"
            )),
            ErrorKind::InvalidInput | ErrorKind::InvalidFilename => Self::unusable(&name),
            // How macOS refuses names that are not valid text.
            _ if error.raw_os_error() == Some(libc::EILSEQ) => Self::unusable(&name),
            _ => Self::Local(error),
        }
    }

    fn unusable(name: &impl fmt::Display) -> Self {
        Self::Invalid(format!(
            "it has a file name that this device can't use: {name}"
        ))
    }
}

fn invalid<T>(reason: impl Into<String>) -> Result<T, Problem> {
    Err(Problem::Invalid(reason.into()))
}

/// What was unpacked. The folders still have to get their final permissions, because read-only
/// ones can't be filled, moved or removed.
#[derive(Debug, Default)]
pub struct Unpacked {
    /// The files and folders directly in the target folder.
    pub names: Vec<OsString>,
    folders: Vec<Folder>,
}

#[derive(Debug)]
struct Folder {
    name: PathBuf,
    mode: u32,
    modified: SystemTime,
}

impl Unpacked {
    /// A single file that didn't come in an archive.
    pub fn file(name: &str) -> Self {
        Self {
            names: vec![name.into()],
            folders: Vec::new(),
        }
    }

    /// Sets the final permissions of an unpacked folder that is now at `path`, and of everything in
    /// it.
    pub fn finish(&self, name: impl AsRef<Path>, path: &Path) -> io::Result<()> {
        // The innermost ones first, while the ones around them can still be entered.
        for folder in self.folders.iter().rev() {
            if let Ok(inside) = folder.name.strip_prefix(&name) {
                let path = path.join(inside);
                File::open(&path)?.set_modified(folder.modified)?;
                fs::set_permissions(&path, Permissions::from_mode(folder.mode))?;
            }
        }
        Ok(())
    }
}

/// Unpacks a stream into an empty folder. It has to match what was announced exactly.
pub fn unpack(stream: impl Read, into: &Path, announced: &Part) -> Result<Unpacked, Problem> {
    let mut archive = tar::Archive::new(stream);
    let mut unpacked = Unpacked::default();
    // Only folders from the stream itself, so nothing can be written through a link.
    let mut folders = HashSet::from([PathBuf::new()]);
    let (mut count, mut size) = (0, 0_u64);
    let damaged = |error: io::Error| Problem::Invalid(format!("it is damaged ({error})"));
    for entry in archive.entries().map_err(damaged)? {
        let mut entry = entry.map_err(damaged)?;
        count += 1;
        size = size.saturating_add(entry.size());
        if count > announced.entries || size > announced.size {
            return invalid("it holds more than announced");
        }
        let name = entry.path().map_err(damaged)?.into_owned();
        let plain = name
            .components()
            .all(|part| matches!(part, Component::Normal(_)));
        let parent = match name.parent() {
            Some(parent) if plain && folders.contains(parent) => parent,
            _ => return invalid("it has a file outside of its folder"),
        };
        if parent.as_os_str().is_empty() {
            unpacked.names.push(name.clone().into_os_string());
        }
        let path = into.join(&name);
        let mode = entry.header().mode().map_err(damaged)? & 0o777;
        let modified = entry.header().mtime().map_err(damaged)?;
        let modified = UNIX_EPOCH
            .checked_add(Duration::from_secs(modified))
            .unwrap_or(UNIX_EPOCH);
        match entry.header().entry_type() {
            EntryType::Directory => {
                let created = DirBuilder::new().mode(0o700).create(&path);
                created.map_err(|error| Problem::saving(error, &name))?;
                folders.insert(name.clone());
                unpacked.folders.push(Folder {
                    name,
                    mode,
                    modified,
                });
            }
            EntryType::Symlink => {
                let target = entry.link_name().map_err(damaged)?;
                match target {
                    Some(target) if stays_inside(&name, &target) => {
                        symlink(target, &path).map_err(|error| Problem::saving(error, &name))?;
                    }
                    _ => return invalid("it has a link that leaves its folder"),
                }
            }
            EntryType::Regular => {
                let expected = entry.size();
                let mut save = || {
                    let mut file = OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .mode(0o600)
                        .open(&path)?;
                    let copied = io::copy(&mut entry, &mut file)?;
                    quarantine(&file)?;
                    file.set_modified(modified)?;
                    file.set_permissions(Permissions::from_mode(mode))?;
                    Ok(copied)
                };
                if save().map_err(|error| Problem::saving(error, &name))? != expected {
                    return invalid("it was cut off");
                }
            }
            _ => return invalid("it has something that is not a file, a folder or a link"),
        }
    }
    if count != announced.entries || size != announced.size {
        return invalid("it holds less than announced");
    }
    // An archive ends with two empty blocks, of which only the first was read. Reading on also
    // finds out whether the stream arrived completely.
    let mut rest = Vec::new();
    let limit = BLOCK as u64 + 1;
    let read = archive.into_inner().take(limit).read_to_end(&mut rest);
    read.map_err(damaged)?;
    if rest.len() > BLOCK || rest.iter().any(|byte| *byte != 0) {
        return invalid("there is more data after the end");
    }
    Ok(unpacked)
}

/// Whether a link points to something in the same top-level folder. `..` is only fine at the
/// start: after a name, it could lead somewhere else if that name is a link too.
fn stays_inside(link: &Path, target: &Path) -> bool {
    // The link itself and the top-level folder don't count.
    let depth = link.components().count().saturating_sub(2);
    let mut parts = target.components().peekable();
    let mut up = 0;
    while parts.next_if_eq(&Component::ParentDir).is_some() {
        up += 1;
    }
    let is_nested = link.components().count() > 1;
    is_nested
        && up <= depth
        && !target.as_os_str().is_empty()
        && parts.all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::describe;

    fn pack(paths: &[PathBuf]) -> (Vec<u8>, Part) {
        let archive = Archive::of(paths).unwrap();
        let mut stream = Vec::new();
        let sent = AtomicU64::new(0);
        archive
            .write(0..archive.length(), &mut stream, &sent)
            .unwrap();
        assert_eq!(stream.len() as u64, archive.length());
        assert_eq!(sent.into_inner(), archive.length());
        let part = archive.part();
        let offer = crate::protocol::Offer::new(0, vec![part.clone()], false);
        assert!(stream.len() as u64 <= offer.max_length());
        (stream, part)
    }

    fn try_unpack(stream: &[u8], part: &Part) -> (tempfile::TempDir, Result<Unpacked, Problem>) {
        let temp = tempfile::tempdir().unwrap();
        let result = unpack(stream, temp.path(), part);
        (temp, result)
    }

    fn refused(stream: &[u8], part: &Part) -> String {
        match try_unpack(stream, part).1 {
            Err(Problem::Invalid(reason)) => reason,
            other => panic!("{other:?}"),
        }
    }

    /// One entry with an unchecked name, which a well-behaved sender would never write.
    fn forged(entries: &[(&str, EntryType, &str)]) -> (Vec<u8>, Part) {
        let mut stream = Vec::new();
        let mut size = 0;
        for (name, kind, content) in entries {
            let mut header = Header::new_gnu();
            header.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
            header.set_entry_type(*kind);
            header.set_mode(0o755);
            header.set_mtime(1);
            let is_file = *kind == EntryType::Regular;
            header.set_size(if is_file { content.len() as u64 } else { 0 });
            if !is_file && !content.is_empty() {
                header.as_old_mut().linkname[..content.len()].copy_from_slice(content.as_bytes());
            }
            header.set_cksum();
            stream.extend(header.as_bytes());
            if is_file {
                size += content.len() as u64;
                stream.extend(content.as_bytes());
                stream.resize(stream.len().next_multiple_of(512), 0);
            }
        }
        stream.extend([0; 1024]);
        let part = Part {
            entries: entries.len() as u64,
            ..Part::data(Format::Files, size)
        };
        (stream, part)
    }

    #[test]
    fn folders_survive_with_permissions_times_and_links() {
        let temp = tempfile::tempdir().unwrap();
        let app = temp.path().join("My App.app");
        let inside = app.join("Contents/Versions/A");
        fs::create_dir_all(&inside).unwrap();
        fs::create_dir(app.join("empty")).unwrap();
        fs::write(inside.join("run"), "#!/bin/sh").unwrap();
        fs::set_permissions(inside.join("run"), Permissions::from_mode(0o755)).unwrap();
        fs::write(inside.join("secret"), "").unwrap();
        fs::set_permissions(inside.join("secret"), Permissions::from_mode(0o400)).unwrap();
        // Longer than a plain tar header can hold.
        fs::write(inside.join("ü".repeat(120)), vec![7; 100_000]).unwrap();
        symlink("A", app.join("Contents/Versions/Current")).unwrap();
        symlink("../Contents/Versions/Current/run", app.join("empty/run")).unwrap();
        let old = UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        let set_old = |path: &Path| File::open(path).unwrap().set_modified(old).unwrap();
        set_old(&inside.join("run"));
        set_old(&inside);
        let lock = |path: &Path, mode| {
            fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
        };
        lock(&inside, 0o500);

        let (stream, part) = pack(std::slice::from_ref(&app));
        assert_eq!(part.name.as_deref(), Some("My App.app"));
        let (target, unpacked) = try_unpack(&stream, &part);
        let unpacked = unpacked.unwrap();
        assert_eq!(unpacked.names, ["My App.app"]);
        let result = target.path().join("My App.app");
        unpacked.finish(&unpacked.names[0], &result).unwrap();
        let (sent, received) = (describe(&app), describe(&result));
        assert_eq!(sent, received);
        assert!(sent.iter().any(|line| line.contains("A 500 1000000000")));
        // So that the temporary folders can be removed.
        lock(&inside, 0o700);
        lock(&result.join("Contents/Versions/A"), 0o700);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn received_files_are_quarantined() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("a"), "x").unwrap();
        let (stream, part) = pack(&[temp.path().join("a")]);
        let (target, unpacked) = try_unpack(&stream, &part);
        unpacked.unwrap();
        let output = std::process::Command::new("/usr/bin/xattr")
            .args(["-p", "com.apple.quarantine"])
            .arg(target.path().join("a"))
            .output()
            .unwrap();
        let value = String::from_utf8(output.stdout).unwrap();
        assert!(value.contains(";beam;"), "{value}");
    }

    #[test]
    fn files_with_the_same_name_are_told_apart() {
        let temp = tempfile::tempdir().unwrap();
        let paths = ["one", "two"].map(|folder| temp.path().join(folder).join("a.txt"));
        for path in &paths {
            fs::create_dir(path.parent().unwrap()).unwrap();
            fs::write(path, path.to_string_lossy().as_bytes()).unwrap();
        }
        let (stream, part) = pack(&paths);
        assert_eq!(part.name.as_deref(), Some("a.txt and 1 more"));
        let (target, unpacked) = try_unpack(&stream, &part);
        assert_eq!(unpacked.unwrap().names, ["a.txt", "a (2).txt"]);
        let second = fs::read_to_string(target.path().join("a (2).txt")).unwrap();
        assert!(second.ends_with("two/a.txt"));
    }

    #[test]
    fn paths_and_links_that_leave_the_folder_are_refused() {
        use EntryType::{Directory, Link, Regular, Symlink};
        for entries in [
            &[("../x", Regular, "x")][..],
            &[("/tmp/beam-escaped", Regular, "x")],
            &[("a", Directory, ""), ("a/../../x", Regular, "x")],
            &[("..", Directory, "")],
            // The folder was never announced.
            &[("a/x", Regular, "x")],
            &[("a", Directory, ""), ("a/x", Symlink, "/etc")],
            &[("a", Directory, ""), ("a/x", Symlink, "../b")],
            &[("a", Directory, ""), ("a/x", Symlink, "b/../../..")],
            &[("x", Symlink, "y")],
            // Through a link that is fine by itself.
            &[
                ("a", Directory, ""),
                ("a/b", Directory, ""),
                ("a/x", Symlink, "b"),
                ("a/x/y", Regular, "x"),
            ],
            &[("a", Regular, "x"), ("b", Link, "a")],
            &[("a", EntryType::Fifo, "")],
        ] {
            let (stream, part) = forged(entries);
            let (target, result) = try_unpack(&stream, &part);
            assert!(matches!(result, Err(Problem::Invalid(_))), "{entries:?}");
            assert!(!target.path().parent().unwrap().join("x").exists());
        }
        let fine = [
            ("a", Directory, ""),
            ("a/b", Directory, ""),
            ("a/b/x", Symlink, "../c"),
        ];
        let (stream, part) = forged(&fine);
        try_unpack(&stream, &part).1.unwrap();
    }

    #[test]
    fn a_stream_must_match_what_was_announced() {
        use EntryType::Regular;
        let (stream, part) = forged(&[("a", Regular, "aaa"), ("b", Regular, "bbb")]);
        try_unpack(&stream, &part).1.unwrap();
        for (entries, size) in [(1, 6), (3, 6), (2, 5), (2, 7)] {
            let wrong = Part {
                entries,
                size,
                ..part.clone()
            };
            refused(&stream, &wrong);
        }
        for length in [0, 100, 512, 700, 1024, 1300] {
            refused(&stream[..length], &part);
        }
        assert!(refused(&[&stream[..], b"more"].concat(), &part).contains("after the end"));
        let (twice, part) = forged(&[("a", Regular, "1"), ("A", Regular, "2")]);
        // Most Macs don't tell upper and lower case apart in file names.
        if tempfile::tempdir().is_ok_and(|temp| {
            fs::write(temp.path().join("a"), "").unwrap();
            temp.path().join("A").exists()
        }) {
            assert!(refused(&twice, &part).contains("same name"));
        }
    }

    #[test]
    fn a_name_that_does_not_work_here_is_named_and_nothing_is_overwritten() {
        use EntryType::{Directory, Regular};
        let (stream, part) = forged(&[
            ("dir", Directory, ""),
            ("dir/Read", Regular, "1"),
            ("dir/read", Regular, "2"),
        ]);
        let (target, result) = try_unpack(&stream, &part);
        let [first, second] = ["dir/Read", "dir/read"].map(|name| target.path().join(name));
        assert_eq!(fs::read(first).unwrap(), b"1");
        match result {
            Ok(_) => assert_eq!(fs::read(second).unwrap(), b"2"),
            // Most Macs don't tell upper and lower case apart.
            Err(error) => assert!(error.to_string().contains("dir/read"), "{error}"),
        }
        // Too long for any system.
        let long = "x".repeat(256);
        let (stream, part) = pack_named(&long);
        assert!(refused(&stream, &part).contains(&long));
    }

    /// Names that are not valid text exist on Linux only.
    #[test]
    fn a_name_that_is_not_text_only_fails_on_a_mac() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let name = OsStr::from_bytes(b"caf\xe9.txt");
        let (stream, part) = pack_named(name);
        if cfg!(target_os = "macos") {
            assert!(refused(&stream, &part).contains(".txt"));
        } else {
            let (target, result) = try_unpack(&stream, &part);
            assert_eq!(result.unwrap().names, [name]);
            assert!(target.path().join(name).exists());
        }
    }

    /// One file with a name that this device may not be able to create.
    fn pack_named(name: impl AsRef<Path>) -> (Vec<u8>, Part) {
        let mut tar = Builder::new(Vec::new());
        let mut header = Header::new_gnu();
        header.set_mode(0o644);
        header.set_mtime(1);
        header.set_size(1);
        tar.append_data(&mut header, name, &b"x"[..]).unwrap();
        let part = Part {
            entries: 1,
            ..Part::data(Format::Files, 1)
        };
        (tar.into_inner().unwrap(), part)
    }

    #[test]
    fn parts_of_a_stream_fit_together() {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir(temp.path().join("dir")).unwrap();
        for (name, size) in [("a", 0), ("b", 1), ("c", 512), ("d", 1300)] {
            fs::write(temp.path().join("dir").join(name), name.repeat(size)).unwrap();
        }
        let paths = [temp.path().join("dir")];
        let (whole, _) = pack(&paths);
        let archive = Archive::of(&paths).unwrap();
        for size in [1, 100, 512, 1000, 5000, 100_000] {
            let mut joined = Vec::new();
            for start in (0..archive.length()).step_by(size) {
                let end = archive.length().min(start + size as u64);
                let sent = AtomicU64::new(0);
                archive.write(start..end, &mut joined, &sent).unwrap();
                assert_eq!((joined.len() as u64, sent.into_inner()), (end, end));
            }
            assert!(joined == whole, "{size}");
        }
    }

    #[test]
    fn a_file_that_changes_is_named() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("log.txt");
        fs::write(&path, "one").unwrap();
        let archive = Archive::of(std::slice::from_ref(&path)).unwrap();
        fs::write(&path, "one, two").unwrap();
        let mut stream = Vec::new();
        let mut write = || {
            let everything = 0..archive.length();
            archive.write(everything, &mut stream, &AtomicU64::new(0))
        };
        let error = write().unwrap_err();
        assert!(error.to_string().contains("log.txt changed"), "{error}");
        fs::remove_file(&path).unwrap();
        let error = write().unwrap_err();
        assert!(error.to_string().contains("log.txt"), "{error}");
    }

    #[test]
    fn what_cannot_be_sent_is_explained() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("dir");
        fs::create_dir(&folder).unwrap();
        symlink("/etc/hosts", folder.join("hosts")).unwrap();
        let error = |path: &Path| Archive::of(&[path.to_owned()]).err().unwrap().to_string();
        assert!(error(&folder).contains("is a link to /etc/hosts"));
        fs::remove_file(folder.join("hosts")).unwrap();
        assert!(error(&folder.join("gone")).contains("gone"));
        assert!(error(Path::new("/")).contains("can't be sent"));

        let _socket = std::os::unix::net::UnixListener::bind(folder.join("s")).unwrap();
        let archive = Archive::of(std::slice::from_ref(&folder)).unwrap();
        assert_eq!(archive.left_out, [folder.join("s")]);
        assert_eq!(archive.part().entries, 1);
        assert!(Archive::of(&[folder.join("s")]).unwrap().is_empty());
        // A folder can be named by where it is.
        let archive = Archive::of(&[folder.join(".")]).unwrap();
        assert_eq!(archive.part().name.as_deref(), Some("dir"));
    }
}

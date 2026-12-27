//! Files and folders as one tar stream. A peer that sends something else than it announced, or
//! tries to write outside of the target folder, is refused.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, DirBuilder, File, Metadata, OpenOptions, Permissions};
use std::io::{self, ErrorKind, Read, Write, empty};
use std::os::unix::fs::{
    DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink,
};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use tar::{Builder, EntryType, Header};

use super::files::numbered;
use super::macos::quarantine;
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

impl Archive {
    /// Lists these files and folders, with everything in the folders.
    pub fn of(paths: &[PathBuf]) -> Result<Self> {
        let mut archive = Self {
            entries: Vec::new(),
            size: 0,
            names: Vec::new(),
            left_out: Vec::new(),
        };
        // Without telling upper and lower case apart, because the other Mac may not.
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
            archive.add(path, PathBuf::from(&name), &details)?;
            if archive.entries.len() > before {
                archive.names.push(name);
            }
        }
        Ok(archive)
    }

    fn add(&mut self, path: &Path, name: PathBuf, details: &Metadata) -> Result<()> {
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
                self.add(&path, name.join(entry.file_name()), &details)?;
            }
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// What to announce to the other device.
    pub fn part(&self) -> Part {
        Part {
            name: Some(label(&self.names)),
            entries: self.entries.len() as u64,
            ..Part::data(Format::Files, self.size)
        }
    }

    /// Writes the stream, adding to `sent` as the content of the files goes out. Fails if a file
    /// is not the same any more.
    pub fn write(&self, out: impl Write, sent: &AtomicU64) -> Result<()> {
        let mut tar = Builder::new(out);
        for source in &self.entries {
            let mut header = Header::new_gnu();
            header.set_mode(source.mode);
            let modified = source.modified.duration_since(UNIX_EPOCH);
            header.set_mtime(modified.map_or(0, |time| time.as_secs()));
            header.set_size(0);
            match &source.kind {
                Kind::Folder => {
                    header.set_entry_type(EntryType::Directory);
                    tar.append_data(&mut header, &source.name, empty())?;
                }
                Kind::Link(target) => {
                    header.set_entry_type(EntryType::Symlink);
                    tar.append_link(&mut header, &source.name, target)?;
                }
                Kind::File => {
                    header.set_size(source.size);
                    let path = source.path.display();
                    let file =
                        File::open(&source.path).with_context(|| format!("can't read {path}"))?;
                    let changed = || format!("{path} changed while it was being sent. Try again");
                    ensure!(source.is_same(&file)?, changed());
                    let mut reader = Counted {
                        content: (&file).take(source.size),
                        sent,
                    };
                    tar.append_data(&mut header, &source.name, &mut reader)
                        .with_context(|| format!("can't send {path}"))?;
                    let complete = reader.content.limit() == 0;
                    ensure!(complete && source.is_same(&file)?, changed());
                }
            }
        }
        tar.finish()?;
        Ok(())
    }
}

impl Source {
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

struct Counted<'a> {
    content: io::Take<&'a File>,
    sent: &'a AtomicU64,
}

impl Read for Counted<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.content.read(buffer)?;
        self.sent.fetch_add(count as u64, Ordering::Relaxed);
        Ok(count)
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
    fn saving(error: io::Error) -> Self {
        match error.kind() {
            // The folder was empty, so the stream has the name twice.
            ErrorKind::AlreadyExists => Self::Invalid("it has two files with the same name".into()),
            ErrorKind::InvalidInput | ErrorKind::InvalidFilename => {
                Self::Invalid("it has a file name that can't be used".into())
            }
            _ => Self::Local(error),
        }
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

    /// Sets the final permissions of a folder in `names` that is now at `path`, and of everything
    /// in it.
    pub fn finish(&self, name: &OsString, path: &Path) -> io::Result<()> {
        // The innermost ones first, while the ones around them can still be entered.
        for folder in self.folders.iter().rev() {
            if let Ok(inside) = folder.name.strip_prefix(name) {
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
                created.map_err(Problem::saving)?;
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
                        symlink(target, &path).map_err(Problem::saving)?;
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
                if save().map_err(Problem::saving)? != expected {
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
        archive.write(&mut stream, &AtomicU64::new(0)).unwrap();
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
        assert!(value.contains(";ipclip;"), "{value}");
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
            &[("/tmp/ipclip-escaped", Regular, "x")],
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
    fn a_file_that_changes_is_named() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("log.txt");
        fs::write(&path, "one").unwrap();
        let archive = Archive::of(std::slice::from_ref(&path)).unwrap();
        fs::write(&path, "one, two").unwrap();
        let mut stream = Vec::new();
        let error = archive.write(&mut stream, &AtomicU64::new(0)).unwrap_err();
        assert!(error.to_string().contains("log.txt changed"), "{error}");
        fs::remove_file(&path).unwrap();
        let error = archive.write(&mut stream, &AtomicU64::new(0)).unwrap_err();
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

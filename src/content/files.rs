//! Copied files are kept as a snapshot until they were sent. Received ones are saved under a
//! name that is still free.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use super::archive::{Archive, Unpacked, label, unpack};
use super::pipe::PipeReader;
use super::system::{quarantine, rename_new, unlock};
use crate::clipboard::Formats;
use crate::config::Size;
use crate::protocol::{Format, Part, files};
use crate::store::{Draft, Store};
use crate::words;

/// Why a copied folder is not sent.
pub const FOLDER: &str = "folders are only sent by hand, with: beam send";

/// What became of files that were copied together.
#[derive(Default)]
pub struct Snapshot {
    pub kept: Option<(Draft, Part)>,
    /// What will not be sent, and why.
    pub left_out: Vec<(Part, String)>,
}

/// Keeps a copy of these files as they are now. On the same disk that takes no extra space.
/// `space_problem` says why a number of bytes can't be kept, if so. Can block for a long time,
/// because macOS may ask the user for permission.
pub fn snapshot(
    store: &Store,
    paths: &[PathBuf],
    limit: Size,
    space_problem: impl FnOnce(u64) -> Result<Option<&'static str>>,
) -> Result<Snapshot> {
    let mut left_out: BTreeMap<String, Vec<OsString>> = BTreeMap::new();
    let mut leave_out = |path: &Path, reason: &str| {
        let names = left_out.entry(reason.to_owned()).or_default();
        names.push(path.file_name().unwrap_or(path.as_os_str()).to_owned());
    };
    let mut kept = Vec::new();
    let mut size = 0;
    for path in paths {
        match fs::metadata(path) {
            Ok(details) if details.is_file() => {
                size += details.len();
                kept.push(path);
            }
            Ok(details) if details.is_dir() => leave_out(path, FOLDER),
            Ok(_) => leave_out(path, "it is not a file"),
            Err(error) => leave_out(path, &unreadable(&error)),
        }
    }
    let mut draft = None;
    let mut problem = None;
    if size > limit.0 {
        problem = Some(over_limit(limit));
    } else if !kept.is_empty() {
        problem = space_problem(size)?.map(str::to_owned);
        if problem.is_none() {
            let folder = store.draft()?;
            match copy_all(&kept, folder.path(), size) {
                Ok(part) => draft = Some((folder, part)),
                Err(error) => {
                    problem = Some(match error.downcast_ref() {
                        Some(error) => unreadable(error),
                        None => format!("{error:#}"),
                    });
                }
            }
        }
    }
    let mut left_out: Vec<_> = left_out
        .into_iter()
        .map(|(reason, names)| (named(&names, 0), reason))
        .collect();
    if let Some(problem) = problem {
        let names: Vec<_> = kept.iter().filter_map(|path| path.file_name()).collect();
        let names: Vec<_> = names.into_iter().map(OsStr::to_owned).collect();
        left_out.push((named(&names, size), problem));
    }
    Ok(Snapshot {
        kept: draft,
        left_out,
    })
}

/// Why an item that is too large for this device's own setting is not sent.
pub fn over_limit(limit: Size) -> String {
    format!("over the {limit} limit")
}

/// Describes files for the history only.
pub fn named(names: &[OsString], size: u64) -> Part {
    Part {
        name: Some(label(names)),
        ..Part::data(Format::Files, size)
    }
}

fn unreadable(error: &std::io::Error) -> String {
    match error.kind() {
        ErrorKind::NotFound => "it is gone".into(),
        ErrorKind::PermissionDenied => words::CANT_READ_FILE.into(),
        _ => error.to_string(),
    }
}

fn copy_all(paths: &[&PathBuf], folder: &Path, size: u64) -> Result<Part> {
    for path in paths {
        let name = path.file_name().context("it has no name")?;
        let copy = (1..)
            .map(|number| folder.join(numbered(name, number)))
            .find(|copy| copy.symlink_metadata().is_err())
            .context("it has no name")?;
        fs::copy(path, &copy)?;
        unlock(&copy)?;
    }
    let part = Archive::of(&contents(folder)?)?.part();
    if part.size != size {
        bail!("it changed while it was being copied");
    }
    Ok(part)
}

/// The files and folders in a folder, sorted by name.
pub fn contents(folder: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut paths = fs::read_dir(folder)?
        .map(|entry| Ok(entry?.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    paths.sort();
    Ok(paths)
}

/// Adds a number to a file name, like `report (2).pdf`. The first one stays as it is.
pub fn numbered(name: &OsStr, number: u32) -> OsString {
    if number == 1 {
        return name.to_owned();
    }
    let path = Path::new(name);
    let mut numbered = path.file_stem().unwrap_or(name).to_owned();
    numbered.push(format!(" ({number})"));
    if let Some(extension) = path.extension() {
        numbered.push(".");
        numbered.push(extension);
    }
    numbered
}

/// Saves something sent by hand in this folder, once it arrived completely. Returns where it is.
pub fn save(mut stream: PipeReader, parts: &[Part], folder: &Path) -> Result<Vec<PathBuf>> {
    // In the same folder, so that moving it to its place takes one step.
    let temp = tempfile::Builder::new()
        .prefix(".beam-")
        .tempdir_in(folder)
        .with_context(|| format!("can't write to {}", folder.display()))?;
    let unpacked = match files(parts) {
        Some(part) => unpack(stream, temp.path(), part)?,
        None => {
            let mut data = Vec::new();
            stream.read_to_end(&mut data)?;
            let formats = Formats::from_parts(parts, &data)?;
            let (name, content) = match formats.get(Format::Text) {
                Some(text) => ("text.txt", text),
                None => (
                    "image.png",
                    formats.get(Format::Png).context("it is empty")?,
                ),
            };
            let mut file = File::create_new(temp.path().join(name))?;
            file.write_all(content)?;
            quarantine(&file)?;
            Unpacked::file(name)
        }
    };
    let mut saved = Vec::new();
    for name in &unpacked.names {
        let path = move_new(&temp.path().join(name), folder, name)?;
        unpacked.finish(name, &path)?;
        saved.push(path);
    }
    Ok(saved)
}

/// Moves something into a folder without replacing anything that is there.
fn move_new(from: &Path, folder: &Path, name: &OsStr) -> Result<PathBuf> {
    for number in 1.. {
        let path = folder.join(numbered(name, number));
        match rename_new(from, &path) {
            Ok(()) => return Ok(path),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(error).with_context(|| format!("can't write {}", path.display()));
            }
        }
    }
    bail!("there is no free name for it")
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::process::Command;

    use super::*;
    use crate::config::{Config, Home};
    use crate::db::Db;

    fn setup() -> (tempfile::TempDir, Store, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let home = Home::open(Some(temp.path().join("home"))).unwrap();
        let db = Db::open(&home).unwrap();
        let store = Store::open(&home, &Config::default(), db).unwrap();
        let folder = temp.path().join("files");
        fs::create_dir(&folder).unwrap();
        (temp, store, folder)
    }

    #[test]
    fn a_snapshot_is_not_affected_by_later_changes() {
        let (_temp, store, folder) = setup();
        let paths = ["a.txt", "locked.txt"].map(|name| folder.join(name));
        for path in &paths {
            fs::write(path, "before").unwrap();
        }
        // Only macOS lets users lock their files.
        let chflags = |flag| {
            let mut command = Command::new("/usr/bin/chflags");
            let command = command.arg(flag).arg(&paths[1]);
            assert!(cfg!(not(target_os = "macos")) || command.status().unwrap().success());
        };
        chflags("uchg");
        let snapshot = snapshot(&store, &paths, Size(100), |_| Ok(None)).unwrap();
        chflags("nouchg");
        fs::write(&paths[0], "after, and longer").unwrap();
        fs::remove_file(&paths[1]).unwrap();
        assert!(snapshot.left_out.is_empty());
        let (draft, part) = snapshot.kept.unwrap();
        assert_eq!((part.size, part.entries), (12, 2));
        let kept = draft.path().to_owned();
        for path in contents(&kept).unwrap() {
            assert_eq!(fs::read(path).unwrap(), b"before");
        }
        drop(draft);
        assert!(!kept.exists());
    }

    #[test]
    fn what_is_not_copied_is_explained() {
        let (_temp, store, folder) = setup();
        fs::write(folder.join("small"), "x").unwrap();
        fs::write(folder.join("large"), "x".repeat(101)).unwrap();
        fs::write(folder.join("private"), "x").unwrap();
        fs::set_permissions(folder.join("private"), fs::Permissions::from_mode(0o0)).unwrap();
        fs::create_dir(folder.join("dir")).unwrap();
        symlink("dir", folder.join("link")).unwrap();
        let try_with = |names: &[&str]| {
            let paths: Vec<_> = names.iter().map(|name| folder.join(name)).collect();
            let snapshot = snapshot(&store, &paths, Size(100), |_| Ok(None)).unwrap();
            let left_out: Vec<_> = snapshot
                .left_out
                .into_iter()
                .map(|(part, reason)| format!("{}: {reason}", part.name.unwrap()))
                .collect();
            let kept = snapshot.kept.map(|(_, part)| part.name.unwrap());
            (kept.unwrap_or_default(), left_out.join("; "))
        };
        let (kept, left_out) = try_with(&["small", "dir", "link"]);
        assert_eq!(kept, "small");
        assert_eq!(left_out, format!("dir and 1 more: {FOLDER}"));
        let (kept, left_out) = try_with(&["small", "large"]);
        assert_eq!(kept, "");
        assert_eq!(left_out, "small and 1 more: over the 100B limit");
        let full = snapshot(&store, &[folder.join("small")], Size(100), |size| {
            assert_eq!(size, 1);
            Ok(Some("low disk space"))
        });
        assert_eq!(full.unwrap().left_out[0].1, "low disk space");
        assert_eq!(try_with(&["gone"]).1, "gone: it is gone");
        assert_eq!(
            try_with(&["private"]).1,
            format!("private: {}", words::CANT_READ_FILE)
        );
    }

    #[test]
    fn numbers_go_before_the_extension() {
        for (name, expected) in [
            ("dir", "dir (2)"),
            ("report.pdf", "report (2).pdf"),
            ("a.tar.gz", "a.tar (2).gz"),
            (".hidden", ".hidden (2)"),
            ("My App.app", "My App (2).app"),
        ] {
            assert_eq!(numbered(name.as_ref(), 2), expected);
        }
    }
}

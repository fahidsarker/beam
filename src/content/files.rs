//! Copied files are kept as a snapshot until they were sent. Received ones are saved under a
//! name that is still free.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fmt::Display;
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use tempfile::TempDir;

use super::archive::{Archive, IsHidden, Unpacked, label, unpack};
use super::pipe::PipeReader;
use super::system::{copy, quarantine, rename_new};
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
        let place = (1..)
            .map(|number| folder.join(numbered(name, number)))
            .find(|place| place.symlink_metadata().is_err())
            .context("it has no name")?;
        copy(path, &place)?;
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

/// What the names of beam's temporary files and folders start with.
pub const TEMPORARY: &str = ".beam-";

/// A place for what is still arriving. It is in the same folder, so that moving something to its
/// final place takes one step.
fn temporary_in(folder: &Path) -> Result<TempDir> {
    tempfile::Builder::new()
        .prefix(TEMPORARY)
        .tempdir_in(folder)
        .with_context(|| format!("can't write to {}", folder.display()))
}

/// Saves something sent by hand in this folder, once it arrived completely. Returns where it is.
pub fn save(mut stream: PipeReader, parts: &[Part], folder: &Path) -> Result<Vec<PathBuf>> {
    let temp = temporary_in(folder)?;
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

/// Saves files and folders under these names, once they arrived completely. The folder is created if
/// it is missing. With `force`, files are replaced and folders merged. Returns where they are.
pub fn save_as(
    stream: PipeReader,
    part: &Part,
    names: &[OsString],
    folder: &Path,
    force: bool,
) -> Result<Vec<PathBuf>> {
    // A link that leads nowhere is there too, and can't be used.
    let existing = folder.ancestors().find(|f| f.symlink_metadata().is_ok());
    let existing = existing
        .filter(|existing| existing.is_dir())
        .with_context(|| cant_use(folder))?;
    let arriving = Arriving::near(existing)?;
    let arrived = arriving.receive(stream, part, names)?;
    arrived.put(folder, force, &|_, _| false)
}

fn cant_use(folder: &Path) -> String {
    format!("can't use {} as a folder", folder.display())
}

/// A place for files and folders until all of them arrived. Dropping it removes them.
pub struct Arriving(TempDir);

impl Arriving {
    /// `folder` has to be on the same disk as the final place.
    pub fn near(folder: &Path) -> Result<Self> {
        temporary_in(folder).map(Self)
    }

    /// Unpacks a stream that has to have exactly these files and folders at its top level.
    pub fn receive(self, stream: PipeReader, part: &Part, names: &[OsString]) -> Result<Arrived> {
        let unpacked = unpack(stream, self.0.path(), part)?;
        // Otherwise the other device could choose what it creates here.
        ensure!(
            unpacked.names == names,
            "something else arrived than expected"
        );
        Ok(Arrived {
            temp: self.0,
            unpacked,
        })
    }
}

/// Files and folders that arrived completely, but are not in their final place yet.
pub struct Arrived {
    temp: TempDir,
    unpacked: Unpacked,
}

impl Arrived {
    /// Moves them into a folder, which is created if it is missing. What `is_hidden` says is never
    /// replaced or merged.
    pub fn put(&self, folder: &Path, force: bool, is_hidden: IsHidden) -> Result<Vec<PathBuf>> {
        let missing = folder.ancestors().take_while(|folder| !folder.exists());
        let missing: Vec<_> = missing.collect();
        let created = fs::create_dir_all(folder).with_context(|| cant_use(folder));
        let moved = created.and_then(|()| self.move_into(folder, force, is_hidden));
        if moved.is_err() {
            for folder in missing {
                // Stays if something else is in it by now.
                let _ = fs::remove_dir(folder);
            }
        }
        moved
    }

    /// Finds out first whether it works, so that nothing is changed if it doesn't.
    fn move_into(&self, folder: &Path, force: bool, is_hidden: IsHidden) -> Result<Vec<PathBuf>> {
        let Self { temp, unpacked } = self;
        let places = unpacked.names.iter().map(|name| folder.join(name));
        let places: Vec<_> = places.collect();
        for (name, place) in unpacked.names.iter().zip(&places) {
            check_place(&temp.path().join(name), place, force, is_hidden)?;
        }
        let mut moved = 0;
        for (name, place) in unpacked.names.iter().zip(&places) {
            let result = merge(
                unpacked,
                &temp.path().join(name),
                Path::new(name),
                place,
                force,
                &mut moved,
            );
            result.with_context(|| match moved {
                0 => "nothing was changed".to_owned(),
                moved => format!("only a part of it was saved (moved so far: {moved})"),
            })?;
        }
        Ok(places)
    }
}

pub const ADD_FORCE: &str = "Add --force to replace it";

/// Whether something with this name can be saved here.
pub fn check_name_is_free(place: &Path, is_folder: bool, force: bool) -> Result<()> {
    let Ok(there) = place.symlink_metadata() else {
        return Ok(());
    };
    let shown = place.display();
    ensure!(force, "{shown} already exists. {ADD_FORCE}");
    ensure!(
        is_folder == there.is_dir(),
        "{shown} {}, so it can't be replaced. Move it away first",
        if is_folder {
            "isn't a folder, but the new one is"
        } else {
            "is a folder, but the new one isn't"
        }
    );
    Ok(())
}

/// Why something is not replaced, even with `force`.
pub fn belongs_to_beam(shown: impl Display) -> String {
    format!("{shown} belongs to beam itself, so it can't be replaced")
}

/// Like [`check_name_is_free`], for everything in a folder too.
fn check_place(from: &Path, to: &Path, force: bool, is_hidden: IsHidden) -> Result<()> {
    let is_folder = from.symlink_metadata()?.is_dir();
    check_name_is_free(to, is_folder, force)?;
    let Ok(there) = to.symlink_metadata() else {
        return Ok(());
    };
    ensure!(!is_hidden(to, &there), belongs_to_beam(to.display()));
    if is_folder {
        for path in contents(from)? {
            let to = to.join(path.file_name().unwrap_or_default());
            check_place(&path, &to, force, is_hidden)?;
        }
    }
    Ok(())
}

/// Moves a file or folder to a place that was checked. `name` is what it is called in the archive.
/// Without `force`, what appeared there since the check is not touched.
fn merge(
    unpacked: &Unpacked,
    from: &Path,
    name: &Path,
    to: &Path,
    force: bool,
    moved: &mut usize,
) -> Result<()> {
    let cant_write = || format!("can't write {}", to.display());
    match to.symlink_metadata() {
        Ok(there) if force && there.is_dir() => {
            for path in contents(from)? {
                let inside = path.file_name().unwrap_or_default();
                let name = name.join(inside);
                merge(unpacked, &path, &name, &to.join(inside), force, moved)?;
            }
            return Ok(());
        }
        // A folder that appeared since the check is not replaced by this either.
        Ok(_) if force => fs::rename(from, to),
        _ => rename_new(from, to),
    }
    .with_context(cant_write)?;
    *moved += 1;
    unpacked.finish(name, to).with_context(cant_write)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::process::Command;
    use std::time::{Duration, UNIX_EPOCH};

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
    fn a_snapshot_keeps_when_files_were_modified() {
        let (_temp, store, folder) = setup();
        let old = UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        // The second one may only be read, and so may its copy.
        let paths = [("a.txt", 0o644), ("b.txt", 0o400)].map(|(name, mode)| {
            let path = folder.join(name);
            fs::write(&path, "x").unwrap();
            File::open(&path).unwrap().set_modified(old).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            path
        });
        let snapshot = snapshot(&store, &paths, Size(100), |_| Ok(None)).unwrap();
        let (draft, _) = snapshot.kept.unwrap();
        let kept = contents(draft.path()).unwrap();
        let times = kept.iter().map(|path| path.metadata()?.modified());
        assert_eq!(times.collect::<Result<Vec<_>, _>>().unwrap(), [old, old]);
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

    /// Everything in a folder, like `dir/a.txt=content`.
    fn tree(folder: &Path) -> Vec<String> {
        let mut found = Vec::new();
        for path in contents(folder).unwrap() {
            let name = path.file_name().unwrap().to_str().unwrap();
            if path.is_symlink() || path.is_file() {
                let content = fs::read_to_string(&path).unwrap_or_default();
                found.push(format!("{name}={content}"));
            } else {
                found.push(format!("{name}/"));
                found.extend(tree(&path).iter().map(|inside| format!("{name}/{inside}")));
            }
        }
        found
    }

    /// Creates files, like `dir/a.txt=content`, and folders, like `dir/`.
    fn plant(folder: &Path, files: &[&str]) {
        for file in files {
            match file.split_once('=') {
                Some((name, content)) => {
                    fs::create_dir_all(folder.join(name).parent().unwrap()).unwrap();
                    fs::write(folder.join(name), content).unwrap();
                }
                None => fs::create_dir_all(folder.join(file)).unwrap(),
            }
        }
    }

    /// Saves `new` in a folder that has `old` in it.
    fn save_over(old: &[&str], new: &[&str], force: bool) -> (Result<Vec<PathBuf>>, Vec<String>) {
        let temp = tempfile::tempdir().unwrap();
        let [from, to] = ["from", "to"].map(|name| temp.path().join(name));
        plant(temp.path(), &["from/", "to/"]);
        plant(&from, new);
        plant(&to, old);
        let archive = Archive::of(&contents(&from).unwrap()).unwrap();
        let mut stream = Vec::new();
        let everything = 0..archive.length();
        archive
            .write(everything, &mut stream, &Default::default())
            .unwrap();
        let names: Vec<_> = contents(&from).unwrap();
        let names: Vec<_> = names
            .iter()
            .map(|path| path.file_name().unwrap().into())
            .collect();
        let saved = save_as(stream.into(), &archive.part(), &names, &to, force);
        (saved, tree(&to))
    }

    #[test]
    fn only_force_replaces_files_and_merges_folders() {
        let old = ["a=1", "dir/keep=1", "dir/sub/x=1"];
        let new = ["b=2", "dir/new=2", "dir/sub/x=2", "dir/sub/y=2"];
        let before = ["a=1", "dir/", "dir/keep=1", "dir/sub/", "dir/sub/x=1"];
        let (result, after) = save_over(&old, &new, false);
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains("dir already exists") && error.contains("--force"),
            "{error}"
        );
        assert_eq!(after, before);

        let (result, after) = save_over(&old, &new, true);
        assert_eq!(result.unwrap().len(), 2);
        let merged = [
            "dir/",
            "dir/keep=1",
            "dir/new=2",
            "dir/sub/",
            "dir/sub/x=2",
            "dir/sub/y=2",
        ];
        assert_eq!(after, [&["a=1", "b=2"], &merged[..]].concat());

        // Nothing is changed if a part of it can't be.
        for (old, new) in [
            (["b/", "z=1"], ["a=2", "b=2"]),
            (["b=1", "z=1"], ["a=2", "b/"]),
            (["dir/b/x=1", "z=1"], ["dir/a=2", "dir/b=2"]),
            (["dir/b=1", "z=1"], ["dir/a=2", "dir/b/x=2"]),
        ] {
            let (_, before) = save_over(&old, &[], true);
            let (result, after) = save_over(&old, &new, true);
            let error = result.unwrap_err().to_string();
            assert!(error.contains("can't be replaced"), "{error}");
            assert_eq!(after, before);
        }
    }

    #[test]
    fn what_appears_after_the_check_is_only_replaced_with_force() {
        for (new, old) in [("a=2", "a=1"), ("a/x=2", "a/x=1"), ("a/x=2", "a/")] {
            let temp = tempfile::tempdir().unwrap();
            let (from, to) = (temp.path().join("from"), temp.path().join("to"));
            plant(temp.path(), &["from/", "to/"]);
            plant(&from, &[new]);
            plant(&to, &[old]);
            let unpacked = Unpacked::default();
            let before = tree(&to);
            let mut moved = 0;
            let mut merge = |force| {
                let (from, to) = (from.join("a"), to.join("a"));
                merge(&unpacked, &from, Path::new("a"), &to, force, &mut moved)
            };
            let error = merge(false).unwrap_err();
            let error = error.downcast_ref::<std::io::Error>().unwrap();
            assert_eq!(error.kind(), ErrorKind::AlreadyExists);
            assert_eq!(tree(&to), before);
            merge(true).unwrap();
            assert!(tree(&to).contains(&new.to_owned()));
            assert_eq!(moved, 1);
        }
    }

    #[test]
    fn what_was_not_asked_for_is_not_saved() {
        let temp = tempfile::tempdir().unwrap();
        plant(temp.path(), &["from/.zshrc=x"]);
        let archive = Archive::of(&contents(&temp.path().join("from")).unwrap()).unwrap();
        let mut stream = Vec::new();
        let everything = 0..archive.length();
        archive
            .write(everything, &mut stream, &Default::default())
            .unwrap();
        let folder = temp.path().join("new/folder");
        let save = |stream: &[u8], name: &str| {
            let names = [name.into()];
            save_as(
                stream.to_vec().into(),
                &archive.part(),
                &names,
                &folder,
                false,
            )
        };
        let error = save(&stream, "notes.txt").unwrap_err().to_string();
        assert!(error.contains("something else"), "{error}");
        save(&stream[..600], ".zshrc").unwrap_err();
        // Nothing is read if the folder can't be used.
        symlink("gone", temp.path().join("link")).unwrap();
        let elsewhere = temp.path().join("link/folder");
        let part = archive.part();
        let error = save_as(Vec::new().into(), &part, &[], &elsewhere, false).unwrap_err();
        assert!(error.to_string().contains("as a folder"), "{error}");
        // The folders were only created for this.
        assert!(!temp.path().join("new").exists());
        assert_eq!(save(&stream, ".zshrc").unwrap(), [folder.join(".zshrc")]);
    }

    #[test]
    fn a_link_is_replaced_and_not_followed() {
        let temp = tempfile::tempdir().unwrap();
        plant(
            temp.path(),
            &["from/a=2", "from/dir/x=2", "to/", "other/x=1", "file=1"],
        );
        let to = temp.path().join("to");
        symlink("../file", to.join("a")).unwrap();
        symlink("../other", to.join("dir")).unwrap();
        let save = |name: &str| {
            let archive = Archive::of(&[temp.path().join("from").join(name)]).unwrap();
            let mut stream = Vec::new();
            let everything = 0..archive.length();
            archive
                .write(everything, &mut stream, &Default::default())
                .unwrap();
            save_as(stream.into(), &archive.part(), &[name.into()], &to, true)
        };
        save("a").unwrap();
        save("dir").unwrap_err();
        assert!(!to.join("a").is_symlink());
        assert_eq!(fs::read(to.join("a")).unwrap(), b"2");
        for (path, content) in [("file", b"1"), ("other/x", b"1")] {
            assert_eq!(fs::read(temp.path().join(path)).unwrap(), content);
        }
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

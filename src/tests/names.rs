use std::fs;
use std::path::{Path, PathBuf};

fn files_in(folder: &Path, found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files_in(&path, found);
        } else {
            found.push(path);
        }
    }
}

#[test]
fn the_old_name_is_gone() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    // Everything that is part of the project, but not what is built from it.
    for entry in fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap();
        match name {
            ".git" | "target" | "_dev" | ".DS_Store" => {}
            _ if path.is_dir() => files_in(&path, &mut files),
            _ => files.push(path),
        }
    }
    assert!(files.len() > 40, "{files:?}");
    // In two parts, so that this file doesn't contain it.
    let old = ["ip", "clip"].concat();
    for file in files {
        let name = file.strip_prefix(root).unwrap().to_string_lossy();
        assert!(!name.contains(&old), "{name}");
        let content = String::from_utf8_lossy(&fs::read(&file).unwrap()).to_lowercase();
        assert!(!content.contains(&old), "{name}");
    }
}

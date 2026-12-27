// The small files in the folder of a world such as its rules and settings.

use std::collections::BTreeMap;
use std::fs::{self, DirEntry};
use std::io::Result;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

const FOLDER: &str = "data";
/// Holds the unique id of a world.
const IDENTITY: &str = "data/paper/metadata.dat";
// Files larger than this are not part of a world.
const LARGEST: u64 = 16 * 1024 * 1024;

/// Path, size and time of every small file. It changes when one of them does.
pub(crate) type Stamp = Vec<(PathBuf, u64, Option<SystemTime>)>;

fn walk(dir: &Path, each: &mut dyn FnMut(&DirEntry) -> Result<()>) -> Result<()> {
    let Ok(list) = fs::read_dir(dir) else {
        return Ok(());
    };
    for entry in list {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            walk(&entry.path(), each)?;
        } else if kind.is_file() {
            each(&entry)?;
        }
    }
    Ok(())
}

/// Tells how the small files of a folder look now.
pub(crate) fn stamp(folder: &Path) -> Result<Stamp> {
    let mut out = Stamp::new();
    walk(&folder.join(FOLDER), &mut |e| {
        let about = e.metadata()?;
        out.push((e.path(), about.len(), about.modified().ok()));
        Ok(())
    })?;
    out.sort_unstable();
    Ok(out)
}

/// Reads the small files of a folder.
pub fn gather(folder: &Path) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut out = BTreeMap::new();
    walk(&folder.join(FOLDER), &mut |e| {
        let path = e.path();
        let name = path.strip_prefix(folder).unwrap_or(&path);
        // A half written file has another ending.
        let saved = path.extension().is_some_and(|x| x == "dat" || x == "json");
        if saved && e.metadata()?.len() <= LARGEST {
            let name = name.to_string_lossy().replace('\\', "/");
            out.insert(name, fs::read(&path)?);
        }
        Ok(())
    })?;
    Ok(out)
}

/// Writes small files into a folder. A copy of a world gets no identity.
pub fn spread(files: &BTreeMap<String, Vec<u8>>, folder: &Path, same: bool) -> Result<()> {
    for (name, data) in files {
        let path = Path::new(name);
        let inside = path.components().all(|c| matches!(c, Component::Normal(_)));
        // A file from elsewhere must not leave the folder.
        if !inside || !path.starts_with(FOLDER) || (!same && name == IDENTITY) {
            continue;
        }
        let path = folder.join(path);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, data)?;
    }
    Ok(())
}

use crate::config::Folder;
use crate::error::{Error, Result};
use crate::store::{Backend, Stamp, Version, split};
use std::fs::{self, File, TryLockError};
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::{Duration, Instant};

const ENDING: &str = ".bin";
const LOCKS: u32 = 64;
// Time a lock may be held by others.
const PATIENCE: Duration = Duration::from_secs(20);
// Time a virus scanner may keep a file busy.
const BUSY: Duration = Duration::from_secs(1);
const SHORT: Duration = Duration::from_millis(10);
// Unfinished files of this age belong to nobody.
const OLD: Duration = Duration::from_secs(24 * 60 * 60);

/// Entries as files. Safe for several processes on one computer.
pub(crate) struct FolderStore {
    entries: PathBuf,
    locks: PathBuf,
    unfinished: PathBuf,
}

impl FolderStore {
    pub(crate) fn open(config: &Folder) -> Result<Self> {
        let store = Self {
            entries: config.path.join("entries"),
            locks: config.path.join("locks"),
            unfinished: config.path.join("unfinished"),
        };
        for folder in [&store.entries, &store.locks, &store.unfinished] {
            fs::create_dir_all(folder).map_err(failed)?;
        }
        for file in fs::read_dir(&store.unfinished).map_err(failed)?.flatten() {
            let changed = file.metadata().and_then(|m| m.modified()).ok();
            if changed.and_then(|t| t.elapsed().ok()) > Some(OLD) {
                let _ = fs::remove_file(file.path());
            }
        }
        Ok(store)
    }

    fn file(&self, key: &str) -> PathBuf {
        let mut path = self.entries.join(key);
        path.as_mut_os_string().push(ENDING);
        path
    }

    fn write(&self, key: &str, stamp: Stamp, bytes: &[u8]) -> io::Result<()> {
        let name = format!("{:032x}", rand::random::<u128>());
        let part = self.unfinished.join(name);
        let done = self.fill(&part, &self.file(key), stamp, bytes);
        if done.is_err() {
            let _ = fs::remove_file(&part);
        }
        done
    }

    fn fill(&self, part: &Path, to: &Path, stamp: Stamp, bytes: &[u8]) -> io::Result<()> {
        let mut file = File::create_new(part)?;
        file.write_all(&stamp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        let folder = to.parent().unwrap_or(&self.entries);
        // Another process may remove the folder while it is empty.
        retry(&[ErrorKind::PermissionDenied, ErrorKind::NotFound], || {
            fs::create_dir_all(folder)?;
            fs::rename(part, to)
        })?;
        // The new name has to reach the disk too.
        #[cfg(unix)]
        File::open(folder)?.sync_all()?;
        Ok(())
    }

    // Waits until no other process changes an entry of the same group.
    fn lock(&self, key: &str) -> Result<File> {
        let group = crc32fast::hash(key.as_bytes()) % LOCKS;
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.locks.join(group.to_string()))
            .map_err(failed)?;
        let since = Instant::now();
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(file),
                Err(TryLockError::Error(e)) => return Err(failed(e)),
                Err(TryLockError::WouldBlock) if since.elapsed() > PATIENCE => {
                    return Err(Error::Unreachable("its folder stays locked".into()));
                }
                Err(TryLockError::WouldBlock) => sleep(SHORT),
            }
        }
    }
}

impl Backend for FolderStore {
    fn get(&self, key: &str) -> Result<Option<(Vec<u8>, Version)>> {
        let path = self.file(key);
        let Some(bytes) = found(patient(|| fs::read(&path)))? else {
            return Ok(None);
        };
        let (bytes, stamp) = split(bytes).ok_or_else(short)?;
        Ok(Some((bytes, stamp.into())))
    }

    fn put(&self, key: &str, stamp: Stamp, bytes: &[u8]) -> Result<()> {
        self.write(key, stamp, bytes).map_err(failed)
    }

    fn swap(
        &self,
        key: &str,
        was: Option<&Version>,
        stamp: Stamp,
        bytes: &[u8],
    ) -> Result<Option<Version>> {
        let _lock = self.lock(key)?;
        let now = match found(patient(|| File::open(self.file(key))))? {
            Some(mut file) => {
                let mut stamp = Stamp::default();
                file.read_exact(&mut stamp).map_err(|_| short())?;
                Some(stamp)
            }
            None => None,
        };
        if now != was.map(|v| v.stamp) {
            return Ok(None);
        }
        self.write(key, stamp, bytes).map_err(failed)?;
        Ok(Some(stamp.into()))
    }

    fn delete(&self, key: &str) -> Result<()> {
        let path = self.file(key);
        found(patient(|| fs::remove_file(&path)))?;
        for folder in path.ancestors().skip(1) {
            // Only an empty folder goes away.
            if folder == self.entries || fs::remove_dir(folder).is_err() {
                break;
            }
        }
        Ok(())
    }

    fn list(&self, prefix: &str) -> Result<Vec<String>> {
        let start = prefix.rfind('/').map_or("", |end| &prefix[..=end]);
        let mut keys = Vec::new();
        walk(&self.entries.join(start), start, &mut keys)?;
        keys.retain(|key| key.starts_with(prefix));
        Ok(keys)
    }
}

fn walk(folder: &Path, key: &str, keys: &mut Vec<String>) -> Result<()> {
    let Some(files) = found(patient(|| fs::read_dir(folder)))? else {
        return Ok(());
    };
    for file in files {
        let file = file.map_err(failed)?;
        let name = file.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if let Some(name) = name.strip_suffix(ENDING) {
            keys.push(format!("{key}{name}"));
        } else {
            walk(&file.path(), &format!("{key}{name}/"), keys)?;
        }
    }
    Ok(())
}

// Tries again while another process is about to let go of a file.
fn patient<T>(work: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    retry(&[ErrorKind::PermissionDenied], work)
}

fn retry<T>(on: &[ErrorKind], mut work: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let since = Instant::now();
    loop {
        match work() {
            Err(e) if on.contains(&e.kind()) && since.elapsed() < BUSY => sleep(SHORT),
            done => return done,
        }
    }
}

fn found<T>(done: io::Result<T>) -> Result<Option<T>> {
    match done {
        Ok(value) => Ok(Some(value)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(failed(e)),
    }
}

fn failed(e: io::Error) -> Error {
    Error::Refused(e.to_string())
}

fn short() -> Error {
    Error::Refused("a file is cut off".into())
}

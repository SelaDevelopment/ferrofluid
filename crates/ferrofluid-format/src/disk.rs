// Reading and writing at a place in a file that several threads share.

use std::collections::hash_map::RandomState;
use std::ffi::OsString;
use std::fs::{File, OpenOptions, TryLockError};
use std::hash::{BuildHasher, Hasher};
use std::io::{Error, ErrorKind, Result};
#[cfg(unix)]
use std::os::unix::fs::FileExt;
#[cfg(windows)]
use std::os::windows::fs::FileExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

// Time a file that another world just closed gets to become free.
const PATIENCE: Duration = Duration::from_secs(5);

fn read_some(file: &File, to: &mut [u8], at: u64) -> Result<usize> {
    #[cfg(unix)]
    return file.read_at(to, at);
    #[cfg(windows)]
    return file.seek_read(to, at);
}

fn write_some(file: &File, from: &[u8], at: u64) -> Result<usize> {
    #[cfg(unix)]
    return file.write_at(from, at);
    #[cfg(windows)]
    return file.seek_write(from, at);
}

/// Fills a buffer from a place in a file.
pub(crate) fn read_at(file: &File, mut to: &mut [u8], mut at: u64) -> Result<()> {
    while !to.is_empty() {
        match read_some(file, to, at) {
            Ok(0) => return Err(ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                to = &mut to[n..];
                at += n as u64;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Writes bytes at a place in a file.
pub(crate) fn write_at(file: &File, mut from: &[u8], mut at: u64) -> Result<()> {
    while !from.is_empty() {
        match write_some(file, from, at) {
            Ok(0) => return Err(ErrorKind::WriteZero.into()),
            Ok(n) => {
                from = &from[n..];
                at += n as u64;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// A path with an ending behind the file name.
pub(crate) fn beside(path: &Path, ending: &str) -> PathBuf {
    let mut name = OsString::from(path.file_name().unwrap_or_default());
    name.push(ending);
    path.with_file_name(name)
}

/// Opens a file so that no other server changes it.
pub(crate) fn locked(path: &Path, writes: bool) -> Result<File> {
    let file = OpenOptions::new().read(true).write(writes).open(path)?;
    let since = Instant::now();
    loop {
        let lock = if writes {
            file.try_lock()
        } else {
            file.try_lock_shared()
        };
        match lock {
            Ok(()) => return Ok(file),
            Err(TryLockError::Error(e)) => return Err(e),
            Err(TryLockError::WouldBlock) if since.elapsed() > PATIENCE => {
                return Err(Error::other("another server uses the world file"));
            }
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

/// A number no other file has.
pub(crate) fn fresh_id() -> u64 {
    RandomState::new().build_hasher().finish()
}

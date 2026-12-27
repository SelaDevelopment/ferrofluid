// A world file that grows with every save and is packed again once it is mostly old data.

use crate::record::{CHECKPOINT, HEAD, Head, START};
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{BufReader, Error, ErrorKind, Read, Result, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

const LEVEL: i32 = 3;
// Old data a file may hold before it is packed again.
const SLACK: u64 = 1024 * 1024;
// The largest chunk that is unpacked.
const LARGEST: u32 = 256 * 1024 * 1024;
// Time a file that another world just closed gets to become free.
const PATIENCE: Duration = Duration::from_secs(5);

/// What an entry of a world file belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Layer {
    /// Blocks and everything else in a chunk.
    Chunks = 0,
    /// Mobs, items and other entities.
    Entities = 1,
    /// Points of interest.
    Poi = 2,
    /// Copies of chunks nothing could read.
    Unread = 3,
}

/// What happens to changes of a world.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// They are saved in the file.
    Saved,
    /// They stay in memory until the world closes and the file never changes.
    Template,
}

type Key = (u8, i32, i32);

// Where the data of an entry lies.
#[derive(Clone, Copy)]
struct Slot {
    at: u64,
    head: Head,
}

struct State {
    // Empty only while the file is packed again.
    file: Option<File>,
    end: u64,
    slots: HashMap<Key, Slot>,
    // Changes of a template, None for a removed chunk.
    changed: HashMap<Key, Option<Arc<[u8]>>>,
    // True while records wait for a checkpoint.
    loose: bool,
}

/// One open world file.
pub struct WorldFile {
    path: PathBuf,
    mode: Mode,
    state: Mutex<State>,
}

static OPEN: LazyLock<Mutex<HashMap<PathBuf, Weak<WorldFile>>>> = LazyLock::new(Mutex::default);

impl WorldFile {
    /// Opens a file or gives the one that is open already. An empty file becomes a new world.
    pub fn open(path: &Path, mode: Mode) -> Result<Arc<Self>> {
        let path = fs::canonicalize(path)?;
        let mut open = OPEN.lock().unwrap_or_else(PoisonError::into_inner);
        open.retain(|_, w| w.strong_count() > 0);
        if let Some(world) = open.get(&path).and_then(Weak::upgrade) {
            if world.mode == mode {
                return Ok(world);
            }
            return Err(Error::other("the world file is open in another mode"));
        }
        let world = Arc::new(Self {
            state: Mutex::new(State::open(&path, mode)?),
            path: path.clone(),
            mode,
        });
        open.insert(path, Arc::downgrade(&world));
        Ok(world)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// True when the world has data for a chunk.
    pub fn contains(&self, layer: Layer, x: i32, z: i32) -> bool {
        let key = (layer as u8, x, z);
        let state = self.state();
        match state.changed.get(&key) {
            Some(change) => change.is_some(),
            None => state.slots.contains_key(&key),
        }
    }

    /// The data of a chunk.
    pub fn read(&self, layer: Layer, x: i32, z: i32) -> Result<Option<Vec<u8>>> {
        let Some((head, stored)) = self.stored(layer, x, z)? else {
            return Ok(None);
        };
        if head.raw > LARGEST {
            return Err(damaged());
        }
        let raw = zstd::bulk::decompress(&stored, head.raw as usize).map_err(|_| damaged())?;
        if raw.len() != head.raw as usize {
            return Err(damaged());
        }
        Ok(Some(raw))
    }

    /// The bytes of a chunk the way they are stored.
    pub fn packed(&self, layer: Layer, x: i32, z: i32) -> Result<Option<Vec<u8>>> {
        Ok(self.stored(layer, x, z)?.map(|(_, bytes)| bytes))
    }

    fn stored(&self, layer: Layer, x: i32, z: i32) -> Result<Option<(Head, Vec<u8>)>> {
        let key = (layer as u8, x, z);
        let mut state = self.state();
        if let Some(change) = state.changed.get(&key) {
            let Some(raw) = change.clone() else {
                return Ok(None);
            };
            drop(state);
            let bytes = zstd::bulk::compress(&raw, 1)?;
            return Ok(Some((head_of(key, &raw, &bytes)?, bytes)));
        }
        let Some(slot) = state.slots.get(&key).copied() else {
            return Ok(None);
        };
        let bytes = state.bytes(&slot)?;
        drop(state);
        if crc32fast::hash(&bytes) != slot.head.sum {
            return Err(damaged());
        }
        Ok(Some((slot.head, bytes)))
    }

    /// Stores the data of a chunk or removes it.
    pub fn write(&self, layer: Layer, x: i32, z: i32, data: Option<&[u8]>) -> Result<()> {
        let key = (layer as u8, x, z);
        if self.mode == Mode::Template {
            let mut state = self.state();
            if data.is_some() || state.slots.contains_key(&key) {
                state.changed.insert(key, data.map(Arc::from));
            } else {
                state.changed.remove(&key);
            }
            return Ok(());
        }
        let Some(raw) = data else {
            let mut state = self.state();
            if state.slots.contains_key(&key) {
                let gone = Head {
                    layer: key.0,
                    x,
                    z,
                    ..Head::checkpoint()
                };
                state.append(gone, &[])?;
                state.slots.remove(&key);
            }
            return Ok(());
        };
        let bytes = zstd::bulk::compress(raw, LEVEL)?;
        let head = head_of(key, raw, &bytes)?;
        let mut state = self.state();
        let at = state.append(head, &bytes)?;
        state.slots.insert(key, Slot { at, head });
        Ok(())
    }

    /// Every chunk with data in a layer.
    pub fn list(&self, layer: Layer) -> Vec<(i32, i32)> {
        let state = self.state();
        let kept = state
            .slots
            .keys()
            .filter(|k| !state.changed.contains_key(k));
        let new = state.changed.iter().filter(|(_, c)| c.is_some());
        kept.chain(new.map(|(k, _)| k))
            .filter(|k| k.0 == layer as u8)
            .map(|k| (k.1, k.2))
            .collect()
    }

    /// Brings every write to the disk.
    pub fn sync(&self) -> Result<()> {
        self.state().sync()
    }
}

impl Drop for WorldFile {
    fn drop(&mut self) {
        if self.mode == Mode::Template {
            return;
        }
        let path = std::mem::take(&mut self.path);
        let state = self.state.get_mut().unwrap_or_else(PoisonError::into_inner);
        // A failure leaves the file as it is, which still holds everything.
        let _ = state.sync();
        let _ = state.pack(&path);
    }
}

impl State {
    fn open(path: &Path, mode: Mode) -> Result<Self> {
        let mut file = locked(path, mode)?;
        let size = file.metadata()?.len();
        if size == 0 && mode == Mode::Saved {
            file.write_all(&START)?;
            file.sync_all()?;
        }
        let mut state = Self {
            file: None,
            end: START.len() as u64,
            slots: HashMap::new(),
            changed: HashMap::new(),
            loose: false,
        };
        if size > 0 {
            state.scan(&file, size)?;
            if state.end < size && mode == Mode::Saved {
                keep_rest(path, &mut file, state.end)?;
                file.set_len(state.end)?;
            }
        }
        state.file = Some(file);
        Ok(state)
    }

    // Finds every entry. Data behind the last checkpoint counts only when it is whole.
    fn scan(&mut self, file: &File, size: u64) -> Result<()> {
        let mut from = BufReader::with_capacity(64 * 1024, file);
        let mut start = [0; START.len()];
        from.seek(SeekFrom::Start(0))?;
        from.read_exact(&mut start)
            .map_err(|_| Error::new(ErrorKind::InvalidData, "not a world file"))?;
        if start[..8] != START[..8] {
            return Err(Error::new(ErrorKind::InvalidData, "not a world file"));
        }
        if start != START {
            let text = "the world file is from another version of Ferrofluid";
            return Err(Error::new(ErrorKind::Unsupported, text));
        }
        let mut at = self.end;
        let mut fresh = Vec::new();
        let mut bytes = [0; HEAD];
        while at + HEAD as u64 <= size {
            from.read_exact(&mut bytes)?;
            let Some(head) = Head::read(&bytes) else {
                break;
            };
            let data = at + HEAD as u64;
            let next = data + u64::from(head.len);
            if next > size {
                break;
            }
            from.seek_relative(i64::from(head.len))?;
            if head.layer == CHECKPOINT {
                for slot in fresh.drain(..) {
                    self.take(slot);
                }
                self.end = next;
            } else {
                fresh.push(Slot { at: data, head });
            }
            at = next;
        }
        for slot in fresh {
            from.seek(SeekFrom::Start(slot.at))?;
            let mut data = vec![0; slot.head.len as usize];
            from.read_exact(&mut data)?;
            if crc32fast::hash(&data) != slot.head.sum {
                break;
            }
            self.end = slot.at + u64::from(slot.head.len);
            self.loose = true;
            self.take(slot);
        }
        Ok(())
    }

    fn take(&mut self, slot: Slot) {
        let key = (slot.head.layer, slot.head.x, slot.head.z);
        if slot.head.len == 0 {
            self.slots.remove(&key);
        } else {
            self.slots.insert(key, slot);
        }
    }

    fn file(&mut self) -> Result<&mut File> {
        self.file
            .as_mut()
            .ok_or_else(|| Error::other("the world file is closed"))
    }

    fn bytes(&mut self, slot: &Slot) -> Result<Vec<u8>> {
        let file = self.file()?;
        file.seek(SeekFrom::Start(slot.at))?;
        let mut bytes = vec![0; slot.head.len as usize];
        file.read_exact(&mut bytes)?;
        Ok(bytes)
    }

    // Writes a record at the end and gives the place of its data.
    fn append(&mut self, head: Head, data: &[u8]) -> Result<u64> {
        let at = self.end;
        let mut record = Vec::with_capacity(HEAD + data.len());
        record.extend_from_slice(&head.write());
        record.extend_from_slice(data);
        let file = self.file()?;
        file.seek(SeekFrom::Start(at))?;
        file.write_all(&record)?;
        self.end = at + record.len() as u64;
        self.loose = head.layer != CHECKPOINT;
        Ok(at + HEAD as u64)
    }

    fn sync(&mut self) -> Result<()> {
        if self.loose {
            self.file()?.sync_data()?;
            self.append(Head::checkpoint(), &[])?;
        }
        Ok(())
    }

    // Writes the file again without old data when that is most of it.
    fn pack(&mut self, path: &Path) -> Result<()> {
        let live = |s: &Slot| HEAD as u64 + u64::from(s.head.len);
        let used: u64 = self.slots.values().map(live).sum();
        if self.end < used * 2 + SLACK {
            return Ok(());
        }
        let part = beside(path, ".part");
        let done = self.copy_to(&part);
        self.file = None;
        let done = done.and_then(|()| fs::rename(&part, path));
        if done.is_err() {
            let _ = fs::remove_file(&part);
        }
        done
    }

    fn copy_to(&mut self, part: &Path) -> Result<()> {
        let mut slots: Vec<Slot> = self.slots.values().copied().collect();
        slots.sort_unstable_by_key(|s| s.at);
        let mut out = std::io::BufWriter::new(File::create(part)?);
        out.write_all(&START)?;
        for slot in slots {
            let bytes = self.bytes(&slot)?;
            out.write_all(&slot.head.write())?;
            out.write_all(&bytes)?;
        }
        out.write_all(&Head::checkpoint().write())?;
        out.into_inner().map_err(|e| e.into_error())?.sync_all()
    }
}

fn damaged() -> Error {
    Error::new(
        ErrorKind::InvalidData,
        "a chunk of the world file is damaged",
    )
}

fn head_of(key: Key, raw: &[u8], bytes: &[u8]) -> Result<Head> {
    let size = |n: usize| u32::try_from(n).ok().filter(|n| *n <= LARGEST);
    let large = || Error::new(ErrorKind::InvalidInput, "the chunk is too large");
    Ok(Head {
        layer: key.0,
        x: key.1,
        z: key.2,
        len: size(bytes.len()).ok_or_else(large)?,
        raw: size(raw.len()).ok_or_else(large)?,
        sum: crc32fast::hash(bytes),
    })
}

fn beside(path: &Path, ending: &str) -> PathBuf {
    let mut name = OsString::from(path.file_name().unwrap_or_default());
    name.push(ending);
    path.with_file_name(name)
}

// Opens a file so that no other server changes it.
fn locked(path: &Path, mode: Mode) -> Result<File> {
    let saved = mode == Mode::Saved;
    let file = OpenOptions::new().read(true).write(saved).open(path)?;
    let since = Instant::now();
    loop {
        let lock = if saved {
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

// Keeps what a crash left unfinished before it is cut off.
fn keep_rest(path: &Path, file: &mut File, from: u64) -> Result<()> {
    file.seek(SeekFrom::Start(from))?;
    let mut kept = File::create(beside(path, ".damaged"))?;
    std::io::copy(file, &mut kept)?;
    kept.sync_all()
}

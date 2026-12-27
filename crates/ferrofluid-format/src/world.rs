// A world file that grows with every save and is packed again once it is mostly old data.

use crate::disk::{beside, fresh_id, locked, read_at, write_at};
use crate::record::{CHECKPOINT, HEAD, Head, MAGIC, START};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Error, ErrorKind, Read, Result, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError, Weak};

const LEVEL: i32 = 3;
// Old data a file may hold before it is packed again.
const SLACK: u64 = 1024 * 1024;
// The largest chunk that is unpacked.
const LARGEST: u32 = 256 * 1024 * 1024;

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
    /// The small files of a world such as its rules and settings.
    Files = 4,
}

/// What happens to changes of a world.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// They are saved in the file.
    Saved,
    /// They stay in memory until the world closes and the file never changes.
    Template,
}

/// How far a copy of a world file elsewhere got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mark {
    id: u64,
    end: u64,
}

impl fmt::Display for Mark {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:x} {:x}", self.id, self.end)
    }
}

impl Mark {
    /// Reads a mark that was written as text.
    pub fn parse(text: &str) -> Option<Self> {
        let (id, end) = text.split_once(' ')?;
        let number = |s| u64::from_str_radix(s, 16).ok();
        Some(Self {
            id: number(id)?,
            end: number(end)?,
        })
    }
}

/// The bytes a copy of a world file is missing.
pub struct Missing {
    /// True when they replace the copy instead of following it.
    pub whole: bool,
    /// Where the copy stands once it has them.
    pub mark: Mark,
    file: File,
    at: u64,
}

impl Read for Missing {
    fn read(&mut self, to: &mut [u8]) -> Result<usize> {
        let n = (self.mark.end - self.at).min(to.len() as u64) as usize;
        read_at(&self.file, &mut to[..n], self.at)?;
        self.at += n as u64;
        Ok(n)
    }
}

type Key = (u8, i32, i32);

// Where the data of an entry lies.
#[derive(Clone, Copy)]
struct Slot {
    at: u64,
    head: Head,
}

struct State {
    file: File,
    id: u64,
    end: u64,
    // Everything before this reached the disk.
    synced: u64,
    slots: HashMap<Key, Slot>,
    // Bytes the slots take in the file.
    used: u64,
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
    packing: Mutex<()>,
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
            packing: Mutex::new(()),
        });
        open.insert(path, Arc::downgrade(&world));
        Ok(world)
    }

    /// True while somebody uses the file.
    pub fn is_open(path: &Path) -> bool {
        let Ok(path) = fs::canonicalize(path) else {
            return false;
        };
        let open = OPEN.lock().unwrap_or_else(PoisonError::into_inner);
        open.get(&path).is_some_and(|w| w.strong_count() > 0)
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
        let state = self.state();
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
        let mut bytes = vec![0; slot.head.len as usize];
        read_at(&state.file, &mut bytes, slot.at)?;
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
                state.remove(key);
            }
            return Ok(());
        };
        let bytes = zstd::bulk::compress(raw, LEVEL)?;
        let head = head_of(key, raw, &bytes)?;
        let mut state = self.state();
        let at = state.append(head, &bytes)?;
        state.insert(key, Slot { at, head });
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
        if self.mode == Mode::Template {
            return Ok(());
        }
        let stale = {
            let mut state = self.state();
            state.sync()?;
            state.end > state.used * 2 + SLACK
        };
        if stale { self.pack() } else { Ok(()) }
    }

    /// What a copy with the given mark lacks of the synced data. None when it has everything.
    pub fn missing(&self, since: Option<Mark>) -> Result<Option<Missing>> {
        let state = self.state();
        let mark = Mark {
            id: state.id,
            end: state.synced,
        };
        if since == Some(mark) {
            return Ok(None);
        }
        let known = since.filter(|m| m.id == mark.id && m.end < mark.end);
        Ok(Some(Missing {
            whole: known.is_none(),
            mark,
            file: state.file.try_clone()?,
            at: known.map_or(0, |m| m.end),
        }))
    }

    /// The small files saved with the world by their paths.
    pub fn files(&self) -> Result<BTreeMap<String, Vec<u8>>> {
        let bytes = self.read(Layer::Files, 0, 0)?.unwrap_or_default();
        unlist(&bytes).ok_or_else(damaged)
    }

    /// Replaces the small files. Nothing is written when none changed.
    pub fn set_files(&self, files: &BTreeMap<String, Vec<u8>>) -> Result<()> {
        let bytes = listed(files)?;
        if self.read(Layer::Files, 0, 0)?.as_ref() == Some(&bytes) {
            return Ok(());
        }
        self.write(Layer::Files, 0, 0, Some(&bytes))
    }

    // Writes the file again without old data. The world stays usable meanwhile.
    fn pack(&self) -> Result<()> {
        let Ok(_only) = self.packing.try_lock() else {
            return Ok(());
        };
        let part = beside(&self.path, ".part");
        let done = self.pack_to(&part);
        if done.is_err() {
            let _ = fs::remove_file(&part);
        }
        done
    }

    fn pack_to(&self, part: &Path) -> Result<()> {
        let (from, seen, mut slots) = {
            let state = self.state();
            let slots: Vec<Slot> = state.slots.values().copied().collect();
            (state.file.try_clone()?, state.end, slots)
        };
        slots.sort_unstable_by_key(|s| s.at);
        File::create(part)?;
        let file = locked(part, true)?;
        let id = fresh_id();
        let mut out = BufWriter::with_capacity(256 * 1024, &file);
        out.write_all(&MAGIC)?;
        out.write_all(&id.to_le_bytes())?;
        let mut end = START as u64;
        let mut moved = HashMap::with_capacity(slots.len());
        let mut bytes = Vec::new();
        for slot in &slots {
            bytes.resize(slot.head.len as usize, 0);
            read_at(&from, &mut bytes, slot.at)?;
            out.write_all(&slot.head.write())?;
            out.write_all(&bytes)?;
            moved.insert(slot.at, end + HEAD as u64);
            end += slot.size();
        }
        out.flush()?;
        drop(out);
        // Most of it reaches the disk before anybody has to wait.
        file.sync_data()?;
        let mut state = self.state();
        // Whatever was saved meanwhile follows as it is.
        let (first, mut at) = (end, seen);
        while at < state.end {
            bytes.resize((state.end - at).min(1 << 20) as usize, 0);
            read_at(&state.file, &mut bytes, at)?;
            write_at(&file, &bytes, end)?;
            at += bytes.len() as u64;
            end += bytes.len() as u64;
        }
        write_at(&file, &Head::checkpoint().write(), end)?;
        end += HEAD as u64;
        file.sync_all()?;
        fs::rename(part, &self.path)?;
        for slot in state.slots.values_mut() {
            slot.at = match moved.get(&slot.at) {
                Some(at) => *at,
                None => slot.at - seen + first,
            };
        }
        state.file = file;
        state.id = id;
        state.end = end;
        state.synced = end;
        state.loose = false;
        Ok(())
    }
}

impl Drop for WorldFile {
    fn drop(&mut self) {
        // A failure leaves the file as it is, which still holds everything.
        let _ = self.sync();
    }
}

impl Slot {
    // Bytes of the whole record.
    fn size(&self) -> u64 {
        HEAD as u64 + u64::from(self.head.len)
    }
}

impl State {
    fn open(path: &Path, mode: Mode) -> Result<Self> {
        let file = locked(path, mode == Mode::Saved)?;
        let size = file.metadata()?.len();
        let mut state = Self {
            file,
            id: fresh_id(),
            end: START as u64,
            synced: START as u64,
            slots: HashMap::new(),
            used: 0,
            changed: HashMap::new(),
            loose: false,
        };
        if size > 0 {
            state.scan(size)?;
            if state.end < size && mode == Mode::Saved {
                keep_rest(path, &state.file, state.end)?;
                state.file.set_len(state.end)?;
            }
        } else if mode == Mode::Saved {
            let start = [&MAGIC[..], &state.id.to_le_bytes()].concat();
            write_at(&state.file, &start, 0)?;
            state.file.sync_all()?;
        }
        Ok(state)
    }

    // Finds every entry. Data behind the last checkpoint counts only when it is whole.
    fn scan(&mut self, size: u64) -> Result<()> {
        let file = self.file.try_clone()?;
        let mut from = BufReader::with_capacity(64 * 1024, &file);
        let mut start = [0; START];
        from.seek(SeekFrom::Start(0))?;
        from.read_exact(&mut start)
            .map_err(|_| Error::new(ErrorKind::InvalidData, "not a world file"))?;
        let (magic, id) = start.split_at(MAGIC.len());
        if magic[..8] != MAGIC[..8] {
            return Err(Error::new(ErrorKind::InvalidData, "not a world file"));
        }
        if *magic != MAGIC {
            let text = "the world file is from another version of Ferrofluid";
            return Err(Error::new(ErrorKind::Unsupported, text));
        }
        self.id = id.iter().rev().fold(0, |n, b| n << 8 | u64::from(*b));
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
                self.synced = next;
            } else {
                fresh.push(Slot { at: data, head });
            }
            at = next;
        }
        for slot in fresh {
            let mut data = vec![0; slot.head.len as usize];
            read_at(&file, &mut data, slot.at)?;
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
            self.remove(key);
        } else {
            self.insert(key, slot);
        }
    }

    fn insert(&mut self, key: Key, slot: Slot) {
        self.remove(key);
        self.used += slot.size();
        self.slots.insert(key, slot);
    }

    fn remove(&mut self, key: Key) {
        if let Some(old) = self.slots.remove(&key) {
            self.used -= old.size();
        }
    }

    // Writes a record at the end and gives the place of its data.
    fn append(&mut self, head: Head, data: &[u8]) -> Result<u64> {
        let at = self.end;
        let mut record = Vec::with_capacity(HEAD + data.len());
        record.extend_from_slice(&head.write());
        record.extend_from_slice(data);
        write_at(&self.file, &record, at)?;
        self.end = at + record.len() as u64;
        self.loose = head.layer != CHECKPOINT;
        Ok(at + HEAD as u64)
    }

    fn sync(&mut self) -> Result<()> {
        if self.loose {
            self.file.sync_data()?;
            self.append(Head::checkpoint(), &[])?;
            self.synced = self.end;
        }
        Ok(())
    }
}

fn damaged() -> Error {
    Error::new(
        ErrorKind::InvalidData,
        "a chunk of the world file is damaged",
    )
}

fn size_of(n: usize) -> Result<u32> {
    let size = u32::try_from(n).ok().filter(|n| *n <= LARGEST);
    size.ok_or_else(|| Error::new(ErrorKind::InvalidInput, "the chunk is too large"))
}

fn head_of(key: Key, raw: &[u8], bytes: &[u8]) -> Result<Head> {
    Ok(Head {
        layer: key.0,
        x: key.1,
        z: key.2,
        len: size_of(bytes.len())?,
        raw: size_of(raw.len())?,
        sum: crc32fast::hash(bytes),
    })
}

// Files in a row, each as a path and its data with their lengths in front.
fn listed(files: &BTreeMap<String, Vec<u8>>) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    for (path, data) in files {
        for bytes in [path.as_bytes(), data] {
            out.extend_from_slice(&size_of(bytes.len())?.to_le_bytes());
            out.extend_from_slice(bytes);
        }
    }
    Ok(out)
}

fn unlist(mut bytes: &[u8]) -> Option<BTreeMap<String, Vec<u8>>> {
    let mut files = BTreeMap::new();
    while !bytes.is_empty() {
        let path = String::from_utf8(one_of(&mut bytes)?.to_vec()).ok()?;
        files.insert(path, one_of(&mut bytes)?.to_vec());
    }
    Some(files)
}

fn one_of<'a>(bytes: &mut &'a [u8]) -> Option<&'a [u8]> {
    let (len, rest) = bytes.split_first_chunk::<4>()?;
    let (data, rest) = rest.split_at_checked(u32::from_le_bytes(*len) as usize)?;
    *bytes = rest;
    Some(data)
}

// Keeps what a crash left unfinished before it is cut off.
fn keep_rest(path: &Path, mut file: &File, from: u64) -> Result<()> {
    file.seek(SeekFrom::Start(from))?;
    let mut kept = File::create(beside(path, ".damaged"))?;
    std::io::copy(&mut file, &mut kept)?;
    kept.sync_all()
}

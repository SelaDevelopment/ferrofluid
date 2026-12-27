// Keeps the worlds this server runs in step with where they are stored.

use crate::note::Note;
use crate::small::{Stamp, gather, spread, stamp};
use anyhow::{Context, Result, bail, ensure};
use ferrofluid_format::{Mark, Mode, WorldFile};
use ferrofluid_store::{Error, Held, Worlds};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

/// The file of a world that is saved.
pub const SAVED: &str = "world.ferro";
/// The file of a world that forgets its changes.
pub const TEMPLATE: &str = "template.ferro";

// Time between two looks for changes.
const EVERY: Duration = Duration::from_secs(5);
// The same while a world waits to be handed back.
const SOON: Duration = Duration::from_millis(50);
// The same after the storage failed.
const LATER: Duration = Duration::from_secs(1);
// Worlds that are handled at the same time.
const HANDS: usize = 8;
// Time a stop may take before the rest stays on this computer.
const LAST_CALL: Duration = Duration::from_secs(60);
// Tries to read a world that its server changes at the same time.
const READS: usize = 5;

/// The worlds of this server and the place they are stored in.
pub struct Hub {
    worlds: Worlds,
    cache: PathBuf,
    table: Mutex<Table>,
    changed: Condvar,
    templates: Mutex<()>,
    jobs: Sender<Job>,
}

type Job = Box<dyn FnOnce(&Hub) + Send>;

#[derive(Default)]
struct Table {
    open: HashMap<PathBuf, Arc<Entry>>,
    // Names and folders of worlds that are on their way. Copies have no name.
    coming: Vec<(String, PathBuf)>,
}

// A stored world in a folder of this server.
struct Entry {
    name: String,
    // False for a copy that forgets its changes.
    saved: bool,
    // The server unloaded the world.
    left: AtomicBool,
    // The last try to store it failed.
    failing: AtomicBool,
    // Locked for as long as an upload takes.
    local: Mutex<Local>,
}

struct Local {
    // None for a copy and once another server has the world.
    held: Option<Held>,
    mark: Option<Mark>,
    stamp: Stamp,
    // The world file as it was before the last upload.
    seen: Option<(u64, SystemTime)>,
}

// Keeps a name and a folder to one load at a time.
struct Coming<'a>(&'a Hub, String, PathBuf);

impl Drop for Coming<'_> {
    fn drop(&mut self) {
        let mut table = lock(&self.0.table);
        let mine = |c: &(String, PathBuf)| c.0 == self.1 && c.1 == self.2;
        table.coming.retain(|c| !mine(c));
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Hub {
    /// Opens the stored worlds. Files that only this server needs go into the cache folder.
    pub fn start(worlds: Worlds, cache: PathBuf) -> Result<Arc<Self>> {
        // Templates of an earlier run may be outdated and copies of it are over.
        for old in ["templates", "work"] {
            let _ = fs::remove_dir_all(cache.join(old));
            fs::create_dir_all(cache.join(old))?;
        }
        let (jobs, waiting) = channel();
        let hub = Arc::new(Self {
            worlds,
            cache,
            table: Mutex::default(),
            changed: Condvar::new(),
            templates: Mutex::default(),
            jobs,
        });
        let waiting = Arc::new(Mutex::new(waiting));
        for _ in 0..HANDS {
            let (weak, waiting) = (Arc::downgrade(&hub), waiting.clone());
            thread::Builder::new()
                .name("ferrofluid-job".into())
                .spawn(move || work(&weak, &waiting))?;
        }
        let weak = Arc::downgrade(&hub);
        thread::Builder::new()
            .name("ferrofluid".into())
            .spawn(move || run(&weak))?;
        Ok(hub)
    }

    /// Does some work on another thread.
    pub fn later(&self, job: impl FnOnce(&Hub) + Send + 'static) {
        // The threads end only with the hub itself.
        let _ = self.jobs.send(Box::new(job));
    }

    /// The names of the stored worlds.
    pub fn list(&self) -> Result<Vec<String>> {
        Ok(self.worlds.list()?)
    }

    /// The stored worlds this server runs with their folders. True for those it saves.
    pub fn running(&self) -> Vec<(String, PathBuf, bool)> {
        let entries = self.entries().into_iter();
        let mut out: Vec<_> = entries
            .map(|(folder, e)| (e.name.clone(), folder, e.saved))
            .collect();
        out.sort_unstable();
        out
    }

    fn entries(&self) -> Vec<(PathBuf, Arc<Entry>)> {
        let table = lock(&self.table);
        let open = table.open.iter();
        open.map(|(folder, e)| (folder.clone(), e.clone()))
            .collect()
    }

    /// True when a world is stored under a name.
    pub fn has(&self, name: &str) -> Result<bool> {
        Ok(self.worlds.version(name)?.is_some())
    }

    /// Stores a copy of a world under a new name.
    pub fn copy(&self, from: &str, to: &str) -> Result<()> {
        ensure!(!self.has(to)?, "a world named {to} is stored already");
        Ok(self.worlds.copy(from, to)?)
    }

    /// Removes a stored world that no server runs.
    pub fn delete(&self, name: &str) -> Result<()> {
        ensure!(self.has(name)?, "no world named {name} is stored");
        Ok(self.worlds.delete(name)?)
    }

    /// Stores a finished world file under a new name.
    pub fn add(&self, name: &str, file: &Path) -> Result<()> {
        ensure!(!self.has(name)?, "a world named {name} is stored already");
        // A damaged file must not get in.
        drop(WorldFile::open(file, Mode::Template)?);
        let mut held = self.worlds.take(name)?;
        held.replace(&mut File::open(file)?)?;
        Ok(held.release()?)
    }

    /// Writes a stored world into a new file.
    pub fn fetch(&self, name: &str, file: &Path) -> Result<()> {
        for _ in 0..READS {
            let mut out = BufWriter::new(File::create(file)?);
            match self.worlds.read(name, &mut out) {
                Err(Error::Changed(_)) => {}
                done => {
                    done?;
                    return Ok(out.flush()?);
                }
            }
        }
        bail!("the world {name} changes too often to be read");
    }

    /// An empty folder of its own for work on files.
    pub fn work_folder(&self) -> Result<WorkFolder> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let folder = self.cache.join("work").join(n.to_string());
        fs::create_dir_all(&folder)?;
        Ok(WorkFolder(folder))
    }

    /// Brings a stored world into a folder. No other server gets it until it is unloaded here.
    pub fn load(&self, name: &str, folder: &Path) -> Result<()> {
        let _coming = self.reserve(name, folder)?;
        ensure!(self.has(name)?, "no world named {name} is stored");
        let mut held = self.worlds.take(name)?;
        let (mark, stamp) = match self.bring(name, folder, &mut held) {
            Ok(state) => state,
            Err(e) => {
                let _ = held.release();
                return Err(e);
            }
        };
        self.insert(folder, name, Some(held), mark, stamp);
        Ok(())
    }

    fn bring(&self, name: &str, folder: &Path, held: &mut Held) -> Result<(Option<Mark>, Stamp)> {
        let version = self.worlds.version(name)?.unwrap_or_default();
        let path = folder.join(SAVED);
        let note = Note::read(folder);
        // After a crash this folder may hold more than what is stored.
        if let Some(note) = &note
            && (note.world.as_str(), &note.version) == (name, &version)
            && note.mark.is_some()
            && path.exists()
        {
            tracing::info!("world {name} goes on from the files of the last run");
            // The small files may have changed after the last upload too.
            return Ok((note.mark, Stamp::default()));
        }
        self.clear(folder)?;
        fs::create_dir_all(folder)?;
        let mut note = Note {
            world: name.to_owned(),
            version,
            mark: None,
        };
        note.write(folder)?;
        let mut out = BufWriter::new(File::create(&path)?);
        held.load(&mut out)?;
        out.flush()?;
        drop(out);
        let world = WorldFile::open(&path, Mode::Saved)?;
        spread(&world.files()?, folder, true)?;
        note.mark = world.missing(None)?.map(|m| m.mark);
        note.write(folder)?;
        Ok((note.mark, stamp(folder)?))
    }

    /// Brings a copy of a stored world into a folder. Its changes are forgotten when it unloads.
    pub fn instance(&self, name: &str, folder: &Path) -> Result<()> {
        let _coming = self.reserve("", folder)?;
        let file = self.template(name)?;
        self.clear(folder)?;
        fs::create_dir_all(folder)?;
        let note = Note {
            world: name.to_owned(),
            version: String::new(),
            mark: None,
        };
        note.write(folder)?;
        let path = folder.join(TEMPLATE);
        // Every copy shares one file on the disk where that is possible.
        if fs::hard_link(&file, &path).is_err() {
            fs::copy(&file, &path)?;
        }
        let world = WorldFile::open(&path, Mode::Template)?;
        spread(&world.files()?, folder, false)?;
        self.insert(folder, name, None, None, Stamp::default());
        Ok(())
    }

    // The newest version of a stored world as a file of this server.
    fn template(&self, name: &str) -> Result<PathBuf> {
        let _one = lock(&self.templates);
        let version = self.worlds.version(name)?;
        let version = version.with_context(|| format!("no world named {name} is stored"))?;
        let templates = self.cache.join("templates");
        let mine = format!("{:08x}-", crc32fast::hash(name.as_bytes()));
        let known = crc32fast::hash(version.as_bytes());
        let file = templates.join(format!("{mine}{known:08x}-{}.ferro", name.len()));
        if file.exists() {
            return Ok(file);
        }
        let part = file.with_extension("part");
        self.fetch(name, &part)?;
        for old in fs::read_dir(&templates)?.flatten() {
            let old_name = old.file_name();
            if old_name.to_string_lossy().starts_with(&mine) && old.path() != part {
                let _ = fs::remove_file(old.path());
            }
        }
        fs::rename(&part, &file)?;
        Ok(file)
    }

    fn insert(
        &self,
        folder: &Path,
        name: &str,
        held: Option<Held>,
        mark: Option<Mark>,
        stamp: Stamp,
    ) {
        let entry = Entry {
            name: name.to_owned(),
            saved: held.is_some(),
            left: AtomicBool::new(false),
            failing: AtomicBool::new(false),
            local: Mutex::new(Local {
                held,
                mark,
                stamp,
                seen: None,
            }),
        };
        let mut table = lock(&self.table);
        table.open.insert(folder.to_owned(), Arc::new(entry));
    }

    // Claims a name and a folder. Waits for a world that was just unloaded.
    fn reserve(&self, name: &str, folder: &Path) -> Result<Coming<'_>> {
        let since = Instant::now();
        let same = |n: &str| !name.is_empty() && n == name;
        let mut table = lock(&self.table);
        loop {
            let coming = table.coming.iter().any(|(n, at)| at == folder || same(n));
            let mut open = table.open.iter();
            let open = open.find(|(at, e)| *at == folder || (e.saved && same(&e.name)));
            match open {
                None if !coming => break,
                Some((_, e)) if !e.left.load(Ordering::Relaxed) => {
                    bail!("the world runs on this server already")
                }
                _ if since.elapsed() > LAST_CALL => {
                    bail!("the world is still busy from its last run")
                }
                _ => {
                    let waited = self.changed.wait_timeout(table, SOON);
                    table = waited.unwrap_or_else(PoisonError::into_inner).0;
                }
            }
        }
        table.coming.push((name.to_owned(), folder.to_owned()));
        Ok(Coming(self, name.to_owned(), folder.to_owned()))
    }

    // Empties a folder that came from here before. Any other folder stays.
    fn clear(&self, folder: &Path) -> Result<()> {
        if !folder.exists() {
            return Ok(());
        }
        ensure!(
            Note::read(folder).is_some(),
            "the folder {} holds a world that is not from the storage",
            folder.display()
        );
        fs::remove_dir_all(folder).with_context(|| format!("cannot empty {}", folder.display()))
    }

    /// Hands a world back once the server closed its files. Any other folder is left alone.
    pub fn unloaded(&self, folder: &Path) {
        if let Some(entry) = lock(&self.table).open.get(folder) {
            entry.left.store(true, Ordering::Relaxed);
            self.changed.notify_all();
        }
    }

    /// Waits until the unloaded world of a folder is stored.
    pub fn settle(&self, folder: &Path) -> Result<()> {
        let since = Instant::now();
        let mut table = lock(&self.table);
        while table.open.contains_key(folder) {
            let waited = since.elapsed();
            ensure!(waited < LAST_CALL, "the world could not be stored yet");
            let next = self.changed.wait_timeout(table, SOON);
            table = next.unwrap_or_else(PoisonError::into_inner).0;
        }
        Ok(())
    }

    /// Hands every world back. What can not be stored stays in its folder for the next start.
    pub fn finish(&self) {
        let since = Instant::now();
        let mut table = lock(&self.table);
        for entry in table.open.values() {
            entry.left.store(true, Ordering::Relaxed);
        }
        self.changed.notify_all();
        while !table.open.is_empty() && since.elapsed() < LAST_CALL {
            let waited = self.changed.wait_timeout(table, SOON);
            table = waited.unwrap_or_else(PoisonError::into_inner).0;
        }
        for (folder, _) in table.open.drain() {
            tracing::error!("the world in {} is not stored yet", folder.display());
        }
    }

    // Stores what changed in every world.
    fn round(&self) {
        let open = self.entries();
        let next = AtomicUsize::new(0);
        thread::scope(|s| {
            for _ in 0..HANDS.min(open.len()) {
                s.spawn(|| {
                    while let Some((folder, entry)) = open.get(next.fetch_add(1, Ordering::Relaxed))
                    {
                        self.turn(folder, entry);
                    }
                });
            }
        });
    }

    fn turn(&self, folder: &Path, entry: &Entry) {
        let file = folder.join(if entry.saved { SAVED } else { TEMPLATE });
        let left = entry.left.load(Ordering::Relaxed);
        let open = WorldFile::is_open(&file);
        // A world that is left closes first and a copy has nothing to store.
        let wait = if left { open } else { !entry.saved };
        if wait {
            return;
        }
        let mut local = lock(&entry.local);
        let about = fs::metadata(&file).ok();
        let now = about.and_then(|m| Some((m.len(), m.modified().ok()?)));
        // A world without players closes its files, so its last changes count once more.
        let same = |l: &Local| l.seen == now && stamp(folder).is_ok_and(|s| s == l.stamp);
        if !left && !open && now.is_some() && same(&local) {
            return;
        }
        match self.store(folder, entry, &mut local) {
            Ok(()) => {
                local.seen = now;
                if entry.failing.swap(false, Ordering::Relaxed) {
                    tracing::info!("world {} is stored again", entry.name);
                }
                if left {
                    self.hand_back(folder, entry, &mut local);
                }
            }
            Err(e) => {
                if !entry.failing.swap(true, Ordering::Relaxed) {
                    tracing::error!("cannot store world {}, trying again: {e:#}", entry.name);
                }
            }
        }
    }

    fn store(&self, folder: &Path, entry: &Entry, local: &mut Local) -> Result<()> {
        let Some(held) = &mut local.held else {
            return Ok(());
        };
        let world = WorldFile::open(&folder.join(SAVED), Mode::Saved)?;
        let now = stamp(folder)?;
        if now != local.stamp {
            world.set_files(&gather(folder)?)?;
            world.sync()?;
            local.stamp = now;
        }
        let Some(mut missing) = world.missing(local.mark)? else {
            return Ok(());
        };
        let done = if missing.whole {
            held.replace(&mut missing)
        } else {
            held.append(&mut missing)
        };
        if let Err(Error::Lost(_)) = done {
            return self.lose(folder, entry, local);
        }
        done?;
        local.mark = Some(missing.mark);
        let note = Note {
            world: entry.name.clone(),
            version: self.worlds.version(&entry.name)?.unwrap_or_default(),
            mark: local.mark,
        };
        Ok(note.write(folder)?)
    }

    // Another server has the world now, so this one goes on without saving it.
    fn lose(&self, folder: &Path, entry: &Entry, local: &mut Local) -> Result<()> {
        let kept = self.cache.join("lost");
        fs::create_dir_all(&kept)?;
        let id = local.mark.map(|m| m.to_string()).unwrap_or_default();
        let kept = kept.join(format!("{}.ferro", id.replace(' ', "-")));
        fs::copy(folder.join(SAVED), &kept)?;
        // Only now, as the folder of a world without a holder may be emptied.
        local.held = None;
        tracing::error!(
            "another server took over the world {}, changes made here are only in {}",
            entry.name,
            kept.display()
        );
        Ok(())
    }

    fn hand_back(&self, folder: &Path, entry: &Entry, local: &mut Local) {
        if let Some(held) = local.held.take() {
            // The next server waits longer when this fails, nothing else.
            if let Err(e) = held.release() {
                tracing::warn!("cannot hand back world {}: {e}", entry.name);
            }
        }
        if let Err(e) = self.clear(folder) {
            tracing::warn!("{e:#}");
        }
        lock(&self.table).open.remove(folder);
        self.changed.notify_all();
    }
}

/// A folder that goes away with its files.
pub struct WorkFolder(PathBuf);

impl WorkFolder {
    /// Where it is.
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for WorkFolder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run(hub: &Weak<Hub>) {
    while let Some(hub) = hub.upgrade() {
        hub.round();
        let table = lock(&hub.table);
        let left = |e: &&Arc<Entry>| e.left.load(Ordering::Relaxed);
        let waiting = table.open.values().filter(left);
        // True sorts last, so one world that works is enough to come back soon.
        let failing = waiting.map(|e| e.failing.load(Ordering::Relaxed)).min();
        let time = match failing {
            None => EVERY,
            Some(true) => LATER,
            Some(false) => SOON,
        };
        drop(hub.changed.wait_timeout(table, time));
    }
}

fn work(hub: &Weak<Hub>, waiting: &Mutex<Receiver<Job>>) {
    loop {
        let job = lock(waiting).recv();
        let (Ok(job), Some(hub)) = (job, hub.upgrade()) else {
            return;
        };
        job(&hub);
    }
}

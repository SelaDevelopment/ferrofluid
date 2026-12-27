use super::head::{HEADS, Head, PARTS, Part, SERVERS, head_key, parts_key, random, server_key};
use crate::error::{Error, Result};
use crate::gate::{Gate, lock};
use crate::store::{Store, Version};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, Weak};
use std::thread::{Builder, JoinHandle, sleep};
use std::time::{Duration, Instant};

// Parts moved at the same time, so that small calls always find a free connection.
const MOVES: usize = 4;

/// How often a server shows that it lives and how others watch it.
#[derive(Clone, Copy)]
pub(super) struct Times {
    pub(super) beat: Duration,
    pub(super) look: Duration,
    // Two looks further apart than this prove nothing.
    pub(super) gap: Duration,
    pub(super) silence: Duration,
}

pub(super) const TIMES: Times = Times {
    beat: Duration::from_secs(10),
    look: Duration::from_secs(1),
    gap: Duration::from_secs(5),
    silence: Duration::from_secs(30),
};

/// What this server has to do with a world.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Claim {
    Held,
    // The storage may still say that it is held here.
    Owed,
}

struct Watch {
    version: Version,
    // When the version was seen first and last.
    since: Instant,
    seen: Instant,
    life: Life,
}

/// What watching the entry of a server tells.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Life {
    Alive,
    Dead,
    Unknown,
}

/// What everything in one session shares.
pub(super) struct Shared {
    pub(super) store: Arc<dyn Store>,
    pub(super) id: String,
    times: Times,
    claims: Mutex<HashMap<String, Claim>>,
    watches: Mutex<HashMap<String, Watch>>,
    moves: Gate,
}

impl Shared {
    pub(super) fn head(&self, world: &str) -> Result<Option<(Head, Version)>> {
        let Some((bytes, version)) = self.store.get(&head_key(world)?)? else {
            return Ok(None);
        };
        Ok(Some((Head::read(world, &bytes)?, version)))
    }

    pub(super) fn upload(&self, world: &str, id: &str, bytes: &[u8]) -> Result<Part> {
        let _pass = self.moves.enter()?;
        self.store.put(&(parts_key(world)? + id), bytes)?;
        Ok(Part {
            id: id.to_owned(),
            len: bytes.len() as u64,
            sum: crc32fast::hash(bytes),
        })
    }

    /// The bytes of a part, or None when they are missing or broken.
    pub(super) fn download(&self, world: &str, part: &Part) -> Result<Option<Vec<u8>>> {
        let _pass = self.moves.enter()?;
        let found = self.store.get(&(parts_key(world)? + &part.id))?;
        let whole =
            |bytes: &Vec<u8>| bytes.len() as u64 == part.len && crc32fast::hash(bytes) == part.sum;
        Ok(found.map(|(bytes, _)| bytes).filter(whole))
    }

    /// Writes the content of a world part by part. Gives false when a part is missing.
    pub(super) fn send(&self, world: &str, head: &Head, to: &mut dyn Write) -> Result<bool> {
        for part in &head.parts {
            let Some(bytes) = self.download(world, part)? else {
                return Ok(false);
            };
            to.write_all(&bytes)?;
        }
        Ok(true)
    }

    /// Makes this server the holder of a world and waits until that is clear.
    pub(super) fn win(&self, world: &str) -> Result<(Head, Version)> {
        let key = head_key(world)?;
        let before = lock(&self.claims).insert(world.to_owned(), Claim::Held);
        if before == Some(Claim::Held) {
            return Err(in_use(world, &self.id));
        }
        let done = self.fight(world, &key);
        if let Err(e) = &done {
            self.let_go(world, !matches!(e, Error::InUse { .. }));
        }
        done
    }

    fn fight(&self, world: &str, key: &str) -> Result<(Head, Version)> {
        loop {
            let (mut head, was) = match self.head(world)? {
                Some((head, version)) => (head, Some(version)),
                None => (Head::new(), None),
            };
            if let Some(holder) = head.holder.take().filter(|holder| *holder != self.id) {
                match self.look(&holder)? {
                    Life::Alive => return Err(in_use(world, &holder)),
                    Life::Unknown => {
                        sleep(self.times.look);
                        continue;
                    }
                    Life::Dead => {}
                }
            }
            head.holder = Some(self.id.clone());
            if let Some(version) = self.store.swap(key, was.as_ref(), &head.write()?)? {
                return Ok((head, version));
            }
        }
    }

    /// Ends a claim. What is owed is given back once the storage answers again.
    pub(super) fn let_go(&self, world: &str, owed: bool) {
        let mut claims = lock(&self.claims);
        if owed {
            claims.insert(world.to_owned(), Claim::Owed);
        } else {
            claims.remove(world);
        }
    }

    /// Looks once at the entry of another server and compares it with earlier looks.
    pub(super) fn look(&self, id: &str) -> Result<Life> {
        let key = server_key(id);
        let Some((_, version)) = self.store.get(&key)? else {
            return Ok(Life::Dead);
        };
        let now = Instant::now();
        let mut watches = lock(&self.watches);
        let watch = watches.entry(id.to_owned()).or_insert_with(|| Watch {
            version: version.clone(),
            since: now,
            seen: now,
            life: Life::Unknown,
        });
        let close = now - watch.seen <= self.times.gap;
        if watch.version != version {
            watch.version = version;
            watch.since = now;
            watch.life = if close { Life::Alive } else { Life::Unknown };
        } else if watch.life != Life::Dead {
            if !close {
                watch.since = now;
            }
            let quiet = now - watch.since;
            if quiet >= self.times.silence {
                watch.life = Life::Dead;
            } else if !close || quiet > self.times.beat {
                watch.life = Life::Unknown;
            }
        }
        watch.seen = now;
        let life = watch.life;
        drop(watches);
        if life == Life::Dead {
            // Other servers then know it at once. A server that only slept writes it again.
            let _ = self.store.delete(&key);
        }
        Ok(life)
    }

    // Gives back worlds that could not be released before.
    fn settle(&self) -> Result<()> {
        let mut owed: Vec<String> = Vec::new();
        for (world, claim) in &*lock(&self.claims) {
            if *claim == Claim::Owed {
                owed.push(world.clone());
            }
        }
        for world in owed {
            let found = self.head(&world)?;
            // A take that comes after this look changes the version and wins.
            if lock(&self.claims).get(&world) != Some(&Claim::Owed) {
                continue;
            }
            if let Some((mut head, version)) = found
                && head.holder.as_ref() == Some(&self.id)
            {
                head.holder = None;
                let key = head_key(&world)?;
                if self
                    .store
                    .swap(&key, Some(&version), &head.write()?)?
                    .is_none()
                {
                    continue;
                }
            }
            let mut claims = lock(&self.claims);
            if claims.get(&world) == Some(&Claim::Owed) {
                claims.remove(&world);
            }
        }
        Ok(())
    }
}

fn in_use(world: &str, server: &str) -> Error {
    Error::InUse {
        world: world.to_owned(),
        server: server.to_owned(),
    }
}

/// Shows other servers that this one lives, until it is dropped.
pub(super) struct Session {
    pub(super) shared: Arc<Shared>,
    stop: Option<Sender<()>>,
    beat: Option<JoinHandle<()>>,
}

impl Session {
    pub(super) fn start(store: Arc<dyn Store>, times: Times) -> Result<Self> {
        let shared = Arc::new(Shared {
            store,
            id: random(),
            times,
            claims: Mutex::default(),
            watches: Mutex::default(),
            moves: Gate::new(MOVES),
        });
        shared.store.put(&server_key(&shared.id), &[])?;
        let (stop, stopped) = mpsc::channel();
        let beats = shared.clone();
        let beat = Builder::new()
            .name("ferrofluid-beat".into())
            .spawn(move || beat(&beats, &stopped))?;
        let session = Self {
            shared,
            stop: Some(stop),
            beat: Some(beat),
        };
        let shared = Arc::downgrade(&session.shared);
        Builder::new()
            .name("ferrofluid-sweep".into())
            .spawn(move || sweep(&shared))?;
        Ok(session)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop = None;
        if let Some(beat) = self.beat.take() {
            let _ = beat.join();
        }
    }
}

fn beat(shared: &Shared, stopped: &Receiver<()>) {
    let key = server_key(&shared.id);
    let mut pause = shared.times.beat;
    while stopped.recv_timeout(pause) == Err(RecvTimeoutError::Timeout) {
        let done = shared.store.put(&key, &[]);
        pause = if done.and_then(|()| shared.settle()).is_ok() {
            shared.times.beat
        } else {
            shared.times.look
        };
    }
    let _ = shared.store.delete(&key);
}

// Removes what crashed servers left behind and stops when the session ends.
fn sweep(shared: &Weak<Shared>) -> Option<()> {
    let store = shared.upgrade()?.store.clone();
    // A head is always older than its parts, so parts without one belong to nobody.
    let parts = store.list(PARTS).ok()?;
    let heads: HashSet<String> = store.list(HEADS).ok()?.into_iter().collect();
    for key in parts {
        let Some((world, _)) = key.strip_prefix(PARTS).and_then(|k| k.rsplit_once('/')) else {
            continue;
        };
        if !heads.contains(&format!("{HEADS}{world}")) {
            shared.upgrade()?;
            let _ = store.delete(&key);
        }
    }
    // Watching the others early makes takes of worlds of dead servers faster.
    let mut servers = store.list(SERVERS).ok()?;
    drop(store);
    while !servers.is_empty() {
        let shared = shared.upgrade()?;
        servers.retain(|key| {
            let id = key.strip_prefix(SERVERS).filter(|id| *id != shared.id);
            id.is_some_and(|id| matches!(shared.look(id), Ok(Life::Unknown)))
        });
        let pause = shared.times.look;
        drop(shared);
        sleep(pause);
    }
    Some(())
}

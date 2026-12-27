use super::head::{PARTS, SERVERS, decode, head_key, parts_key};
use super::{Held, Times, Worlds};
use crate::error::{Error, Result};
use crate::gate::lock;
use crate::steady::Steady;
use crate::store::{Backend, Stamp, Store, Version};
use std::collections::{BTreeMap, HashSet};
use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use std::thread::sleep;
use std::time::{Duration, Instant};

const QUICK: Times = Times {
    beat: Duration::from_millis(50),
    look: Duration::from_millis(10),
    gap: Duration::from_secs(1),
    silence: Duration::from_secs(2),
};

type Entries = Arc<Mutex<BTreeMap<String, (Vec<u8>, Version)>>>;

/// What goes wrong once a number of calls worked.
#[derive(Clone, Copy, PartialEq)]
enum Fault {
    None,
    Death,
    LostCall,
    LostAnswer,
}

/// One server's way to a storage in memory.
#[derive(Clone)]
struct Fake {
    entries: Entries,
    plan: Arc<Mutex<(usize, Fault)>>,
}

impl Fake {
    fn new(entries: &Entries, calls: usize, fault: Fault) -> Self {
        Self {
            entries: entries.clone(),
            plan: Arc::new(Mutex::new((calls, fault))),
        }
    }

    fn call<T>(
        &self,
        key: &str,
        work: impl FnOnce(&mut BTreeMap<String, (Vec<u8>, Version)>) -> T,
    ) -> Result<T> {
        let lost = || Error::Unreachable("test".into());
        let mut plan = lock(&self.plan);
        // The threads of a session make these calls at any time.
        let background = key.starts_with(SERVERS) || key.ends_with("s/");
        if plan.0 > 0 || plan.1 == Fault::None {
            if !background {
                plan.0 = plan.0.saturating_sub(1);
            }
            return Ok(work(&mut lock(&self.entries)));
        }
        if plan.1 == Fault::Death {
            return Err(lost());
        }
        if background {
            return Ok(work(&mut lock(&self.entries)));
        }
        if plan.1 == Fault::LostAnswer {
            work(&mut lock(&self.entries));
        }
        plan.1 = Fault::None;
        Err(lost())
    }

    fn fired(&self) -> bool {
        let plan = lock(&self.plan);
        plan.0 == 0
    }
}

impl Backend for Fake {
    fn get(&self, key: &str) -> Result<Option<(Vec<u8>, Version)>> {
        self.call(key, |e| e.get(key).cloned())
    }

    fn put(&self, key: &str, stamp: Stamp, bytes: &[u8]) -> Result<()> {
        let entry = (bytes.to_vec(), stamp.into());
        self.call(key, |e| e.insert(key.into(), entry)).map(|_| ())
    }

    fn swap(
        &self,
        key: &str,
        was: Option<&Version>,
        stamp: Stamp,
        bytes: &[u8],
    ) -> Result<Option<Version>> {
        self.call(key, |e| {
            if e.get(key).map(|(_, version)| version) != was {
                return None;
            }
            e.insert(key.into(), (bytes.to_vec(), stamp.into()));
            Some(stamp.into())
        })
    }

    fn delete(&self, key: &str) -> Result<()> {
        self.call(key, |e| e.remove(key)).map(|_| ())
    }

    fn list(&self, prefix: &str) -> Result<Vec<String>> {
        self.call(prefix, |e| {
            let keys = e.keys().filter(|key| key.starts_with(prefix));
            keys.cloned().collect()
        })
    }
}

/// Passes every call on without a second try.
struct Direct(Fake);

impl Store for Direct {
    fn get(&self, key: &str) -> Result<Option<(Vec<u8>, Version)>> {
        self.0.get(key)
    }

    fn put(&self, key: &str, bytes: &[u8]) -> Result<()> {
        self.0.put(key, rand::random(), bytes)
    }

    fn swap(&self, key: &str, was: Option<&Version>, bytes: &[u8]) -> Result<Option<Version>> {
        self.0.swap(key, was, rand::random(), bytes)
    }

    fn delete(&self, key: &str) -> Result<()> {
        self.0.delete(key)
    }

    fn list(&self, prefix: &str) -> Result<Vec<String>> {
        self.0.list(prefix)
    }
}

fn server(fake: &Fake) -> Worlds {
    Worlds::start(Arc::new(Direct(fake.clone())), QUICK).unwrap()
}

fn healthy(entries: &Entries) -> Worlds {
    server(&Fake::new(entries, 0, Fault::None))
}

fn content(held: &Held) -> Vec<u8> {
    let mut bytes = Vec::new();
    held.load(&mut bytes).unwrap();
    bytes
}

fn parts(entries: &Entries, world: &str) -> usize {
    let prefix = parts_key(world).unwrap();
    let entries = lock(entries);
    entries
        .keys()
        .filter(|key| key.starts_with(&prefix))
        .count()
}

#[test]
fn names_become_safe_keys() {
    let long = "\u{e9}".repeat(100);
    let names = [
        "lobby", "Lobby", "a/b", "../x", "con", "a~b", "~61", " ", &long,
    ];
    let mut keys = HashSet::new();
    for name in names {
        let key = head_key(name).unwrap();
        let end = key.strip_prefix("worlds/").unwrap();
        assert!(end.split('/').all(|piece| piece.len() <= 200) && key.len() < 660);
        assert_eq!(decode(end).as_deref(), Some(name));
        assert!(keys.insert(key.to_lowercase()));
    }
    assert!(matches!(head_key(""), Err(Error::Name)));
    assert!(matches!(head_key(&"x".repeat(201)), Err(Error::Name)));
}

#[test]
fn only_one_server_has_a_world() {
    let entries = Entries::default();
    let (one, two) = (healthy(&entries), healthy(&entries));
    let mut held = one.take("w").unwrap();
    held.append(&mut &b"abc"[..]).unwrap();
    for (server, name) in [(&one, one.id()), (&two, one.id())] {
        let taken = server.take("w").err().unwrap();
        assert!(matches!(taken, Error::InUse { server, .. } if server == name));
    }
    let version = two.version("w").unwrap();
    held.release().unwrap();
    let mut held = two.take("w").unwrap();
    assert_eq!(content(&held), b"abc");
    assert_eq!(two.version("w").unwrap(), version);
    held.append(&mut &b"d"[..]).unwrap();
    assert_ne!(two.version("w").unwrap(), version);
    drop(held);

    one.copy("w", "Copy").unwrap();
    assert!(matches!(one.copy("w", "Copy"), Err(Error::Exists(_))));
    assert_eq!(one.list().unwrap(), ["Copy", "w"]);
    one.delete("w").unwrap();
    assert!(matches!(
        one.read("w", &mut Vec::new()),
        Err(Error::Missing(_))
    ));
    assert_eq!(content(&two.take("Copy").unwrap()), b"abcd");
    assert_eq!(parts(&entries, "w"), 0);
}

#[test]
fn worlds_of_a_dead_server_are_taken_over() {
    let entries = Entries::default();
    let fake = Fake::new(&entries, 0, Fault::None);
    let one = server(&fake);
    let mut held = one.take("a").unwrap();
    held.append(&mut &b"old"[..]).unwrap();
    let mut other = one.take("b").unwrap();
    other.append(&mut &b"kept"[..]).unwrap();
    *lock(&fake.plan) = (0, Fault::Death);

    let two = healthy(&entries);
    let since = Instant::now();
    let mut new = two.take("a").unwrap();
    assert!(since.elapsed() >= QUICK.silence - QUICK.look);
    new.replace(&mut &b"new"[..]).unwrap();
    let since = Instant::now();
    assert_eq!(content(&two.take("b").unwrap()), b"kept");
    assert!(since.elapsed() < QUICK.silence / 2);

    // The first server only slept and now finds out.
    *lock(&fake.plan) = (0, Fault::None);
    assert!(matches!(held.append(&mut &b"x"[..]), Err(Error::Lost(_))));
    assert!(matches!(held.replace(&mut &b"x"[..]), Err(Error::Lost(_))));
    assert!(matches!(held.release(), Err(Error::Lost(_))));
    assert_eq!(content(&new), b"new");
}

#[test]
fn a_crash_leaves_the_last_good_state() {
    for calls in 1.. {
        let entries = Entries::default();
        let fake = Fake::new(&entries, calls, Fault::Death);
        let one = server(&fake);
        // Contents that may be found after the crash.
        let mut good = vec![Vec::new()];
        let _ = (|| {
            let mut held = one.take("w")?;
            for (text, whole) in [
                ("one", false),
                ("two", false),
                ("three", true),
                ("four", false),
            ] {
                let mut next = good.last().unwrap().clone();
                if whole {
                    next.clear();
                }
                next.extend(text.bytes());
                good.push(next);
                if whole {
                    held.replace(&mut text.as_bytes())?;
                } else {
                    held.append(&mut text.as_bytes())?;
                }
                good.drain(..good.len() - 1);
            }
            held.release()?;
            one.copy("w", "x")?;
            good.push(Vec::new());
            one.delete("w")
        })();
        let done = !fake.fired();
        lock(&entries).retain(|key, _| !key.starts_with(SERVERS));
        let two = healthy(&entries);
        let held = two.take("w").unwrap();
        assert!(good.contains(&content(&held)), "after {calls} calls");
        assert_eq!(parts(&entries, "w"), held.parts());
        let copy = content(&two.take("x").unwrap());
        assert!(copy.is_empty() || copy == b"threefour");
        if done {
            return;
        }
    }
}

#[test]
fn a_lost_answer_never_repeats_bytes() {
    for fault in [Fault::LostCall, Fault::LostAnswer] {
        for calls in 0.. {
            let entries = Entries::default();
            let fake = Fake::new(&entries, calls, fault);
            let one = server(&fake);
            let mut held = again(|| one.take("w"));
            for text in ["one", "two", "three"] {
                again(|| held.append(&mut text.as_bytes()));
            }
            again(|| held.replace(&mut &b"four"[..]));
            again(|| held.append(&mut &b"five"[..]));
            let _ = held.release();
            let done = !fake.fired();

            let two = healthy(&entries);
            let since = Instant::now();
            // The first server repeats a failed release with its next beat.
            let held = loop {
                match two.take("w") {
                    Err(Error::InUse { .. }) if since.elapsed() < QUICK.silence => {
                        sleep(QUICK.look);
                    }
                    held => break held.unwrap(),
                }
            };
            assert_eq!(content(&held), b"fourfive", "after {calls} calls");
            assert_eq!(parts(&entries, "w"), held.parts());
            if done {
                break;
            }
        }
    }
}

fn again<T>(mut work: impl FnMut() -> Result<T>) -> T {
    work().or_else(|_| work()).unwrap()
}

#[test]
fn lost_answers_of_the_storage_are_found_out() {
    let entries = Entries::default();
    let steady = Steady::new(Fake::new(&entries, 0, Fault::LostAnswer));
    let first = steady.swap("a", None, b"1").unwrap().unwrap();
    let steady = Steady::new(Fake::new(&entries, 0, Fault::LostCall));
    let second = steady.swap("a", Some(&first), b"2").unwrap();
    assert!(second.is_some());
    let steady = Steady::new(Fake::new(&entries, 0, Fault::LostAnswer));
    assert_eq!(steady.swap("a", Some(&first), b"3").unwrap(), None);
    assert_eq!(steady.get("a").unwrap().unwrap().0, b"2");
}

#[test]
fn many_small_parts_are_merged() {
    let entries = Entries::default();
    let one = healthy(&entries);
    let mut held = one.take("w").unwrap();
    let mut whole: Vec<u8> = (0..20_000_000u32).map(|i| (i / 7) as u8).collect();
    held.replace(&mut &whole[..]).unwrap();
    assert_eq!(held.parts(), 3);
    for i in 0..250u8 {
        held.append(&mut &[i; 1000][..]).unwrap();
        whole.extend([i; 1000]);
        assert!(held.parts() <= 100);
    }
    assert!(content(&held) == whole);
    assert_eq!(parts(&entries, "w"), held.parts());

    // The key of any part will do to break the content.
    let key = lock(&entries)
        .keys()
        .find(|k| k.starts_with(PARTS))
        .cloned();
    lock(&entries).remove(&key.unwrap());
    let mut bytes = Vec::new();
    assert!(matches!(held.load(&mut bytes), Err(Error::Damaged(_))));
    assert!(matches!(one.read("w", &mut bytes), Err(Error::Damaged(_))));
}

/// Replaces the world as soon as the first part arrives.
struct Meddler(Held);

impl Write for Meddler {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.replace(&mut &b"new"[..]).unwrap();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_change_while_reading_is_noticed() {
    let entries = Entries::default();
    let (one, two) = (healthy(&entries), healthy(&entries));
    let mut held = one.take("w").unwrap();
    held.append(&mut &b"a"[..]).unwrap();
    held.append(&mut &b"b"[..]).unwrap();
    assert!(matches!(
        two.read("w", &mut Meddler(held)),
        Err(Error::Changed(_))
    ));
    let mut bytes = Vec::new();
    two.read("w", &mut bytes).unwrap();
    assert_eq!(bytes, b"new");
}

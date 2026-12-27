#![doc = "Runs the same steps against every kind of storage."]

use ferrofluid_store::{Config, Error, Folder, Store, Worlds, open};
use std::env::{temp_dir, var};
use std::fs::remove_dir_all;
use std::process::id;
use std::sync::Arc;
use std::thread::scope;

const THREADS: usize = 6;

#[test]
fn folder() {
    let path = temp_dir().join(format!("ferrofluid-store-{}", id()));
    let store = open(&Config::Folder(Folder { path: path.clone() })).unwrap();
    check(&store, 100);
    drop(store);
    remove_dir_all(path).unwrap();
}

#[test]
fn redis() {
    check_server("FERROFLUID_TEST_REDIS");
}

#[test]
fn mysql() {
    check_server("FERROFLUID_TEST_MYSQL");
}

#[test]
fn mariadb() {
    check_server("FERROFLUID_TEST_MARIADB");
}

#[test]
fn s3() {
    check_server("FERROFLUID_TEST_S3");
}

#[test]
fn h2() {
    check_server("FERROFLUID_TEST_H2");
}

// The variable holds the settings as JSON. Without it there is no server to test.
fn check_server(variable: &str) {
    if let Ok(settings) = var(variable) {
        let store = open(&serde_json::from_str(&settings).unwrap()).unwrap();
        // S3 lists at most 1000 entries at once.
        check(&store, 1100);
    }
}

fn check(store: &Arc<dyn Store>, entries: usize) {
    let top = format!("test-{:016x}/", rand::random::<u64>());
    single_entries(&**store, &format!("{top}a"));
    large_entries(&**store, &format!("{top}b"));
    many_entries(&**store, &format!("{top}c/"), entries);
    races(&**store, &format!("{top}d"));
    assert_eq!(store.list(&top).unwrap(), Vec::<String>::new());
    worlds(store);
}

fn single_entries(store: &dyn Store, key: &str) {
    assert!(store.get(key).unwrap().is_none());
    store.delete(key).unwrap();
    store.put(key, b"").unwrap();
    let (bytes, first) = store.get(key).unwrap().unwrap();
    assert!(bytes.is_empty());
    store.put(key, b"").unwrap();
    assert_ne!(store.get(key).unwrap().unwrap().1, first);
    store.delete(key).unwrap();

    assert!(store.swap(key, Some(&first), b"x").unwrap().is_none());
    let one = store.swap(key, None, b"1").unwrap().unwrap();
    assert!(store.swap(key, None, b"x").unwrap().is_none());
    let two = store.swap(key, Some(&one), b"2").unwrap().unwrap();
    assert!(store.swap(key, Some(&one), b"x").unwrap().is_none());
    assert_eq!(store.get(key).unwrap().unwrap(), (b"2".to_vec(), two));
    store.delete(key).unwrap();
    // The same bytes again are still not the same entry.
    store.swap(key, None, b"1").unwrap().unwrap();
    assert!(store.swap(key, Some(&one), b"x").unwrap().is_none());
    store.delete(key).unwrap();
}

fn large_entries(store: &dyn Store, key: &str) {
    let bytes: Vec<u8> = (0..8 * 1024 * 1024u32)
        .map(|i| (i ^ (i >> 9)) as u8)
        .collect();
    store.put(key, &bytes).unwrap();
    let (found, version) = store.get(key).unwrap().unwrap();
    assert!(found == bytes);
    let short = &bytes[..3_000_000];
    store.swap(key, Some(&version), short).unwrap().unwrap();
    assert!(store.get(key).unwrap().unwrap().0 == short);
    store.delete(key).unwrap();
}

fn many_entries(store: &dyn Store, prefix: &str, count: usize) {
    let long = "~2f".repeat(70);
    let mut keys: Vec<String> = (0..count).map(|i| format!("{prefix}{i}/x")).collect();
    keys.push(format!("{prefix}{long}/{long}/{long}/x"));
    each(&keys, |key| store.put(key, b"x").unwrap());
    let mut found = store.list(prefix).unwrap();
    found.sort_unstable();
    keys.sort_unstable();
    assert_eq!(found, keys);
    let some = format!("{prefix}9");
    keys.retain(|key| key.starts_with(&some));
    let mut found = store.list(&some).unwrap();
    found.sort_unstable();
    assert_eq!(found, keys);
    each(&store.list(prefix).unwrap(), |key| {
        store.delete(key).unwrap()
    });
}

fn each(keys: &[String], work: impl Fn(&str) + Sync) {
    scope(|s| {
        for some in keys.chunks(keys.len().div_ceil(THREADS)) {
            s.spawn(|| some.iter().for_each(|key| work(key)));
        }
    });
}

// Several threads count together and no step may get lost.
fn races(store: &dyn Store, key: &str) {
    let count = || loop {
        let found = store.get(key).unwrap();
        let next = found.as_ref().map_or(0, |(bytes, _)| bytes[0]) + 1;
        let was = found.as_ref().map(|(_, version)| version);
        if store.swap(key, was, &[next]).unwrap().is_some() {
            return;
        }
    };
    scope(|s| {
        for _ in 0..THREADS {
            s.spawn(|| (0..10).for_each(|_| count()));
        }
    });
    assert_eq!(store.get(key).unwrap().unwrap().0, [10 * THREADS as u8]);
    store.delete(key).unwrap();
}

fn worlds(store: &Arc<dyn Store>) {
    let name = format!("Test \u{e9}/{:016x}", rand::random::<u64>());
    let (one, two) = (
        Worlds::open(store.clone()).unwrap(),
        Worlds::open(store.clone()).unwrap(),
    );
    let mut whole: Vec<u8> = (0..9_000_000u32).map(|i| (i / 3) as u8).collect();
    let mut held = one.take(&name).unwrap();
    held.replace(&mut &whole[..]).unwrap();
    held.append(&mut &b"end"[..]).unwrap();
    whole.extend(b"end");
    let mut bytes = Vec::new();
    two.read(&name, &mut bytes).unwrap();
    assert!(bytes == whole);
    held.release().unwrap();

    let held = two.take(&name).unwrap();
    bytes.clear();
    held.load(&mut bytes).unwrap();
    assert!(bytes == whole);
    drop(held);
    let copy = format!("{name} copy");
    one.copy(&name, &copy).unwrap();
    assert!(one.list().unwrap().contains(&copy));
    one.delete(&name).unwrap();
    two.delete(&copy).unwrap();
    assert!(matches!(two.version(&name), Ok(None)));
    assert!(matches!(two.delete(&copy), Err(Error::Missing(_))));
}

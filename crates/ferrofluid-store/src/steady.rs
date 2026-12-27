use crate::error::{Error, Result};
use crate::gate::lock;
use crate::store::{Backend, Store, Version};
use std::sync::Mutex;
use std::thread::sleep;
use std::time::{Duration, Instant};

// Waits between the tries of one call.
const PAUSES: [Duration; 2] = [Duration::from_millis(200), Duration::from_secs(1)];
// Calls fail at once for this long after a call that used up its tries.
const REST: Duration = Duration::from_secs(5);
const LONGEST_KEY: usize = 700;
// What every file system allows between two slashes, with room for an ending.
const LONGEST_NAME: usize = 240;

/// Repeats calls after a lost connection, only where that is safe.
pub(crate) struct Steady<B> {
    backend: B,
    down: Mutex<Option<(Instant, String)>>,
}

impl<B: Backend> Steady<B> {
    pub(crate) fn new(backend: B) -> Self {
        let down = Mutex::default();
        Self { backend, down }
    }

    fn run<T>(&self, key: &str, mut call: impl FnMut() -> Result<T>) -> Result<T> {
        check(key)?;
        if let Some((since, text)) = &*lock(&self.down)
            && since.elapsed() < REST
        {
            return Err(Error::Unreachable(text.clone()));
        }
        for pause in PAUSES {
            match call() {
                Err(Error::Unreachable(_)) => sleep(pause),
                done => return done,
            }
        }
        let done = call();
        if let Err(Error::Unreachable(text)) = &done {
            *lock(&self.down) = Some((Instant::now(), text.clone()));
        }
        done
    }
}

impl<B: Backend> Store for Steady<B> {
    fn get(&self, key: &str) -> Result<Option<(Vec<u8>, Version)>> {
        self.run(key, || self.backend.get(key))
    }

    fn put(&self, key: &str, bytes: &[u8]) -> Result<()> {
        self.run(key, || self.backend.put(key, rand::random(), bytes))
    }

    fn swap(&self, key: &str, was: Option<&Version>, bytes: &[u8]) -> Result<Option<Version>> {
        let stamp = rand::random();
        let mut unsure = false;
        self.run(key, || {
            let done = self.backend.swap(key, was, stamp, bytes);
            match done {
                Err(Error::Unreachable(_)) => {
                    unsure = true;
                    done
                }
                // An earlier try whose answer got lost may be what is in the way.
                Ok(None) if unsure => {
                    let found = self.backend.get(key)?.map(|(_, version)| version);
                    Ok(found.filter(|version| version.stamp == stamp))
                }
                done => done,
            }
        })
    }

    fn delete(&self, key: &str) -> Result<()> {
        self.run(key, || self.backend.delete(key))
    }

    fn list(&self, prefix: &str) -> Result<Vec<String>> {
        self.run(prefix, || self.backend.list(prefix))
    }
}

fn check(key: &str) -> Result<()> {
    let plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-~/".contains(&b);
    let short = key.len() <= LONGEST_KEY && key.split('/').all(|name| name.len() <= LONGEST_NAME);
    if short && key.bytes().all(plain) {
        return Ok(());
    }
    Err(Error::Refused(
        "a key has other signs or is too long".into(),
    ))
}

use crate::error::{Error, Result};
use std::mem::take;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

// Connections of one storage.
const CONNECTIONS: usize = 8;
// Time a caller waits for a free place.
const PATIENCE: Duration = Duration::from_secs(60);

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Lets a few threads in at a time.
pub(crate) struct Gate {
    free: Mutex<usize>,
    left: Condvar,
}

/// One place behind a gate, free again when dropped.
pub(crate) struct Pass<'a>(&'a Gate);

impl Gate {
    pub(crate) fn new(places: usize) -> Self {
        Self {
            free: Mutex::new(places),
            left: Condvar::new(),
        }
    }

    pub(crate) fn enter(&self) -> Result<Pass<'_>> {
        let free = lock(&self.free);
        let (mut free, _) = self
            .left
            .wait_timeout_while(free, PATIENCE, |f| *f == 0)
            .unwrap_or_else(PoisonError::into_inner);
        if *free == 0 {
            return Err(Error::Unreachable("too much waits for it".into()));
        }
        *free -= 1;
        Ok(Pass(self))
    }
}

impl Drop for Pass<'_> {
    fn drop(&mut self) {
        *lock(&self.0.free) += 1;
        self.0.left.notify_one();
    }
}

/// Open connections that wait for the next request.
pub(crate) struct Pool<C> {
    idle: Mutex<Vec<C>>,
    gate: Gate,
}

impl<C> Pool<C> {
    pub(crate) fn new() -> Self {
        Self {
            idle: Mutex::default(),
            gate: Gate::new(CONNECTIONS),
        }
    }

    /// Works with an idle or a new connection. Only one without errors is kept.
    pub(crate) fn run<T>(
        &self,
        connect: impl FnOnce() -> Result<C>,
        work: impl FnOnce(&mut C) -> Result<T>,
    ) -> Result<T> {
        let _pass = self.gate.enter()?;
        let idle = lock(&self.idle).pop();
        let mut connection = idle.map_or_else(connect, Ok)?;
        let done = work(&mut connection);
        match &done {
            Ok(_) => lock(&self.idle).push(connection),
            // The other idle ones lost their server too.
            Err(Error::Unreachable(_)) => self.clear(),
            Err(_) => {}
        }
        done
    }

    pub(crate) fn clear(&self) {
        let idle = take(&mut *lock(&self.idle));
        drop(idle);
    }
}

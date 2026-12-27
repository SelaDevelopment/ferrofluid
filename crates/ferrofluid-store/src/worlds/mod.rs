mod head;
mod held;
mod session;
#[cfg(test)]
mod tests;

pub use held::Held;

use crate::error::{Error, Result};
use crate::store::Store;
use head::{HEADS, decode};
use session::{Session, TIMES, Times};
use std::io::Write;
use std::sync::Arc;

/// The worlds in a storage, seen by one server.
#[derive(Clone)]
pub struct Worlds {
    session: Arc<Session>,
}

impl Worlds {
    /// Makes this server known in the storage until this value and every held world are gone.
    pub fn open(store: Arc<dyn Store>) -> Result<Self> {
        Self::start(store, TIMES)
    }

    fn start(store: Arc<dyn Store>, times: Times) -> Result<Self> {
        let session = Arc::new(Session::start(store, times)?);
        Ok(Self { session })
    }

    /// The id that other servers see in errors about worlds of this one.
    pub fn id(&self) -> &str {
        &self.session.shared.id
    }

    /// The names of all worlds in order.
    pub fn list(&self) -> Result<Vec<String>> {
        let keys = self.session.shared.store.list(HEADS)?;
        let names = keys.iter().filter_map(|key| key.strip_prefix(HEADS));
        let mut names: Vec<String> = names.filter_map(decode).collect();
        names.sort_unstable();
        Ok(names)
    }

    /// Takes a world or makes a new one. This waits for 30 seconds when its last server died.
    pub fn take(&self, name: &str) -> Result<Held> {
        let (head, version) = self.session.shared.win(name)?;
        Ok(Held::new(self.session.clone(), name, head, version))
    }

    /// Writes the content of a world without taking it. After an error the target is worthless.
    pub fn read(&self, name: &str, to: &mut dyn Write) -> Result<()> {
        let shared = &self.session.shared;
        let missing = || Error::Missing(name.to_owned());
        let (head, _) = shared.head(name)?.ok_or_else(missing)?;
        if shared.send(name, &head, to)? {
            return Ok(());
        }
        if shared
            .head(name)?
            .is_some_and(|(now, _)| now.parts == head.parts)
        {
            return Err(Error::Damaged(name.to_owned()));
        }
        Err(Error::Changed(name.to_owned()))
    }

    /// A text that is another one whenever the content of the world changed.
    pub fn version(&self, name: &str) -> Result<Option<String>> {
        let head = self.session.shared.head(name)?;
        Ok(head.map(|(head, _)| head.content))
    }

    /// Copies the content of a world into a new world.
    pub fn copy(&self, from: &str, to: &str) -> Result<()> {
        let shared = &self.session.shared;
        let missing = || Error::Missing(from.to_owned());
        let (mut head, _) = shared.head(from)?.ok_or_else(missing)?;
        let mut held = self.take(to)?;
        if !held.is_empty() {
            return Err(Error::Exists(to.to_owned()));
        }
        while !held.fill(from, &head)? {
            let (now, _) = shared.head(from)?.ok_or_else(missing)?;
            if now.parts == head.parts {
                return Err(Error::Damaged(from.to_owned()));
            }
            head = now;
        }
        // The copy is complete even when its release has to wait.
        drop(held);
        Ok(())
    }

    /// Removes a world that no other server has.
    pub fn delete(&self, name: &str) -> Result<()> {
        if self.session.shared.head(name)?.is_none() {
            return Err(Error::Missing(name.to_owned()));
        }
        self.take(name)?.delete()
    }
}

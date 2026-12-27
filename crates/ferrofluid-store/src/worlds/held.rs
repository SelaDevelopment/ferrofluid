use super::head::{Head, Part, head_key, parts_key, random};
use super::session::Session;
use crate::error::{Error, Result};
use crate::store::Version;
use std::io::{Read, Write};
use std::mem::{replace, take};
use std::sync::Arc;

// The largest part and the memory that moving content needs.
const PART: u64 = 8 * 1024 * 1024;
// Parts of a small world before small ones are merged.
const PARTS: u64 = 100;
// Small parts a very large world may have on top of its full ones.
const ROOM: u64 = 32;

/// A world that only this server may write. Dropping it releases it.
pub struct Held {
    session: Arc<Session>,
    world: String,
    head: Head,
    version: Version,
    // Stored parts that the head does not need or may not need.
    loose: Vec<String>,
    // True after a write of the head that ended without an answer.
    unsure: bool,
    state: State,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Held,
    Lost,
    Closed,
}

impl Held {
    pub(super) fn new(session: Arc<Session>, world: &str, head: Head, version: Version) -> Self {
        let mut held = Self {
            session,
            world: world.to_owned(),
            head,
            version,
            loose: Vec::new(),
            unsure: false,
            state: State::Held,
        };
        held.clean();
        held
    }

    /// Writes the whole content. A new world has none.
    pub fn load(&self, to: &mut dyn Write) -> Result<()> {
        self.check()?;
        let shared = &self.session.shared;
        if shared.send(&self.world, &self.head, to)? {
            return Ok(());
        }
        let found = shared.head(&self.world)?;
        if found.is_some_and(|(head, _)| head.holder.as_ref() == Some(&shared.id)) {
            return Err(Error::Damaged(self.world.clone()));
        }
        Err(self.lost())
    }

    /// Adds bytes to the end of the content. After an error the same bytes can be given again.
    pub fn append(&mut self, from: &mut dyn Read) -> Result<()> {
        self.check()?;
        let mut parts = self.head.parts.clone();
        let old = parts.len();
        self.store(from, &mut parts)?;
        if parts.len() == old {
            return Ok(());
        }
        self.commit(self.head.with(random(), parts))?;
        // The new bytes are safe already and the next call tries this again.
        let _ = self.merge();
        Ok(())
    }

    /// Stores new content in place of the old one.
    pub fn replace(&mut self, from: &mut dyn Read) -> Result<()> {
        self.check()?;
        let mut parts = Vec::new();
        self.store(from, &mut parts)?;
        self.commit(self.head.with(random(), parts))
    }

    /// Lets other servers have the world.
    pub fn release(mut self) -> Result<()> {
        self.close()
    }

    #[cfg(test)]
    pub(super) fn parts(&self) -> usize {
        self.head.parts.len()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.head.parts.is_empty()
    }

    /// Takes over the content of another world. Gives false when a part of it is missing.
    pub(super) fn fill(&mut self, from: &str, head: &Head) -> Result<bool> {
        let mut parts = Vec::new();
        for part in &head.parts {
            let Some(bytes) = self.session.shared.download(from, part)? else {
                return Ok(false);
            };
            parts.push(self.upload(&bytes)?);
        }
        self.commit(self.head.with(random(), parts))?;
        Ok(true)
    }

    /// Removes the world for good.
    pub(super) fn delete(mut self) -> Result<()> {
        let parts = self.head.parts.clone();
        self.erase()?;
        self.state = State::Closed;
        for part in parts {
            // A server that starts later removes what is left here.
            let _ = self.remove(&part.id);
        }
        self.session.shared.let_go(&self.world, false);
        Ok(())
    }

    fn check(&self) -> Result<()> {
        if self.state == State::Held {
            return Ok(());
        }
        Err(self.lost())
    }

    fn lost(&self) -> Error {
        Error::Lost(self.world.clone())
    }

    // Uploads everything a reader gives, one part at a time.
    fn store(&mut self, from: &mut dyn Read, parts: &mut Vec<Part>) -> Result<()> {
        let mut bytes = Vec::new();
        loop {
            bytes.clear();
            (&mut *from).take(PART).read_to_end(&mut bytes)?;
            if bytes.is_empty() {
                return Ok(());
            }
            parts.push(self.upload(&bytes)?);
        }
    }

    fn upload(&mut self, bytes: &[u8]) -> Result<Part> {
        let id = random();
        self.loose.push(id.clone());
        self.session.shared.upload(&self.world, &id, bytes)
    }

    fn remove(&self, id: &str) -> Result<()> {
        let key = parts_key(&self.world)? + id;
        self.session.shared.store.delete(&key)
    }

    // Stores a new head and then removes the parts that nothing needs any more.
    fn commit(&mut self, head: Head) -> Result<()> {
        self.version = self.swap(&head)?;
        self.unsure = false;
        self.adopt(head);
        let loose = take(&mut self.loose);
        let old = loose.into_iter().filter(|id| !self.head.has(id));
        self.loose = old.filter(|id| self.remove(id).is_err()).collect();
        Ok(())
    }

    fn adopt(&mut self, head: Head) {
        let old = replace(&mut self.head, head);
        self.loose.extend(old.parts.into_iter().map(|part| part.id));
    }

    fn swap(&mut self, head: &Head) -> Result<Version> {
        let key = head_key(&self.world)?;
        let bytes = head.write()?;
        loop {
            let done = self
                .session
                .shared
                .store
                .swap(&key, Some(&self.version), &bytes);
            match done {
                Ok(Some(version)) => return Ok(version),
                // An earlier write without an answer may have arrived after all.
                Ok(None) => (_, self.version) = self.current()?,
                Err(e) => {
                    self.unsure = true;
                    return Err(e);
                }
            }
        }
    }

    // The stored head, as long as it still names this server.
    fn current(&mut self) -> Result<(Head, Version)> {
        let shared = &self.session.shared;
        let found = shared.head(&self.world)?;
        let ours = |(head, _): &(Head, Version)| head.holder.as_ref() == Some(&shared.id);
        if let Some(found) = found.filter(ours) {
            return Ok(found);
        }
        self.state = State::Lost;
        Err(self.lost())
    }

    // Joins small parts that follow each other, with at most two parts in memory.
    fn merge(&mut self) -> Result<()> {
        let size: u64 = self.head.parts.iter().map(|part| part.len).sum();
        let most = PARTS.max(size.div_ceil(PART) + ROOM);
        if self.head.parts.len() as u64 <= most {
            return Ok(());
        }
        let old = self.head.parts.clone();
        let mut parts = Vec::new();
        for run in old.chunk_by(|a, b| a.len < PART && b.len < PART) {
            if let [part] = run {
                parts.push(part.clone());
                continue;
            }
            let mut bytes = Vec::new();
            for part in run {
                let more = self.session.shared.download(&self.world, part)?;
                bytes.extend(more.ok_or_else(|| Error::Damaged(self.world.clone()))?);
                if bytes.len() as u64 >= PART {
                    let rest = bytes.split_off(PART as usize);
                    parts.push(self.upload(&bytes)?);
                    bytes = rest;
                }
            }
            if !bytes.is_empty() {
                parts.push(self.upload(&bytes)?);
            }
        }
        self.commit(self.head.with(self.head.content.clone(), parts))
    }

    // Removes parts of uploads that ended before their head was stored.
    fn clean(&mut self) {
        let store = &self.session.shared.store;
        let Ok(prefix) = parts_key(&self.world) else {
            return;
        };
        for key in store.list(&prefix).unwrap_or_default() {
            if key
                .strip_prefix(&prefix)
                .is_some_and(|id| !self.head.has(id))
            {
                let _ = store.delete(&key);
            }
        }
    }

    fn close(&mut self) -> Result<()> {
        let done = self.check().and_then(|()| self.give_back());
        self.state = State::Closed;
        let owed = matches!(&done, Err(e) if !matches!(e, Error::Lost(_)));
        self.session.shared.let_go(&self.world, owed);
        done
    }

    fn give_back(&mut self) -> Result<()> {
        if self.unsure {
            // Content that arrived without an answer is newer and stays.
            let (head, version) = self.current()?;
            self.adopt(head);
            self.version = version;
        }
        if self.is_empty() {
            return self.erase();
        }
        let mut head = self.head.clone();
        head.holder = None;
        self.commit(head)
    }

    // Writing the head first proves that the world still belongs to this server.
    fn erase(&mut self) -> Result<()> {
        self.commit(self.head.clone())?;
        self.session.shared.store.delete(&head_key(&self.world)?)
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        if self.state != State::Closed {
            let _ = self.close();
        }
    }
}

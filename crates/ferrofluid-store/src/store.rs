use crate::config::Config;
use crate::error::Result;
use crate::folder::FolderStore;
use crate::h2::H2Store;
use crate::mysql::SqlStore;
use crate::redis::RedisStore;
use crate::s3::{S3Store, probe};
use crate::steady::Steady;
use std::sync::Arc;

/// Random bytes that every write puts beside its data.
pub(crate) type Stamp = [u8; 16];

/// The state of an entry. Every write gives a new one, even with the same bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    pub(crate) stamp: Stamp,
    // The name S3 gives this state.
    pub(crate) tag: String,
}

impl From<Stamp> for Version {
    fn from(stamp: Stamp) -> Self {
        let tag = String::new();
        Self { stamp, tag }
    }
}

/// A place that keeps bytes under keys. Every call blocks, so no async thread may use it.
pub trait Store: Send + Sync {
    /// The bytes of an entry and its version. Keys have a-z, 0-9 and the signs _ - ~ and slash.
    fn get(&self, key: &str) -> Result<Option<(Vec<u8>, Version)>>;

    /// Writes an entry that nobody else changes.
    fn put(&self, key: &str, bytes: &[u8]) -> Result<()>;

    /// Writes an entry only if it still has this version. None stands for a missing entry.
    fn swap(&self, key: &str, was: Option<&Version>, bytes: &[u8]) -> Result<Option<Version>>;

    /// Removes an entry if it is there.
    fn delete(&self, key: &str) -> Result<()>;

    /// Every key that starts with a text.
    fn list(&self, prefix: &str) -> Result<Vec<String>>;
}

/// One kind of storage. Each call tries once and the caller picks the stamp.
pub(crate) trait Backend: Send + Sync {
    fn get(&self, key: &str) -> Result<Option<(Vec<u8>, Version)>>;
    fn put(&self, key: &str, stamp: Stamp, bytes: &[u8]) -> Result<()>;
    fn swap(
        &self,
        key: &str,
        was: Option<&Version>,
        stamp: Stamp,
        bytes: &[u8],
    ) -> Result<Option<Version>>;
    fn delete(&self, key: &str) -> Result<()>;
    fn list(&self, prefix: &str) -> Result<Vec<String>>;
}

/// Connects to the storage and prepares it for the first use.
pub fn open(config: &Config) -> Result<Arc<dyn Store>> {
    Ok(match config {
        Config::Folder(c) => Arc::new(Steady::new(FolderStore::open(c)?)),
        Config::Redis(c) => Arc::new(Steady::new(RedisStore::open(c)?)),
        Config::MySql(c) | Config::MariaDb(c) => Arc::new(Steady::new(SqlStore::open(c)?)),
        Config::S3(c) => {
            let store = Steady::new(S3Store::open(c)?);
            probe(&store)?;
            Arc::new(store)
        }
        Config::H2(c) => Arc::new(Steady::new(H2Store::open(c)?)),
    })
}

/// The data and stamp of an entry that is stored as one piece.
pub(crate) fn split(mut bytes: Vec<u8>) -> Option<(Vec<u8>, Stamp)> {
    let stamp = *bytes.first_chunk::<16>()?;
    bytes.drain(..stamp.len());
    Some((bytes, stamp))
}

use std::{error, io, result};
use thiserror::Error;

/// Why something with the storage or a world did not work.
#[derive(Debug, Error)]
pub enum Error {
    /// The storage is down, too slow or not in reach.
    #[error("the storage does not answer, {0}")]
    Unreachable(String),
    /// The storage answered with an error.
    #[error("the storage refused a request, {0}")]
    Refused(String),
    /// The settings can not work.
    #[error("the storage settings are wrong, {0}")]
    Settings(String),
    /// A world name is empty or longer than 200 bytes.
    #[error("a world name needs 1 to 200 bytes")]
    Name,
    /// No world has this name.
    #[error("the world {0} does not exist")]
    Missing(String),
    /// A copy would overwrite a world.
    #[error("the world {0} exists already")]
    Exists(String),
    /// A living server has the world.
    #[error("the world {world} is in use by the server {server}")]
    InUse {
        /// The name of the world.
        world: String,
        /// The id of the server that has it.
        server: String,
    },
    /// Another server owns the world now and nothing was written.
    #[error("the world {0} belongs to another server now")]
    Lost(String),
    /// The owner replaced content before all of it was read.
    #[error("the world {0} changed while it was read")]
    Changed(String),
    /// Stored content is missing or broken.
    #[error("the stored world {0} is damaged")]
    Damaged(String),
    /// A newer Ferrofluid stored the world.
    #[error("the world {0} was stored by a newer version of Ferrofluid")]
    Newer(String),
    /// Reading the new content or writing the loaded content failed.
    #[error("the content could not be passed on, {0}")]
    Content(#[from] io::Error),
}

/// The result of everything in this crate.
pub type Result<T> = result::Result<T, Error>;

/// The message of an error and of everything that led to it.
pub(crate) fn chain(e: &dyn error::Error) -> String {
    let mut text = e.to_string();
    let mut next = e.source();
    while let Some(e) = next {
        let cause = e.to_string();
        if !text.contains(&cause) {
            text = format!("{text}, {cause}");
        }
        next = e.source();
    }
    text
}

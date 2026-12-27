use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use std::fmt::Write;

const FORMAT: u32 = 1;
const LONGEST_NAME: usize = 200;
// File systems and some S3 services allow 255 bytes between two slashes.
const LONGEST_PIECE: usize = 199;
// Ends a piece whose name goes on after the slash. Encoded names never have it.
const MORE: &str = "~/";

/// A piece of the content of a world. It never changes once it is stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Part {
    pub(super) id: String,
    pub(super) len: u64,
    pub(super) sum: u32,
}

/// Who has a world and what is in it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Head {
    format: u32,
    pub(super) holder: Option<String>,
    // A new random text for every new content.
    pub(super) content: String,
    pub(super) parts: Vec<Part>,
}

#[derive(Deserialize)]
struct Format {
    format: u32,
}

impl Head {
    pub(super) fn new() -> Self {
        Self {
            format: FORMAT,
            holder: None,
            content: random(),
            parts: Vec::new(),
        }
    }

    pub(super) fn read(world: &str, bytes: &[u8]) -> Result<Self> {
        let damaged = |_| Error::Damaged(world.to_owned());
        let found: Format = serde_json::from_slice(bytes).map_err(damaged)?;
        if found.format > FORMAT {
            return Err(Error::Newer(world.to_owned()));
        }
        serde_json::from_slice(bytes).map_err(damaged)
    }

    pub(super) fn write(&self) -> Result<Vec<u8>> {
        serde_json::to_vec(self).map_err(|e| Error::Content(e.into()))
    }

    /// The same head with other content.
    pub(super) fn with(&self, content: String, parts: Vec<Part>) -> Self {
        Self {
            content,
            parts,
            ..self.clone()
        }
    }

    pub(super) fn has(&self, id: &str) -> bool {
        self.parts.iter().any(|part| part.id == id)
    }
}

pub(super) fn random() -> String {
    format!("{:032x}", rand::random::<u128>())
}

pub(super) const HEADS: &str = "worlds/";
pub(super) const PARTS: &str = "parts/";
pub(super) const SERVERS: &str = "servers/";

pub(super) fn head_key(world: &str) -> Result<String> {
    Ok(format!("{HEADS}{}", encode(world)?))
}

pub(super) fn parts_key(world: &str) -> Result<String> {
    Ok(format!("{PARTS}{}/", encode(world)?))
}

pub(super) fn server_key(id: &str) -> String {
    format!("{SERVERS}{id}")
}

// The sign in front keeps names like con apart from the devices of Windows.
fn encode(name: &str) -> Result<String> {
    if name.is_empty() || name.len() > LONGEST_NAME {
        return Err(Error::Name);
    }
    let mut text = String::from("_");
    for byte in name.bytes() {
        if byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"_-".contains(&byte) {
            text.push(byte.into());
        } else {
            let _ = write!(text, "~{byte:02x}");
        }
    }
    let pieces: Vec<&str> = text
        .as_bytes()
        .chunks(LONGEST_PIECE)
        .filter_map(|piece| str::from_utf8(piece).ok())
        .collect();
    Ok(pieces.join(MORE))
}

/// The name of a world whose key ends with this text.
pub(super) fn decode(text: &str) -> Option<String> {
    let text = text.replace(MORE, "");
    let mut bytes = Vec::new();
    let mut rest = text.strip_prefix('_')?.as_bytes();
    while let Some((first, more)) = rest.split_first() {
        rest = more;
        if *first == b'~' {
            let (hex, more) = rest.split_at_checked(2)?;
            bytes.push(u8::from_str_radix(str::from_utf8(hex).ok()?, 16).ok()?);
            rest = more;
        } else {
            bytes.push(*first);
        }
    }
    String::from_utf8(bytes).ok()
}

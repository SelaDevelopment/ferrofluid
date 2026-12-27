// The bytes in front of every entry of a world file.

/// The first bytes of a world file with the format version behind them.
pub(crate) const MAGIC: [u8; 10] = *b"FERROFLD\x01\x00";
/// Bytes in front of the first record. The last eight name the file until it is packed again.
pub(crate) const START: usize = 18;
/// Bytes a record takes in front of its data.
pub(crate) const HEAD: usize = 25;
/// The layer number of a record that says everything before it reached the disk.
pub(crate) const CHECKPOINT: u8 = 255;

/// What a record says about the data behind it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Head {
    pub layer: u8,
    pub x: i32,
    pub z: i32,
    /// Stored bytes, 0 for a chunk that was removed.
    pub len: u32,
    /// Bytes after unpacking.
    pub raw: u32,
    /// Checksum of the stored bytes.
    pub sum: u32,
}

impl Head {
    pub fn checkpoint() -> Self {
        Self {
            layer: CHECKPOINT,
            x: 0,
            z: 0,
            len: 0,
            raw: 0,
            sum: 0,
        }
    }

    pub fn write(&self) -> [u8; HEAD] {
        let mut out = [0; HEAD];
        out[0] = self.layer;
        out[1..5].copy_from_slice(&self.x.to_le_bytes());
        out[5..9].copy_from_slice(&self.z.to_le_bytes());
        out[9..13].copy_from_slice(&self.len.to_le_bytes());
        out[13..17].copy_from_slice(&self.raw.to_le_bytes());
        out[17..21].copy_from_slice(&self.sum.to_le_bytes());
        let own = crc32fast::hash(&out[..21]);
        out[21..].copy_from_slice(&own.to_le_bytes());
        out
    }

    /// None when the bytes are not a whole record head.
    pub fn read(bytes: &[u8; HEAD]) -> Option<Self> {
        let four = |at: usize| [bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]];
        if crc32fast::hash(&bytes[..21]) != u32::from_le_bytes(four(21)) {
            return None;
        }
        Some(Self {
            layer: bytes[0],
            x: i32::from_le_bytes(four(1)),
            z: i32::from_le_bytes(four(5)),
            len: u32::from_le_bytes(four(9)),
            raw: u32::from_le_bytes(four(13)),
            sum: u32::from_le_bytes(four(17)),
        })
    }
}

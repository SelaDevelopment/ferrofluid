#![doc = "Reads the slime files of Advanced Slime Paper and the plugins before it."]

mod nbt;

use nbt::{Bytes, Field, Writer, compounds, fields, find, root};
use std::fmt;
use std::io::Read;

/// The first bytes of a slime file.
pub const START: [u8; 2] = [0xB1, 0x0B];
const LIGHT: usize = 2048;
// Most bytes one packed part may unpack to.
const LARGEST: u64 = 1 << 30;
// The first data version whose worlds reach below zero.
const DEEP_WORLDS: i32 = 2825;

/// Why a slime file does not read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// It does not start like a slime file.
    NotSlime,
    /// Its format version is not supported.
    Version(u8),
    /// Bytes are missing or wrong.
    Damaged,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotSlime => f.write_str("this is not a slime file"),
            Self::Version(v) => write!(f, "slime format version {v} is not supported"),
            Self::Damaged => f.write_str("the slime file is damaged"),
        }
    }
}

impl std::error::Error for Error {}

/// One chunk in the layout of region files as uncompressed NBT.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlimeChunk {
    pub x: i32,
    pub z: i32,
    /// Blocks and everything else in the chunk.
    pub chunk: Vec<u8>,
    /// The entities file entry when there are any.
    pub entities: Option<Vec<u8>>,
    /// The poi file entry when the file has one.
    pub poi: Option<Vec<u8>>,
}

/// A whole slime world.
#[derive(Debug, Clone, PartialEq)]
pub struct SlimeWorld {
    /// Version of the slime format.
    pub format: u8,
    /// Minecraft data version of the chunks.
    pub data_version: i32,
    /// Where players start when the world says so.
    pub spawn: Option<[i32; 3]>,
    /// Which way they look there.
    pub spawn_yaw: f32,
    /// The kind of dimension such as normal, nether or the_end.
    pub environment: String,
    pub chunks: Vec<SlimeChunk>,
}

/// True when the bytes start like a slime file.
pub fn is_slime(bytes: &[u8]) -> bool {
    bytes.starts_with(&START)
}

// One chunk before it is written the way region files hold it.
#[derive(Default)]
struct Parts<'a> {
    x: i32,
    z: i32,
    sections: Vec<Section<'a>>,
    heightmaps: &'a [u8],
    poi: &'a [u8],
    block_ticks: Vec<&'a [u8]>,
    fluid_ticks: Vec<&'a [u8]>,
    tiles: Vec<Vec<u8>>,
    entities: Vec<Vec<u8>>,
    extra: &'a [u8],
}

struct Section<'a> {
    block_light: Option<&'a [u8]>,
    sky_light: Option<&'a [u8]>,
    blocks: &'a [u8],
    biomes: &'a [u8],
}

/// Reads a slime file.
pub fn read(bytes: &[u8]) -> Result<SlimeWorld, Error> {
    let mut from = Bytes(bytes.strip_prefix(&START[..]).ok_or(Error::NotSlime)?);
    let format = from.u8()?;
    if !(10..=13).contains(&format) {
        return Err(Error::Version(format));
    }
    let data_version = from.i32()?;
    let flags = if format >= 13 { from.u8()? } else { 0 };
    let packed = unpack(&mut from)?;
    let mut at = Bytes(&packed);
    let count = at.size()?;
    let mut parts = Vec::new();
    for _ in 0..count {
        parts.push(chunk(&mut at, format, flags)?);
    }
    if format == 10 {
        spread(&unpack(&mut from)?, "tiles", &mut parts, tile_place, |p| {
            &mut p.tiles
        })?;
        spread(
            &unpack(&mut from)?,
            "entities",
            &mut parts,
            entity_place,
            |p| &mut p.entities,
        )?;
    }
    let extra = unpack(&mut from)?;
    let settings = Settings::read(&extra)?;
    let chunks = parts
        .iter()
        .map(|p| p.write(data_version, settings.lowest(data_version)))
        .collect::<Result<_, _>>()?;
    Ok(SlimeWorld {
        format,
        data_version,
        spawn: settings.spawn,
        spawn_yaw: settings.yaw,
        environment: settings.environment,
        chunks,
    })
}

// Unpacks a part that has its packed and unpacked length in front.
fn unpack(from: &mut Bytes<'_>) -> Result<Vec<u8>, Error> {
    let (packed, _) = (from.size()?, from.i32()?);
    let packed = from.take(packed)?;
    if packed.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    // The unpacked length is wrong in some files so only the data counts.
    let read = zstd::stream::read::Decoder::new(packed)
        .and_then(|d| d.take(LARGEST + 1).read_to_end(&mut out));
    match read {
        Ok(n) if n as u64 <= LARGEST => Ok(out),
        _ => Err(Error::Damaged),
    }
}

// Bytes with their length in front.
fn block<'a>(from: &mut Bytes<'a>) -> Result<&'a [u8], Error> {
    let n = from.size()?;
    from.take(n)
}

// The list a compound holds under a name.
fn listed<'a>(bytes: &'a [u8], name: &str) -> Result<Vec<&'a [u8]>, Error> {
    let Some(inside) = root(bytes)? else {
        return Ok(Vec::new());
    };
    find(&fields(inside)?, name).map_or(Ok(Vec::new()), compounds)
}

fn owned(list: Vec<&[u8]>) -> Vec<Vec<u8>> {
    list.into_iter().map(<[u8]>::to_vec).collect()
}

fn chunk<'a>(from: &mut Bytes<'a>, format: u8, flags: u8) -> Result<Parts<'a>, Error> {
    let mut out = Parts {
        x: from.i32()?,
        z: from.i32()?,
        ..Parts::default()
    };
    if format == 10 {
        out.heightmaps = block(from)?;
    }
    for _ in 0..from.size()? {
        out.sections.push(section(from, format)?);
    }
    if format == 10 {
        return Ok(out);
    }
    out.heightmaps = block(from)?;
    if flags & 1 != 0 {
        out.poi = block(from)?;
    }
    if flags & 2 != 0 {
        out.block_ticks = listed(block(from)?, "block_ticks")?;
    }
    if flags & 4 != 0 {
        out.fluid_ticks = listed(block(from)?, "fluid_ticks")?;
    }
    // Every newer flag adds one more part.
    for _ in 0..(flags >> 3).count_ones() {
        block(from)?;
    }
    if format == 11 {
        out.tiles = owned(listed(&unpack(from)?, "tileEntities")?);
        out.entities = owned(listed(&unpack(from)?, "entities")?);
    } else {
        out.tiles = owned(listed(block(from)?, "tileEntities")?);
        out.entities = owned(listed(block(from)?, "entities")?);
        out.extra = block(from)?;
    }
    Ok(out)
}

fn section<'a>(from: &mut Bytes<'a>, format: u8) -> Result<Section<'a>, Error> {
    let light = |on: bool, from: &mut Bytes<'a>| on.then(|| from.take(LIGHT)).transpose();
    let (block_light, sky_light) = if format >= 13 {
        let flags = from.u8()?;
        (light(flags & 1 != 0, from)?, light(flags & 2 != 0, from)?)
    } else {
        let on = from.u8()? != 0;
        let block_light = light(on, from)?;
        let on = from.u8()? != 0;
        (block_light, light(on, from)?)
    };
    Ok(Section {
        block_light,
        sky_light,
        blocks: block(from)?,
        biomes: block(from)?,
    })
}

// Hands the entries of a list for the whole world to their chunks.
fn spread(
    bytes: &[u8],
    name: &str,
    parts: &mut [Parts<'_>],
    place: fn(&[Field<'_>]) -> Option<(i32, i32)>,
    to: for<'p, 'a> fn(&'p mut Parts<'a>) -> &'p mut Vec<Vec<u8>>,
) -> Result<(), Error> {
    let index: std::collections::HashMap<(i32, i32), usize> = parts
        .iter()
        .enumerate()
        .map(|(i, p)| ((p.x, p.z), i))
        .collect();
    for one in listed(bytes, name)? {
        let at = place(&fields(one)?).ok_or(Error::Damaged)?;
        if let Some(&i) = index.get(&at) {
            to(&mut parts[i]).push(one.to_vec());
        }
    }
    Ok(())
}

fn tile_place(tile: &[Field<'_>]) -> Option<(i32, i32)> {
    Some((int(tile, "x")? >> 4, int(tile, "z")? >> 4))
}

fn entity_place(entity: &[Field<'_>]) -> Option<(i32, i32)> {
    // A list of three doubles.
    let pos = find(entity, "Pos").filter(|f| f.id == nbt::LIST && f.data.len() == 29)?;
    let at = |i: usize| {
        let bytes = pos.data[5 + i * 8..][..8].try_into().ok()?;
        Some((f64::from_be_bytes(bytes) / 16.0).floor() as i32)
    };
    Some((at(0)?, at(2)?))
}

fn int(of: &[Field<'_>], name: &str) -> Option<i32> {
    let f = find(of, name).filter(|f| f.id == nbt::INT)?;
    Some(i32::from_be_bytes(f.data.try_into().ok()?))
}

// What the extra data of a world says about it.
struct Settings {
    spawn: Option<[i32; 3]>,
    yaw: f32,
    environment: String,
}

impl Settings {
    fn read(extra: &[u8]) -> Result<Self, Error> {
        let inside = root(extra)?.map_or(Ok(Vec::new()), fields)?;
        let own = match find(&inside, "properties") {
            Some(f) if f.id == nbt::COMPOUND => fields(f.data)?,
            _ => Vec::new(),
        };
        let spawn = |axis| int(&own, axis);
        let yaw = find(&own, "spawnYaw").filter(|f| f.id == 5);
        let yaw = yaw.and_then(|f| Some(f32::from_be_bytes(f.data.try_into().ok()?)));
        let environment = find(&own, "environment").filter(|f| f.id == nbt::STRING);
        let environment = environment.map(|f| String::from_utf8_lossy(&f.data[2..]));
        Ok(Self {
            spawn: spawn("spawnX")
                .zip(spawn("spawnY"))
                .zip(spawn("spawnZ"))
                .map(|((x, y), z)| [x, y, z]),
            yaw: yaw.filter(|y| y.is_finite()).unwrap_or_default(),
            environment: environment.map_or_else(|| "normal".into(), |e| e.to_lowercase()),
        })
    }

    // The height of the first section of every chunk in sections.
    fn lowest(&self, data_version: i32) -> i32 {
        let deep = data_version >= DEEP_WORLDS;
        let flat = matches!(self.environment.as_str(), "nether" | "the_end");
        if deep && !flat { -4 } else { 0 }
    }
}

impl Parts<'_> {
    fn write(&self, data_version: i32, lowest: i32) -> Result<SlimeChunk, Error> {
        let start = || {
            let mut out = Writer::root();
            out.int("DataVersion", data_version);
            out
        };
        let mut out = start();
        out.int("xPos", self.x);
        out.int("zPos", self.z);
        out.int("yPos", lowest);
        out.text("Status", "minecraft:full");
        out.tag(nbt::LONG, "LastUpdate", &[0; 8]);
        out.tag(nbt::LONG, "InhabitedTime", &[0; 8]);
        let lit = self.sections.iter().any(|s| s.sky_light.is_some());
        out.tag(nbt::BYTE, "isLightOn", &[u8::from(lit)]);
        let sections: Vec<Vec<u8>> = (lowest..)
            .zip(&self.sections)
            .map(|(y, s)| s.write(y))
            .collect::<Result<_, _>>()?;
        out.list("sections", &sections);
        if let Some(maps) = root(self.heightmaps)? {
            out.tag(nbt::COMPOUND, "Heightmaps", maps);
        }
        out.list("block_entities", &self.tiles);
        out.list("block_ticks", &self.block_ticks);
        out.list("fluid_ticks", &self.fluid_ticks);
        // Values that plugins keep on the chunk are saved under the name region files use.
        if let Some(extra) = root(self.extra)? {
            for f in fields(extra)? {
                if f.name == b"ChunkBukkitValues" {
                    out.tag(f.id, "ChunkBukkitValues", f.data);
                }
            }
        }
        let entities = (!self.entities.is_empty()).then(|| {
            let mut out = start();
            let mut place = 2i32.to_be_bytes().to_vec();
            place.extend_from_slice(&self.x.to_be_bytes());
            place.extend_from_slice(&self.z.to_be_bytes());
            out.tag(11, "Position", &place);
            out.list("Entities", &self.entities);
            out.end()
        });
        let poi = root(self.poi)?.map(|sections| {
            let mut out = start();
            out.tag(nbt::COMPOUND, "Sections", sections);
            out.end()
        });
        Ok(SlimeChunk {
            x: self.x,
            z: self.z,
            chunk: out.end(),
            entities,
            poi,
        })
    }
}

impl Section<'_> {
    fn write(&self, y: i32) -> Result<Vec<u8>, Error> {
        let mut out = Writer::inner();
        let y = i8::try_from(y).map_err(|_| Error::Damaged)?;
        out.tag(nbt::BYTE, "Y", &y.to_be_bytes());
        for (name, bytes) in [("block_states", self.blocks), ("biomes", self.biomes)] {
            if let Some(inside) = root(bytes)? {
                out.tag(nbt::COMPOUND, name, inside);
            }
        }
        for (name, light) in [
            ("BlockLight", self.block_light),
            ("SkyLight", self.sky_light),
        ] {
            if let Some(light) = light {
                out.bytes(name, light);
            }
        }
        Ok(out.end())
    }
}

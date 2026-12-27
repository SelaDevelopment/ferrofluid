use ferrofluid_slime::{Error, SlimeWorld, read};

// A named tag.
fn tag(id: u8, name: &str, data: &[u8]) -> Vec<u8> {
    let mut out = vec![id];
    out.extend_from_slice(&text(name));
    out.extend_from_slice(data);
    out
}

fn text(s: &str) -> Vec<u8> {
    [&(s.len() as u16).to_be_bytes(), s.as_bytes()].concat()
}

fn int(name: &str, v: i32) -> Vec<u8> {
    tag(3, name, &v.to_be_bytes())
}

fn compound(tags: &[Vec<u8>]) -> Vec<u8> {
    [&tags.concat()[..], &[0]].concat()
}

fn list(id: u8, of: &[Vec<u8>]) -> Vec<u8> {
    let count = (of.len() as i32).to_be_bytes();
    [&[id], &count[..], &of.concat()[..]].concat()
}

// A saved compound.
fn saved(tags: &[Vec<u8>]) -> Vec<u8> {
    tag(10, "", &compound(tags))
}

fn sized(data: &[u8]) -> Vec<u8> {
    [&(data.len() as i32).to_be_bytes(), data].concat()
}

fn packed(data: &[u8]) -> Vec<u8> {
    let small = zstd::encode_all(data, 3).unwrap();
    let sizes = [small.len() as i32, data.len() as i32].map(i32::to_be_bytes);
    [&sizes.concat(), &small[..]].concat()
}

fn palette(entry: Vec<u8>, id: u8) -> Vec<u8> {
    saved(&[tag(9, "palette", &list(id, &[entry]))])
}

fn sections(format: u8) -> Vec<u8> {
    let light = |v: u8| vec![v; 2048];
    let flags = if format >= 13 {
        [&[3][..], &light(1), &light(2)].concat()
    } else {
        [&[1][..], &light(1), &[1], &light(2)].concat()
    };
    let stone = palette(compound(&[tag(8, "Name", &text("minecraft:stone"))]), 10);
    let desert = palette(text("minecraft:desert"), 8);
    let one = [flags, sized(&stone), sized(&desert)].concat();
    [&2i32.to_be_bytes()[..], &one, &one].concat()
}

// One chunk at minus two and one in the given version of the format.
fn file(format: u8) -> Vec<u8> {
    let (x, z) = (-2i32, 1i32);
    let doubles = [-31.5f64, 1.0, 17.5].map(|v| v.to_be_bytes().to_vec());
    let pig = compound(&[tag(9, "Pos", &list(6, &doubles))]);
    let chest = compound(&[int("x", -32), int("y", 0), int("z", 16)]);
    let one =
        |name: &str, of: &Vec<u8>| saved(&[tag(9, name, &list(10, std::slice::from_ref(of)))]);
    let ticks = compound(&[int("t", 5)]);
    let maps = sized(&saved(&[tag(12, "MOTION_BLOCKING", &[0; 4])]));
    let values = compound(&[int("test:level", 42)]);
    let place = [x, z].map(i32::to_be_bytes).concat();
    let mut chunk = match format {
        10 => [place, maps, sections(format)].concat(),
        _ => [place, sections(format), maps].concat(),
    };
    if format >= 13 {
        chunk.extend(sized(&saved(&[tag(10, "0", &compound(&[]))])));
        chunk.extend(sized(&one("block_ticks", &ticks)));
        chunk.extend(sized(&one("fluid_ticks", &ticks)));
        // A part from a newer writer.
        chunk.extend(sized(b"later"));
    }
    match format {
        10 => {}
        11 => {
            chunk.extend(packed(&one("tileEntities", &chest)));
            chunk.extend(packed(&one("entities", &pig)));
        }
        _ => {
            chunk.extend(sized(&one("tileEntities", &chest)));
            chunk.extend(sized(&one("entities", &pig)));
            chunk.extend(sized(&saved(&[tag(10, "ChunkBukkitValues", &values)])));
        }
    }
    let spawn = [int("spawnX", 7), int("spawnY", 2), int("spawnZ", -9)];
    let extra = saved(&[tag(10, "properties", &compound(&spawn))]);
    let mut out = [&[0xB1, 0x0B, format][..], &4790i32.to_be_bytes()].concat();
    if format >= 13 {
        out.push(0b1111);
    }
    out.extend(packed(&[&1i32.to_be_bytes()[..], &chunk].concat()));
    if format == 10 {
        out.extend(packed(&one("tiles", &chest)));
        out.extend(packed(&one("entities", &pig)));
    }
    out.extend(packed(&extra));
    out
}

fn has(bytes: &[u8], part: &[u8]) -> bool {
    bytes.windows(part.len()).any(|w| w == part)
}

#[test]
fn every_version_gives_the_same_chunk() {
    let worlds: Vec<SlimeWorld> = (10..=13).map(|v| read(&file(v)).unwrap()).collect();
    for world in &worlds {
        assert_eq!((world.data_version, world.spawn), (4790, Some([7, 2, -9])));
        assert_eq!(world.environment, "normal");
        let chunk = &world.chunks[0];
        assert_eq!((world.chunks.len(), chunk.x, chunk.z), (1, -2, 1));
        assert!(has(&chunk.chunk, &tag(1, "Y", &[-4i8 as u8])));
        assert!(has(&chunk.chunk, &tag(1, "Y", &[-3i8 as u8])));
        assert!(has(&chunk.chunk, &int("x", -32)));
        assert!(has(
            chunk.entities.as_ref().unwrap(),
            &(-31.5f64).to_be_bytes()
        ));
        let values = has(&chunk.chunk, &int("test:level", 42));
        let ticks = has(&chunk.chunk, &int("t", 5));
        assert_eq!((values, ticks), (world.format >= 12, world.format >= 13));
        assert_eq!(chunk.poi.is_some(), world.format >= 13);
    }
    assert_eq!(worlds[0].chunks, worlds[1].chunks);
}

#[test]
fn broken_files_give_errors() {
    assert_eq!(read(b"not a world"), Err(Error::NotSlime));
    assert_eq!(read(&[0xB1, 0x0B, 9, 8]), Err(Error::Version(9)));
    let whole = file(13);
    for end in (3..whole.len()).step_by(7) {
        assert_eq!(read(&whole[..end]), Err(Error::Damaged), "cut at {end}");
    }
    for at in 3..whole.len() {
        let mut bad = whole.clone();
        bad[at] ^= 0xFF;
        // Any answer is fine as long as it comes without a crash.
        let _ = read(&bad);
    }
}

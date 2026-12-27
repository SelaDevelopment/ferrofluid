// World files on a real disk.

use ferrofluid_format::{Layer, Mode, WorldFile};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

// A new empty world file.
fn fresh(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ferrofluid-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("world.ferro");
    fs::write(&path, []).unwrap();
    path
}

// Data that hardly gets smaller.
fn noise(seed: u32, len: usize) -> Vec<u8> {
    let mut n = seed | 1;
    let next = |_| {
        n ^= n << 13;
        n ^= n >> 17;
        n ^= n << 5;
        n as u8
    };
    (0..len).map(next).collect()
}

#[test]
fn a_world_comes_back_as_it_was_saved() {
    let path = fresh("saved");
    let world = WorldFile::open(&path, Mode::Saved).unwrap();
    world.write(Layer::Chunks, -3, 7, Some(b"old")).unwrap();
    world.write(Layer::Chunks, -3, 7, Some(b"new")).unwrap();
    world.write(Layer::Entities, -3, 7, Some(b"cow")).unwrap();
    world.write(Layer::Chunks, 1, 1, Some(b"gone")).unwrap();
    world.write(Layer::Chunks, 1, 1, None).unwrap();
    assert!(WorldFile::open(&path, Mode::Template).is_err());
    drop(world);
    let world = WorldFile::open(&path, Mode::Saved).unwrap();
    let read = |layer, x, z| world.read(layer, x, z).unwrap();
    assert_eq!(read(Layer::Chunks, -3, 7).unwrap(), b"new");
    assert_eq!(read(Layer::Entities, -3, 7).unwrap(), b"cow");
    assert_eq!(read(Layer::Chunks, 1, 1), None);
    assert_eq!(world.list(Layer::Chunks), [(-3, 7)]);
    assert!(!world.contains(Layer::Poi, -3, 7));
}

#[test]
fn a_template_forgets_its_changes() {
    let path = fresh("template");
    let world = WorldFile::open(&path, Mode::Saved).unwrap();
    world.write(Layer::Chunks, 0, 0, Some(b"arena")).unwrap();
    drop(world);
    let before = fs::read(&path).unwrap();
    let world = WorldFile::open(&path, Mode::Template).unwrap();
    world.write(Layer::Chunks, 0, 0, None).unwrap();
    world.write(Layer::Chunks, 5, 5, Some(b"built")).unwrap();
    assert_eq!(world.list(Layer::Chunks), [(5, 5)]);
    let built = world.read(Layer::Chunks, 5, 5).unwrap();
    assert_eq!(built.unwrap(), b"built");
    drop(world);
    let world = WorldFile::open(&path, Mode::Template).unwrap();
    assert_eq!(world.list(Layer::Chunks), [(0, 0)]);
    assert_eq!(fs::read(&path).unwrap(), before);
}

#[test]
fn a_crash_while_saving_keeps_every_whole_chunk() {
    let path = fresh("crash");
    let world = WorldFile::open(&path, Mode::Saved).unwrap();
    world.write(Layer::Chunks, 0, 0, Some(b"first")).unwrap();
    world.sync().unwrap();
    let synced = fs::metadata(&path).unwrap().len();
    world.write(Layer::Chunks, 0, 0, Some(b"second")).unwrap();
    world.write(Layer::Chunks, 1, 0, Some(b"third")).unwrap();
    let whole = fs::metadata(&path).unwrap().len();
    drop(world);
    fs::copy(&path, path.with_extension("copy")).unwrap();
    // Every length a crash can leave behind.
    for len in synced..=whole {
        let cut = path.with_extension("cut");
        fs::copy(path.with_extension("copy"), &cut).unwrap();
        let file = OpenOptions::new().write(true).open(&cut).unwrap();
        file.set_len(len).unwrap();
        drop(file);
        let world = WorldFile::open(&cut, Mode::Saved).unwrap();
        let first = world.read(Layer::Chunks, 0, 0).unwrap().unwrap();
        assert!(first == b"first" || first == b"second", "{len}");
        assert_eq!(world.contains(Layer::Chunks, 1, 0), len == whole, "{len}");
        world.write(Layer::Chunks, 2, 0, Some(b"later")).unwrap();
        drop(world);
        let world = WorldFile::open(&cut, Mode::Saved).unwrap();
        assert!(world.contains(Layer::Chunks, 2, 0), "{len}");
        assert!(world.contains(Layer::Chunks, 0, 0), "{len}");
    }
}

#[test]
fn a_file_of_old_data_shrinks_and_a_foreign_file_stays() {
    let path = fresh("pack");
    let world = WorldFile::open(&path, Mode::Saved).unwrap();
    for round in 0..40 {
        let data = noise(round, 100_000);
        world.write(Layer::Chunks, 0, 0, Some(&data)).unwrap();
    }
    world.write(Layer::Poi, 9, 9, Some(b"bed")).unwrap();
    let full = fs::metadata(&path).unwrap().len();
    world.sync().unwrap();
    let small = fs::metadata(&path).unwrap().len();
    assert!(small * 10 < full, "{small} of {full}");
    world.write(Layer::Chunks, 3, 3, Some(b"next")).unwrap();
    assert!(world.read(Layer::Chunks, 0, 0).unwrap().unwrap() == noise(39, 100_000));
    drop(world);
    let world = WorldFile::open(&path, Mode::Saved).unwrap();
    assert!(world.contains(Layer::Chunks, 3, 3));
    let kept = world.read(Layer::Chunks, 0, 0).unwrap().unwrap();
    assert!(kept == noise(39, 100_000));
    assert!(world.contains(Layer::Poi, 9, 9));
    drop(world);
    let other = path.with_extension("txt");
    fs::File::create(&other)
        .unwrap()
        .write_all(b"my own notes")
        .unwrap();
    assert!(WorldFile::open(&other, Mode::Saved).is_err());
    assert_eq!(fs::read(&other).unwrap(), b"my own notes");
}

#[test]
fn a_copy_follows_with_the_missing_bytes_alone() {
    let path = fresh("copy");
    let world = WorldFile::open(&path, Mode::Saved).unwrap();
    let mut copy = Vec::new();
    let mut mark = None;
    let mut wholes = 0;
    for round in 0..60 {
        let data = noise(round, 50_000);
        let at = round as i32 % 3;
        world.write(Layer::Chunks, at, 0, Some(&data)).unwrap();
        world.sync().unwrap();
        let mut missing = world.missing(mark).unwrap().unwrap();
        if missing.whole {
            copy.clear();
            wholes += 1;
        }
        missing.read_to_end(&mut copy).unwrap();
        mark = Some(missing.mark);
        assert!(world.missing(mark).unwrap().is_none());
    }
    let files = BTreeMap::from([
        ("data/rules.dat".to_owned(), vec![1, 2]),
        ("b".into(), vec![]),
    ]);
    world.set_files(&files).unwrap();
    world.sync().unwrap();
    world
        .missing(mark)
        .unwrap()
        .unwrap()
        .read_to_end(&mut copy)
        .unwrap();
    assert!((2..10).contains(&wholes), "{wholes}");
    let other = path.with_file_name("other.ferro");
    fs::write(&other, copy).unwrap();
    let other = WorldFile::open(&other, Mode::Template).unwrap();
    assert_eq!(other.files().unwrap(), files);
    for at in 0..3 {
        let read = |w: &WorldFile| w.read(Layer::Chunks, at, 0).unwrap().unwrap();
        assert!(read(&other) == read(&world));
    }
}

#[test]
fn saving_goes_on_while_the_file_is_packed() {
    let path = fresh("busy");
    let world = WorldFile::open(&path, Mode::Saved).unwrap();
    let stop = AtomicBool::new(false);
    thread::scope(|s| {
        s.spawn(|| {
            while !stop.load(Ordering::Relaxed) {
                world.sync().unwrap();
            }
        });
        let savers: Vec<_> = (0..4)
            .map(|x| {
                let world = &world;
                s.spawn(move || {
                    for round in 0..150 {
                        let data = noise(x as u32 * 1000 + round, 20_000);
                        world.write(Layer::Chunks, x, 0, Some(&data)).unwrap();
                        world
                            .write(Layer::Entities, x, round as i32, Some(b"cow"))
                            .unwrap();
                        world.write(Layer::Entities, x, round as i32, None).unwrap();
                        let back = world.read(Layer::Chunks, x, 0).unwrap().unwrap();
                        assert!(back == data);
                    }
                })
            })
            .collect();
        for saver in savers {
            saver.join().unwrap();
        }
        stop.store(true, Ordering::Relaxed);
    });
    drop(world);
    assert!(fs::metadata(&path).unwrap().len() < 3 * 1024 * 1024);
    let world = WorldFile::open(&path, Mode::Saved).unwrap();
    for x in 0..4 {
        let last = noise(x as u32 * 1000 + 149, 20_000);
        assert!(world.read(Layer::Chunks, x, 0).unwrap().unwrap() == last);
    }
    assert!(world.list(Layer::Entities).is_empty());
}

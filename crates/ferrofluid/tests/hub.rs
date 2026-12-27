// Two servers that share one storage folder.

use ferrofluid::{Hub, SAVED, Settings, TEMPLATE};
use ferrofluid_format::{Layer, Mode, WorldFile};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::sleep;
use std::time::{Duration, Instant};

fn fresh(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ferrofluid-hub-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    dir
}

// A server folder beside the shared storage.
fn server(dir: &Path, name: &str) -> (PathBuf, Arc<Hub>) {
    let own = dir.join(name);
    fs::create_dir_all(&own).unwrap();
    let text = "[storage]\ntype = \"folder\"\npath = \"../shared\"\n";
    fs::write(own.join("ferrofluid.toml"), text).unwrap();
    let hub = Settings::read(&own).unwrap().open(&own, None).unwrap();
    (own.join("world"), hub)
}

fn add(hub: &Hub, name: &str, block: &[u8]) {
    let work = hub.work_folder().unwrap();
    let file = work.path().join("new.ferro");
    fs::write(&file, []).unwrap();
    let world = WorldFile::open(&file, Mode::Saved).unwrap();
    world.write(Layer::Chunks, 0, 0, Some(block)).unwrap();
    let rules = [("data/rules.dat".to_owned(), b"rain".to_vec())];
    world.set_files(&rules.into()).unwrap();
    drop(world);
    hub.add(name, &file).unwrap();
}

fn chunk(world: &WorldFile) -> Vec<u8> {
    world.read(Layer::Chunks, 0, 0).unwrap().unwrap()
}

// Waits until the stored world has a chunk.
fn wait_for(hub: &Hub, copy: &Path, block: &[u8]) {
    let since = Instant::now();
    loop {
        hub.fetch("island", copy).unwrap();
        let seen = WorldFile::open(copy, Mode::Template).unwrap();
        if chunk(&seen) == block {
            return;
        }
        drop(seen);
        assert!(since.elapsed() < Duration::from_secs(20));
        sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_world_moves_between_servers_with_its_changes() {
    let dir = fresh("move");
    let (one, a) = server(&dir, "a");
    let (two, b) = server(&dir, "b");
    add(&a, "island", b"grass");
    assert_eq!(b.list().unwrap(), ["island"]);
    assert!(a.copy("island", "island").is_err());
    a.load("island", &one).unwrap();
    assert!(a.load("island", &dir.join("a/again")).is_err());
    assert!(b.load("island", &two).is_err(), "only one server may save");
    assert!(b.delete("island").is_err());
    let world = WorldFile::open(&one.join(SAVED), Mode::Saved).unwrap();
    assert_eq!(chunk(&world), b"grass");
    world.write(Layer::Chunks, 0, 0, Some(b"house")).unwrap();
    world.sync().unwrap();
    fs::write(one.join("data/rules.dat"), b"sun").unwrap();
    // A running world is stored every few seconds.
    let copy = dir.join("copy.ferro");
    wait_for(&a, &copy, b"house");
    // The server closes a world without players and it still arrives.
    world.write(Layer::Chunks, 0, 0, Some(b"tower")).unwrap();
    drop(world);
    wait_for(&a, &copy, b"tower");
    let world = WorldFile::open(&one.join(SAVED), Mode::Saved).unwrap();
    world.write(Layer::Chunks, 0, 0, Some(b"castle")).unwrap();
    a.unloaded(&one);
    drop(world);
    a.settle(&one).unwrap();
    assert!(!one.exists());
    b.load("island", &two).unwrap();
    let world = WorldFile::open(&two.join(SAVED), Mode::Saved).unwrap();
    assert_eq!(chunk(&world), b"castle");
    assert_eq!(fs::read(two.join("data/rules.dat")).unwrap(), b"sun");
    drop(world);
    b.finish();
    b.delete("island").unwrap();
    assert!(a.list().unwrap().is_empty());
    drop((a, b));
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn copies_of_a_template_forget_their_changes() {
    let dir = fresh("template");
    let (_, hub) = server(&dir, "a");
    add(&hub, "arena", b"sand");
    let games: Vec<PathBuf> = (0..3).map(|i| dir.join(format!("a/game{i}"))).collect();
    for game in &games {
        hub.instance("arena", game).unwrap();
        assert!(game.join("data/rules.dat").exists());
    }
    let open = |i: usize| WorldFile::open(&games[i].join(TEMPLATE), Mode::Template).unwrap();
    let (first, second) = (open(0), open(1));
    first.write(Layer::Chunks, 0, 0, Some(b"lava")).unwrap();
    assert_eq!(
        (chunk(&first), chunk(&second)),
        (b"lava".to_vec(), b"sand".to_vec())
    );
    // One copy goes away while another one runs.
    drop(first);
    hub.unloaded(&games[0]);
    hub.settle(&games[0]).unwrap();
    assert!(!games[0].exists());
    assert_eq!(chunk(&second), b"sand");
    drop(second);
    for game in &games[1..] {
        hub.unloaded(game);
        hub.settle(game).unwrap();
        assert!(!game.exists());
    }
    hub.instance("arena", &games[0]).unwrap();
    assert_eq!(chunk(&open(0)), b"sand");
    // A world that was here before is never replaced.
    fs::create_dir_all(games[1].join("region")).unwrap();
    assert!(hub.instance("arena", &games[1]).is_err());
    assert!(games[1].join("region").exists());
    hub.finish();
    drop(hub);
    fs::remove_dir_all(&dir).unwrap();
}

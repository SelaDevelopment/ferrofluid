# Ferrofluid

A [Magnetite](https://github.com/SelaDevelopment/magnetite) fork that keeps each world in one small file. Made for minigames, skyblock and survival servers.

It is a separate server. Magnetite itself contains nothing of it.

## Use it

Download a build from the [releases](https://github.com/SelaDevelopment/ferrofluid/releases) and set it up like Magnetite. The [docs](https://magnetite.rishon.systems/ferrofluid.html) explain everything else.

- Worlds live in a folder, Redis, MySQL, MariaDB, S3 or H2 and move between servers. Set it in `ferrofluid.toml`.
- One stored world can run as many copies that forget their changes.
- `/ferro import` reads `.slime` files, `.ferro` files and world folders.
- Java and Rust plugins can load, copy and unload worlds.

## Build it

```sh
cargo tool setup
```

This downloads Magnetite and applies the patches in the `server` folder. Build it there [like Magnetite](https://magnetite.rishon.systems/getting-started.html#build-from-source).

To change something, commit it in `server` and run `cargo tool save`. To move to a newer Magnetite, run `cargo tool update <commit>`.

## License

GPL-3.0

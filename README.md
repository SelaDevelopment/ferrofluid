# Ferrofluid

A [Magnetite](https://github.com/SelaDevelopment/magnetite) fork that keeps each world in one small file. Made for minigames, skyblock and survival servers.

It is a separate server. Magnetite itself contains nothing of it.

## Use it

Put a file in the folder of a world, such as `world/dimensions/minecraft/lobby`:

- `world.ferro` saves the world in that file. Start with an empty file for a new world.
- `template.ferro` resets the world every time it loads.

Worlds without such a file work as in Magnetite.

## Build it

```sh
cargo tool setup
```

This downloads Magnetite and applies the patches in the `server` folder. Build it there [like Magnetite](https://magnetite.rishon.systems/getting-started.html#build-from-source).

To change something, commit it in `server` and run `cargo tool save`. To move to a newer Magnetite, run `cargo tool update <commit>`.

## Planned

- Reading `.slime` files
- Worlds in Redis, MariaDB, MySQL, S3 and H2
- Many copies of one template at once
- An API for Java and Rust plugins

## License

GPL-3.0

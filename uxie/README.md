<img src="docs/uxie.gif" align="right" width="120" alt="Animated sprite of Uxie from Pokemon Black and White"/>

# uxie

rotom's data crate. It reads the game and project data rotom needs to compile and
decompile scripts. It is part of the rotom workspace and is not published on its own.

- **Projects**: opens DSPRE, hg-engine and pokeplatinum/pokeheartgold decomp projects
  and detects the game and language.
- **Constants**: parses C headers (`#define`, enums, includes) and armips `.equ` files,
  evaluates constant expressions, and loads the command database's vars and flags.
- **Script tables**: maps script file IDs to names, and global script IDs to their script
  file and text archive. The [`script_file`](src/script_file/mod.rs) module docs explain
  how script IDs resolve.
- **Map headers**: reads which script file, level script file and text archive each map
  uses, from `arm9.bin` or the decomp's map header data.
- **Messages**: reads message text, adds new messages for rotom's string literals, loads
  game name tables such as species, items and moves ([archive IDs](docs/text_archives.md)),
  and decodes or encodes whole text archive folders.

It supports Diamond, Pearl, Platinum, HeartGold and SoulSilver. Platinum has the most
complete support.

Build it from the rotom repository root with `cargo build -p uxie`. Tests and fixtures
are described in rotom's [CONTRIBUTING.md](../CONTRIBUTING.md).

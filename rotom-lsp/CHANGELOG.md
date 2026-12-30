# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.10.0](https://github.com/KalaayPT/rotom/compare/v0.9.0...v0.10.0) - 2026-12-30

### Added

- *(lsp)* show message text previews in inlay hints
- [**breaking**] support pokeheartgold's meson build and JSON texts, drop .gmm

### Fixed

- *(lsp)* find the texts of named messages, menu builders and second menu texts
- *(lsp)* show new message texts after a text archive is saved
- use the text archive a menu was started with for its entries
- *(lsp)* fix hover and go-to-definition at the end of a word and for local menu texts

### Other

- drop fallbacks for unbuilt decomps, report missing includes in the editor

## [0.9.0](https://github.com/KalaayPT/rotom/compare/v0.8.2...v0.9.0) - 2026-12-29

### Added

- allow constants in slot lists and use them for trainers and hidden items
- compile and decompile scripts in pokeplatinum's mapproc layout
- [**breaking**] read pokeplatinum's mapproc layout from its build

### Other

- [**breaking**] load decomp constants from the workspace instead of a cache

## [0.8.2](https://github.com/KalaayPT/rotom/compare/v0.8.1...v0.8.2) - 2026-12-19

### Other

- move uxie into the rotom workspace

## [0.8.1](https://github.com/KalaayPT/rotom/compare/v0.8.0...v0.8.1) - 2026-10-31

### Other

- bump uxie version

## [0.8.0](https://github.com/KalaayPT/rotom/compare/v0.7.0...v0.8.0) - 2026-10-25

### Added

- *(builtins)* easy multiline formatting in format()
- *(lsp)* nicer mesasge preview formatting
- *(language)* allow customizing autovar return variable using

## [0.7.0](https://github.com/KalaayPT/rotom/compare/v0.6.0...v0.7.0) - 2026-10-09

### Added

- *(lsp)* add jump table slot number to document symbol for easier

## [0.6.0](https://github.com/KalaayPT/rotom/compare/v0.5.0...v0.6.0) - 2026-08-02

### Added

- *(language)* add inline actions through `action()` builtin

### Other

- oops lmao

## [0.5.0](https://github.com/KalaayPT/rotom/compare/v0.4.0...v0.5.0) - 2026-07-31

### Fixed

- *(globalscripts)* fix globalscript heuristic, now emits raw slot ids

## [0.4.0](https://github.com/KalaayPT/rotom/compare/v0.3.0...v0.4.0) - 2026-07-27

### Added

- *(globalscripts)* add project-wide globalscript references and
- *(language)* add menu builder syntax for easy menu definition

## [0.3.0](https://github.com/KalaayPT/rotom/compare/v0.2.0...v0.3.0) - 2026-07-12

### Fixed

- *(lowering)* fix AND/OR lowering

## [0.2.0](https://github.com/KalaayPT/rotom/compare/v0.1.4...v0.2.0) - 2026-07-12

### Fixed

- *(db)* fix broken db resolution in uxie

### Other

- improve test coverage
- improve test coverage, especially in decompiler and lsp
- use snafu for error handling

# Installing Rotom

Rotom is most useful when it is wired into an existing DS decomp or DSPRE-style
project so your normal build can compile `.rotom` scripts automatically.

Before changing a project build, make a backup!

## Table of Contents
- [Install Binaries](#install-binaries)
- [Project Setup](#project-setup)
  - [DSPRE Projects](#dspre-projects)
  - [pokeplatinum and pokeheartgold Decomps](#pokeplatinum-and-pokeheartgold-decomps)
  - [hg-engine Projects](#hg-engine-projects)
- [Editor Support](#editor-support)
- [Building From Source](#building-from-source)

## Install Binaries

Download a release zip, extract it, and put the extracted folder on your
`PATH`. Keep these files together:

| File | Purpose |
| ---- | ------- |
| `rotom` / `rotom.exe` | Compiler CLI |
| `rotom-lsp` / `rotom-lsp.exe` | Language server |

Verify the CLI is available:

```bash
rotom --version
```

## Project Setup

### DSPRE Projects

Open DSPRE's Script Editor and Text Editor once. They create `unpacked/scripts`
and `expanded/textArchives`, which rotom reads. Then run this in the project root:

```bash
rotom init
```

`rotom init` detects the project type, downloads the command database, and writes
`rotom.toml` plus the `.rotom/` project directory. It also asks whether to convert
the project to Rotom format. If conversion fails, backup and remove the generated `.script`
files and run:

```bash
rotom decompile
```

After setup, open any `.rotom` file in your editor. The language server will pick
up the project automatically if you have the rotom extension installed and `rotom-lsp` is on your `PATH`.

### pokeplatinum and pokeheartgold Decomps

> [!IMPORTANT]
> If at all possible, please try to update your fork to the latest version.
> Some commands may not work correctly with older versions, as they have been renamed or updated.

Build the project once with `make`, then run this in the project root:

```bash
rotom init
rotom convert
```

`rotom init` detects the project type, downloads the command database, and changes
a few of the decomp's build files so that `make` compiles `.rotom` scripts too.
If your fork changed the same lines, it tells you how to apply the changes by hand.
`rotom convert` translates all `.s` scripts to `.rotom` and backs up the originals
under `.rotom/backups/`.

After that, run `make` as normal. `rotom` has to be on the `PATH` of everyone who
builds the project.

If you use git, commit `.rotom/command_database` along with `rotom.toml`, the scripts
and the changed build files. A fresh clone can't be built without it.

In pokeheartgold, a new script also needs an entry in
`files/fielddata/script/scr_seq/meson.build`, just like a new `.s` file.

### hg-engine Projects

Two build files need changes. After that, the first `make` initializes Rotom and
decompiles the scripts automatically.

Note: this also replaces .txt archives with pokeplatinum-style chatot json archives!

In `Makefile`, add this near the top, after the ROM validation block:

```diff
+# Rotom integration check
+ROTOM_STATE := $(wildcard .rotom/status/compile-state.json)
MAC = $(shell uname -s | grep -i -q 'darwin'; echo $$?)
```

Then add this at the end of the `all` target:

```diff
	@echo "Done.  See output $(BUILDROM)."
+ifeq ($(ROTOM_STATE),)
+	@echo "Initializing rotom and decompiling scripts..."
+	rotom init --non-interactive || true
+	rotom decompile || true
+	rotom text-decode $(BUILD)/text .rotom/text/ || true
+endif
```

In `narcs.mk`, replace the `$(SCR_SEQ_NARC)` rule:

```diff
-$(SCR_SEQ_NARC): $(SCR_SEQ_DEPENDENCIES)
-	$(NARCHIVE) extract $(SCR_SEQ_TARGET) -o $(SCR_SEQ_DIR) -nf
-	for file in $^; do $(ARMIPS) $$file; done
-	$(NARCHIVE) create $@ $(SCR_SEQ_DIR) -nf
-
-# for convenience, rebuild SCR_SEQ_NARC every build so that DSPRE changes are not overwritten
-.PHONY: $(SCR_SEQ_NARC)
+ifneq ($(ROTOM_STATE),)
+# Rotom script mode: compile from .rotom sources.
+.PHONY: $(SCR_SEQ_NARC)
+$(SCR_SEQ_NARC):
+	rotom compile
+	$(NARCHIVE) create $@ $(SCR_SEQ_DIR) -nf
+else
+# Armips script mode: assemble from armips/scr_seq.
+$(SCR_SEQ_NARC): $(SCR_SEQ_DEPENDENCIES)
+	$(NARCHIVE) extract $(SCR_SEQ_TARGET) -o $(SCR_SEQ_DIR) -nf
+	for file in $^; do $(ARMIPS) $$file; done
+	$(NARCHIVE) create $@ $(SCR_SEQ_DIR) -nf
+# for convenience, rebuild SCR_SEQ_NARC every build so that DSPRE changes are not overwritten
+.PHONY: $(SCR_SEQ_NARC)
+endif
```

Replace the `$(MSGDATA_NARC)` rule:

```diff
-$(MSGDATA_NARC): $(MSGDATA_DEPENDENCIES) $(MSGDATA_COMPILETIME_DEPENDENCIES)
-	$(NARCHIVE) extract $(MSGDATA_TARGET) -o $(MSGDATA_DIR) -nf
-	for file in $(MSGDATA_DEPENDENCIES); do $(PYTHON) tools/source/dumptools/validate_text_archive.py $(CHARMAP) $$file || exit 1; done
-	for file in $^; do $(MSGENC) -e -c $(CHARMAP) $$file $(MSGDATA_DIR)/7_$$(basename $$file .txt); done
-	$(NARCHIVE) create $@ $(MSGDATA_DIR) -nf
+ifneq ($(ROTOM_STATE),)
+# Rotom text mode: encode from .rotom/text/ .json sources.
+.PHONY: $(MSGDATA_NARC)
+$(MSGDATA_NARC):
+	$(NARCHIVE) extract $(MSGDATA_TARGET) -o $(MSGDATA_DIR) -nf
+	rotom text-encode .rotom/text/ $(MSGDATA_DIR)
+	$(NARCHIVE) create $@ $(MSGDATA_DIR) -nf
+else
+# Original hg-engine text mode.
+$(MSGDATA_NARC): $(MSGDATA_DEPENDENCIES) $(MSGDATA_COMPILETIME_DEPENDENCIES)
+	$(NARCHIVE) extract $(MSGDATA_TARGET) -o $(MSGDATA_DIR) -nf
+	for file in $(MSGDATA_DEPENDENCIES); do $(PYTHON) tools/source/dumptools/validate_text_archive.py $(CHARMAP) $$file || exit 1; done
+	for file in $^; do $(MSGENC) -e -c $(CHARMAP) $$file $(MSGDATA_DIR)/7_$$(basename $$file .txt); done
+	$(NARCHIVE) create $@ $(MSGDATA_DIR) -nf
+endif
```

## Editor Support

`rotom-lsp` powers diagnostics, completion, hover, go-to-definition, inlay hints,
signature help, and code lenses. 

Editor extensions can be found in the [Rotom Extensions Repo](https://github.com/KalaayPT/rotom-extensions).

Tree-sitter grammar and highlighting live in
[`tree-sitter-rotom`](https://github.com/KalaayPT/tree-sitter-rotom).

## Building From Source

Install a recent stable Rust toolchain with [rustup](https://rustup.rs). Rotom needs
Rust 1.88 or newer.

The build embeds the command database from the `scrcmd-database` submodule, so check
it out first:

```bash
git submodule update --init
```

Install the CLI:

```bash
cargo install --path .
```

Install the language server:

```bash
cargo install --path rotom-lsp
```

Or build everything without installing:

```bash
cargo build --release --workspace
```

The binaries are written to `target/release/`.

//! Compilation and binary-round-trip integration tests for the Rotom CLI.
//!
//! Compilation tests compile scripts from the decomp repositories and compare
//! the output with the vendored SHA-256 hashes.
//!
//! Platinum and HGSS round-trip tests decompile those verified binaries, force a
//! rebuild of the generated source, and check that the rebuilt binaries have
//! the same hashes.
//!
//! The Diamond round-trip test starts with the binaries in the pinned decomp
//! repository and checks rebuilt files against the vendored SHA-256 hashes.
//!
//! DSPRE tests record the original binary hashes before conversion and compare
//! the rebuilt binaries with that snapshot.
//!
//! ## Fixtures
//! Decomp repos are auto-cloned on first run via `ensure_decomp_fixtures`.
//! DSPRE fixtures must be present manually; tests are silently skipped otherwise.
//!
//! ## Verbose mode
//! Platinum and HGSS have `#[ignore]`-gated verbose variants. Run with:
//! ```bash
//! cargo test <game>_verbose --ignored -- --nocapture
//! ```
//! The verbose variant uses `rotom compile --json` to capture per-file results
//! and prints a full breakdown of compile errors and hash mismatches.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use sha2::{Digest, Sha256};

use rotom::compiler::ir::TopLevelItem;
use rotom::project::config::{
    DatabaseConfig, PathsConfig, ProjectMetadata, ProjectTypeConfig, RotomConfig, WorkspaceConfig,
};

mod common;
mod known_hashes;
use common::fixture_setup::{
    dspre_fixture_root, ensure_decomp_fixtures, fixture_root, persistent_test_dir,
};

/// Where rotom writes compiled Platinum decomp scripts.
const PLATINUM_BINARY_ROOT: &str = "build/res/field/maps/scripts.p";

/// Where rotom writes compiled `HeartGold` decomp scripts.
const HEARTGOLD_BINARY_ROOT: &str = "build/heartgold.us/files/fielddata/script/scr_seq.narc.p";

/// Where the `HeartGold` decomp keeps its script sources.
const HEARTGOLD_SOURCE_ROOT: &str = "files/fielddata/script/scr_seq";

// ── CLI helpers ────────────────────────────────────────────────────────────────

fn rotom_bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_rotom"))
}

fn run_rotom(args: &[&str], cwd: &Path) -> Result<String, String> {
    let mut cmd = rotom_bin();
    cmd.args(args);
    cmd.current_dir(cwd);
    // Isolate the per-project database cache so parallel tests don't race on
    // the shared default directory (~/.local/share/rotom/databases).
    let cache_dir = cwd.file_name().map_or_else(
        || {
            Path::new(env!("CARGO_TARGET_TMPDIR"))
                .join("rotom_test_cache")
                .join("default")
        },
        |n| {
            Path::new(env!("CARGO_TARGET_TMPDIR"))
                .join("rotom_test_cache")
                .join(n)
        },
    );
    cmd.env("XDG_DATA_HOME", &cache_dir);
    let output = cmd
        .output()
        .map_err(|e| format!("Failed to run rotom: {}", e))?;
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    if !output.status.success() {
        return Err(format!(
            "rotom {} exited with {}\nstdout:\n{}\nstderr:\n{}",
            args.join(" "),
            output.status,
            stdout,
            stderr
        ));
    }
    Ok(stdout)
}

/// Check that the CLI summary in `stdout` processed at least `minimum` files.
///
/// Include `phase` in failures. This prevents a round-trip check from passing
/// when files were not decompiled or the compiler skipped their rebuild.
fn assert_processed(stdout: &str, minimum: usize, phase: &str) {
    let summary = stdout
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix("Done: "))
        .unwrap_or_else(|| panic!("no {phase} summary in rotom output:\n{stdout}"));
    let processed: usize = summary
        .split('/')
        .next()
        .and_then(|count| count.trim().parse().ok())
        .unwrap_or_else(|| panic!("unparsable {phase} summary 'Done: {summary}'"));
    assert!(
        processed >= minimum,
        "{phase} processed only {processed} file(s), expected at least {minimum}; \
         the round-trip check would be vacuous\n{stdout}"
    );
}

/// Run a decomp's build command in `project` and return its output.
fn run_build(project: &Path, command: &[&str]) -> String {
    // Meson finds rotom through PATH.
    let rotom_dir = Path::new(env!("CARGO_BIN_EXE_rotom")).parent().unwrap();
    let mut path = std::ffi::OsString::from(rotom_dir);
    path.push(":");
    path.push(std::env::var_os("PATH").unwrap_or_default());
    let output = Command::new(command[0])
        .args(&command[1..])
        .current_dir(project)
        .env("PATH", &path)
        .output()
        .unwrap_or_else(|error| panic!("Failed to run {command:?}: {error}"));
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        output.status.success(),
        "{command:?} failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    stdout
}

fn copy_fixture(src: &Path, dst: &Path) {
    let status = Command::new("cp")
        .arg("-r")
        .arg(format!("{}/.", src.display()))
        .arg(dst)
        .status()
        .expect("cp -r failed — is this a Unix system?");
    assert!(status.success(), "cp -r exited with failure");
}

/// Copy `fixture` into the isolated directory for `test_name` and compile it.
///
/// Remove the binaries the hash check reads from `binary_root`, run init,
/// conversion, and compilation in the copy, then return its path.
fn compile_decomp_fixture(
    fixture: &str,
    test_name: &str,
    binary_root: &str,
    binary_ext: Option<&str>,
) -> PathBuf {
    ensure_decomp_fixtures();
    let project = persistent_test_dir(test_name);
    copy_fixture(&fixture_root().join("decomp").join(fixture), &project);
    remove_checked_binaries(&project.join(binary_root), binary_ext);

    run_rotom(&["init", "--non-interactive"], &project).expect("baseline init failed");
    run_rotom(&["convert", "--non-interactive"], &project).expect("baseline conversion failed");
    run_rotom(&["compile"], &project).expect("baseline compilation failed");
    project
}

/// The jump-table slots of each public script in a compiled file, in file order.
fn script_slots(compiled: &Path) -> Vec<Vec<u32>> {
    let bytes = std::fs::read(compiled).expect("read compiled script");
    let output = rotom::decompile_to_ir(bytes, rotom::DatabaseV2::test_platinum())
        .expect("disassemble compiled script");
    let rotom::ScriptOutput::Normal { items, .. } = output else {
        panic!("{} is a level script", compiled.display());
    };
    items
        .iter()
        .filter_map(|item| match item {
            TopLevelItem::Function(script) if script.is_public() => {
                Some(script.jump_table_slots().map(|(slot, _)| slot).collect())
            }
            _ => None,
        })
        .collect()
}

// ── Hashing helpers ────────────────────────────────────────────────────────────

fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

/// Snapshot SHA256 of every regular file in `dir` (non-recursive).
/// Keys are filename stems (extension stripped).
fn snapshot_dir_hashes(dir: &Path) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for entry in std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("Cannot read {}: {}", dir.display(), e))
        .flatten()
    {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let stem = path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let bytes = std::fs::read(&path).expect("read failed");
        map.insert(stem, sha256_hex(&bytes));
    }
    map
}

/// Parse a `sha256  rel/path` manifest into `stem → hash`.
fn parse_manifest_by_stem(manifest: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for line in manifest.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if let Some((hash, path)) = line.split_once("  ")
            && let Some(stem) = Path::new(path).file_stem()
        {
            map.insert(stem.to_string_lossy().to_string(), hash.to_string());
        }
    }
    map
}

/// Whether the hash checks read `path` for the given `binary_ext`.
fn is_checked_binary(path: &Path, binary_ext: Option<&str>) -> bool {
    path.is_file()
        && match binary_ext {
            Some(ext) => path.extension().is_some_and(|e| e == ext),
            None => path.extension().is_none(),
        }
}

/// Delete the files the hash checks would read in `binary_root`.
///
/// The Platinum decomp's build writes its own binaries there, and they already
/// match the known hashes. Removing them makes the check fail when rotom
/// doesn't write a file.
fn remove_checked_binaries(binary_root: &Path, binary_ext: Option<&str>) {
    let Ok(entries) = std::fs::read_dir(binary_root) else {
        return;
    };
    for path in entries.flatten().map(|entry| entry.path()) {
        if is_checked_binary(&path, binary_ext) {
            std::fs::remove_file(&path).expect("remove binary failed");
        }
    }
}

/// Delete the converted Platinum sources, so a rebuild can only use what
/// decompilation writes.
fn remove_platinum_sources(project: &Path) {
    std::fs::remove_dir_all(project.join("res/field/scripts")).expect("remove scripts failed");
    for map in std::fs::read_dir(project.join("res/field/maps"))
        .expect("read maps failed")
        .flatten()
    {
        for source in ["scripts.rotom", "init.json"] {
            std::fs::remove_file(map.path().join(source)).ok();
        }
    }
}

/// Walk `binary_root` and assert every file's SHA256 matches `expected_by_stem`.
///
/// `binary_ext`:
/// - `None`        → only visit extensionless files (Platinum decomp, DSPRE)
/// - `Some("bin")` → only visit `.bin` files (Diamond and `HeartGold`)
fn verify_compiled_binaries(
    binary_root: &Path,
    expected_by_stem: &HashMap<String, String>,
    binary_ext: Option<&str>,
) {
    assert!(
        binary_root.exists(),
        "Binary output directory missing: {}",
        binary_root.display()
    );

    let mut actual: HashMap<String, String> = HashMap::new();
    for entry in std::fs::read_dir(binary_root)
        .expect("read_dir failed")
        .flatten()
    {
        let path = entry.path();
        if !is_checked_binary(&path, binary_ext) {
            continue;
        }
        let stem = path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let bytes = std::fs::read(&path).expect("read binary failed");
        actual.insert(stem, sha256_hex(&bytes));
    }

    let mut failures: Vec<String> = Vec::new();
    for (stem, expected_hash) in expected_by_stem {
        match actual.get(stem) {
            Some(actual_hash) if actual_hash == expected_hash => {}
            Some(actual_hash) => failures.push(format!(
                "MISMATCH {}: expected {}..., got {}...",
                stem,
                &expected_hash[..8],
                &actual_hash[..8],
            )),
            None => failures.push(format!("MISSING: {}", stem)),
        }
    }
    for stem in actual.keys() {
        if !expected_by_stem.contains_key(stem) {
            failures.push(format!("UNEXPECTED: {}", stem));
        }
    }

    assert!(
        failures.is_empty(),
        "{}/{} files matched. Failures:\n{}",
        expected_by_stem.len().saturating_sub(failures.len()),
        expected_by_stem.len(),
        failures.join("\n"),
    );
}

// ── Verbose diagnostics ────────────────────────────────────────────────────────

/// Run rotom without asserting success. Returns `(exit_ok, stdout, stderr)`.
fn run_rotom_raw(args: &[&str], cwd: &Path) -> (bool, String, String) {
    let mut cmd = rotom_bin();
    cmd.args(args);
    cmd.current_dir(cwd);
    let cache_dir = cwd.file_name().map_or_else(
        || {
            Path::new(env!("CARGO_TARGET_TMPDIR"))
                .join("rotom_test_cache")
                .join("default")
        },
        |n| {
            Path::new(env!("CARGO_TARGET_TMPDIR"))
                .join("rotom_test_cache")
                .join(n)
        },
    );
    cmd.env("XDG_DATA_HOME", &cache_dir);
    let output = cmd.output().expect("Failed to spawn rotom");
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// Parse `rotom compile --json` stdout and print a human-readable report.
/// Returns `(compiled, total)` counts.
fn print_compile_report(json_stdout: &str, game: &str) -> (usize, usize) {
    let v: serde_json::Value = match serde_json::from_str(json_stdout) {
        Ok(v) => v,
        Err(e) => {
            println!("[{game}] Could not parse compile JSON: {e}");
            println!("{json_stdout}");
            return (0, 0);
        }
    };

    let successes = v["successes"].as_array().map_or(0, std::vec::Vec::len);
    let failures = v["failures"].as_array().map_or(&[][..], |a| a.as_slice());
    let total = successes + failures.len();

    println!();
    println!("╔══════════════════════════════════════════════════════════╗");
    println!("  COMPILE REPORT: {game}");
    println!("╠══════════════════════════════════════════════════════════╣");
    println!("  Compiled:  {successes}/{total}");
    if !failures.is_empty() {
        println!("  Failed:    {}", failures.len());
    }
    println!("╚══════════════════════════════════════════════════════════╝");

    if !failures.is_empty() {
        println!();
        println!("Compile failures:");
        println!("──────────────────────────────────────────────────────────");
        let limit = std::env::var("VERBOSE_FAILURE_LIMIT")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(50);
        for failure in failures.iter().take(limit) {
            let path = failure["path"].as_str().unwrap_or("?");
            let name = std::path::Path::new(path)
                .file_name()
                .map_or(path, |n| n.to_str().unwrap_or(path));
            let error = failure["error"]["details"]["message"]
                .as_str()
                .or_else(|| failure["error"]["details"].as_str())
                .unwrap_or_else(|| failure["error"]["type"].as_str().unwrap_or("unknown error"));
            let kind = failure["error"]["type"].as_str().unwrap_or("Error");
            println!("  ✗ {name}  [{kind}] {error}");
        }
        if failures.len() > limit {
            println!(
                "  … and {} more (set VERBOSE_FAILURE_LIMIT to raise the cap)",
                failures.len() - limit
            );
        }
    }

    (successes, total)
}

/// Collect hash verification failures without asserting; also prints the report.
fn print_hash_report(
    binary_root: &Path,
    expected_by_stem: &HashMap<String, String>,
    binary_ext: Option<&str>,
    game: &str,
) -> Vec<String> {
    let mut actual: HashMap<String, String> = HashMap::new();
    if binary_root.exists() {
        for entry in std::fs::read_dir(binary_root).expect("read_dir").flatten() {
            let path = entry.path();
            if !is_checked_binary(&path, binary_ext) {
                continue;
            }
            let stem = path
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            let bytes = std::fs::read(&path).expect("read binary");
            actual.insert(stem, sha256_hex(&bytes));
        }
    }

    let mut failures: Vec<String> = Vec::new();
    for (stem, expected_hash) in expected_by_stem {
        match actual.get(stem) {
            Some(actual_hash) if actual_hash == expected_hash => {}
            Some(actual_hash) => failures.push(format!(
                "MISMATCH {stem}: expected {expected_hash}, got {actual_hash}",
            )),
            None => failures.push(format!("MISSING: {stem}")),
        }
    }
    for stem in actual.keys() {
        if !expected_by_stem.contains_key(stem) {
            failures.push(format!("UNEXPECTED: {stem}"));
        }
    }

    let matched = expected_by_stem.len().saturating_sub(
        failures
            .iter()
            .filter(|f| !f.starts_with("UNEXPECTED"))
            .count(),
    );
    println!();
    println!("╔══════════════════════════════════════════════════════════╗");
    println!("  HASH REPORT: {game}");
    println!("╠══════════════════════════════════════════════════════════╣");
    println!("  Matched:   {matched}/{}", expected_by_stem.len());
    if !failures.is_empty() {
        println!("  Failures:  {}", failures.len());
    }
    println!("╚══════════════════════════════════════════════════════════╝");

    if !failures.is_empty() {
        println!();
        println!("Hash failures:");
        println!("──────────────────────────────────────────────────────────");
        let limit = std::env::var("VERBOSE_FAILURE_LIMIT")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(50);
        for f in failures.iter().take(limit) {
            println!("  {f}");
        }
        if failures.len() > limit {
            println!("  … and {} more", failures.len() - limit);
        }
    }

    failures
}

// ── Lifecycle tests ────────────────────────────────────────────────────────────

/// Pokeplatinum: init → convert (.s → .rotom/.json) → compile → verify hashes.
///
/// Binary output: extensionless files under `build/res/field/maps/scripts.p/`.
/// Known hashes: vendored SHA-256 manifest of pokeplatinum compiled binaries.
#[test]
fn test_lifecycle_platinum_decomp() {
    let project = compile_decomp_fixture(
        "pokeplatinum",
        "lifecycle_platinum_decomp",
        PLATINUM_BINARY_ROOT,
        None,
    );

    let expected = parse_manifest_by_stem(known_hashes::POKEPLATINUM_FIELD_SCRIPT_HASHES);
    verify_compiled_binaries(&project.join(PLATINUM_BINARY_ROOT), &expected, None);
}

/// Pokeplatinum: init (patches the build) → convert → build from scratch with
/// pokeplatinum's own build system → compare with the unmodified fixture's build.
///
/// Then move every object in one map's events, add a trainer, and build again.
/// Scripts name objects and `battles` has one slot per trainer, so the build has
/// to notice that both scripts need a recompile.
#[test]
fn test_platinum_decomp_builds_after_conversion() {
    const MAPS: &str = "build/res/field/maps";

    ensure_decomp_fixtures();
    let fixture = fixture_root().join("decomp/pokeplatinum");
    let project = persistent_test_dir("build_platinum_decomp");
    copy_fixture(&fixture, &project);
    // Init has to patch the build even when the closest repository is another one,
    // here rotom's.
    std::fs::remove_dir_all(project.join(".git")).expect("remove .git failed");
    run_rotom(&["init", "--non-interactive"], &project).expect("init failed");
    run_rotom(&["convert", "--non-interactive"], &project).expect("conversion failed");

    let build_maps = || {
        run_build(
            &project,
            &["ninja", "-C", "build", "res/field/maps/mapbuild.stamp"],
        );
    };

    std::fs::remove_dir_all(project.join("build")).expect("remove build failed");
    run_build(&project, &["make", "build/build.ninja"]);
    build_maps();
    for file in ["scr_seq.narc", "headers.h", "zone_event.narc"] {
        assert!(
            std::fs::read(project.join(MAPS).join(file)).unwrap()
                == std::fs::read(fixture.join(MAPS).join(file)).unwrap(),
            "{file} differs from the unmodified build"
        );
    }

    let events_path = project.join("res/field/maps/twinleaf_town/events.json");
    let script_path = project.join(MAPS).join("scripts.p/scripts_twinleaf_town");
    let old_script = std::fs::read(&script_path).unwrap();
    let mut events: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&events_path).unwrap()).unwrap();
    events["object_events"].as_array_mut().unwrap().reverse();
    std::fs::write(&events_path, events.to_string()).unwrap();

    let battles_path = project.join(MAPS).join("scripts.p/scripts_battles");
    let mut expected_battles = script_slots(&battles_path);
    let edit = |file: &str, old: &str, new: &str| {
        let path = project.join(file);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains(old), "{file} has no {old:?}");
        std::fs::write(&path, text.replacen(old, new, 1)).unwrap();
    };
    edit(
        "generated/trainers.txt",
        "\nMAX_TRAINERS",
        "\nTRAINER_ADDED\nMAX_TRAINERS",
    );
    edit(
        "generated/vars_flags.txt",
        "\nTRAINER_DEFEATED_FLAGS_END = FLAG_DEFEATED_TRAINER_COMMANDER_JUPITER_STARK_MOUNTAIN\n",
        "\nFLAG_DEFEATED_TRAINER_ADDED\nTRAINER_DEFEATED_FLAGS_END = FLAG_DEFEATED_TRAINER_ADDED\n",
    );
    std::fs::copy(
        project.join("res/trainers/data/youngster_tyler.json"),
        project.join("res/trainers/data/added.json"),
    )
    .unwrap();

    build_maps();

    // The shared trainer script gets one more slot, which moves the script for
    // trainers walking up to the player from the last slot to the next one.
    let [trainer, approaching] = expected_battles.as_mut_slice() else {
        panic!("battles should have two public scripts");
    };
    trainer.push(approaching[0]);
    approaching[0] += 1;
    assert!(
        script_slots(&battles_path) == expected_battles,
        "the build did not add a slot for the new trainer"
    );

    let built_script = std::fs::read(&script_path).unwrap();
    assert!(
        built_script != old_script,
        "the build did not recompile the script after its map's events changed"
    );
    run_rotom(&["compile", "--force"], &project).expect("compilation failed");
    assert!(
        std::fs::read(&script_path).unwrap() == built_script,
        "the build compiled the script with outdated constants"
    );
}

/// Pokeheartgold: init → convert (.s → .rotom/.json) → compile → verify hashes
/// → write texts in scripts.
///
/// Binary output: `.bin` files under `build/heartgold.us/files/fielddata/script/scr_seq.narc.p/`.
/// Known hashes: vendored SHA-256 manifest of pokeheartgold compiled binaries.
#[test]
fn test_lifecycle_heartgold_decomp() {
    let project = compile_decomp_fixture(
        "pokeheartgold",
        "lifecycle_heartgold_decomp",
        HEARTGOLD_BINARY_ROOT,
        Some("bin"),
    );

    let expected = parse_manifest_by_stem(known_hashes::POKEHEARTGOLD_FIELD_SCRIPT_HASHES);
    verify_compiled_binaries(&project.join(HEARTGOLD_BINARY_ROOT), &expected, Some("bin"));

    // A text written in a script goes into the archive the game reads for that
    // script: the map header names it for a map's script, the shared script
    // table for all others.
    for (script, archive) in [
        ("scr_seq_0842_T20", "msg_0542_T20"),
        ("scr_seq_0003", "msg_0040"),
    ] {
        let script_path = project.join(format!("{HEARTGOLD_SOURCE_ROOT}/{script}.rotom"));
        let source = std::fs::read_to_string(&script_path).unwrap();
        let old = format!("NPCMsg {archive}_");
        assert!(
            source.contains(&old),
            "{script} shows no text from {archive}"
        );
        let text = format!("Written in {script}");
        let source = source.replacen(&old, &format!("NPCMsg \"{text}\"\n    {old}"), 1);
        std::fs::write(&script_path, source).unwrap();
        run_rotom(&["compile"], &project).expect("compiling a script with a text failed");

        let archive_path = project.join(format!("files/msgdata/msg/{archive}.json"));
        let json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(archive_path).unwrap()).unwrap();
        let messages = json["messages"].as_array().unwrap();
        let index = messages
            .iter()
            .position(|message| message["en_US"] == text.as_str())
            .unwrap_or_else(|| panic!("{archive} is missing the text from {script}"));
        assert_eq!(messages[index]["id"], format!("{archive}_{index:05}"));
    }
}

/// Pokeheartgold: init (patches the build) → build → convert → build again with
/// pokeheartgold's own build system → compare the script archives of both builds.
///
/// Then change a constant and write a text in a script. The build has to notice both,
/// and also the text rotom adds to pokeheartgold's own text files.
///
/// This builds `SoulSilver` without a `HeartGold` build next to it, because rotom has to
/// use the files of the version being built.
#[test]
fn test_heartgold_decomp_builds_after_conversion() {
    const BUILD: &str = "build/soulsilver.us";
    const SCRIPTS: &str = "files/fielddata/script/scr_seq.narc";
    const TEXTS: &str = "files/msgdata/msg.narc";

    ensure_decomp_fixtures();
    let project = persistent_test_dir("build_heartgold_decomp");
    copy_fixture(&fixture_root().join("decomp/pokeheartgold"), &project);
    let build = |target: &str| {
        run_build(&project, &["ninja", "-C", BUILD, target]);
        std::fs::read(project.join(BUILD).join(target)).unwrap()
    };
    let edit = |file: &str, old: &str, new: &str| {
        let path = project.join(file);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains(old), "{file} has no {old:?}");
        std::fs::write(&path, text.replacen(old, new, 1)).unwrap();
    };

    run_rotom(&["init", "--non-interactive"], &project).expect("init failed");
    run_build(
        &project,
        &[
            "make",
            "GAME_VERSION=SOULSILVER",
            &format!("{BUILD}/build.ninja"),
        ],
    );
    let original = build(SCRIPTS);

    run_rotom(&["convert", "--non-interactive"], &project).expect("conversion failed");
    std::fs::remove_dir_all(project.join("build/heartgold.us")).expect("remove build failed");
    let converted = build(SCRIPTS);
    assert!(
        converted == original,
        "the scripts rotom compiled differ from the assembled ones"
    );

    edit(
        "include/constants/flags.h",
        "#define FLAG_HIDE_NEW_BARK_RIVAL ",
        "#define FLAG_HIDE_NEW_BARK_RIVAL 1 //",
    );
    assert!(
        build(SCRIPTS) != converted,
        "the build did not recompile scripts after a constant changed"
    );

    let texts = build(TEXTS);
    edit(
        &format!("{HEARTGOLD_SOURCE_ROOT}/scr_seq_0842_T20.rotom"),
        "NPCMsg msg_0542_T20_",
        "NPCMsg \"Written in a script\"\n    NPCMsg msg_0542_T20_",
    );
    build(SCRIPTS);
    assert!(
        build(TEXTS) != texts,
        "the build did not add a text written in a script"
    );

    // Adding the text changed files that scripts depend on.
    build(SCRIPTS);
    let output = run_build(&project, &["ninja", "-C", BUILD, SCRIPTS, TEXTS]);
    assert!(
        output.contains("no work to do"),
        "the build never finishes:\n{output}"
    );
}

/// Verify a Platinum binary round trip in its own checksum-verified fixture copy.
#[test]
fn test_roundtrip_platinum_decomp() {
    let project = compile_decomp_fixture(
        "pokeplatinum",
        "roundtrip_platinum_decomp",
        PLATINUM_BINARY_ROOT,
        None,
    );
    let binary_root = project.join(PLATINUM_BINARY_ROOT);
    let expected = parse_manifest_by_stem(known_hashes::POKEPLATINUM_FIELD_SCRIPT_HASHES);
    println!("Checking compiled Platinum baseline against the trusted hashes");
    verify_compiled_binaries(&binary_root, &expected, None);
    remove_platinum_sources(&project);

    let stdout = run_rotom(&["decompile"], &project)
        .expect("Platinum round-trip decompilation failed after baseline verification");
    assert_processed(&stdout, expected.len(), "Platinum round-trip decompilation");
    let stdout = run_rotom(&["compile", "--force"], &project)
        .expect("Platinum round-trip rebuild failed after baseline verification");
    assert_processed(&stdout, expected.len(), "Platinum round-trip rebuild");

    println!("Checking Platinum round-trip output against the same trusted hashes");
    verify_compiled_binaries(&binary_root, &expected, None);
}

/// Verify a `HeartGold` binary round trip in its own checksum-verified fixture copy.
#[test]
fn test_roundtrip_heartgold_decomp() {
    let project = compile_decomp_fixture(
        "pokeheartgold",
        "roundtrip_heartgold_decomp",
        HEARTGOLD_BINARY_ROOT,
        Some("bin"),
    );
    let binary_root = project.join(HEARTGOLD_BINARY_ROOT);
    let expected = parse_manifest_by_stem(known_hashes::POKEHEARTGOLD_FIELD_SCRIPT_HASHES);
    println!("Checking compiled HeartGold baseline against the trusted hashes");
    verify_compiled_binaries(&binary_root, &expected, Some("bin"));

    let stdout = run_rotom(&["decompile"], &project)
        .expect("HeartGold round-trip decompilation failed after baseline verification");
    assert_processed(
        &stdout,
        expected.len(),
        "HeartGold round-trip decompilation",
    );
    let stdout = run_rotom(&["compile", "--force"], &project)
        .expect("HeartGold round-trip rebuild failed after baseline verification");
    assert_processed(&stdout, expected.len(), "HeartGold round-trip rebuild");

    println!("Checking HeartGold round-trip output against the same trusted hashes");
    verify_compiled_binaries(&binary_root, &expected, Some("bin"));
}

/// Verify a Diamond binary round trip against the vendored SHA-256 hashes.
#[test]
fn test_roundtrip_diamond_decomp() {
    ensure_decomp_fixtures();
    let project = persistent_test_dir("roundtrip_diamond_decomp");
    let binary_root = project.join("binaries");
    std::fs::create_dir_all(&binary_root).unwrap();
    let fixture_binaries =
        fixture_root().join("decomp/pokediamond/files/fielddata/script/scr_seq_release");
    for entry in std::fs::read_dir(&fixture_binaries).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|ext| ext == "bin") {
            std::fs::copy(&path, binary_root.join(path.file_name().unwrap())).unwrap();
        }
    }
    let expected = parse_manifest_by_stem(known_hashes::POKEDIAMOND_FIELD_SCRIPT_HASHES);
    assert_eq!(
        expected.len(),
        1051,
        "unexpected pinned Diamond corpus size"
    );
    let empty_hash = sha256_hex(&[]);
    let nonempty_count = expected
        .values()
        .filter(|hash| **hash != empty_hash)
        .count();

    // Test the binary toolchain without requiring a ROM or a Diamond project adapter.
    let database_dir = project.join(".rotom/command_database");
    std::fs::create_dir_all(&database_dir).unwrap();
    std::fs::copy(
        rotom::DatabaseV2::test_db_root().join("diamond_pearl_v2.json"),
        database_dir.join("diamond_pearl_v2.json"),
    )
    .unwrap();
    let config = RotomConfig {
        format_version: 1,
        project: ProjectMetadata {
            name: "diamond_roundtrip".to_string(),
        },
        workspace: WorkspaceConfig {
            project_type: ProjectTypeConfig::Generic,
            game_family: Some(rotom::GameFamily::DP),
        },
        paths: PathsConfig {
            database_dir: ".rotom/command_database".to_string(),
            status_dir: ".rotom/status".to_string(),
            source_roots: vec!["scripts".to_string()],
            binary_roots: vec!["binaries".to_string()],
        },
        database: Some(DatabaseConfig {
            default_file: ".rotom/command_database/diamond_pearl_v2.json".to_string(),
        }),
    };
    std::fs::write(
        project.join("rotom.toml"),
        toml::to_string_pretty(&config).unwrap(),
    )
    .unwrap();

    let stdout =
        run_rotom(&["decompile"], &project).expect("Diamond round-trip decompilation failed");
    assert_processed(&stdout, nonempty_count, "Diamond round-trip decompilation");
    let stdout =
        run_rotom(&["compile", "--force"], &project).expect("Diamond round-trip rebuild failed");
    assert_processed(&stdout, nonempty_count, "Diamond round-trip rebuild");
    verify_compiled_binaries(&binary_root, &expected, Some("bin"));
}

/// DSPRE Platinum: snapshot binary hashes → init → convert (.script → .rotom/.json)
/// → compile → verify compiled output matches pre-compile snapshot.
///
/// Tests that the round-trip (binary → source → binary) is lossless.
/// Skipped when the DSPRE fixture tree is absent.
#[test]
fn test_lifecycle_platinum_dspre() {
    let Some(fixture) = dspre_fixture_root("pt") else {
        eprintln!("Skipping test_lifecycle_platinum_dspre: DSPRE Platinum fixture not found");
        return;
    };

    let project = persistent_test_dir("lifecycle_platinum_dspre");
    copy_fixture(&fixture, &project);

    let binary_root = project.join("unpacked/scripts");
    let expected = snapshot_dir_hashes(&binary_root);

    run_rotom(&["init", "--non-interactive"], &project).expect("rotom init failed");
    run_rotom(&["convert", "--non-interactive"], &project).expect("rotom convert failed");
    let stdout = run_rotom(&["compile", "--force"], &project).expect("rotom compile failed");
    assert_processed(&stdout, expected.len(), "Platinum DSPRE rebuild");

    verify_compiled_binaries(&binary_root, &expected, None);
}

/// DSPRE `HeartGold`: snapshot binary hashes → init → convert (.script → .rotom/.json)
/// → compile → verify compiled output matches pre-compile snapshot.
///
/// Tests that the round-trip (binary → source → binary) is lossless.
/// Skipped when the DSPRE fixture tree is absent.
#[test]
fn test_lifecycle_heartgold_dspre() {
    let Some(fixture) = dspre_fixture_root("hg") else {
        eprintln!("Skipping test_lifecycle_heartgold_dspre: DSPRE HeartGold fixture not found");
        return;
    };

    let project = persistent_test_dir("lifecycle_heartgold_dspre");
    copy_fixture(&fixture, &project);

    let binary_root = project.join("unpacked/scripts");
    let expected = snapshot_dir_hashes(&binary_root);

    run_rotom(&["init", "--non-interactive"], &project).expect("rotom init failed");
    run_rotom(&["convert", "--non-interactive"], &project).expect("rotom convert failed");
    let converted = std::fs::read_to_string(project.join("expanded/scripts/0004.rotom"))
        .expect("converted HeartGold script should exist");
    assert!(
        converted.contains("CallStd CommonScripts::script_42"),
        "HeartGold DSPRE conversion did not resolve common script 2041"
    );
    let stdout = run_rotom(&["compile", "--force"], &project).expect("rotom compile failed");
    assert_processed(&stdout, expected.len(), "HeartGold DSPRE rebuild");

    verify_compiled_binaries(&binary_root, &expected, None);
}

// ── Verbose variants (opt-in with --ignored --nocapture) ──────────────────────

#[test]
#[ignore = "verbose diagnostics are opt-in: cargo test platinum_decomp_verbose -- --ignored --nocapture"]
fn test_lifecycle_platinum_decomp_verbose() {
    ensure_decomp_fixtures();

    let project = persistent_test_dir("lifecycle_platinum_decomp_verbose");
    copy_fixture(&fixture_root().join("decomp/pokeplatinum"), &project);
    remove_checked_binaries(&project.join(PLATINUM_BINARY_ROOT), None);

    run_rotom(&["init", "--non-interactive"], &project).expect("rotom init failed");
    run_rotom(&["convert", "--non-interactive"], &project).expect("rotom convert failed");

    let (compile_ok, json_stdout, compile_stderr) = run_rotom_raw(&["compile", "--json"], &project);
    let (compiled, total) = print_compile_report(&json_stdout, "Platinum Decomp");
    if !compile_stderr.is_empty() {
        println!("\nCompile stderr:\n{compile_stderr}");
    }

    let expected = parse_manifest_by_stem(known_hashes::POKEPLATINUM_FIELD_SCRIPT_HASHES);
    let hash_failures = print_hash_report(
        &project.join(PLATINUM_BINARY_ROOT),
        &expected,
        None,
        "Platinum Decomp",
    );

    assert!(
        compile_ok && hash_failures.is_empty(),
        "{compiled}/{total} compiled; {}/{} hashes matched",
        expected.len().saturating_sub(hash_failures.len()),
        expected.len(),
    );
}

#[test]
#[ignore = "verbose diagnostics are opt-in: cargo test heartgold_decomp_verbose -- --ignored --nocapture"]
fn test_lifecycle_heartgold_decomp_verbose() {
    ensure_decomp_fixtures();

    let project = persistent_test_dir("lifecycle_heartgold_decomp_verbose");
    copy_fixture(&fixture_root().join("decomp/pokeheartgold"), &project);

    run_rotom(&["init", "--non-interactive"], &project).expect("rotom init failed");
    run_rotom(&["convert", "--non-interactive"], &project).expect("rotom convert failed");

    let (compile_ok, json_stdout, compile_stderr) = run_rotom_raw(&["compile", "--json"], &project);
    let (compiled, total) = print_compile_report(&json_stdout, "HeartGold Decomp");
    if !compile_stderr.is_empty() {
        println!("\nCompile stderr:\n{compile_stderr}");
    }

    let expected = parse_manifest_by_stem(known_hashes::POKEHEARTGOLD_FIELD_SCRIPT_HASHES);
    let hash_failures = print_hash_report(
        &project.join(HEARTGOLD_BINARY_ROOT),
        &expected,
        Some("bin"),
        "HeartGold Decomp",
    );

    assert!(
        compile_ok && hash_failures.is_empty(),
        "{compiled}/{total} compiled; {}/{} hashes matched",
        expected.len().saturating_sub(hash_failures.len()),
        expected.len(),
    );
}

#[test]
#[ignore = "verbose diagnostics are opt-in: cargo test platinum_dspre_verbose -- --ignored --nocapture"]
fn test_lifecycle_platinum_dspre_verbose() {
    let Some(fixture) = dspre_fixture_root("pt") else {
        eprintln!("Skipping: DSPRE Platinum fixture not found");
        return;
    };

    let project = persistent_test_dir("lifecycle_platinum_dspre_verbose");
    copy_fixture(&fixture, &project);

    let binary_root = project.join("unpacked/scripts");
    let expected = snapshot_dir_hashes(&binary_root);

    run_rotom(&["init", "--non-interactive"], &project).expect("rotom init failed");
    run_rotom(&["convert", "--non-interactive"], &project).expect("rotom convert failed");

    let (compile_ok, json_stdout, compile_stderr) =
        run_rotom_raw(&["compile", "--force", "--json"], &project);
    let (compiled, total) = print_compile_report(&json_stdout, "Platinum DSPRE");
    if !compile_stderr.is_empty() {
        println!("\nCompile stderr:\n{compile_stderr}");
    }

    let hash_failures = print_hash_report(&binary_root, &expected, None, "Platinum DSPRE");

    assert!(
        compile_ok && hash_failures.is_empty(),
        "{compiled}/{total} compiled; {}/{} hashes matched",
        expected.len().saturating_sub(hash_failures.len()),
        expected.len(),
    );
}

#[test]
#[ignore = "verbose diagnostics are opt-in: cargo test heartgold_dspre_verbose -- --ignored --nocapture"]
fn test_lifecycle_heartgold_dspre_verbose() {
    let Some(fixture) = dspre_fixture_root("hg") else {
        eprintln!("Skipping: DSPRE HeartGold fixture not found");
        return;
    };

    let project = persistent_test_dir("lifecycle_heartgold_dspre_verbose");
    copy_fixture(&fixture, &project);

    let binary_root = project.join("unpacked/scripts");
    let expected = snapshot_dir_hashes(&binary_root);

    run_rotom(&["init", "--non-interactive"], &project).expect("rotom init failed");
    run_rotom(&["convert", "--non-interactive"], &project).expect("rotom convert failed");

    let (compile_ok, json_stdout, compile_stderr) =
        run_rotom_raw(&["compile", "--force", "--json"], &project);
    let (compiled, total) = print_compile_report(&json_stdout, "HeartGold DSPRE");
    if !compile_stderr.is_empty() {
        println!("\nCompile stderr:\n{compile_stderr}");
    }

    let hash_failures = print_hash_report(&binary_root, &expected, None, "HeartGold DSPRE");

    assert!(
        compile_ok && hash_failures.is_empty(),
        "{compiled}/{total} compiled; {}/{} hashes matched",
        expected.len().saturating_sub(hash_failures.len()),
        expected.len(),
    );
}

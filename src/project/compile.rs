use crate::{
    BatchCompileResult, BatchDecompileResult, CompileError, CompileFailure, CompiledFile,
    ConstantDb, DecompileFailure, decompile_file_from_ir, decompile_to_ir,
};
use rayon::prelude::{
    IndexedParallelIterator, IntoParallelIterator, IntoParallelRefIterator, ParallelIterator,
};
use snafu::ResultExt;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use xxhash_rust::xxh3::xxh3_64;

use super::config::{ProjectTypeConfig, RotomConfig};
use super::error::{IoSnafu, ProjectError, Result};
use crate::compile_state::{BinaryQuirk, COMPILER_VERSION, CompileState, FileState, FileStatus};
use crate::compiler::ir::TopLevelItem;
use crate::decompiler::{DecompileError, ScriptOutput};

enum WorkerResult {
    Skip {
        relative_path: PathBuf,
        source_hash: u64,
        dependency_hashes: HashMap<PathBuf, u64>,
    },
    Failure {
        relative_path: PathBuf,
        failure: CompileFailure,
    },
    Success {
        relative_path: PathBuf,
        source_hash: u64,
        dependency_hashes: HashMap<PathBuf, u64>,
        result: CompiledFile,
    },
}

struct CompileSession {
    project: std::sync::Arc<crate::ProjectContext>,
    force_compile: bool,
    shared_headers_hash: u64,
    state: CompileState,
    status_path: PathBuf,
}

fn relative_project_path(root: &Path, path: &Path) -> Result<PathBuf> {
    if let Ok(relative) = path.strip_prefix(root) {
        return Ok(relative.to_owned());
    }

    let canonical_root = root.canonicalize().context(IoSnafu {
        action: "Failed to canonicalize project root",
        path: root.to_path_buf(),
    })?;
    let canonical_path = path.canonicalize().context(IoSnafu {
        action: "Failed to canonicalize tracked path",
        path: path.to_path_buf(),
    })?;
    let relative = canonical_path.strip_prefix(&canonical_root).map_err(|_| {
        ProjectError::PathOutsideProject {
            root: canonical_root.clone(),
            path: canonical_path.clone(),
        }
    })?;
    Ok(relative.to_owned())
}

pub fn project_output_path(
    source_path: &Path,
    source_root: &Path,
    binary_root: &Path,
    project_type: ProjectTypeConfig,
) -> PathBuf {
    let relative = source_path.strip_prefix(source_root).unwrap_or(source_path);
    let extensionless = matches!(
        project_type,
        ProjectTypeConfig::Dspre | ProjectTypeConfig::HgEngine
    );
    if extensionless {
        let stem = relative.file_stem().unwrap_or_default();
        match relative.parent() {
            Some(parent) => binary_root.join(parent).join(stem),
            None => binary_root.join(stem),
        }
    } else {
        binary_root.join(relative).with_extension("bin")
    }
}

/// Compile all configured project sources and update incremental compile state.
///
/// # Errors
/// Returns an error when project resources, source dependencies, output files,
/// or compile-state data cannot be loaded or written.
#[allow(clippy::too_many_lines)]
pub fn compile_project(
    root: &Path,
    config: &RotomConfig,
    force: bool,
) -> Result<BatchCompileResult> {
    let mut session = load_compile_session(root, config, force)?;

    let project = std::sync::Arc::clone(&session.project);
    let root = project.root();
    let config = project.config();
    let workspace = project
        .workspace()
        .expect("strict project loading provides a workspace");
    let work = collect_project_compile_work(root, config, workspace)?;
    // Borrow fields immutably so the parallel closure can use them.
    let constants = project.project_constants();
    let state = &session.state;
    let force_compile = session.force_compile;
    let total_files = work.len();
    let progress = indicatif::ProgressBar::new(total_files as u64);
    progress.set_style(
        indicatif::ProgressStyle::default_bar()
            .template("{spinner:.green} [{elapsed_precise}] [{bar:40.cyan/blue}] {pos}/{len} {msg}")
            .unwrap()
            .progress_chars("#>-"),
    );
    progress.set_message("");

    // Single parallel pass: check staleness and compile stale files in one go.
    let results: Vec<_> = work
        .par_iter()
        .map(|(input, output)| {
            let relative_path = match relative_project_path(root, input) {
                Ok(rp) => rp,
                Err(error) => {
                    progress.inc(1);
                    return Ok(WorkerResult::Failure {
                        relative_path: input.clone(),
                        failure: CompileFailure {
                            path: input.clone(),
                            error: CompileError::Io {
                                message: error.to_string(),
                            },
                            source: String::new(),
                        },
                    });
                }
            };

            let source = match fs::read_to_string(input) {
                Ok(s) => s,
                Err(source) => {
                    progress.inc(1);
                    return Ok(WorkerResult::Failure {
                        relative_path,
                        failure: CompileFailure {
                            path: input.clone(),
                            error: CompileError::Io {
                                message: format!(
                                    "Failed to read input file '{}': {}",
                                    input.display(),
                                    source
                                ),
                            },
                            source: String::new(),
                        },
                    });
                }
            };
            let source_hash = xxh3_64(source.as_bytes());
            let output_hash = fs::read(output).ok().map(|bytes| xxh3_64(&bytes));

            // Fast path: if source_hash + output_hash match stored values, the
            // file isn't dirty, and all stored dependency files are still
            // unchanged, skip include-parsing entirely.
            if !force_compile
                && let Some(entry) = state.entries.get(&relative_path)
                && entry.status != FileStatus::Dirty
                && entry.source_hash == source_hash
                && entry.output_hash == output_hash.unwrap_or(0)
                && entry
                    .dependency_hashes
                    .iter()
                    .all(|(dep_path, &stored_hash)| {
                        crate::project_dependency_hash(&root.join(dep_path)) == Some(stored_hash)
                    })
            {
                progress.inc(1);
                return Ok(WorkerResult::Skip {
                    relative_path,
                    source_hash,
                    dependency_hashes: entry.dependency_hashes.clone(),
                });
            }

            let file_name = input
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            progress.set_message(format!("Resolving {file_name}"));
            let (mut dependency_hashes, loaded_constants) =
                match dependency_hashes_for_script(root, input, constants) {
                    Ok(result) => result,
                    Err(failure) => {
                        progress.inc(1);
                        return Ok(WorkerResult::Failure {
                            relative_path,
                            failure,
                        });
                    }
                };
            progress.set_message(format!("Compiling {file_name}"));
            // Use the already-loaded per-file constants to avoid a second clone_for_script.
            let constants_for_compile = loaded_constants.as_ref().unwrap_or(constants);
            let binary_quirks = state
                .entries
                .get(&relative_path)
                .map(|e| e.quirks)
                .unwrap_or_default();
            let compile_result = crate::compile_file_internal(
                input,
                output,
                crate::CompileContext::Project(&project),
                Some(constants_for_compile),
                binary_quirks,
            );
            progress.inc(1);

            match compile_result {
                Ok((result, global_script_dependencies, compiled_source_hash)) => {
                    dependency_hashes.extend(global_script_dependencies.into_iter().filter_map(
                        |(path, hash)| {
                            let relative = relative_project_path(root, &path).ok()?;
                            (relative != relative_path).then_some((relative, hash))
                        },
                    ));
                    Ok(WorkerResult::Success {
                        relative_path,
                        source_hash: compiled_source_hash,
                        dependency_hashes,
                        result,
                    })
                }
                Err(e) => Ok(WorkerResult::Failure {
                    relative_path,
                    failure: e,
                }),
            }
        })
        .collect::<Result<Vec<_>>>()?;

    progress.finish_with_message("Done");

    let mut successes = Vec::new();
    let mut failures = Vec::new();
    let mut current_paths = Vec::with_capacity(work.len());

    for worker_result in results {
        match worker_result {
            WorkerResult::Skip {
                relative_path,
                source_hash,
                dependency_hashes,
            } => {
                current_paths.push(relative_path.clone());
                // Preserve the existing output_hash so the file isn't
                // spuriously marked stale on the next run.
                let existing = session
                    .state
                    .entries
                    .get(&relative_path)
                    .map_or(0, |e| e.output_hash);
                let quirks = session
                    .state
                    .entries
                    .get(&relative_path)
                    .map(|e| e.quirks)
                    .unwrap_or_default();
                let file_state = FileState::compiled(source_hash, existing, dependency_hashes)
                    .with_quirks(quirks);
                session.state.entries.insert(relative_path, file_state);
            }
            WorkerResult::Success {
                relative_path,
                source_hash,
                dependency_hashes,
                result,
            } => {
                current_paths.push(relative_path.clone());
                let output_hash = fs::read(&result.output).ok().map(|bytes| xxh3_64(&bytes));
                let quirks = session
                    .state
                    .entries
                    .get(&relative_path)
                    .map(|e| e.quirks)
                    .unwrap_or_default();
                let file_state =
                    FileState::compiled(source_hash, output_hash.unwrap_or(0), dependency_hashes)
                        .with_quirks(quirks);
                session.state.entries.insert(relative_path, file_state);
                successes.push(result);
            }
            WorkerResult::Failure {
                relative_path,
                failure,
            } => {
                current_paths.push(relative_path.clone());
                let output_hash = fs::read(&failure.path).ok().map(|bytes| xxh3_64(&bytes));
                session.state.entries.insert(
                    relative_path,
                    FileState::dirty(0, output_hash.unwrap_or(0), HashMap::new()),
                );
                failures.push(failure);
            }
        }
    }

    workspace.flush_pending_messages().context(IoSnafu {
        action: "Failed to flush text archives after compilation",
        path: root.to_path_buf(),
    })?;
    finish_compile_session(&mut session, current_paths)?;

    Ok(BatchCompileResult {
        successes,
        failures,
        inputs: collect_project_inputs(root, config, &session),
    })
}

/// List the files a compile of the whole project depends on: its config, command
/// database and shared headers, and every script with its own dependencies.
///
/// Paths are sorted, and relative to `root` unless they are outside it.
fn collect_project_inputs(
    root: &Path,
    config: &RotomConfig,
    session: &CompileSession,
) -> Vec<PathBuf> {
    let shared = session.project.project_constants().shared_file_paths();
    let mut inputs: std::collections::BTreeSet<_> = config
        .database_file(root)
        .into_iter()
        .chain(shared)
        .map(|path| relative_project_path(root, &path).unwrap_or(path))
        .collect();
    inputs.insert(PathBuf::from("rotom.toml"));
    for (source, entry) in &session.state.entries {
        inputs.insert(source.clone());
        inputs.extend(entry.dependency_hashes.keys().cloned());
    }
    // Compile state also tracks files that don't exist, in case they appear.
    // Ninja would rebuild every time because of them.
    inputs.retain(|path| root.join(path).exists());
    inputs.into_iter().collect()
}

/// Clone the constant database for a script file, discover its include-file
/// dependencies, and return both the loaded `ConstantDb` and the dependency
/// hashes so the caller can reuse the clone for compilation without a second
/// include-parse.  Returns `None` for the `ConstantDb` on non-script files.
fn dependency_hashes_for_script(
    root: &Path,
    input: &Path,
    constants: &ConstantDb,
) -> std::result::Result<(HashMap<PathBuf, u64>, Option<ConstantDb>), CompileFailure> {
    let extension = input
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if extension != "s" && extension != "rotom" {
        return Ok((HashMap::new(), None));
    }

    let loaded = constants
        .clone_for_script(input)
        .map_err(|error| CompileFailure {
            path: input.to_path_buf(),
            error,
            source: String::new(),
        })?;

    let canonical_input = input.canonicalize().unwrap_or_else(|_| input.to_path_buf());
    let mut dependency_hashes = HashMap::new();

    for path in loaded.loaded_script_file_paths() {
        if path == canonical_input {
            continue;
        }

        match fs::read(&path).map(|bytes| xxh3_64(&bytes)) {
            Ok(hash) => {
                let relative =
                    relative_project_path(root, &path).map_err(|error| CompileFailure {
                        path: input.to_path_buf(),
                        error: CompileError::Io {
                            message: error.to_string(),
                        },
                        source: String::new(),
                    })?;
                dependency_hashes.insert(relative, hash);
            }
            Err(source) => {
                return Err(CompileFailure {
                    path: input.to_path_buf(),
                    error: CompileError::Io {
                        message: format!(
                            "Failed to hash dependency '{}' for '{}': {}",
                            path.display(),
                            input.display(),
                            source
                        ),
                    },
                    source: String::new(),
                });
            }
        }
    }

    Ok((dependency_hashes, Some(loaded)))
}

/// Decompile every project binary into its configured source tree and record the
/// generated sources in compile state so a follow-up project compile can skip
/// unchanged outputs.
pub fn decompile_project(root: &Path, config: &RotomConfig) -> Result<BatchDecompileResult> {
    decompile_project_files(root, config, &[])
}

/// Decompile only `files` with the full project context, or every binary when `files` is empty.
///
/// Disassemble in parallel, collect global labels from the retained IR, then write sources
/// in parallel. Selected global files use their generated labels, not old source labels.
/// Only a full run marks the compile state as current, so a partial run never hides a rebuild the
/// other entries need.
#[allow(clippy::too_many_lines)] // Keep the three batch stages and their shared resources together.
pub fn decompile_project_files(
    root: &Path,
    config: &RotomConfig,
    files: &[PathBuf],
) -> Result<BatchDecompileResult> {
    let project = std::sync::Arc::new(crate::ProjectContext::load_for_decompile(root, config)?);
    let db_hash = project.database_hash();
    let root = project.root();
    let config = project.config();

    let mut work = collect_project_decompile_work(root, config, project.workspace())?;
    if !files.is_empty() {
        let wanted = files
            .iter()
            .map(|file| {
                let canonical = fs::canonicalize(file).unwrap_or_else(|_| file.clone());
                work.iter()
                    .position(|(input, _)| {
                        fs::canonicalize(input).unwrap_or_else(|_| input.clone()) == canonical
                    })
                    .ok_or_else(|| ProjectError::UnknownDecompileFile { path: file.clone() })
            })
            .collect::<Result<std::collections::BTreeSet<usize>>>()?;
        work = wanted.into_iter().map(|i| work[i].clone()).collect();
    }

    let total_files = work.len();
    let progress = indicatif::ProgressBar::new(total_files as u64);
    progress.set_style(
        indicatif::ProgressStyle::default_bar()
            .template("{spinner:.green} [{elapsed_precise}] [{bar:40.cyan/blue}] {pos}/{len} {msg}")
            .unwrap()
            .progress_chars("#>-"),
    );
    progress.set_message("Disassembling");

    let disassembled: Vec<_> = work
        .par_iter()
        .map(|(input, _)| {
            let bytes = fs::read(input).map_err(|error| DecompileFailure {
                path: input.clone(),
                error: DecompileError::Io {
                    message: format!("Failed to read input file '{}': {error}", input.display()),
                },
            })?;
            decompile_to_ir(bytes, project.db()).map_err(|error| DecompileFailure {
                path: input.clone(),
                error,
            })
        })
        .collect();

    let mut global_script_names = HashMap::new();
    if let Some(workspace) = project.workspace() {
        for ((input, _), output) in work.iter().zip(&disassembled) {
            let Some(file_id) = input
                .file_stem()
                .and_then(|stem| stem.to_str())
                .and_then(|name| workspace.scripts.get_id(name).or_else(|| name.parse().ok()))
                .and_then(|id| u16::try_from(id).ok())
            else {
                continue;
            };
            if workspace
                .global_script_table
                .find_by_script_file_id(file_id)
                .is_none()
            {
                continue;
            }
            let names = global_script_names
                .entry(file_id)
                .or_insert_with(HashMap::new);
            let Ok(ScriptOutput::Normal { items, .. }) = output else {
                continue;
            };
            for item in items {
                let TopLevelItem::Function(function) = item else {
                    continue;
                };
                let headers: Vec<_> = function
                    .headers
                    .iter()
                    .filter(|header| header.is_public)
                    .filter_map(|header| header.id.map(|slot| (slot, header.name.as_str())))
                    .collect();
                for &(slot, name) in &headers {
                    // One generated label can cover several slots. Keep the same
                    // unambiguous spelling as source-backed global resolution.
                    let label = if headers.len() == 1 || name == format!("script_{}", slot + 1) {
                        name.to_string()
                    } else {
                        (slot + 1).to_string()
                    };
                    names.insert(slot, label);
                }
            }
        }
    }

    let mut context = crate::DecompileContext::for_project(&project);
    context.global_script_names = Some(&global_script_names);
    progress.set_message("Writing");
    let results: Vec<_> = work
        .par_iter()
        .zip(disassembled.into_par_iter())
        .map(|((input, source), output)| {
            let result = output.and_then(|ir| {
                let source = match ir {
                    ScriptOutput::Normal { .. } => source.clone(),
                    ScriptOutput::Levelscript(_) => source.with_extension("json"),
                };
                decompile_file_from_ir(input, &ir, Some(&source), None, context)
            });
            progress.inc(1);
            result
        })
        .collect();

    let mut successes = Vec::new();
    let mut failures = Vec::new();
    for result in results {
        match result {
            Ok(success) => successes.push(success),
            Err(failure) => failures.push(failure),
        }
    }

    progress.finish_with_message("Done");

    update_decompile_state(
        root,
        config,
        db_hash,
        project.hash_shared_headers()?,
        &successes,
        files.is_empty(),
    )?;

    Ok(BatchDecompileResult {
        successes,
        failures,
    })
}

/// Load the shared inputs for a project compile run: command database, constant
/// sets, and the persisted compile-state snapshot. This stage also decides
/// whether the run must rebuild from scratch.
fn load_compile_session(root: &Path, config: &RotomConfig, force: bool) -> Result<CompileSession> {
    let status_path = config.status_dir(root).join("compile-state.json");
    let project = std::sync::Arc::new(crate::ProjectContext::load(root, config)?);
    let db_hash = project.database_hash();
    let shared_headers_hash = project.hash_shared_headers()?;
    let state = CompileState::load_or_default(&status_path).context(IoSnafu {
        action: "Failed to read compile state",
        path: status_path.clone(),
    })?;
    let force_compile =
        force || state.needs_rebuild(db_hash, shared_headers_hash, COMPILER_VERSION);
    // Entries are kept even when forcing: `force_compile` already prevents the
    // skip fast path from reading their staleness, and each one carries the
    // `BinaryQuirk`s recovered from the original binary by `rotom convert`.
    // Dropping them makes a forced rebuild re-emit the file with default
    // framing (e.g. a jump-table end marker the original does not have).

    Ok(CompileSession {
        project,
        force_compile,
        shared_headers_hash,
        state,
        status_path,
    })
}

/// Finalize a compile session by dropping stale entries for files that no longer
/// exist in the project, updating global metadata, and atomically writing the
/// refreshed compile-state file to disk.
fn finish_compile_session(session: &mut CompileSession, current_paths: Vec<PathBuf>) -> Result<()> {
    session.state.retain_only(current_paths);
    session.state.mark_metadata(
        session.project.database_hash(),
        session.shared_headers_hash,
        COMPILER_VERSION,
    );
    session.state.save(&session.status_path).context(IoSnafu {
        action: "Failed to write compile state",
        path: session.status_path.clone(),
    })
}

/// Merge successful decompile outputs into compile state so regenerated sources are not stale on
/// the next [`compile_project`] pass (matches [`decompile_project`] bookkeeping).
pub(crate) fn update_decompile_state(
    root: &Path,
    config: &RotomConfig,
    db_hash: u64,
    shared_headers_hash: u64,
    successes: &[crate::DecompileFileResult],
    mark_metadata: bool,
) -> Result<()> {
    if successes.is_empty() {
        return Ok(());
    }

    let status_path = config.status_dir(root).join("compile-state.json");
    let mut state = CompileState::load_or_default(&status_path).context(IoSnafu {
        action: "Failed to read compile state",
        path: status_path.clone(),
    })?;

    for success in successes {
        let relative_path = relative_project_path(root, &success.output)?;
        let source_hash = fs::read(&success.output)
            .map(|bytes| xxh3_64(&bytes))
            .context(IoSnafu {
                action: "Failed to hash decompiled source",
                path: success.output.clone(),
            })?;
        let output_hash = fs::read(&success.input)
            .map(|bytes| xxh3_64(&bytes))
            .context(IoSnafu {
                action: "Failed to hash decompiled input",
                path: success.input.clone(),
            })?;
        let mut file_state = FileState::decompiled(source_hash, output_hash);
        file_state.quirks.clone_from(&success.quirks);
        state.entries.insert(relative_path, file_state);
    }

    if mark_metadata {
        state.mark_metadata(db_hash, shared_headers_hash, COMPILER_VERSION);
    }
    state.save(&status_path).context(IoSnafu {
        action: "Failed to write compile state",
        path: status_path,
    })
}

/// Seed the compile state with [`BinaryQuirk`]s discovered by `rotom convert`
/// so the subsequent `rotom compile` pass produces byte-identical output
/// without re-running the transpiler.
///
/// Each entry is stored as [`FileStatus::Dirty`] so the first compile always
/// writes the binary, but the quirks are available from the very first read at
/// lines 236-240 of this file.
pub(crate) fn seed_convert_quirks(
    root: &Path,
    config: &RotomConfig,
    entries: &[(PathBuf, BinaryQuirk)],
) -> Result<()> {
    if entries.is_empty() {
        return Ok(());
    }

    let status_path = config.status_dir(root).join("compile-state.json");
    let mut state = CompileState::load_or_default(&status_path).context(IoSnafu {
        action: "Failed to read compile state",
        path: status_path.clone(),
    })?;

    for (output_path, quirks) in entries {
        let relative = relative_project_path(root, output_path)?;
        let source_hash = fs::read(output_path).map(|b| xxh3_64(&b)).unwrap_or(0);
        let file_state = FileState::dirty(source_hash, 0, HashMap::new()).with_quirks(*quirks);
        state.entries.insert(relative, file_state);
    }

    state.save(&status_path).context(IoSnafu {
        action: "Failed to write compile state",
        path: status_path,
    })
}

/// Discover every project source file, map it to its target binary path, and
/// reject ambiguous configurations where multiple inputs would write to the same
/// output.
fn collect_project_compile_work(
    root: &Path,
    config: &RotomConfig,
    workspace: &uxie::Workspace,
) -> Result<Vec<(PathBuf, PathBuf)>> {
    let root_pairs = project_root_pairs(root, config)?;
    let mut work = Vec::new();

    for (source_root, binary_root) in root_pairs {
        let mut files = Vec::new();
        collect_compile_source_files(&source_root, &mut files).context(IoSnafu {
            action: "Failed to read source root",
            path: source_root.clone(),
        })?;

        for input in files {
            let output = if workspace.is_platinum_decomp() {
                // The decomp's build assembles these itself.
                if input.extension().is_some_and(|extension| extension == "s") {
                    continue;
                }
                // Map folders also hold JSON files that are not scripts.
                let Some(name) = workspace.script_name(&input) else {
                    continue;
                };
                binary_root.join(name)
            } else {
                project_output_path(
                    &input,
                    &source_root,
                    &binary_root,
                    config.workspace.project_type,
                )
            };
            work.push((input, output));
        }
    }

    if work.is_empty() {
        return Err(ProjectError::NoProjectSourceFiles);
    }

    let collisions = detect_project_output_collisions(&work);
    if !collisions.is_empty() {
        return Err(ProjectError::OutputCollision {
            details: collisions.join("; "),
        });
    }

    work.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(work)
}

/// Discover every project binary and map it to its `.rotom` source path.
fn collect_project_decompile_work(
    root: &Path,
    config: &RotomConfig,
    workspace: Option<&uxie::Workspace>,
) -> Result<Vec<(PathBuf, PathBuf)>> {
    let root_pairs = project_root_pairs(root, config)?;
    let mut work = Vec::new();

    for (source_root, binary_root) in root_pairs {
        let mut files = Vec::new();
        collect_binary_files(&binary_root, &mut files).context(IoSnafu {
            action: "Failed to read binary root",
            path: binary_root.clone(),
        })?;

        for input in files {
            // An empty member holds no script (retail Diamond ships one), so there is nothing to decompile
            // and compile leaves a binary without a source as it is.
            if fs::metadata(&input).is_ok_and(|meta| meta.len() == 0) {
                continue;
            }
            let stem = input.file_stem().unwrap_or_default().to_string_lossy();
            let source = if let Some(workspace) = workspace
                && workspace.is_platinum_decomp()
            {
                let Some(source) = workspace.scripts.order_source_path(&stem) else {
                    continue;
                };
                source
            } else {
                let relative = input.strip_prefix(&binary_root).unwrap_or(&input);
                source_root
                    .join(relative)
                    .with_file_name(format!("{stem}.rotom"))
            };
            work.push((input, source));
        }
    }

    if work.is_empty() {
        return Err(ProjectError::NoProjectBinaryFiles);
    }

    work.sort();
    // Platinum keeps map scripts in `res/field/maps` and shared ones in `res/field/scripts`,
    // but builds both into one folder, so the loop above finds each binary once per source root.
    work.dedup();
    Ok(work)
}

/// DSPRE extensionless binary path paired with `script_path` (`[paths]` source/binary roots).
pub(crate) fn dspre_binary_path_for_script(
    root: &Path,
    config: &RotomConfig,
    script_path: &Path,
) -> Result<PathBuf> {
    debug_assert!(matches!(
        config.workspace.project_type,
        ProjectTypeConfig::Dspre
    ));

    let pairs = project_root_pairs(root, config)?;
    for (source_root, binary_root) in pairs {
        if script_path.starts_with(&source_root) {
            return Ok(project_output_path(
                script_path,
                &source_root,
                &binary_root,
                ProjectTypeConfig::Dspre,
            ));
        }
    }
    Err(ProjectError::DspreScriptOutsideSourceRoots {
        script: script_path.to_path_buf(),
    })
}

fn project_root_pairs(root: &Path, config: &RotomConfig) -> Result<Vec<(PathBuf, PathBuf)>> {
    let source_roots = config.source_roots(root);
    if source_roots.is_empty() {
        return Err(ProjectError::MissingSourceRoots);
    }

    let binary_roots = config.binary_roots(root);
    if binary_roots.is_empty() {
        return Err(ProjectError::MissingBinaryRoots);
    }

    if binary_roots.len() == source_roots.len() {
        return Ok(source_roots.into_iter().zip(binary_roots).collect());
    }

    let primary_binary_root = binary_roots[0].clone();
    Ok(source_roots
        .into_iter()
        .map(|source_root| (source_root, primary_binary_root.clone()))
        .collect())
}

fn collect_compile_source_files(dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    if !dir.exists() {
        return Ok(());
    }

    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            collect_compile_source_files(&path, out)?;
            continue;
        }

        let is_supported = path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                extension.eq_ignore_ascii_case("rotom")
                    || extension.eq_ignore_ascii_case("script")
                    || extension.eq_ignore_ascii_case("s")
                    || extension.eq_ignore_ascii_case("json")
            });

        if is_supported {
            out.push(path);
        }
    }

    Ok(())
}

fn collect_binary_files(dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    if !dir.exists() {
        return Ok(());
    }

    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            collect_binary_files(&path, out)?;
            continue;
        }

        // Skip hidden files and known non-binary metadata files
        let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if file_name.starts_with('.') {
            continue;
        }

        if path.extension().is_none_or(|extension| {
            extension
                .to_str()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("bin"))
        }) {
            out.push(path);
        }
    }

    Ok(())
}

fn detect_project_output_collisions(work: &[(PathBuf, PathBuf)]) -> Vec<String> {
    let mut output_to_inputs: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
    for (input, output) in work {
        output_to_inputs
            .entry(output.clone())
            .or_default()
            .push(input.clone());
    }

    let mut collisions = output_to_inputs
        .into_iter()
        .filter(|(_, inputs)| inputs.len() > 1)
        .map(|(output, inputs)| {
            let mut names: Vec<String> = inputs
                .iter()
                .map(|input| input.display().to_string())
                .collect();
            names.sort();
            format!("{} <= [{}]", output.display(), names.join(", "))
        })
        .collect::<Vec<_>>();
    collisions.sort();
    collisions
}

#[cfg(test)]
mod tests {
    use super::{
        collect_compile_source_files, compile_project, decompile_project, decompile_project_files,
        detect_project_output_collisions, project_output_path, project_root_pairs,
        relative_project_path,
    };
    use crate::compile_state::{COMPILER_VERSION, CompileState, FileStatus};
    use crate::project::config::{
        DatabaseConfig, PathsConfig, ProjectMetadata, ProjectTypeConfig, RotomConfig,
        WorkspaceConfig,
    };
    use crate::project::error::ProjectError;
    use crate::tests::write_test_decomp_project;
    use crate::{DatabaseV2, GameFamily};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::LazyLock;
    use tempfile::tempdir;

    static TEST_SCRIPT_PATH: LazyLock<PathBuf> =
        LazyLock::new(|| PathBuf::from("scripts/test.rotom"));

    fn project_config(project_type: ProjectTypeConfig) -> RotomConfig {
        RotomConfig {
            format_version: 1,
            project: ProjectMetadata {
                name: "example".to_string(),
            },
            workspace: WorkspaceConfig {
                project_type,
                game_family: None,
            },
            paths: PathsConfig {
                database_dir: ".rotom/command_database".to_string(),
                status_dir: ".rotom/status".to_string(),
                source_roots: vec!["scripts".to_string()],
                binary_roots: vec!["build/scripts".to_string()],
            },
            database: Some(DatabaseConfig {
                default_file: DatabaseV2::test_platinum_path().display().to_string(),
            }),
        }
    }

    fn decomp_project_config() -> RotomConfig {
        RotomConfig {
            format_version: 1,
            project: ProjectMetadata {
                name: "example".to_string(),
            },
            workspace: WorkspaceConfig {
                project_type: ProjectTypeConfig::Decomp,
                game_family: Some(GameFamily::Platinum),
            },
            paths: PathsConfig {
                database_dir: ".rotom/command_database".to_string(),
                status_dir: ".rotom/status".to_string(),
                source_roots: vec!["res/field/scripts".to_string()],
                binary_roots: vec!["res/field/scripts".to_string()],
            },
            database: Some(DatabaseConfig {
                default_file: DatabaseV2::test_platinum_path().display().to_string(),
            }),
        }
    }

    #[test]
    fn project_output_path_maps_dspre_and_decomp_layouts() {
        let source_root = Path::new("/tmp/scripts");
        let binary_root = Path::new("/tmp/build/scripts");

        assert_eq!(
            project_output_path(
                Path::new("/tmp/scripts/0001.rotom"),
                source_root,
                binary_root,
                ProjectTypeConfig::Dspre,
            ),
            Path::new("/tmp/build/scripts/0001")
        );
        assert_eq!(
            project_output_path(
                Path::new("/tmp/scripts/sub/0001.rotom"),
                source_root,
                binary_root,
                ProjectTypeConfig::Decomp,
            ),
            Path::new("/tmp/build/scripts/sub/0001.bin")
        );
    }

    #[test]
    fn relative_project_path_normalizes_project_paths_and_rejects_external_paths() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let nested = root.join("scripts/test.rotom");
        fs::create_dir_all(nested.parent().unwrap()).unwrap();
        fs::write(&nested, "script Main #1:\n    End\n").unwrap();

        assert_eq!(
            relative_project_path(root, &nested).unwrap(),
            *TEST_SCRIPT_PATH
        );
        assert_eq!(
            relative_project_path(root, &nested.canonicalize().unwrap()).unwrap(),
            *TEST_SCRIPT_PATH
        );
        assert!(relative_project_path(root, Path::new("/tmp/not-in-project.rotom")).is_err());
    }

    #[test]
    fn project_root_pairs_preserve_positional_mapping_when_lengths_match() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let config = RotomConfig {
            format_version: 1,
            project: ProjectMetadata {
                name: "example".to_string(),
            },
            workspace: WorkspaceConfig {
                project_type: ProjectTypeConfig::Dspre,
                game_family: None,
            },
            paths: PathsConfig {
                database_dir: ".rotom/command_database".to_string(),
                status_dir: ".rotom/status".to_string(),
                source_roots: vec!["scripts/a".to_string(), "scripts/b".to_string()],
                binary_roots: vec!["build/a".to_string(), "build/b".to_string()],
            },
            database: None,
        };

        assert_eq!(
            project_root_pairs(root, &config).unwrap(),
            vec![
                (root.join("scripts/a"), root.join("build/a")),
                (root.join("scripts/b"), root.join("build/b"))
            ]
        );
    }

    #[test]
    fn project_root_pairs_fall_back_to_primary_binary_root_when_lengths_differ() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let config = RotomConfig {
            format_version: 1,
            project: ProjectMetadata {
                name: "example".to_string(),
            },
            workspace: WorkspaceConfig {
                project_type: ProjectTypeConfig::Dspre,
                game_family: None,
            },
            paths: PathsConfig {
                database_dir: ".rotom/command_database".to_string(),
                status_dir: ".rotom/status".to_string(),
                source_roots: vec!["scripts/a".to_string(), "scripts/b".to_string()],
                binary_roots: vec!["build/shared".to_string()],
            },
            database: None,
        };

        assert_eq!(
            project_root_pairs(root, &config).unwrap(),
            vec![
                (root.join("scripts/a"), root.join("build/shared")),
                (root.join("scripts/b"), root.join("build/shared"))
            ]
        );
    }

    #[test]
    fn collect_compile_source_files_only_keeps_supported_extensions() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("nested")).unwrap();
        fs::write(root.join("keep.rotom"), "").unwrap();
        fs::write(root.join("legacy.script"), "").unwrap();
        fs::write(root.join("asm.s"), "").unwrap();
        fs::write(root.join("level.json"), "").unwrap();
        fs::write(root.join("nested/ignore.txt"), "").unwrap();

        let mut files = Vec::new();
        collect_compile_source_files(root, &mut files).unwrap();
        files.sort();

        assert_eq!(
            files,
            vec![
                root.join("asm.s"),
                root.join("keep.rotom"),
                root.join("legacy.script"),
                root.join("level.json")
            ]
        );
    }

    #[test]
    fn detect_project_output_collisions_reports_duplicate_outputs() {
        let collisions = detect_project_output_collisions(&[
            (
                PathBuf::from("scripts/a.rotom"),
                PathBuf::from("build/0001"),
            ),
            (
                PathBuf::from("scripts/b.rotom"),
                PathBuf::from("build/0001"),
            ),
        ]);

        assert_eq!(
            collisions,
            vec!["build/0001 <= [scripts/a.rotom, scripts/b.rotom]".to_string()]
        );
        assert!(
            detect_project_output_collisions(&[
                (
                    PathBuf::from("scripts/a.rotom"),
                    PathBuf::from("build/0001")
                ),
                (
                    PathBuf::from("scripts/b.rotom"),
                    PathBuf::from("build/0002")
                ),
            ])
            .is_empty()
        );
    }

    #[test]
    fn compile_project_writes_to_project_binary_root() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("scripts")).unwrap();
        fs::write(
            root.join("scripts/0001.rotom"),
            "script Main #1:\n    End\n",
        )
        .unwrap();

        let result = compile_project(root, &project_config(ProjectTypeConfig::Dspre), false)
            .expect("project compile should succeed");

        assert!(result.is_success());
        assert!(root.join("build/scripts/0001").exists());
    }

    #[test]
    fn compile_project_loads_dspre_text_archive_constants() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("scripts")).unwrap();
        fs::create_dir_all(root.join("expanded/textArchives")).unwrap();
        fs::write(
            root.join("scripts/0001.rotom"),
            "alias SPECIES_NIDORANF as MON\nscript Main #1:\n    End\n",
        )
        .unwrap();
        fs::write(
            root.join("expanded/textArchives/0412.json"),
            concat!(
                "{\n",
                "  \"key\": 30764,\n",
                "  \"messages\": [\n",
                "    { \"id\": \"msg_0412_00000\", \"en_US\": \"-----\" },\n",
                "    { \"id\": \"msg_0412_00001\", \"en_US\": \"Bulbasaur\" },\n",
                "    { \"id\": \"msg_0412_00002\", \"en_US\": \"Nidoran♀\" }\n",
                "  ]\n",
                "}\n"
            ),
        )
        .unwrap();

        let result = compile_project(root, &project_config(ProjectTypeConfig::Dspre), false)
            .expect("project compile should succeed with DSPRE text archive constants");

        assert!(result.is_success());
        assert!(root.join("build/scripts/0001").exists());
    }

    /// Check batch references against generated global labels, including a first export.
    #[test]
    fn decompile_project_writes_into_source_root() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let mut config = project_config(ProjectTypeConfig::Dspre);
        config.paths.source_roots = vec!["expanded/scripts".to_string()];
        let scripts = root.join("expanded/scripts");
        fs::create_dir_all(&scripts).unwrap();
        fs::write(
            scripts.join("0001.rotom"),
            "script Main #1:\n    CallCommonScript 2002\n    End\n",
        )
        .unwrap();
        fs::write(
            scripts.join("0211.rotom"),
            concat!(
                "script First #1:\n    CallCommonScript 2002\n    ReturnCommonScript\n",
                "script Second #2:\n    ReturnCommonScript\n",
                "script Third #3:\n    CallCommonScript 2001\n    ReturnCommonScript\n",
            ),
        )
        .unwrap();

        compile_project(root, &config, false).unwrap();
        let original_caller = fs::read(root.join("build/scripts/0001")).unwrap();
        let original_global = fs::read(root.join("build/scripts/0211")).unwrap();

        // Enable the real Platinum global table after fixture compilation.
        let mut header = [0_u8; 512];
        header[12..16].copy_from_slice(b"CPUE");
        fs::write(root.join("header.bin"), header).unwrap();
        fs::write(root.join("arm9.bin"), []).unwrap();
        fs::create_dir_all(root.join("expanded/textArchives")).unwrap();
        fs::write(
            root.join("expanded/textArchives/0213.json"),
            r#"{"key": 0, "messages": []}"#,
        )
        .unwrap();

        // Existing labels must not survive when their files are regenerated.
        for fresh_export in [false, true] {
            if fresh_export {
                fs::remove_file(scripts.join("0001.rotom")).unwrap();
                fs::remove_file(scripts.join("0211.rotom")).unwrap();
            }
            let result = decompile_project(root, &config).unwrap();
            assert!(result.is_success(), "{:?}", result.failures);
            let caller = fs::read_to_string(scripts.join("0001.rotom")).unwrap();
            let global = fs::read_to_string(scripts.join("0211.rotom")).unwrap();
            assert!(
                caller.contains("CallCommonScript CommonScripts::script_3"),
                "{caller}"
            );
            assert!(
                global.contains("CallCommonScript CommonScripts::script_3"),
                "{global}"
            );
            assert!(
                global.contains("CallCommonScript CommonScripts::script_2"),
                "{global}"
            );
            compile_project(root, &config, true).unwrap();
            assert_eq!(
                fs::read(root.join("build/scripts/0001")).unwrap(),
                original_caller
            );
            assert_eq!(
                fs::read(root.join("build/scripts/0211")).unwrap(),
                original_global
            );
        }
    }

    /// Check partial exports, external source labels, and failed global targets.
    #[test]
    fn decompile_project_files_writes_only_the_named_sources() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let mut config = project_config(ProjectTypeConfig::Dspre);
        config.paths.source_roots = vec!["expanded/scripts".to_string()];
        let scripts = root.join("expanded/scripts");
        fs::create_dir_all(&scripts).unwrap();
        fs::write(
            scripts.join("0001.rotom"),
            "script Main #1:\n    CallCommonScript 2002\n    End\n",
        )
        .unwrap();
        fs::write(scripts.join("0002.rotom"), "script Main #1:\n    End\n").unwrap();
        let global_source = "script HealParty #3:\n    ReturnCommonScript\n";
        fs::write(scripts.join("0211.rotom"), global_source).unwrap();

        compile_project(root, &config, false).unwrap();
        let mut header = [0_u8; 512];
        header[12..16].copy_from_slice(b"CPUE");
        fs::write(root.join("header.bin"), header).unwrap();
        fs::write(root.join("arm9.bin"), []).unwrap();
        fs::write(scripts.join("0001.rotom"), "stale").unwrap();
        fs::write(scripts.join("0002.rotom"), "untouched").unwrap();

        let result = decompile_project_files(root, &config, &[root.join("build/scripts/0001")])
            .expect("single-file project decompile should succeed");

        assert!(result.is_success());
        assert_eq!(result.successes.len(), 1);
        let caller = fs::read_to_string(scripts.join("0001.rotom")).unwrap();
        assert!(
            caller.contains("CallCommonScript CommonScripts::HealParty"),
            "{caller}"
        );
        assert_eq!(
            fs::read_to_string(scripts.join("0211.rotom")).unwrap(),
            global_source
        );
        assert_eq!(
            fs::read_to_string(scripts.join("0002.rotom")).unwrap(),
            "untouched"
        );

        // A failed selected global must not use its obsolete source labels.
        fs::write(root.join("build/scripts/0211"), [1]).unwrap();
        let result = decompile_project_files(
            root,
            &config,
            &[
                root.join("build/scripts/0001"),
                root.join("build/scripts/0211"),
            ],
        )
        .unwrap();
        assert_eq!(result.successes.len(), 1);
        assert_eq!(result.failures.len(), 1);
        let caller = fs::read_to_string(scripts.join("0001.rotom")).unwrap();
        assert!(caller.contains("CallCommonScript 2002"), "{caller}");
        assert_eq!(
            fs::read_to_string(scripts.join("0211.rotom")).unwrap(),
            global_source
        );

        fs::remove_file(scripts.join("0211.rotom")).unwrap();
        decompile_project_files(root, &config, &[root.join("build/scripts/0001")]).unwrap();
        assert!(!scripts.join("0211.rotom").exists());
        let caller = fs::read_to_string(scripts.join("0001.rotom")).unwrap();
        assert!(caller.contains("CallCommonScript 2002"), "{caller}");

        let missing = decompile_project_files(root, &config, &[root.join("build/scripts/9999")]);
        assert!(matches!(
            missing,
            Err(ProjectError::UnknownDecompileFile { .. })
        ));
    }

    #[test]
    fn decompile_project_leaves_empty_binaries_alone() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("scripts")).unwrap();
        fs::write(
            root.join("scripts/0001.rotom"),
            "script Main #1:
    End
",
        )
        .unwrap();
        let config = project_config(ProjectTypeConfig::Dspre);

        compile_project(root, &config, false).unwrap();
        fs::write(root.join("build/scripts/0002"), []).unwrap();
        fs::remove_file(root.join("scripts/0001.rotom")).unwrap();

        let result = decompile_project(root, &config).expect("project decompile should succeed");

        assert!(
            result.is_success(),
            "failures: {:?}",
            result
                .failures
                .iter()
                .map(|f| f.error.to_string())
                .collect::<Vec<_>>()
        );
        assert_eq!(result.successes.len(), 1);
        assert!(root.join("scripts/0001.rotom").exists());
        assert!(!root.join("scripts/0002.rotom").exists());

        compile_project(root, &config, false).unwrap();
        assert_eq!(
            fs::metadata(root.join("build/scripts/0002")).unwrap().len(),
            0
        );
    }

    #[test]
    fn round_trip_keeps_code_nothing_jumps_to_after_a_movement() {
        // Retail Diamond script 230 has this shape: a movement, then a routine nothing calls whose last cell
        // reads as a movement opcode, then that routine's own movement.
        let bin: Vec<u8> = [
            &[0x02, 0x00, 0x00, 0x00, 0x13, 0xFD][..], // script 1 at 6, jump table end
            &[0x5E, 0x00, 0xFF, 0x00, 0x02, 0x00, 0x00, 0x00], // ApplyMovement 255 -> 16
            &[0x02, 0x00],                             // End
            &[0x3F, 0x00, 0x01, 0x00, 0xFE, 0x00, 0x00, 0x00], // movement at 16
            &[0x69, 0x00, 0x04, 0x80, 0x05, 0x80],     // unreferenced: GetPlayerMapPos
            &[0x5E, 0x00, 0xF1, 0x00, 0x02, 0x00, 0x00, 0x00], // ApplyMovement 241 -> 40
            &[0x1B, 0x00],                             // Return
            &[0x13, 0x00, 0x02, 0x00, 0xFE, 0x00, 0x00, 0x00], // movement at 40
        ]
        .concat();

        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("build/scripts")).unwrap();
        fs::write(root.join("build/scripts/0001"), &bin).unwrap();
        let config = project_config(ProjectTypeConfig::Dspre);

        let result = decompile_project(root, &config).expect("project decompile should succeed");
        assert!(result.is_success());
        compile_project(root, &config, true).unwrap();

        assert_eq!(fs::read(root.join("build/scripts/0001")).unwrap(), bin);
    }

    #[test]
    fn decompile_project_updates_compile_state_for_generated_sources() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("scripts")).unwrap();
        fs::write(
            root.join("scripts/0001.rotom"),
            "script Main #1:\n    End\n",
        )
        .unwrap();

        let config = project_config(ProjectTypeConfig::Dspre);

        compile_project(root, &config, false).unwrap();
        fs::remove_file(root.join("scripts/0001.rotom")).unwrap();
        decompile_project(root, &config).unwrap();

        let state: CompileState = serde_json::from_str(
            &fs::read_to_string(root.join(".rotom/status/compile-state.json")).unwrap(),
        )
        .unwrap();
        let entry = state
            .entries
            .get(&PathBuf::from("scripts/0001.rotom"))
            .unwrap();
        let recompile = compile_project(root, &config, false).unwrap();

        assert_eq!(entry.status, FileStatus::Decompiled);
        assert_eq!(recompile.successes.len(), 0);
        assert!(recompile.failures.is_empty());
    }

    #[test]
    fn compile_project_skips_unchanged_files_after_first_build() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        write_test_decomp_project(root);
        fs::write(
            root.join("include/constants/test.h"),
            "#define TEST_CONST 1\n",
        )
        .unwrap();
        fs::write(
            root.join("res/field/scripts/test.rotom"),
            "#include \"include/constants/test.h\"\nalias TEST_CONST as LOCAL\nscript Main #1:\n    End\n",
        )
        .unwrap();

        let config = decomp_project_config();

        let first = compile_project(root, &config, false).unwrap();
        let second = compile_project(root, &config, false).unwrap();
        fs::write(
            root.join("res/field/scripts/test.rotom"),
            "#include \"include/constants/test.h\"\nalias TEST_CONST as LOCAL\n\nscript Main #1:\n    End\n",
        )
        .unwrap();
        let third = compile_project(root, &config, false).unwrap();

        assert_eq!(first.successes.len(), 1);
        assert!(first.failures.is_empty());
        assert!(root.join(".rotom/status/compile-state.json").exists());
        assert_eq!(second.successes.len(), 0);
        assert!(second.failures.is_empty());
        assert_eq!(third.successes.len(), 1);
        assert!(third.failures.is_empty());
    }

    #[test]
    fn compile_project_rebuilds_when_dependency_header_changes() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        write_test_decomp_project(root);
        let source_root = root.join("res/field/scripts");
        let header = source_root.join("local_dep.h");
        fs::write(&header, "#define TEST_CONST 1\n").unwrap();
        fs::write(
            source_root.join("test.rotom"),
            "#include \"local_dep.h\"\nalias TEST_CONST as LOCAL\nscript Main #1:\n    End\n",
        )
        .unwrap();

        let config = decomp_project_config();

        let first = compile_project(root, &config, false).unwrap();
        let second = compile_project(root, &config, false).unwrap();
        fs::write(&header, "#define TEST_CONST 2\n").unwrap();
        let third = compile_project(root, &config, false).unwrap();

        assert_eq!(first.successes.len(), 1);
        assert_eq!(second.successes.len(), 0);
        assert_eq!(third.successes.len(), 1);
        assert!(third.failures.is_empty());
    }

    #[test]
    fn compile_project_rebuilds_callers_when_global_script_resolution_changes() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let global_root = root.join("res/field/scripts");
        fs::create_dir_all(&global_root).unwrap();
        fs::create_dir_all(root.join("include/constants/field")).unwrap();
        fs::create_dir_all(root.join("build/res/field/maps")).unwrap();
        fs::write(root.join("build/res/field/maps/headers.h"), "").unwrap();
        fs::create_dir_all(root.join("scripts")).unwrap();
        let order_path = root.join("res/field/scripts.order");
        let mut order = (0..211)
            .map(|id| format!("scripts_unk_{id:04}"))
            .collect::<Vec<_>>();
        order.push("scripts_common".to_string());
        order.push("scripts_other".to_string());
        fs::write(&order_path, format!("{}\n", order.join("\n"))).unwrap();
        let target = global_root.join("common.rotom");
        fs::write(&target, "script NewGame #1:\n    End\n").unwrap();
        let other = global_root.join("other.rotom");
        fs::write(&other, "script NewGame #1:\n    End\n").unwrap();
        let caller = root.join("scripts/caller.rotom");
        fs::write(
            &caller,
            "script Main #1:\n    CallCommonScript CommonScripts::NewGame\n    End\n",
        )
        .unwrap();
        fs::write(
            root.join("scripts/unrelated.rotom"),
            "script Main #1:\n    End\n",
        )
        .unwrap();
        let mut config = decomp_project_config();
        config.workspace.project_type = ProjectTypeConfig::Generic;
        config.paths.source_roots = vec!["scripts".to_string()];
        config.paths.binary_roots = vec!["build/scripts".to_string()];

        let first = compile_project(root, &config, false).unwrap();
        let second = compile_project(root, &config, false).unwrap();
        let state = CompileState::load(&root.join(".rotom/status/compile-state.json")).unwrap();
        let caller_dependencies = &state
            .entries
            .get(&PathBuf::from("scripts/caller.rotom"))
            .unwrap()
            .dependency_hashes;
        assert!(
            caller_dependencies.contains_key(Path::new("include/constants/field/script_ranges.h")),
            "{caller_dependencies:?}"
        );
        let mut ranges = (0..29)
            .map(|index| format!("Entry({}, 0, 0)", 10_000 - index))
            .collect::<Vec<_>>();
        ranges.push("Entry(2000, 212, 213)".to_string());
        fs::write(
            root.join("include/constants/field/script_ranges.h"),
            format!("#define SCRIPT_RANGE_TABLE(Entry) {}\n", ranges.join(" ")),
        )
        .unwrap();
        let third = compile_project(root, &config, false).unwrap();
        fs::write(&other, "script NewGame #2:\n    End\n").unwrap();
        let fourth = compile_project(root, &config, false).unwrap();
        order.swap(211, 212);
        fs::write(&order_path, format!("{}\n", order.join("\n"))).unwrap();
        let fifth = compile_project(root, &config, false).unwrap();

        assert_eq!(first.successes.len(), 2);
        assert_eq!(second.successes.len(), 0);
        assert!(third.failures.is_empty(), "{:?}", third.failures);
        assert_eq!(third.successes.len(), 1);
        assert_eq!(third.successes[0].input, caller);
        assert_eq!(fourth.successes.len(), 1);
        assert!(fourth.failures.is_empty());
        assert_eq!(fourth.successes[0].input, caller);
        assert_eq!(fifth.successes.len(), 1);
        assert!(fifth.failures.is_empty());
        assert_eq!(fifth.successes[0].input, caller);
    }

    #[test]
    fn compile_project_tracks_local_include_dependencies() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        write_test_decomp_project(root);
        let source_root = root.join("res/field/scripts");
        let include_path = source_root.join("local_dep.inc");
        fs::write(&include_path, "#define TEST_CONST 1\n").unwrap();
        fs::write(
            source_root.join("test.rotom"),
            "#include \"local_dep.inc\"\nalias TEST_CONST as LOCAL\nscript Main #1:\n    End\n",
        )
        .unwrap();

        let config = decomp_project_config();

        let first = compile_project(root, &config, false).unwrap();
        let second = compile_project(root, &config, false).unwrap();
        fs::write(&include_path, "#define TEST_CONST 2\n").unwrap();
        let third = compile_project(root, &config, false).unwrap();

        let state: CompileState = serde_json::from_str(
            &fs::read_to_string(root.join(".rotom/status/compile-state.json")).unwrap(),
        )
        .unwrap();
        let entry = state
            .entries
            .get(&PathBuf::from("res/field/scripts/test.rotom"))
            .unwrap();

        assert_eq!(first.successes.len(), 1);
        assert_eq!(second.successes.len(), 0);
        assert_eq!(third.successes.len(), 1);
        assert!(
            entry
                .dependency_hashes
                .contains_key(&PathBuf::from("res/field/scripts/local_dep.inc"))
        );
        assert!(
            !entry
                .dependency_hashes
                .contains_key(&PathBuf::from("res/field/scripts/test.rotom"))
        );
    }

    #[test]
    fn compile_project_force_recompiles_unchanged_files() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        write_test_decomp_project(root);
        fs::write(
            root.join("res/field/scripts/test.rotom"),
            "script Main #1:\n    End\n",
        )
        .unwrap();

        let config = decomp_project_config();

        let first = compile_project(root, &config, false).unwrap();
        let forced = compile_project(root, &config, true).unwrap();

        assert_eq!(first.successes.len(), 1);
        assert_eq!(forced.successes.len(), 1);
        assert!(forced.failures.is_empty());
    }

    #[test]
    fn compile_project_rebuilds_when_database_hash_changes() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        write_test_decomp_project(root);
        fs::create_dir_all(root.join(".rotom/command_database")).unwrap();
        fs::copy(
            DatabaseV2::test_platinum_path(),
            root.join(".rotom/command_database/platinum_v2.json"),
        )
        .unwrap();
        fs::write(
            root.join("res/field/scripts/test.rotom"),
            "script Main #1:\n    End\n",
        )
        .unwrap();

        let mut config = decomp_project_config();
        config.database = Some(DatabaseConfig {
            default_file: root
                .join(".rotom/command_database/platinum_v2.json")
                .display()
                .to_string(),
        });

        let first = compile_project(root, &config, false).unwrap();
        let second = compile_project(root, &config, false).unwrap();
        let mut db =
            fs::read_to_string(root.join(".rotom/command_database/platinum_v2.json")).unwrap();
        db.push('\n');
        fs::write(root.join(".rotom/command_database/platinum_v2.json"), db).unwrap();
        let third = compile_project(root, &config, false).unwrap();

        assert_eq!(first.successes.len(), 1);
        assert_eq!(second.successes.len(), 0);
        assert_eq!(third.successes.len(), 1);
        assert!(third.failures.is_empty());
    }

    #[test]
    fn compile_project_rebuilds_when_compile_state_compiler_version_changes() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        write_test_decomp_project(root);
        fs::write(
            root.join("res/field/scripts/test.rotom"),
            "script Main #1:\n    End\n",
        )
        .unwrap();

        let config = decomp_project_config();

        let first = compile_project(root, &config, false).unwrap();
        let second = compile_project(root, &config, false).unwrap();
        assert_eq!(first.successes.len(), 1);
        assert_eq!(second.successes.len(), 0);

        let state_path = root.join(".rotom/status/compile-state.json");
        let state = fs::read_to_string(&state_path).unwrap();
        fs::write(
            &state_path,
            state.replace(COMPILER_VERSION, "phase-c-test-version"),
        )
        .unwrap();

        let third = compile_project(root, &config, false).unwrap();
        assert_eq!(third.successes.len(), 1);
        assert!(third.failures.is_empty());
    }

    #[test]
    fn compile_project_rebuilds_when_shared_header_changes() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        write_test_decomp_project(root);
        fs::write(
            root.join("include/constants/test.h"),
            "#define TEST_CONST 1\n",
        )
        .unwrap();
        fs::write(
            root.join("res/field/scripts/test.rotom"),
            "alias TEST_CONST as LOCAL\nscript Main #1:\n    End\n",
        )
        .unwrap();

        let config = decomp_project_config();

        let first = compile_project(root, &config, false).unwrap();
        let second = compile_project(root, &config, false).unwrap();
        fs::write(
            root.join("include/constants/test.h"),
            "#define TEST_CONST 2\n",
        )
        .unwrap();
        let third = compile_project(root, &config, false).unwrap();

        assert_eq!(first.successes.len(), 1);
        assert_eq!(second.successes.len(), 0);
        assert_eq!(third.successes.len(), 1);
        assert!(third.failures.is_empty());
    }

    #[test]
    fn compile_project_resolves_constants_a_shared_header_includes() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        write_test_decomp_project(root);
        fs::write(root.join("include/nested.h"), "#define NESTED_CONST 1\n").unwrap();
        fs::write(
            root.join("include/constants/test.h"),
            "#include \"nested.h\"\n",
        )
        .unwrap();
        fs::write(
            root.join("res/field/scripts/test.rotom"),
            "#include \"constants/test.h\"\nscript Main #1:\n    SetFlag NESTED_CONST\n    End\n",
        )
        .unwrap();

        let result = compile_project(root, &decomp_project_config(), false).unwrap();

        assert!(result.failures.is_empty(), "{:?}", result.failures);
        assert_eq!(result.successes.len(), 1);
    }

    #[test]
    fn compile_project_compiles_s_files_with_required_local_includes() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        // HGSS, since pokeplatinum's own build assembles `.s` files.
        let source_root = root.join("files/fielddata/script/scr_seq");
        fs::create_dir_all(&source_root).unwrap();
        let msgdata = root.join("build/heartgold.us/files/msgdata");
        fs::create_dir_all(&msgdata).unwrap();
        fs::write(msgdata.join("msg.naix"), "").unwrap();
        fs::write(
            source_root.join("scr_seq_0001.s"),
            "#define LOCAL_CONST 1\n#define LOCAL_ALIAS LOCAL_CONST\n\n    ScriptEntry Test\n    ScriptEntryEnd\n\nTest:\n    End\n",
        )
        .unwrap();

        let mut config = decomp_project_config();
        config.paths.source_roots = vec!["files/fielddata/script/scr_seq".to_string()];
        config.paths.binary_roots = config.paths.source_roots.clone();

        let result = compile_project(root, &config, false).unwrap();

        assert_eq!(result.successes.len(), 1);
        assert!(result.failures.is_empty());
    }

    #[test]
    fn compile_project_does_not_collect_file_local_constants_for_legacy_dspre_scripts() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("scripts")).unwrap();
        fs::write(
            root.join("scripts/test.script"),
            "/*\n#include \"missing.h\"\n*/\nScript 1:\nEnd\n",
        )
        .unwrap();

        let result =
            compile_project(root, &project_config(ProjectTypeConfig::Dspre), false).unwrap();

        assert_eq!(result.successes.len(), 1);
        assert!(result.failures.is_empty());
    }
}

use std::path::PathBuf;
use std::sync::Arc;

use clap::{Parser as ClapParser, Subcommand};

// Use the library crate
use rotom::compiler::diagnostic::{CompileError, print_error, print_warning};
use rotom::database::{ConstantDb, DatabaseV2, GameFamilyExt, game_family_from_hint};
use rotom::decompile_path;
use rotom::project::command::{
    compile_mode as compile_project_mode, convert_mode, decompile_mode as decompile_project_mode,
    init_mode,
};
use rotom::project::config::{find_project_root, load_config};
use rotom::project::convert::ConvertOptions;
use rotom::project::error::ProjectError;
use rotom::{CompileContext, compile_path};

#[derive(Debug, ClapParser)]
#[command(name = "rotom")]
#[command(version, about = "A Pokemon Gen 4 script compiler/decompiler", long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Compile a .rotom script to binary
    Compile {
        /// Path to the V2 database JSON file
        #[arg(short, long)]
        database: Option<PathBuf>,

        /// Input .rotom script file or directory containing .rotom files
        #[arg(short, long)]
        input: Option<PathBuf>,

        /// Output binary file or directory (defaults to input path with .bin extension).
        /// Project mode: directory to use instead of the binary_roots in rotom.toml
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Path to a decomp project root (e.g., pokeplatinum).
        /// Loads constants from build/generated/ and include/constants/.
        /// Requires the project to have been built at least once.
        #[arg(long)]
        decomp_root: Option<PathBuf>,

        /// Output results as JSON to stdout (suppresses other output)
        #[arg(long)]
        json: bool,

        /// Rebuild all project files, ignoring any future incremental state
        #[arg(long)]
        force: bool,

        /// Project mode: write the files this compile depends on to PATH, in the format make and ninja read
        #[arg(long, value_name = "PATH", conflicts_with_all = ["database", "input"])]
        depfile: Option<PathBuf>,

        /// Show per-file compilation output
        #[arg(short, long)]
        verbose: bool,
    },

    /// Decompile a binary script to .rotom source
    Decompile {
        /// Path to the V2 database JSON file
        #[arg(short, long)]
        database: Option<PathBuf>,

        /// Input binary script file
        #[arg(short, long)]
        input: Option<PathBuf>,

        /// Output .rotom file (defaults to input with .rotom extension)
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Show per-file decompilation output
        #[arg(short, long)]
        verbose: bool,

        /// Project mode: decompile only this binary (repeatable)
        #[arg(long = "file", value_name = "BINARY")]
        files: Vec<PathBuf>,
    },

    /// Initialize a new Rotom project, downloading or embedding the command database and writing `rotom.toml` etc.
    Init {
        /// Project root (defaults to current directory)
        #[arg(value_name = "ROOT")]
        root: Option<PathBuf>,

        /// Skip any interactive prompts
        #[arg(long)]
        non_interactive: bool,
    },

    /// Convert legacy script files to .rotom/.json format
    Convert {
        /// Project root (defaults to current directory or nearest rotom.toml ancestor)
        #[arg(value_name = "ROOT")]
        root: Option<PathBuf>,

        /// Preview conversions without writing files
        #[arg(long)]
        dry_run: bool,

        /// No prompts
        #[arg(long)]
        non_interactive: bool,
    },

    /// Decode binary text archives into chatot JSON files
    TextDecode {
        /// Directory containing binary text archives
        binary_dir: PathBuf,

        /// Directory to write decoded .json files
        output_dir: PathBuf,
    },

    /// Encode chatot JSON files into binary text archives
    TextEncode {
        /// Directory containing .json text sources
        source_dir: PathBuf,

        /// Directory to write encoded binary archives
        output_dir: PathBuf,
    },
}

fn main() {
    let cli = Cli::parse();

    match &cli.command {
        Commands::Compile {
            database,
            input,
            output,
            decomp_root,
            json,
            force,
            depfile,
            verbose,
        } => handle_compile_command(
            database.as_deref(),
            input.as_deref(),
            output.as_deref(),
            decomp_root.as_deref(),
            *json,
            *force,
            depfile.as_deref(),
            *verbose,
        ),
        Commands::Decompile {
            database,
            input,
            output,
            verbose,
            files,
        } => handle_decompile_command(
            database.as_deref(),
            input.as_deref(),
            output.as_deref(),
            *verbose,
            files,
        ),
        Commands::Init {
            root,
            non_interactive,
        } => handle_init_command(root.as_deref(), *non_interactive),
        Commands::Convert {
            root,
            dry_run,
            non_interactive,
        } => handle_convert_command(root.as_deref(), *dry_run, *non_interactive),
        Commands::TextDecode {
            binary_dir,
            output_dir,
        } => {
            if let Err(error) = uxie::decode_text_archives(binary_dir, output_dir) {
                eprintln!("Text decode failed: {error}");
                std::process::exit(1);
            }
            println!(
                "Decoded text archives from {} to {}",
                binary_dir.display(),
                output_dir.display()
            );
        }
        Commands::TextEncode {
            source_dir,
            output_dir,
        } => {
            if let Err(error) = uxie::encode_text_archives(source_dir, output_dir) {
                eprintln!("Text encode failed: {error}");
                std::process::exit(1);
            }
            println!(
                "Encoded text archives from {} to {}",
                source_dir.display(),
                output_dir.display()
            );
        }
    }
}

fn handle_compile_command(
    database: Option<&std::path::Path>,
    input: Option<&std::path::Path>,
    output: Option<&std::path::Path>,
    decomp_root: Option<&std::path::Path>,
    json: bool,
    force: bool,
    depfile: Option<&std::path::Path>,
    verbose: bool,
) {
    let start = std::time::Instant::now();
    let result = if database.is_none() && input.is_none() {
        if decomp_root.is_some() {
            Err(ProjectError::UnsupportedProjectCompileArgs)
        } else {
            compile_project_mode(output, force, depfile).and_then(|result| {
                report_compile_result(&result, json, verbose, Some(start.elapsed()))
                    .map_err(ProjectError::from)?;
                if result.is_success() {
                    Ok(())
                } else {
                    Err(ProjectError::CompileFailures {
                        count: result.failures.len(),
                    })
                }
            })
        }
    } else {
        let database = database.ok_or(ProjectError::MissingCompileArgs);
        let input = input.ok_or(ProjectError::MissingCompileArgs);
        match (database, input) {
            (Ok(database), Ok(input)) => {
                compile(database, input, output, decomp_root, json, Some(start))
                    .map_err(ProjectError::from)
            }
            (Err(error), _) | (_, Err(error)) => Err(error),
        }
    };

    if let Err(error) = result {
        // --json already reports per-file failures on stdout; other errors go to stderr to keep it JSON.
        if !json || !matches!(error, ProjectError::CompileFailures { .. }) {
            eprintln!("Compilation failed: {}", error);
        }
        std::process::exit(1);
    }
}

fn handle_decompile_command(
    database: Option<&std::path::Path>,
    input: Option<&std::path::Path>,
    output: Option<&std::path::Path>,
    verbose: bool,
    files: &[PathBuf],
) {
    let start = std::time::Instant::now();
    let result = if database.is_none() && input.is_none() {
        if output.is_some() {
            Err(ProjectError::UnsupportedProjectDecompileArgs)
        } else {
            decompile_project_mode(files).and_then(|result| {
                report_decompile_result(&result, verbose, Some(start.elapsed()));
                if result.is_success() {
                    Ok(())
                } else {
                    Err(ProjectError::DecompileFailures {
                        count: result.failures.len(),
                    })
                }
            })
        }
    } else {
        let database = database.ok_or(ProjectError::MissingDecompileArgs);
        let input = input.ok_or(ProjectError::MissingDecompileArgs);
        match (database, input) {
            (Ok(database), Ok(input)) => {
                decompile(database, input, output, verbose).map_err(ProjectError::from)
            }
            (Err(error), _) | (_, Err(error)) => Err(error),
        }
    };

    if let Err(error) = result {
        eprintln!("Decompilation failed: {}", error);
        std::process::exit(1);
    }
}

fn handle_init_command(root: Option<&std::path::Path>, non_interactive: bool) {
    match init_mode(root, non_interactive) {
        Ok(report) => {
            println!("Init successful.");

            if report.used_embedded_database {
                println!(
                    "Used baked-in database snapshot because the latest release download was unavailable."
                );
            }

            if !report.reused_paths.is_empty() {
                println!("Reused existing: {}.", report.reused_paths.join(", "));
            }

            if report.patched_build {
                println!(
                    "Changed the project's build files to compile .rotom scripts. `rotom` has to be on your PATH when you build."
                );
            }

            if report.converted_files > 0 {
                println!("Converted {} file(s) to .rotom.", report.converted_files);
            } else if report.convertible_files_detected > 0 {
                println!(
                    "Detected {} convertible file(s). Run `rotom convert` to convert them.",
                    report.convertible_files_detected
                );
            }
        }
        Err(error) => {
            eprintln!("Init failed: {}", error);
            std::process::exit(1);
        }
    }
}

fn handle_convert_command(root: Option<&std::path::Path>, dry_run: bool, non_interactive: bool) {
    let options = ConvertOptions {
        dry_run,
        non_interactive,
    };
    match convert_mode(root, options) {
        Ok(report) => {
            if dry_run {
                println!("Planned {} conversion(s):", report.plans.len());
                for plan in &report.plans {
                    println!(
                        "  {} -> {} (backup: {})",
                        plan.input.display(),
                        plan.output.display(),
                        plan.backup.display()
                    );
                }
                return;
            }

            println!("Converted {} file(s).", report.converted);
            if let Some(backup_dir) = report.backup_dir {
                println!("Backups written to {}.", backup_dir.display());
            }
        }
        Err(error) => {
            eprintln!("Convert failed: {}", error);
            std::process::exit(1);
        }
    }
}

fn compile(
    db_path: &std::path::Path,
    input: &std::path::Path,
    output: Option<&std::path::Path>,
    decomp_root: Option<&std::path::Path>,
    json: bool,
    start: Option<std::time::Instant>,
) -> Result<(), CompileError> {
    let start_total = start.unwrap_or_else(std::time::Instant::now);
    if !json {
        println!("Loading database from: {}", db_path.display());
    }
    let db = Arc::new(DatabaseV2::load(db_path)?);
    if !json {
        println!(
            "Loaded {} commands for {}",
            db.commands.len(),
            db.meta.version
        );

        // Auto-detect game family from database version
        if let Some(family) = game_family_from_hint(&db.meta.version) {
            println!("Detected game family: {}", family.display_name());
        }
    }

    let mut constants = ConstantDb::new();
    let const_count = constants.load_from_db(&db);

    if let Some(db_dir) = db_path.parent() {
        let dir_count = constants.load_directory(db_dir)?;
        if !json && dir_count > 0 {
            println!(
                "Loaded {} additional constants from {}",
                dir_count,
                db_dir.display()
            );
        }
    }

    if !json {
        println!("Loaded {} built-in constants", const_count);
    }

    // Load constants from decomp project if specified
    if let Some(decomp) = decomp_root {
        if !json {
            println!(
                "\nLoading constants from decomp project: {}",
                decomp.display()
            );
        }
        let decomp_count = constants.load_decomp_project(decomp)?;
        if !json {
            println!("Loaded {} constants from decomp project", decomp_count);
        }
    }

    // Determine output path
    let output_path = match output {
        Some(path) => path.to_path_buf(),
        None => {
            if input.is_dir() {
                // Default to same directory for directory input
                input.to_path_buf()
            } else {
                // Default to .bin extension for single file
                input.with_extension("bin")
            }
        }
    };

    if !json {
        println!("\nCompiling: {}", input.display());
        println!("Output to: {}", output_path.display());
    }

    let project = find_project_root(input).and_then(|root| {
        let config = load_config(&root).ok()?;
        let workspace = uxie::Workspace::open(&root).ok().map(Arc::new);
        Some(Arc::new(rotom::ProjectContext::from_parts(
            root,
            config,
            Arc::clone(&db),
            constants.clone(),
            workspace,
        )))
    });
    let context = project.as_deref().map_or(
        CompileContext::Standalone {
            db: &db,
            constants: &constants,
        },
        CompileContext::Project,
    );
    let result = compile_path(input, &output_path, context)?;

    report_compile_result(&result, json, false, Some(start_total.elapsed()))?;

    if result.is_success() {
        Ok(())
    } else {
        // Exit non-zero on any failure; JSON consumers still get the full report above.
        Err(CompileError::Io {
            message: format!("{} file(s) failed to compile", result.failures.len()),
        })
    }
}

fn decompile(
    db_path: &std::path::Path,
    input: &std::path::Path,
    output: Option<&std::path::Path>,
    verbose: bool,
) -> Result<(), rotom::decompiler::decomp_error::DecompileError> {
    println!("Loading database from: {}", db_path.display());
    let db = DatabaseV2::load(db_path).map_err(|e| {
        rotom::decompiler::decomp_error::DecompileError::Io {
            message: format!("Failed to load database: {}", e),
        }
    })?;
    println!(
        "Loaded {} commands for {}",
        db.commands.len(),
        db.meta.version
    );

    let mut constants = rotom::ConstantDb::new();
    constants.load_from_db(&db);
    if let Some(db_dir) = db_path.parent() {
        let _ = constants.load_directory(db_dir);
    }

    let output_path = match output {
        Some(path) => path.to_path_buf(),
        None => {
            if input.is_dir() {
                input.to_path_buf()
            } else {
                input
                    .parent()
                    .map(std::path::Path::to_path_buf)
                    .unwrap_or_default()
            }
        }
    };

    println!("\nDecompiling: {}", input.display());
    let start = std::time::Instant::now();

    let progress = if input.is_dir() {
        let files = std::fs::read_dir(input)
            .map_err(|e| rotom::decompiler::decomp_error::DecompileError::Io {
                message: format!("Failed to read input directory: {}", e),
            })?
            .flatten()
            .filter(|entry| {
                let path = entry.path();
                path.is_file()
                    && path.extension().is_none_or(|ext| {
                        ext.to_str().is_some_and(|s| s.eq_ignore_ascii_case("bin"))
                    })
            })
            .count();
        if files > 1 {
            let p = rotom::CompileProgress::new(files);
            p.spawn_printer("Decompiling");
            Some(p)
        } else {
            None
        }
    } else {
        None
    };

    let result = decompile_path(
        input,
        &output_path,
        &db,
        Some(&constants),
        progress.as_ref(),
    )?;
    report_decompile_result(&result, verbose, Some(start.elapsed()));

    if result.is_success() {
        Ok(())
    } else {
        Err(rotom::decompiler::decomp_error::DecompileError::Io {
            message: format!("{} file(s) failed to decompile", result.failures.len()),
        })
    }
}

fn report_compile_result(
    result: &rotom::BatchCompileResult,
    json: bool,
    verbose: bool,
    elapsed: Option<std::time::Duration>,
) -> Result<(), CompileError> {
    if json {
        let json_output =
            serde_json::to_string_pretty(result).map_err(|e| CompileError::Database {
                message: e.to_string(),
            })?;
        println!("{}", json_output);
        return Ok(());
    }

    if verbose {
        for success in &result.successes {
            println!(
                "  ✓ {} -> {} ({} bytes)",
                success.input.display(),
                success.output.display(),
                success.size
            );
        }
    }

    for success in &result.successes {
        let filename = success
            .input
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        for warning in &success.warnings {
            if success.source.is_empty() {
                eprintln!("  ⚠ {}: {}", filename, warning.message());
            } else {
                print_warning(&filename, &success.source, warning);
            }
        }
    }

    for failure in &result.failures {
        let filename = failure
            .path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        if failure.source.is_empty() {
            eprintln!("  ✗ {}: {}", filename, failure.error);
        } else {
            print_error(&filename, &failure.source, &failure.error);
        }
    }

    let time_str = elapsed
        .map(|d| format!(" in {}ms", d.as_millis()))
        .unwrap_or_default();
    println!(
        "Done: {}/{} files compiled{}",
        result.successes.len(),
        result.total(),
        time_str
    );
    Ok(())
}

fn report_decompile_result(
    result: &rotom::BatchDecompileResult,
    verbose: bool,
    elapsed: Option<std::time::Duration>,
) {
    if verbose {
        for success in &result.successes {
            println!(
                "  ✓ {} -> {} ({} bytes)",
                success.input.display(),
                success.output.display(),
                success.size
            );
        }
    }

    for failure in &result.failures {
        let filename = failure
            .path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        eprintln!("  ✗ {}: {}", filename, failure.error);
    }

    let time_str = elapsed
        .map(|d| format!(" in {}ms", d.as_millis()))
        .unwrap_or_default();
    println!(
        "Done: {}/{} files decompiled{}",
        result.successes.len(),
        result.total(),
        time_str
    );
}

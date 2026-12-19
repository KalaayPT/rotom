use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use zip::write::SimpleFileOptions;

/// The scrcmd-database submodule, pinned to the commit rotom is tested against.
const DATABASE_DIR: &str = "scrcmd-database";

fn main() -> io::Result<()> {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={DATABASE_DIR}");

    // Package the same files as the scrcmd-database release zip.
    let mut files = Vec::new();
    collect_v2_files(Path::new(DATABASE_DIR), &mut files)?;
    files.sort();
    if files.is_empty() {
        return Err(io::Error::other(format!(
            "no *_v2.json files in {DATABASE_DIR}; run `git submodule update --init`"
        )));
    }

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR should be set"));
    let mut zip = zip::ZipWriter::new(File::create(out_dir.join("embedded-command-database.zip"))?);
    for path in files {
        let name = path
            .strip_prefix(DATABASE_DIR)
            .expect("collected under DATABASE_DIR")
            .to_string_lossy()
            .replace('\\', "/");
        zip.start_file(name, SimpleFileOptions::default())
            .map_err(io::Error::other)?;
        zip.write_all(&fs::read(&path)?)?;
    }
    zip.finish().map_err(io::Error::other)?;

    Ok(())
}

fn collect_v2_files(dir: &Path, files: &mut Vec<PathBuf>) -> io::Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        // The same exclusions as the release workflow: `dist` holds its packaging output.
        if path
            .file_name()
            .is_some_and(|name| name == ".git" || name == "dist")
        {
            continue;
        }
        if path.is_dir() {
            collect_v2_files(&path, files)?;
        } else if path.to_string_lossy().ends_with("_v2.json") {
            files.push(path);
        }
    }
    Ok(())
}

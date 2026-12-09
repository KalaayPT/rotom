//! Paths to the real-project fixtures that rotom's tests prepare under
//! `tests/fixtures/` in the repository root.

use std::path::{Path, PathBuf};

/// Return the fixture at `relative` under rotom's `tests/fixtures/`, such as
/// `decomp/pokeplatinum` or `dspre/pt_DSPRE_contents`.
///
/// Returns `None` and prints why `context` was skipped when the fixture is missing.
#[doc(hidden)]
pub fn fixture_path(relative: &str, context: &str) -> Option<PathBuf> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../tests/fixtures")
        .join(relative);
    if !path.exists() {
        eprintln!(
            "Skipping {}: fixture {} is missing",
            context,
            path.display()
        );
        return None;
    }

    Some(path)
}

/// Return the first of `relative_candidates` that exists inside the fixture `fixture`.
///
/// Returns `None` and prints why `context` was skipped when the fixture or all
/// candidates are missing.
#[doc(hidden)]
pub fn fixture_file(fixture: &str, relative_candidates: &[&str], context: &str) -> Option<PathBuf> {
    let root = fixture_path(fixture, context)?;
    for rel in relative_candidates {
        let candidate = root.join(rel);
        if candidate.exists() {
            return Some(candidate);
        }
    }

    eprintln!(
        "Skipping {}: none of the expected files exist under {} (checked: {})",
        context,
        root.display(),
        relative_candidates.join(", ")
    );
    None
}

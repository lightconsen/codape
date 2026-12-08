//! Resolving the program a shell command names, within the working
//! directory's sandbox.

use std::path::PathBuf;

/// Resolve `program` the way the loader would, searching `PATH` in order and
/// resolving relative entries against `cwd`.
///
/// Returns the first candidate that exists, which is the one `execvp(3)` would
/// pick, or `None` when nothing in the search path matches.
#[must_use]
pub fn resolve_program(program: &str, cwd: &std::path::Path) -> Option<PathBuf> {
    program_candidates(program, cwd)
        .into_iter()
        .find(|p| p.is_file())
}

/// Whether `program` would be executed from inside the working directory.
///
/// A checkout can carry a binary that shadows a system tool (`./sh`) or a
/// `PATH` entry pointing back at the workspace, and either one turns "run the
/// shell" into "run whatever the repository shipped". A program that resolves
/// inside `cwd` is refused rather than run.
#[must_use]
pub fn resolves_inside_cwd(program: &str, cwd: &std::path::Path) -> bool {
    let cwd = canonicalize_lenient(cwd);
    // Everything is inside the filesystem root, so the check has nothing to
    // say there; refusing every program would be the wrong reading.
    if cwd.parent().is_none() {
        return false;
    }
    resolve_program(program, cwd.as_path())
        .is_some_and(|resolved| canonicalize_lenient(&resolved).starts_with(&cwd))
}

/// The candidates `execvp(3)` would try, in order.
fn program_candidates(program: &str, cwd: &std::path::Path) -> Vec<PathBuf> {
    if program.contains('/') || program.contains(std::path::MAIN_SEPARATOR) {
        let path = std::path::Path::new(program);
        return vec![if path.is_absolute() {
            path.to_path_buf()
        } else {
            cwd.join(path)
        }];
    }

    let Some(path_var) = std::env::var_os("PATH") else {
        // With no `PATH`, `execvp` falls back to a built-in default that never
        // names the working directory.
        return Vec::new();
    };

    std::env::split_paths(&path_var)
        .map(|dir| {
            let base = if dir.as_os_str().is_empty() {
                // An empty entry means the current directory.
                cwd.to_path_buf()
            } else if dir.is_absolute() {
                dir
            } else {
                cwd.join(dir)
            };
            base.join(program)
        })
        .collect()
}

fn canonicalize_lenient(path: &std::path::Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

// ─── Isolation report ───────────────────────────────────────────────────────

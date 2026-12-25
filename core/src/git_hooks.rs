//! Keeps the hooks that Git runs on the host out of the agent's reach, also where symlinks lead to them.
use crate::git_includes::{Configuration, Route, protect_file, real_path};
use crate::git_protection::is_inside;
use crate::sandbox::absolute;
use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// Makes hooks directories read-only where the agent could write to them, along with files elsewhere that a
/// hook is a symlink to. Fails when the agent could still change what Git runs. Files that a hook calls by
/// itself are not considered.
pub(crate) fn protect(
    configurations: &[Configuration],
    writable: &[PathBuf],
    read_only: &mut HashSet<PathBuf>,
) -> Result<(), String> {
    let writable: Vec<PathBuf> = writable.iter().map(|path| real_path(path)).collect();
    for directory in configurations.iter().map(|config| &config.hooks) {
        let named = |kind: &str, path: &Path, reason: String| {
            format!(
                "unsupported Git {kind} {}: {reason}",
                absolute(path).display()
            )
        };
        protect_directory(directory, &writable, read_only)
            .map_err(|reason| named("hooks directory", directory, reason))?;
        let hooks = linked_hooks(directory)
            .map_err(|reason| named("hooks directory", directory, reason))?;
        for hook in hooks {
            protect_file(&hook, &writable, read_only)
                .map_err(|reason| named("hook", &hook, reason))?;
        }
    }
    Ok(())
}

fn protect_directory(
    path: &Path,
    writable: &[PathBuf],
    read_only: &mut HashSet<PathBuf>,
) -> Result<(), String> {
    let route = Route::to(path)?;
    let directory = &route.end;
    let exposed = is_inside(directory, writable) && !is_inside(directory, read_only.iter());
    if exposed {
        if let Some(inner) = writable.iter().find(|path| path.starts_with(directory)) {
            return Err(format!(
                "it contains {}, which the agent may change; use a separate directory for hooks",
                inner.display()
            ));
        }
        read_only.insert(directory.clone());
    }
    route.require_fixed(writable, read_only)?;
    if exposed {
        // Otherwise the agent could create the directory and fill it.
        std::fs::create_dir_all(directory)
            .map_err(|e| format!("{} is not usable as a directory: {e}", directory.display()))?;
    }
    Ok(())
}

/// Hooks that are symlinks. Git reads the others from the directory itself.
pub(crate) fn linked_hooks(directory: &Path) -> Result<Vec<PathBuf>, String> {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        // `core.hooksPath` is often set to `/dev/null` to turn hooks off.
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(Vec::new());
        }
        Err(e) => return Err(format!("cannot list it: {e}")),
    };
    let failed = |e: std::io::Error| format!("cannot list it: {e}");
    let mut hooks = Vec::new();
    for entry in entries {
        let entry = entry.map_err(failed)?;
        let linked = entry.file_type().map_err(failed)?.is_symlink();
        if linked && entry.file_name().to_str().is_some_and(is_hook_name) {
            hooks.push(entry.path());
        }
    }
    Ok(hooks)
}

/// Whether Git could run a file of this name. The pattern covers every hook so far without listing them, and
/// leaves out samples, helper scripts, and notes. Case is ignored because some file systems do.
fn is_hook_name(name: &str) -> bool {
    name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

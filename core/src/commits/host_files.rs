//! Finds the files of a repository that Git on the host runs or takes settings from.
//!
//! They are often read-only for the agent, but that is not enough: with a linked worktree, the file that Git uses can
//! be in another checkout, which the agent does not have. A commit still reaches it, as soon as that checkout gets it.
use crate::git_hooks::linked_hooks;
use crate::git_includes::{self, Configuration, Route, real_path};
use crate::git_protection::git;
use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

/// Paths relative to the top of a checkout, for the repository that has a checkout at `root`. `known` are the
/// configurations that have been read already.
pub(crate) async fn find(
    root: &Path,
    known: &[Configuration],
) -> Result<BTreeSet<PathBuf>, String> {
    let checkouts = checkouts(root).await?;
    let mut used = HashSet::new();
    for configuration in known {
        collect(configuration, &mut used)?;
    }
    if known.iter().any(|known| known.varies) {
        for other in checkouts.iter().filter(|other| *other != root) {
            // A checkout that was deleted without telling Git is still listed.
            if other.is_dir() {
                collect(&git_includes::read(other).await?, &mut used)?;
            }
        }
    }
    let mut files = BTreeSet::new();
    for checkout in &checkouts {
        let inside = used.iter();
        let inside = inside.filter_map(|path| path.strip_prefix(checkout).ok());
        // Git never tracks anything called `.git`.
        let tracked = inside.filter(|path| !path.starts_with(".git"));
        files.extend(tracked.map(Path::to_owned));
    }
    Ok(files)
}

/// The top directory of every checkout of the repository.
async fn checkouts(root: &Path) -> Result<Vec<PathBuf>, String> {
    // The option `-z` would need Git 2.36.
    let listing = git(root, &["worktree", "list", "--porcelain"]).await?;
    // For a submodule, Git lists the Git directory instead of the checkout.
    let mut checkouts = vec![root.to_owned()];
    for record in listing.split("\n\n") {
        // A bare repository is listed too, but has no files.
        if record.lines().any(|line| line == "bare") {
            continue;
        }
        let path = record
            .lines()
            .find_map(|line| line.strip_prefix("worktree "));
        checkouts.extend(path.map(|path| real_path(Path::new(path))));
    }
    Ok(checkouts)
}

/// Adds everything that decides which hooks and settings apply.
fn collect(configuration: &Configuration, used: &mut HashSet<PathBuf>) -> Result<(), String> {
    let hooks = linked_hooks(&configuration.hooks)?;
    let hooks = hooks.iter().chain([&configuration.hooks]);
    for path in configuration.paths().chain(hooks) {
        used.extend(Route::to(path)?.replaceable_parts());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn protected(root: &Path) -> Vec<String> {
        let known = [git_includes::read(root).await.unwrap()];
        let files = find(root, &known).await.unwrap();
        let files = files.iter().map(|path| path.to_string_lossy().into_owned());
        // The developer's own configuration may be part of the result, but never inside the test's repository.
        files.collect()
    }

    #[tokio::test]
    async fn files_of_every_checkout_are_found_from_each_of_them() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().canonicalize().unwrap().join("main");
        let tree = main.with_file_name("tree");
        std::fs::create_dir_all(main.join("scripts")).unwrap();
        let commit = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
        let commit = [&commit[..], &["commit", "-q", "--allow-empty", "-m", "x"]].concat();
        for args in [
            &["init", "-q"][..],
            &commit,
            &["worktree", "add", "-q", "../tree"],
        ] {
            git(&main, args).await.unwrap();
        }
        for checkout in [&main, &tree] {
            assert_eq!(protected(checkout).await, [""; 0]);
        }
        std::os::unix::fs::symlink("../../link", main.join(".git/hooks/pre-commit")).unwrap();
        std::os::unix::fs::symlink("scripts/check", main.join("link")).unwrap();
        git(&main, &["config", "include.path", "../settings"])
            .await
            .unwrap();
        for checkout in [&main, &tree] {
            assert_eq!(
                protected(checkout).await,
                ["link", "scripts/check", "settings"]
            );
        }
        let hooks = tree.join("shared-hooks");
        git(
            &main,
            &["config", "core.hooksPath", hooks.to_str().unwrap()],
        )
        .await
        .unwrap();
        for checkout in [&main, &tree] {
            assert_eq!(protected(checkout).await, ["settings", "shared-hooks"]);
        }
        // Only the main checkout uses these hooks.
        for args in [
            &["config", "--unset", "core.hooksPath"][..],
            &["config", "extensions.worktreeConfig", "true"],
            &["config", "--worktree", "core.hooksPath", "own-hooks"],
        ] {
            git(&main, args).await.unwrap();
        }
        let found = protected(&tree).await;
        assert!(found.contains(&"own-hooks".to_owned()), "{found:?}");
        // A checkout that is gone does not matter.
        std::fs::remove_dir_all(&tree).unwrap();
        protected(&main).await;
    }
}

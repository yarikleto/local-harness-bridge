//! Keeps an agent from changing Git state that the host later executes: configuration, hooks, and submodules.
use crate::commits::{Checkout, host_files};
use crate::git_hooks;
use crate::git_includes::{self, Configuration, Route, real_path};
use crate::mounts;
use crate::nested_repositories::{self, NestedRepository};
use crate::sandbox::absolute;
use std::collections::{BTreeSet, HashSet};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;
use tokio::process::Command;
use tokio::time::timeout;

/// Variables that redirect Git to another repository when hooks export them.
pub(crate) const REDIRECT_VARS: [&str; 7] = [
    "GIT_DIR",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_WORK_TREE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_PREFIX",
];

/// Keeps Git from fetching missing objects, because a transport can be a command from the repository's configuration.
/// Versions before 2.45 do not know the first variable. The empty list in the second one allows no transport.
pub(crate) const NO_FETCHES: [(&str, &str); 2] =
    [("GIT_NO_LAZY_FETCH", "1"), ("GIT_ALLOW_PROTOCOL", "")];

pub(crate) const LIST_INDEX: [&str; 3] = ["ls-files", "--stage", "-z"];

/// What the agent can reach in one run.
pub(crate) struct AgentAccess<'a> {
    pub workspaces: &'a [String],
    /// Host paths mounted writable regardless of the permission level.
    pub extra_mounts: &'a [String],
    pub scratch: &'a Path,
    pub writable_workspaces: bool,
    /// Lets the agent commit in the workspaces through private Git directories; see `commits`.
    pub allow_commits: bool,
    /// Directories with a `.git` entry in what the agent can write, as `RepositoryWatch` found them.
    pub existing_repositories: &'a [PathBuf],
}

#[derive(Default)]
pub(crate) struct GitMounts {
    /// Whether a workspace belongs to a checkout.
    pub has_checkout: bool,
    /// Git directories, and `.git` files that lead to them, outside the workspace that its checkout needs.
    pub metadata: HashSet<PathBuf>,
    pub read_only: HashSet<PathBuf>,
    /// Checkouts inside a read-only Git directory, such as worktrees in a bare repository. The agent may edit them.
    pub reopened: Vec<PathBuf>,
    /// Checkouts whose Git directory is replaced by a private one, and therefore absent from `read_only`.
    pub commit_checkouts: Vec<Checkout>,
}

struct Repository {
    root: PathBuf,
    /// Git directory shared by every worktree.
    common: PathBuf,
    /// Git directory of this checkout; equals `common` outside linked worktrees.
    private: PathBuf,
}

impl Repository {
    /// `directories` are all that the agent can write.
    fn checkout(&self, directories: &[PathBuf]) -> Checkout {
        let whole = is_inside(&self.root, directories);
        let visible = directories
            .iter()
            .filter(|directory| directory.is_dir())
            .filter_map(|directory| Some(directory.strip_prefix(&self.root).ok()?.to_owned()));
        Checkout {
            root: self.root.clone(),
            common: self.common.clone(),
            git_dir: self.private.clone(),
            visible: (!whole).then(|| visible.collect()),
            protected: Vec::new(),
        }
    }
}

/// Finds the Git paths each reachable repository needs protected, including existing submodules and other nested
/// repositories.
pub(crate) async fn plan(access: &AgentAccess<'_>) -> Result<GitMounts, String> {
    let mut mounts = GitMounts::default();
    let mut writable: Vec<PathBuf> = access.extra_mounts.iter().map(absolute).collect();
    writable.push(absolute(access.scratch));
    if access.writable_workspaces {
        writable.extend(access.workspaces.iter().map(absolute));
    }
    let agent_directories = writable.clone();
    let mut pending = Vec::new();
    for workspace in access.workspaces {
        let workspace = absolute(workspace);
        let Some(repository) = discover(&workspace).await? else {
            continue;
        };
        mounts.has_checkout = true;
        // A linked worktree or a submodule has a file here, which a workspace further down does not contain.
        let marker = repository.root.join(".git");
        if marker.is_file() {
            mounts.metadata.insert(marker);
        }
        if access.writable_workspaces && access.allow_commits {
            // Submodules keep their Git directories in here, and the container needs to find them.
            writable.push(repository.private.clone());
            mounts
                .commit_checkouts
                .push(repository.checkout(&agent_directories));
        } else if !repository.common.starts_with(&workspace) {
            mounts.metadata.insert(repository.common.clone());
        }
        pending.push(repository);
    }
    for mount in access.extra_mounts.iter().map(absolute) {
        if mount.is_dir() {
            pending.extend(discover(&mount).await?);
        }
    }
    let mut inspected = HashSet::new();
    let mut configurations = Vec::new();
    let mut nested: BTreeSet<PathBuf> = access.existing_repositories.iter().cloned().collect();
    while let Some(repository) = pending.pop() {
        if !inspected.insert(repository.root.clone()) {
            continue;
        }
        let config = git_includes::read(&repository.root).await?;
        for path in protected_paths(&repository, &config, &writable)? {
            mounts.read_only.insert(path);
        }
        configurations.push(config);
        let submodules = submodule_paths(&repository.root).await?;
        nested.extend(protect_submodules(submodules, &writable, &mut mounts)?);
    }
    let nested = read_nested(nested, inspected, &writable, &mut mounts).await?;
    protect_entries(&nested, &writable, &mut mounts)?;
    let contents = nested.into_iter().filter_map(|nested| nested.contents);
    configurations.extend(contents.map(|contents| contents.configuration));
    git_includes::protect(&configurations, &writable, &mut mounts.read_only)?;
    git_hooks::protect(&configurations, &writable, &mut mounts.read_only)?;
    if !mounts.read_only.is_empty() {
        for path in access.extra_mounts {
            reject_symlink(&absolute(path))?;
        }
    }
    let mut replaced = HashSet::new();
    mounts
        .commit_checkouts
        .retain(|checkout| replaced.insert(checkout.git_dir.clone()));
    mounts.read_only.retain(|path| !replaced.contains(path));
    for checkout in &mut mounts.commit_checkouts {
        let inside = mounts.read_only.iter();
        let inside = inside.filter_map(|path| path.strip_prefix(&checkout.root).ok());
        let mut protected = host_files::find(&checkout.root, &configurations).await?;
        protected.extend(inside.map(Path::to_owned));
        checkout.protected = protected.into_iter().collect();
    }
    Ok(mounts)
}

/// Reads nested repositories and the submodules in them. `known` are directories that the caller protects itself.
async fn read_nested(
    mut found: BTreeSet<PathBuf>,
    mut known: HashSet<PathBuf>,
    writable: &[PathBuf],
    mounts: &mut GitMounts,
) -> Result<Vec<NestedRepository>, String> {
    let mut repositories = Vec::new();
    loop {
        found.retain(|directory| known.insert(directory.clone()));
        // Each one needs a mount for itself and one for its Git directory.
        mounts::check_limit(2 * (repositories.len() + found.len()))?;
        if found.is_empty() {
            return Ok(repositories);
        }
        let read = nested_repositories::read_all(std::mem::take(&mut found)).await?;
        for contents in read.iter().filter_map(|nested| nested.contents.as_ref()) {
            let submodules = contents.submodules.iter().cloned();
            found.extend(protect_submodules(submodules, writable, mounts)?);
        }
        repositories.extend(read);
    }
}

/// Makes nested repositories stay what they are: their `.git` entries, and the Git directories these lead to.
fn protect_entries(
    repositories: &[NestedRepository],
    writable: &[PathBuf],
    mounts: &mut GitMounts,
) -> Result<(), String> {
    let writable: Vec<PathBuf> = writable.iter().map(|path| real_path(path)).collect();
    let mut stores = HashSet::new();
    let mut routes = Vec::new();
    for repository in repositories {
        let marker = &repository.marker;
        reject_symlink(marker)?;
        mounts.read_only.insert(marker.clone());
        for directory in &repository.git_directories {
            let route = Route::to(directory)?;
            // `RepositoryWatch` reports a Git directory that is created only during the run.
            if route.end.exists() {
                if is_inside(&route.end, &writable) {
                    mounts.read_only.insert(route.end.clone());
                    stores.insert(route.end.clone());
                }
                routes.push((marker, route));
            }
        }
    }
    let directories = repositories
        .iter()
        .filter_map(|repository| repository.marker.parent());
    let inside =
        directories.filter(|directory| directory.ancestors().any(|above| stores.contains(above)));
    mounts.reopened.extend(inside.map(Path::to_owned));
    for (marker, route) in routes {
        let fixed = route.require_fixed(&writable, &mounts.read_only);
        fixed.map_err(|reason| {
            format!(
                "unsupported Git directory of {}: {reason}",
                marker.display()
            )
        })?;
    }
    Ok(())
}

/// Submodules recorded in a checkout's index. Host `git status` runs Git inside each of these paths.
pub(crate) async fn submodule_paths(root: &Path) -> Result<Vec<PathBuf>, String> {
    let index = GitReader::discovering(root).bytes(&LIST_INDEX).await?;
    Ok(submodules_in(&index, root))
}

/// Reads the output of `LIST_INDEX`, which has to come from the top of the checkout.
pub(crate) fn submodules_in(index: &[u8], top: &Path) -> Vec<PathBuf> {
    index
        .split(|byte| *byte == 0)
        .filter(|entry| entry.starts_with(b"160000 "))
        .filter_map(|entry| entry.splitn(2, |byte| *byte == b'\t').nth(1))
        .map(|path| top.join(OsStr::from_bytes(path)))
        .collect()
}

/// Protects submodules without a repository, and returns the others.
fn protect_submodules(
    submodules: impl IntoIterator<Item = PathBuf>,
    writable: &[PathBuf],
    mounts: &mut GitMounts,
) -> Result<Vec<PathBuf>, String> {
    let mut repositories = Vec::new();
    for submodule in submodules {
        if !is_inside(&submodule, writable) {
            continue;
        }
        reject_symlink(&submodule)?;
        if std::fs::symlink_metadata(submodule.join(".git")).is_ok() {
            repositories.push(submodule);
        } else {
            // Git reads any repository placed at a submodule's path, so an empty one stays read-only.
            std::fs::create_dir_all(&submodule)
                .map_err(|e| format!("cannot create the submodule {}: {e}", submodule.display()))?;
            mounts.read_only.insert(submodule);
        }
    }
    Ok(repositories)
}

async fn discover(workspace: &Path) -> Result<Option<Repository>, String> {
    let root = match git(workspace, &["rev-parse", "--show-toplevel"]).await {
        Ok(root) => absolute(root),
        Err(problem)
            if !workspace.join(".git").exists() && problem.contains("not a git repository") =>
        {
            return Ok(None);
        }
        Err(problem) => {
            return Err(format!(
                "cannot discover Git protection for {}: {problem}",
                workspace.display()
            ));
        }
    };
    let common =
        absolute(workspace.join(git(workspace, &["rev-parse", "--git-common-dir"]).await?));
    let private =
        absolute(workspace.join(git(workspace, &["rev-parse", "--absolute-git-dir"]).await?));
    for path in [workspace, &root, &common, &private, &root.join(".git")] {
        reject_symlink(path)?;
    }
    Ok(Some(Repository {
        root,
        common,
        private,
    }))
}

fn protected_paths(
    repository: &Repository,
    config: &Configuration,
    writable: &[PathBuf],
) -> Result<Vec<PathBuf>, String> {
    let Repository {
        root,
        common,
        private,
    } = repository;
    for origin in config.files.iter().map(absolute) {
        if is_inside(&origin, writable) && !origin.starts_with(common) {
            return Err(format!(
                "unsupported exposed Git configuration: {}",
                origin.display()
            ));
        }
    }
    let mut targets = vec![root.join(".git"), common.clone(), private.clone()];
    targets.retain(|path| is_inside(path, writable));
    for path in &targets {
        reject_symlink(path)?;
    }
    Ok(targets)
}

pub(crate) fn is_inside<'a>(path: &Path, parents: impl IntoIterator<Item = &'a PathBuf>) -> bool {
    parents.into_iter().any(|parent| path.starts_with(parent))
}

/// Asks Git about a repository. An agent may have created it in an earlier run, so nothing in its configuration may
/// run a command: Git would start a file system monitor for the index, and fetch missing objects through a transport.
pub(crate) struct GitReader {
    /// Where Git starts.
    pub directory: PathBuf,
    /// Without one, Git looks for a repository in the directory and in those above it.
    entry: Option<PathBuf>,
}

impl GitReader {
    pub fn discovering(directory: &Path) -> Self {
        Self {
            directory: directory.to_owned(),
            entry: None,
        }
    }

    /// Uses exactly this `.git` entry, even if the repository belongs to another user, which Git otherwise refuses.
    pub fn of_entry(directory: PathBuf, entry: &Path) -> Self {
        Self {
            directory,
            entry: Some(entry.to_owned()),
        }
    }

    pub async fn text(&self, args: &[&str]) -> Result<String, String> {
        let answer = self.bytes(args).await?;
        Ok(String::from_utf8_lossy(&answer)
            .trim_end_matches('\n')
            .into())
    }

    async fn bytes(&self, args: &[&str]) -> Result<Vec<u8>, String> {
        let output = self.output(args).await?;
        if !output.status.success() {
            return Err(String::from_utf8_lossy(&output.stderr).trim().into());
        }
        Ok(output.stdout)
    }

    /// Fails only if Git could not be asked.
    pub async fn output(&self, args: &[&str]) -> Result<Output, String> {
        let mut command = Command::new("git");
        command
            .args(["-c", "core.fsmonitor=false", "-C"])
            .arg(&self.directory);
        if let Some(entry) = &self.entry {
            command.arg("--git-dir").arg(entry);
        }
        command
            .args(args)
            // `discover` matches Git's English messages.
            .env("LC_ALL", "C")
            .envs(NO_FETCHES)
            .stdin(Stdio::null())
            .kill_on_drop(true);
        // Git redirect variables exported by hooks must not change which repository is protected.
        for key in REDIRECT_VARS {
            command.env_remove(key);
        }
        timeout(Duration::from_secs(10), command.output())
            .await
            .map_err(|_| "Git discovery timed out".to_owned())?
            .map_err(|e| e.to_string())
    }
}

pub(crate) async fn git(directory: &Path, args: &[&str]) -> Result<String, String> {
    GitReader::discovering(directory).text(args).await
}

fn reject_symlink(path: &Path) -> Result<(), String> {
    let path = absolute(path);
    let mut existing = path.as_path();
    loop {
        match std::fs::symlink_metadata(existing) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(format!(
                        "unsupported Git protection symlink: {}; replace the link, or choose directories without it",
                        existing.display()
                    ));
                }
                let canonical = std::fs::canonicalize(existing).map_err(|e| e.to_string())?;
                if canonical != existing {
                    return Err(format!(
                        "unsupported Git protection symlink: {} is really {}; use that path",
                        existing.display(),
                        canonical.display()
                    ));
                }
                return Ok(());
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                existing = existing.parent().ok_or_else(|| error.to_string())?;
            }
            Err(error) => return Err(error.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repository_watch::RepositoryWatch;

    async fn repository(config: &[&str]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        git(&root, &["init", "-q"]).await.unwrap();
        if !config.is_empty() {
            git(&root, &[&["config"], config].concat()).await.unwrap();
        }
        (dir, root)
    }

    async fn plan_edit(root: &Path) -> GitMounts {
        try_plan(root).await.unwrap()
    }

    /// What a run with `edit` permission in `root` protects.
    async fn try_plan(root: &Path) -> Result<GitMounts, String> {
        let watch = RepositoryWatch::start(vec![root.to_owned()]).await;
        plan(&AgentAccess {
            workspaces: &[root.to_string_lossy().into_owned()],
            extra_mounts: &[],
            scratch: Path::new("/nonexistent-scratch"),
            writable_workspaces: true,
            allow_commits: false,
            existing_repositories: watch.existing(),
        })
        .await
    }

    #[tokio::test]
    async fn custom_hooks_inside_the_workspace_are_protected() {
        let (_dir, root) = repository(&["core.hooksPath", ".githooks"]).await;
        let mounts = plan_edit(&root).await;
        assert_eq!(
            mounts.read_only,
            HashSet::from([root.join(".git"), root.join(".githooks")])
        );
    }

    #[tokio::test]
    async fn submodules_without_their_git_directory_do_not_fail_the_run() {
        let (_dir, root) = repository(&[]).await;
        let entry = "160000,1111111111111111111111111111111111111111,module";
        git(&root, &["update-index", "--add", "--cacheinfo", entry])
            .await
            .unwrap();
        let marker = root.join("module/.git");
        std::fs::create_dir(root.join("module")).unwrap();
        std::fs::write(&marker, "gitdir: ../.git/modules/absent\n").unwrap();
        let mounts = plan_edit(&root).await;
        assert_eq!(mounts.read_only, HashSet::from([root.join(".git"), marker]));
    }

    /// Paths below `root` that become read-only for an agent that may edit it.
    async fn protected_in(root: &Path) -> Vec<String> {
        let mounts = plan_edit(root).await;
        let mut paths: Vec<String> = mounts
            .read_only
            .iter()
            .map(|path| path.strip_prefix(root).unwrap().to_str().unwrap().into())
            .collect();
        paths.sort();
        paths
    }

    fn plain_directory(directories: &[&str]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for directory in directories {
            std::fs::create_dir_all(root.join(directory)).unwrap();
        }
        (dir, root)
    }

    const IDENTITY: [&str; 4] = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];

    async fn commit(root: &Path) {
        let change = [
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "x",
            "--allow-empty",
        ];
        git(root, &[&IDENTITY[..], &change].concat()).await.unwrap();
    }

    #[tokio::test]
    async fn repositories_below_a_workspace_are_protected_wherever_their_git_directory_is() {
        let (_dir, root) = plain_directory(&["group/clone", "apart", "stores"]);
        git(&root, &["init", "-q", "group/clone"]).await.unwrap();
        git(
            &root,
            &["init", "-q", "--separate-git-dir", "stores/apart", "apart"],
        )
        .await
        .unwrap();
        commit(&root.join("group/clone")).await;
        git(
            &root.join("group/clone"),
            &["worktree", "add", "-q", "../../tree"],
        )
        .await
        .unwrap();
        // The usual layout for a bare repository with worktrees.
        git(&root, &["init", "-q", "--bare", "shared/.bare"])
            .await
            .unwrap();
        std::fs::write(root.join("shared/.git"), "gitdir: ./.bare\n").unwrap();
        let expected = [
            "apart/.git",
            "group/clone/.git",
            "group/clone/.git/worktrees/tree",
            "shared/.bare",
            "shared/.git",
            "stores/apart",
            "tree/.git",
        ];
        assert_eq!(protected_in(&root).await, expected);
        // The same inside a repository.
        git(&root, &["init", "-q"]).await.unwrap();
        assert_eq!(
            protected_in(&root).await,
            [&[".git"], &expected[..]].concat()
        );
    }

    #[tokio::test]
    async fn worktrees_inside_a_bare_repository_stay_writable() {
        let (_dir, root) = plain_directory(&[]);
        git(&root, &["init", "-q", "source"]).await.unwrap();
        commit(&root.join("source")).await;
        let bare = root.join("bare.git");
        std::fs::rename(root.join("source/.git"), &bare).unwrap();
        git(&bare, &["config", "core.bare", "true"]).await.unwrap();
        git(&bare, &["worktree", "add", "-q", "task"])
            .await
            .unwrap();
        let mounts = plan_edit(&root).await;
        for path in [bare.clone(), bare.join("task/.git")] {
            assert!(mounts.read_only.contains(&path), "{path:?}");
        }
        assert_eq!(mounts.reopened, [bare.join("task")]);
    }

    #[tokio::test]
    async fn settings_hooks_and_submodules_of_nested_repositories_are_protected_too() {
        let (_dir, root) = plain_directory(&["app/conf", "app/scripts", "app/vendor/ready"]);
        let app = root.join("app");
        git(&app, &["init", "-q"]).await.unwrap();
        for (file, content) in [
            ("conf/shared.inc", "[user]\n name = t\n"),
            ("scripts/check", ""),
        ] {
            std::fs::write(app.join(file), content).unwrap();
        }
        git(&app, &["config", "include.path", "../conf/shared.inc"])
            .await
            .unwrap();
        git(&app, &["config", "core.hooksPath", ".githooks"])
            .await
            .unwrap();
        std::fs::create_dir(app.join(".githooks")).unwrap();
        std::os::unix::fs::symlink("../scripts/check", app.join(".githooks/pre-commit")).unwrap();
        git(&app, &["init", "-q", "vendor/ready"]).await.unwrap();
        for module in ["vendor/ready", "vendor/empty"] {
            let entry = format!("160000,1111111111111111111111111111111111111111,{module}");
            git(&app, &["update-index", "--add", "--cacheinfo", &entry])
                .await
                .unwrap();
        }
        assert_eq!(
            protected_in(&root).await,
            [
                "app/.git",
                "app/.githooks",
                "app/conf/shared.inc",
                "app/scripts/check",
                "app/vendor/empty",
                "app/vendor/ready/.git",
            ]
        );
    }

    #[tokio::test]
    async fn damaged_repositories_are_protected_without_failing_the_run() {
        let (_dir, root) = plain_directory(&["empty/.git", "lost", "stale"]);
        std::fs::write(root.join("lost/.git"), "gitdir: ../stores/lost\n").unwrap();
        std::fs::write(root.join("stale/.git"), "not a pointer").unwrap();
        for name in ["headless", "misconfigured", "unindexed"] {
            git(&root, &["init", "-q", name]).await.unwrap();
        }
        std::fs::remove_file(root.join("headless/.git/HEAD")).unwrap();
        std::fs::write(root.join("misconfigured/.git/config"), "[core\n").unwrap();
        std::fs::write(root.join("unindexed/.git/index"), "link").unwrap();
        let expected = [
            "empty",
            "headless",
            "lost",
            "misconfigured",
            "stale",
            "unindexed",
        ];
        let expected = expected.map(|name| format!("{name}/.git"));
        assert_eq!(protected_in(&root).await, expected);
        // Git would find an intact repository further up instead of the damaged ones.
        git(&root, &["init", "-q"]).await.unwrap();
        let outer = [".git".to_owned()];
        assert_eq!(protected_in(&root).await, [&outer[..], &expected].concat());
    }

    #[tokio::test]
    async fn nested_repositories_that_the_agent_could_redirect_are_refused_with_advice() {
        let (_dir, root) = plain_directory(&["linked", "stores", "redirected"]);
        git(&root, &["init", "-q", "--bare", "stores/real"])
            .await
            .unwrap();
        std::os::unix::fs::symlink("../stores/real", root.join("linked/.git")).unwrap();
        let refusal = |problem: Result<GitMounts, String>| problem.err().unwrap();
        let problem = refusal(try_plan(&root).await);
        assert!(
            problem.contains("linked/.git; replace the link"),
            "{problem}"
        );
        std::fs::remove_dir_all(root.join("linked")).unwrap();

        std::os::unix::fs::symlink("real", root.join("stores/alias")).unwrap();
        std::fs::write(root.join("redirected/.git"), "gitdir: ../stores/alias\n").unwrap();
        let problem = refusal(try_plan(&root).await);
        for expected in [
            "redirected/.git",
            "stores/alias, which the agent could replace",
        ] {
            assert!(problem.contains(expected), "{problem}");
        }
    }

    #[tokio::test]
    async fn more_repositories_than_docker_can_mount_are_refused_before_git_reads_them() {
        let (_dir, root) = plain_directory(&[]);
        for number in 0..501 {
            std::fs::create_dir_all(root.join(format!("{number}/.git"))).unwrap();
        }
        let problem = try_plan(&root).await.err().unwrap();
        assert!(
            problem.contains("1002 mounts") && problem.contains("fewer repositories"),
            "{problem}"
        );
    }

    #[tokio::test]
    async fn hooks_in_the_home_directory_leave_the_repository_untouched() {
        let (_dir, root) = repository(&["core.hooksPath", "~/hbridge-absent-hooks"]).await;
        let mounts = plan_edit(&root).await;
        assert_eq!(mounts.read_only, HashSet::from([root.join(".git")]));
        assert!(!root.join("~").exists());
    }
}

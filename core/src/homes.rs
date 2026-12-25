//! Chooses the Docker home of a request: the volume that keeps provider logins and sessions.
//! Every project gets its own by default, so an agent cannot read or replace another project's login.
use crate::digest::sha256_hex;
use crate::execution::PATH_LIMIT;
use crate::git_pointers;
use crate::problem::Problem;
use crate::providers::Provider;
use crate::run_spec::{Container, Placement, Sandbox};
use regex::Regex;
use std::io;
use std::path::{Path, PathBuf};
use tokio::time::timeout;

/// Home of runs without a workspace. Every project used it before homes were separate.
pub const SHARED_HOME: &str = "default";
/// Keeps names readable and far below the 255 bytes that Docker's volume directory allows for a name.
const SLUG_LIMIT: usize = 40;
/// Hexadecimal digits. The hash separates logins, so it is long enough to resist a deliberate collision.
const HASH_LENGTH: usize = 12;

/// The name of a Docker home. It becomes part of a volume name and of a mount option, so only valid names exist.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Home(String);

impl Home {
    pub fn named(name: &str) -> Option<Self> {
        Regex::new(r"^[a-zA-Z0-9][a-zA-Z0-9_.-]*$")
            .unwrap()
            .is_match(name)
            .then(|| Self(name.to_owned()))
    }

    fn of_project(project: &Path) -> Self {
        let directory = project.file_name().unwrap_or_default().to_string_lossy();
        let words: Vec<&str> = directory
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|word| !word.is_empty())
            .collect();
        let slug: String = words
            .join("-")
            .to_ascii_lowercase()
            .chars()
            .take(SLUG_LIMIT)
            .collect();
        let slug = match slug.trim_end_matches('-') {
            "" => "project",
            slug => slug,
        };
        let hash = sha256_hex(project.as_os_str().as_encoded_bytes());
        Self(format!("{slug}-{}", &hash[..HASH_LENGTH]))
    }

    pub fn name(&self) -> &str {
        &self.0
    }

    pub fn volume(&self) -> String {
        format!("llmb-home-{}", self.0)
    }
}

/// The home of a run: the requested one, otherwise the one of the project that contains `cwd`.
/// Fails when the project cannot be determined, rather than sharing a login by accident.
pub async fn resolve(requested: Option<Home>, cwd: Option<&str>) -> Result<Home, String> {
    if let Some(home) = requested {
        return Ok(home);
    }
    let Some(cwd) = cwd else {
        return Ok(Home(SHARED_HOME.to_owned()));
    };
    let failed = |problem: String| format!("cannot choose a Docker home for {cwd}: {problem}");
    let workspace = PathBuf::from(cwd);
    let project = tokio::task::spawn_blocking(move || project_directory(&workspace));
    let project = timeout(PATH_LIMIT, project)
        .await
        .map_err(|_| failed("the directory did not respond".into()))?
        .map_err(|e| failed(e.to_string()))?
        .map_err(|e| failed(e.to_string()))?;
    Ok(Home::of_project(&project))
}

/// Settles the home of a Docker run, so mounts, the login cache, and messages all agree on it.
pub async fn place(sandbox: Sandbox, cwd: Option<&str>) -> Result<Placement, String> {
    match sandbox {
        Sandbox::Host => Ok(Placement::Host),
        Sandbox::Docker { home, options } => {
            let home = resolve(home, cwd).await?;
            Ok(Placement::Docker(Container { home, options }))
        }
    }
}

/// Adds the usual cause when a session is missing: it lives in the home of the run that created it.
pub(crate) fn explain_missing_session(problem: Problem, placement: &Placement) -> Problem {
    let message = &problem.message;
    let Some(home) = placement.home() else {
        return problem;
    };
    if !Provider::all().any(|provider| message.contains(provider.missing_session)) {
        return problem;
    }
    let home = home.name();
    let explanation = format!(
        "{message}; sessions exist only in the Docker home that created them, and this run used \"{home}\". \
         Choose another with sandbox.home (--home), such as \"{SHARED_HOME}\", which every project shared in \
         earlier versions"
    );
    Problem::new(problem.kind, explanation)
}

/// The directory that stands for a project: the main checkout for every worktree and subdirectory of a
/// Git repository, or the workspace itself outside Git.
///
/// Agents write files in their workspace, so nothing there may select the home of another project. Git
/// itself would follow `core.worktree` or a rewritten `.git` file, so its answer is not used here.
fn project_directory(workspace: &Path) -> io::Result<PathBuf> {
    let workspace = workspace.canonicalize()?;
    let Some(checkout) = workspace.ancestors().find(|dir| is_checkout(dir)) else {
        return Ok(workspace);
    };
    Ok(main_checkout(checkout).unwrap_or_else(|| checkout.to_owned()))
}

/// Git also skips a `.git` directory without `HEAD` and continues with the parent.
fn is_checkout(directory: &Path) -> bool {
    let marker = directory.join(".git");
    marker.is_file() || marker.join("HEAD").exists()
}

/// Follows a linked worktree to its repository, but only if that repository lists the checkout as its
/// own. The proof is inside the repository's Git directory, where agents of other projects cannot write.
fn main_checkout(checkout: &Path) -> Option<PathBuf> {
    let marker = checkout.join(".git");
    let private = read_pointer(&marker, "gitdir: ")?;
    if read_pointer(&private.join("gitdir"), "")? != marker {
        return None;
    }
    let worktrees = private.parent()?;
    if worktrees.file_name()? != "worktrees" {
        return None;
    }
    let common = worktrees.parent()?;
    // A bare repository has no checkout, so its own directory stands for it.
    let project = if common.file_name()? == ".git" {
        common.parent()?
    } else {
        common
    };
    Some(project.to_owned())
}

fn read_pointer(file: &Path, prefix: &str) -> Option<PathBuf> {
    git_pointers::read(file, prefix)?.canonicalize().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::problem::ErrorKind;
    use crate::run_spec::testing;
    use serde_json::{Value, json};
    use std::fs;
    use std::process::Command;

    /// A temporary directory outside symlinked prefixes such as macOS `/var`.
    fn temp_root() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap();
        (dir, path)
    }

    fn directory(path: PathBuf) -> PathBuf {
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn git(cwd: &Path, args: &[&str]) {
        let output = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(cwd)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn repository(path: PathBuf) -> PathBuf {
        directory(path.clone());
        git(&path, &["init", "-q"]);
        git(&path, &["commit", "-q", "--allow-empty", "-m", "initial"]);
        path
    }

    async fn resolve(spec: Value) -> Result<String, String> {
        let run = testing::try_spec(spec)?;
        let placement = place(run.sandbox, run.task.workspaces.cwd.as_deref()).await?;
        Ok(placement.home().unwrap().name().to_owned())
    }

    async fn home_of(workspace: &Path) -> String {
        resolve(json!({"cwd":workspace, "sandbox":{"kind":"docker"}}))
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn explicit_homes_are_unchanged_and_runs_without_a_workspace_share_one() {
        let (_dir, root) = temp_root();
        for home in ["default", "coder", "A_b.c-1"] {
            let spec = json!({"cwd":root, "sandbox":{"kind":"docker","home":home}});
            assert_eq!(resolve(spec).await.unwrap(), home);
        }
        let invalid = json!({"cwd":root, "sandbox":{"kind":"docker","home":"../x"}});
        assert!(resolve(invalid).await.is_err());
        let without_workspace = json!({"sandbox":{"kind":"docker"}});
        assert_eq!(resolve(without_workspace).await.unwrap(), "default");
        let missing = json!({"cwd":root.join("missing"), "sandbox":{"kind":"docker"}});
        let problem = resolve(missing).await.unwrap_err();
        assert!(problem.contains("missing"), "{problem}");
    }

    #[tokio::test]
    async fn worktrees_and_subdirectories_share_the_home_of_their_repository() {
        let (_dir, root) = temp_root();
        let repo = repository(root.join("My App"));
        let home = home_of(&repo).await;
        assert!(home.starts_with("my-app-"), "{home}");
        assert_eq!(home_of(&directory(repo.join("src/deep"))).await, home);
        git(&repo, &["worktree", "add", "-q", "../linked"]);
        let linked = root.join("linked");
        assert_eq!(home_of(&linked).await, home);
        assert_eq!(home_of(&directory(linked.join("src"))).await, home);

        // Newer Git versions can record both links as relative paths.
        let private = repo.join(".git/worktrees/linked");
        fs::write(
            linked.join(".git"),
            "gitdir: ../My App/.git/worktrees/linked\n",
        )
        .unwrap();
        fs::write(private.join("gitdir"), "../../../../linked/.git\n").unwrap();
        assert_eq!(home_of(&linked).await, home);

        assert_ne!(home_of(&repository(root.join("other/My App"))).await, home);
    }

    #[tokio::test]
    async fn bare_repositories_and_their_worktrees_share_a_home() {
        let (_dir, root) = temp_root();
        let source = repository(root.join("source"));
        git(&source, &["clone", "-q", "--bare", ".", "../app.git"]);
        let bare = root.join("app.git");
        git(&bare, &["worktree", "add", "-q", "../linked"]);
        let home = home_of(&bare).await;
        assert!(home.starts_with("app-git-"), "{home}");
        assert_eq!(home_of(&root.join("linked")).await, home);
    }

    #[tokio::test]
    async fn workspaces_outside_git_use_their_own_path_and_keep_it_after_git_init() {
        let (_dir, root) = temp_root();
        let project = directory(root.join("notes"));
        let home = home_of(&project).await;
        assert_ne!(home_of(&directory(project.join("sub"))).await, home);
        // Git ignores an empty `.git` directory as well.
        directory(project.join("sub/.git"));
        assert_ne!(home_of(&project.join("sub")).await, home);
        git(&project, &["init", "-q"]);
        assert_eq!(home_of(&project).await, home);
        assert_eq!(home_of(&project.join("sub")).await, home);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlinked_paths_lead_to_the_same_home() {
        let (_dir, root) = temp_root();
        let project = directory(root.join("project"));
        std::os::unix::fs::symlink(&project, root.join("alias")).unwrap();
        assert_eq!(home_of(&root.join("alias")).await, home_of(&project).await);
    }

    #[tokio::test]
    async fn planted_git_files_never_select_another_project() {
        let (_dir, root) = temp_root();
        let victim = repository(root.join("victim"));
        git(&victim, &["worktree", "add", "-q", "../linked"]);
        let stolen = home_of(&victim).await;
        let workspace = directory(root.join("workspace"));
        let own = home_of(&workspace).await;
        let marker = workspace.join(".git");
        for target in [
            victim.join(".git"),
            victim.join(".git/worktrees/linked"),
            workspace.join("fake"),
        ] {
            // A fake private directory can claim anything, including the victim as its repository.
            directory(workspace.join("fake"));
            fs::write(workspace.join("fake/gitdir"), marker.to_str().unwrap()).unwrap();
            fs::write(
                workspace.join("fake/commondir"),
                victim.join(".git").to_str().unwrap(),
            )
            .unwrap();
            fs::write(&marker, format!("gitdir: {}\n", target.display())).unwrap();
            assert_eq!(home_of(&workspace).await, own, "{}", target.display());
        }
        fs::remove_file(&marker).unwrap();
        git(&workspace, &["init", "-q"]);
        git(
            &workspace,
            &["config", "core.worktree", victim.to_str().unwrap()],
        );
        assert_eq!(home_of(&workspace).await, own);
        assert_ne!(own, stolen);
    }

    #[test]
    fn names_are_readable_valid_and_bounded() {
        let long = "Very.Long_".repeat(30);
        for (directory, slug) in [
            ("/work/cli-llm-bridge", "cli-llm-bridge"),
            ("/work/.dotfiles", "dotfiles"),
            ("/work/_My  App (2)!", "my-app-2"),
            ("/work/default", "default"),
            ("/work/проект", "project"),
            ("/work/café-api", "caf-api"),
            ("/", "project"),
            (
                &format!("/work/{long}"),
                "very-long-very-long-very-long-very-long",
            ),
        ] {
            let name = Home::of_project(Path::new(directory));
            let (readable, hash) = name.name().rsplit_once('-').unwrap();
            assert_eq!(readable, slug, "{directory}");
            assert_eq!(hash.len(), HASH_LENGTH);
            assert_eq!(Home::named(name.name()).as_ref(), Some(&name));
            assert!(name.volume().len() <= 64, "{name:?}");
        }
        assert_ne!(
            Home::of_project(Path::new("/a/проект")),
            Home::of_project(Path::new("/a/задача"))
        );
        // Existing logins depend on this value, so it must never change.
        assert_eq!(
            Home::of_project(Path::new("/work/cli-llm-bridge")).name(),
            "cli-llm-bridge-423d05cfa3a4"
        );
    }

    #[test]
    fn missing_sessions_name_the_home_that_was_searched() {
        let docker = testing::placement(json!({"kind":"docker","home":"app-1"}));
        for message in [
            "No conversation found with session ID: x",
            "cannot resume: Error: no rollout found for thread id x",
        ] {
            let problem = Problem::new(ErrorKind::InvalidSpec, message);
            let explained = explain_missing_session(problem.clone(), &docker);
            let text = explained.message;
            assert!(
                text.starts_with(message) && text.contains("\"app-1\""),
                "{text}"
            );
            assert_eq!(explained.kind, ErrorKind::InvalidSpec);
            assert_eq!(
                explain_missing_session(problem.clone(), &Placement::Host),
                problem
            );
        }
        let other = Problem::new(ErrorKind::Agent, "boom");
        assert_eq!(explain_missing_session(other.clone(), &docker), other);
    }
}

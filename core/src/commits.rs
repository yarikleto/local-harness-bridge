//! Lets a Docker agent commit without write access to the user's Git directory.
//!
//! 1. Before the run, `private_dir` prepares a private Git directory for each checkout. It has the refs, the
//!    index, and the few settings that commits need, and it borrows objects from the original. The container
//!    sees it where the original would be. The original's objects are mounted read-only elsewhere, and nothing
//!    else of the original is visible.
//! 2. After the agent has stopped, `export` asks a second container for the refs that changed and a pack of the
//!    new objects. Only that container runs Git with configuration the agent could write, and it has no
//!    network, login, or workspace.
//! 3. `import` treats the answer as untrusted data. It checks the objects in quarantine, asks `policy` what may
//!    happen to each ref, and only then changes the user's repository. Refs that `policy` holds back stay
//!    reachable below `refs/hbridge/<id>/`.
//! 4. Commits that the agent made and then dropped are exported and imported in the same way, into the log of
//!    `refs/hbridge/dropped`. In a normal repository Git's own logs would keep them for a while.
//!
//! The working directory of a run survives every failure and even a killed hbridge, so `import_kept` can repeat
//! steps 2 and 3 later.
mod export;
pub(crate) mod host_files;
mod host_git;
mod import;
mod policy;
mod private_dir;
mod report;
mod unicode_names;
mod user_index;
mod work_directory;

pub use report::notice;

use crate::management::data_directory;
use crate::mounts::MountSet;
use crate::run_spec::{DockerOptions, Sandbox};
use crate::{sandbox, terminal};
use export::Part;
use import::Importer;
use private_dir::Baseline;
use report::Report;
use serde_json::{Value, json};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::time::{Instant, timeout_at};
use work_directory::WorkDirectory;

/// Bounds one transfer from the agent's Git directory.
struct TransferLimits {
    time: Duration,
    /// Size of the pack with the new objects.
    bytes: u64,
}

/// For all checkouts of a run together. Removing the containers of the agent and of the export may take 20 seconds
/// each, and all of it has to fit into the 120 seconds that applications should allow for shutdown.
const RUN_LIMITS: TransferLimits = TransferLimits {
    time: Duration::from_secs(60),
    bytes: 1 << 30,
};
/// For a transfer that the user repeats by hand, possibly because it exceeded the limits above.
const MANUAL_LIMITS: TransferLimits = TransferLimits {
    time: Duration::from_secs(60 * 60),
    bytes: 64 << 30,
};
/// Agents drop commits by which they added large files by mistake, and those need not come back.
const DROPPED_BYTES: u64 = 100 << 20;
const MANIFEST: &str = "manifest.json";

/// A checkout in which the agent may commit.
pub(crate) struct Checkout {
    pub root: PathBuf,
    /// Git directory shared by every worktree of the repository.
    pub common: PathBuf,
    /// Git directory of this checkout; the private one appears here in the container.
    pub git_dir: PathBuf,
    /// Directories relative to `root` that the agent has; `None` when it has the whole checkout.
    pub visible: Option<Vec<PathBuf>>,
    /// Paths relative to the top of a checkout that commits must not change, because Git on the host runs them or
    /// takes settings from them.
    pub protected: Vec<PathBuf>,
}

/// The private Git directories of one run.
#[derive(Default)]
pub(crate) struct CommitSessions(Vec<CommitSession>);

impl CommitSessions {
    /// The export uses the image and the limits of the run's `options`.
    pub async fn prepare(
        mut checkouts: Vec<Checkout>,
        options: &DockerOptions,
    ) -> Result<Self, String> {
        // Git directories of worktrees and submodules are inside others, which have to be mounted first.
        checkouts.sort_by(|a, b| a.git_dir.cmp(&b.git_dir));
        let parent = sandbox::absolute(data_directory().join("commits"));
        let mut sessions = Vec::new();
        for checkout in checkouts {
            let session = CommitSession::prepare(&parent, &checkout, options)
                .await
                .map_err(|problem| {
                    format!(
                        "sandbox.allowCommits (--allow-commits) cannot be used in {}: {problem}",
                        checkout.root.display()
                    )
                })?;
            sessions.push(session);
        }
        Ok(Self(sessions))
    }

    pub fn mount(&self, mounts: &mut MountSet) -> Result<(), String> {
        for session in &self.0 {
            mounts.protect(&session.baseline.git_dir)?;
            mounts.substitute(&session.baseline.git_dir, session.private(), true);
            session
                .baseline
                .mount_objects(&session.id, mounts, &session.empty());
        }
        for session in &self.0 {
            // Docker would create these mount points as root, and hbridge could not remove them.
            let nested = mounts.below(&session.baseline.git_dir);
            private_dir::create_mount_points(&session.private(), nested)
                .map_err(|e| format!("cannot prepare {}: {e}", session.private().display()))?;
        }
        Ok(())
    }

    /// Git directories that the agent writes to, as the container sees them.
    pub fn container_paths(&self) -> impl Iterator<Item = String> + '_ {
        self.0
            .iter()
            .map(|session| session.baseline.git_dir.to_string_lossy().into_owned())
    }

    /// Call this before the agent starts. Its commits then survive even if this value is dropped.
    pub fn hand_over(mut self) -> Self {
        for session in &mut self.0 {
            session.directory.hand_over();
        }
        self
    }

    /// Imports what the agent committed, also after a timeout or cancellation. `agent_stopped` is false when
    /// its container may still be running. Returns `RunResult.commits`, or `None` if there was nothing to import.
    pub async fn finish(self, agent_stopped: bool, issues: &mut Vec<Value>) -> Option<Value> {
        let deadline = Instant::now() + RUN_LIMITS.time;
        let mut report = Report::default();
        let mut imported = Vec::new();
        for session in self.0 {
            if agent_stopped {
                let finished = session.finish(deadline, &RUN_LIMITS, &mut report, issues);
                imported.extend(finished.await);
            } else {
                let problem = "the agent's container could not be stopped";
                issues.push(session.keep(problem));
            }
        }
        issues.extend(work_directory::remove_all(imported).await);
        report.into_json()
    }
}

/// Repeats the transfer from a directory that a run left behind. The result has the shape of a `RunResult` with
/// only `ok`, `commits`, and `cleanupIssues`.
pub async fn import_kept(directory: &Path) -> Result<Value, String> {
    let session = CommitSession::load(&sandbox::absolute(directory))?;
    let mut report = Report::default();
    let mut issues = Vec::new();
    let deadline = Instant::now() + MANUAL_LIMITS.time;
    let imported = session
        .finish(deadline, &MANUAL_LIMITS, &mut report, &mut issues)
        .await;
    issues.extend(work_directory::remove_all(imported.into_iter().collect()).await);
    let mut result = json!({"ok":issues.is_empty()});
    if let Some(commits) = report.into_json() {
        result["commits"] = commits;
    }
    if !issues.is_empty() {
        result["cleanupIssues"] = issues.into();
    }
    Ok(result)
}

/// One checkout's private Git directory and what is needed to import from it.
struct CommitSession {
    /// Also names the refs below `refs/hbridge/`.
    id: String,
    directory: WorkDirectory,
    baseline: Baseline,
    /// For the export's container.
    options: DockerOptions,
}

/// What the export takes from a run, in the form of a request's `sandbox`. Limits below the defaults may suit an agent,
/// but the export and every repetition of it would fail. What `dockerArgs` sets does not apply.
fn export_sandbox(run: &DockerOptions) -> Value {
    let mut sandbox = json!({"kind":"docker", "image":run.image});
    let (cpus, memory) = run.limits.above_defaults();
    if let Some(cpus) = cpus {
        sandbox["cpus"] = cpus.into();
    }
    if let Some(memory) = memory {
        sandbox["memory"] = memory.into();
    }
    sandbox
}

/// Reads `export_sandbox` back with the checks that apply to a request.
fn export_options(sandbox: &Value) -> Result<DockerOptions, String> {
    match Sandbox::decode(sandbox)? {
        Sandbox::Docker { options, .. } => Ok(options),
        Sandbox::Host => Err("the export needs a container".into()),
    }
}

impl CommitSession {
    /// Works in a new directory below `parent`.
    async fn prepare(
        parent: &Path,
        checkout: &Checkout,
        options: &DockerOptions,
    ) -> Result<Self, String> {
        let id = uuid::Uuid::new_v4().simple().to_string()[..8].to_owned();
        let path = parent.join(&id);
        let directory = WorkDirectory::create(&path).map_err(|e| {
            format!(
                "cannot create {}: {e}; set XDG_DATA_HOME to a writable directory",
                path.display()
            )
        })?;
        let baseline = private_dir::create(&id, directory.path(), checkout).await?;
        let session = Self {
            id,
            directory,
            baseline,
            options: export_options(&export_sandbox(options))?,
        };
        session
            .save()
            .map_err(|e| format!("cannot write {}: {e}", session.directory.path().display()))?;
        Ok(session)
    }

    /// The agent's Git directory. Nothing on the host may use it as a repository.
    fn private(&self) -> PathBuf {
        self.directory.path().join(private_dir::PRIVATE)
    }

    fn empty(&self) -> PathBuf {
        self.directory.path().join(private_dir::EMPTY)
    }

    /// Everything outside `private()` is invisible to the agent, so a later import can rely on it.
    fn save(&self) -> io::Result<()> {
        let manifest = json!({"version":1, "sandbox":export_sandbox(&self.options), "baseline":self.baseline.to_json()});
        std::fs::write(self.directory.path().join(MANIFEST), manifest.to_string())
    }

    fn load(directory: &Path) -> Result<Self, String> {
        let invalid = |problem: String| {
            format!(
                "{} is not a directory with commits kept by hbridge: {problem}",
                directory.display()
            )
        };
        let manifest =
            std::fs::read(directory.join(MANIFEST)).map_err(|e| invalid(e.to_string()))?;
        let manifest: Value =
            serde_json::from_slice(&manifest).map_err(|e| invalid(e.to_string()))?;
        if manifest["version"] != 1 {
            return Err(invalid("unknown version".into()));
        }
        let id = directory.file_name().unwrap_or_default().to_string_lossy();
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(invalid("it was renamed".into()));
        }
        let options = export_options(&manifest["sandbox"]).map_err(invalid)?;
        let baseline = Baseline::load(directory, &manifest["baseline"]).map_err(invalid)?;
        let work = WorkDirectory::open(directory)
            .map_err(|e| format!("cannot use {}: {e}", directory.display()))?;
        Ok(Self {
            id: id.into_owned(),
            baseline,
            options,
            directory: work,
        })
    }

    /// Returns the working directory if everything in it was imported, so it can be removed.
    async fn finish(
        self,
        deadline: Instant,
        limits: &TransferLimits,
        report: &mut Report,
        issues: &mut Vec<Value>,
    ) -> Option<WorkDirectory> {
        match self.transfer(deadline, limits, report, issues).await {
            Ok(()) => Some(self.directory),
            Err(problem) => {
                issues.push(self.keep(&problem));
                None
            }
        }
    }

    /// The process id is part of the name because a killed hbridge leaves its container behind.
    fn container(&self, purpose: &str) -> String {
        format!("hbridge-{purpose}-{}-{}", self.id, std::process::id())
    }

    async fn transfer(
        &self,
        deadline: Instant,
        limits: &TransferLimits,
        report: &mut Report,
        issues: &mut Vec<Value>,
    ) -> Result<(), String> {
        let container = self.container("commits");
        let importer = Importer::new(&self.id, &self.baseline, self.directory.path(), limits.time)?;
        // The deadline can interrupt only what the user does not see. Refs and the index change afterwards, in
        // steps with limits of their own.
        let decided = timeout_at(deadline, async {
            let exported = export::export(self, &container, Part::Refs, limits.bytes).await?;
            let has_dropped = !exported.dropped.is_empty();
            Ok::<_, String>((importer.decide(exported).await?, has_dropped))
        })
        .await;
        issues.extend(sandbox::remove_container(&container).await);
        let (decided, has_dropped) = decided.map_err(|_| {
            format!(
                "the transfer did not finish within {} seconds",
                limits.time.as_secs()
            )
        })??;
        importer.apply(decided, report).await?;
        if has_dropped {
            if let Err(problem) = self.keep_dropped(deadline, &importer, issues).await {
                // The agent did not want these commits, so losing them does not make the run fail.
                terminal::notice(&format!(
                    "hbridge: commits that the agent dropped in {} were not kept: {}\n",
                    self.baseline.root.display(),
                    problem.trim()
                ))
                .await;
            }
        }
        Ok(())
    }

    async fn keep_dropped(
        &self,
        deadline: Instant,
        importer: &Importer<'_>,
        issues: &mut Vec<Value>,
    ) -> Result<(), String> {
        let container = self.container("dropped");
        let kept = timeout_at(deadline, async {
            let part = Part::Dropped;
            let exported = export::export(self, &container, part, DROPPED_BYTES).await?;
            importer.keep_dropped(exported).await
        })
        .await;
        issues.extend(sandbox::remove_container(&container).await);
        kept.map_err(|_| "there was no time left".to_owned())?
    }

    /// Leaves the agent's work where it is and tells the user how to get it.
    fn keep(self, problem: &str) -> Value {
        let shown = self.directory.path().display();
        json!({
            "resource":"commits",
            "name":shown.to_string(),
            "message":format!(
                "the agent's commits were not completely imported into {}: {problem}. They are kept in {shown}. \
                 Run `hbridge import-commits '{}'` to try again, or delete that directory to discard them",
                self.baseline.root.display(),
                shown.to_string().replace('\'', r"'\''")
            )
        })
    }
}

#[cfg(test)]
mod tests;

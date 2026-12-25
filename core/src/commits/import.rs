//! Verifies exported commits and brings them into the user's repository. Nothing here touches files of the working
//! tree, and Git never reads the agent's directory.
use super::export::Exported;
use super::host_git::{Failure, HostGit, Input};
use super::policy::{self, Action, AgentRef, Change, Snapshot};
use super::private_dir::{Baseline, read_head, read_refs};
use super::report::Report;
use super::unicode_names;
use super::user_index::IndexUpdate;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Changing one ref or the index takes milliseconds, so a longer wait means that something is stuck.
const UPDATE_LIMIT: Duration = Duration::from_secs(10);
const BRANCHES: &str = "refs/heads/";
/// Its log has the dropped commits of every run in the repository.
const DROPPED_COMMITS: &str = "refs/hbridge/dropped";

pub(super) struct Importer<'a> {
    id: &'a str,
    baseline: &'a Baseline,
    /// The checkout's own Git directory, or the shared one if the user has removed the worktree.
    git_dir: &'a Path,
    git: HostGit,
    /// Sees the new objects before the user's repository has them.
    quarantined: HostGit,
    quarantine: PathBuf,
}

/// Verified changes whose objects are in the user's repository, although no ref uses them yet.
pub(super) struct Decided {
    changes: Vec<Decision>,
    now: Snapshot,
}

struct Decision {
    change: AgentRef,
    action: Action,
    new_commits: usize,
}

/// What became of a branch that was allowed to change.
enum Applied {
    Done,
    Held(String),
    /// The repository could not be brought back into a consistent state.
    Broken(String),
}

impl<'a> Importer<'a> {
    /// Fails if the repository no longer exists.
    pub fn new(
        id: &'a str,
        baseline: &'a Baseline,
        directory: &Path,
        limit: Duration,
    ) -> Result<Self, String> {
        let git_dir = [&baseline.git_dir, &baseline.common]
            .into_iter()
            .find(|directory| directory.is_dir())
            .ok_or_else(|| {
                format!(
                    "the repository's directory {} does not exist",
                    baseline.common.display()
                )
            })?;
        let quarantine = directory.join("quarantine");
        let git = HostGit::new(git_dir, limit);
        Ok(Self {
            id,
            baseline,
            git_dir,
            quarantined: git
                .clone()
                .with_quarantine(&quarantine, &baseline.objects[0]),
            git,
            quarantine,
        })
    }

    fn checkout_is_gone(&self) -> bool {
        self.git_dir != self.baseline.git_dir
    }

    /// Changes nothing that the user can see, so it may be interrupted at any point.
    pub async fn decide(&self, exported: Exported) -> Result<Decided, String> {
        let refs = read_refs(&self.git).await?;
        let now = Snapshot::parse(read_head(&self.git).await?, &refs);
        let mut changes = Vec::new();
        if let Some(pack) = &exported.pack {
            self.verify(pack, &exported.refs).await?;
            for change in &exported.refs {
                let done = now.target(&change.name) == Some(&change.target);
                if !done && !self.is_redundant_head(change, &exported.refs).await? {
                    changes.push(self.judge(change, &now).await?);
                }
            }
            if !changes.is_empty() {
                self.store(pack).await?;
            }
        }
        Ok(Decided { changes, now })
    }

    /// Brings verified objects into the user's repository.
    async fn store(&self, pack: &Path) -> Result<(), Failure> {
        let store = ["index-pack", "--stdin", "--fix-thin"];
        self.git.run(&store, Input::File(pack)).await.map(drop)
    }

    /// Keeps the commits that the agent has dropped in the log of one ref. Git lets them expire there, as it would have
    /// done in the agent's own logs.
    pub async fn keep_dropped(&self, exported: Exported) -> Result<(), String> {
        let Some(pack) = &exported.pack else {
            return Ok(());
        };
        self.verify(pack, &exported.dropped).await?;
        self.store(pack).await?;
        let message = format!("hbridge: dropped by the agent in run {}", self.id);
        for commit in exported.dropped.iter().rev() {
            let log = [
                "update-ref",
                "--create-reflog",
                "-m",
                &message,
                DROPPED_COMMITS,
                &commit.target,
            ];
            self.git.run(&log, Input::Nothing).await?;
        }
        Ok(())
    }

    /// Checks every new object, that nothing they refer to is missing, and that refs have the right type.
    async fn verify(&self, pack: &Path, refs: &[AgentRef]) -> Result<(), String> {
        // Left over if an earlier attempt failed.
        let _ = std::fs::remove_dir_all(&self.quarantine);
        std::fs::create_dir_all(self.quarantine.join("pack")).map_err(|e| e.to_string())?;
        let check = ["index-pack", "--stdin", "--fix-thin", "--strict"];
        self.quarantined
            .run(&check, Input::File(pack))
            .await
            .map_err(|failure| {
                format!(
                    "the new objects did not pass verification: {}",
                    failure.message
                )
            })?;
        let targets: String = refs.iter().map(|r| format!("{}\n", r.target)).collect();
        let types = ["cat-file", "--batch-check=%(objecttype)"];
        let types = self
            .quarantined
            .run(&types, Input::Text(targets.as_bytes()))
            .await?;
        let types = String::from_utf8_lossy(&types);
        let is_expected = |(change, found): (&AgentRef, &str)| {
            found == "commit" || (found == "tag" && change.name.starts_with("refs/tags/"))
        };
        if types.lines().count() != refs.len() || !refs.iter().zip(types.lines()).all(is_expected) {
            return Err("the agent left a ref that does not name a commit".into());
        }
        let connected = [
            "rev-list",
            "--objects",
            "--quiet",
            "--stdin",
            "--not",
            "--all",
        ];
        self.quarantined
            .run(&connected, Input::Text(targets.as_bytes()))
            .await
            .map_err(|failure| format!("the new history is incomplete: {}", failure.message))?;
        Ok(())
    }

    /// A detached HEAD on a commit that a ref has anyway, such as a tag that the agent looked at.
    async fn is_redundant_head(
        &self,
        change: &AgentRef,
        all: &[AgentRef],
    ) -> Result<bool, Failure> {
        if change.name != "HEAD" {
            return Ok(false);
        }
        let mut query = vec![
            "rev-list",
            "--max-count=1",
            &change.target,
            "--not",
            "--all",
        ];
        let others = all.iter().filter(|other| other.name != "HEAD");
        query.extend(others.map(|other| other.target.as_str()));
        Ok(self.quarantined.text(&query).await?.is_empty())
    }

    async fn judge(&self, change: &AgentRef, now: &Snapshot) -> Result<Decision, String> {
        let before = &self.baseline.snapshot;
        let mut action = policy::action(&change.name, before, now);
        if self.checkout_is_gone() && before.head.branch() == Some(&change.name) {
            action = Action::Hold(format!(
                "its worktree no longer exists; look for the commits in {}",
                self.git_dir.display()
            ));
        }
        let base = before.target(&change.name);
        if let (Action::FastForward, Some(base)) = (&action, base) {
            let is_ancestor = ["merge-base", "--is-ancestor", base, &change.target];
            if !self.quarantined.holds(&is_ancestor).await? {
                action = Action::Hold("it is not a fast-forward".into());
            }
        }
        let new_commits = self.new_commits(&action, base, &change.target).await?;
        if !matches!(action, Action::Hold(_)) {
            if let Some(reason) = self.objection(&new_commits).await? {
                action = Action::Hold(reason);
            }
        }
        Ok(Decision {
            change: change.clone(),
            action,
            new_commits: new_commits.iter().filter(|byte| **byte == b'\n').count(),
        })
    }

    /// One commit per line: those that a fast-forward adds to the branch, or that are new to the repository.
    async fn new_commits(
        &self,
        action: &Action,
        base: Option<&str>,
        target: &str,
    ) -> Result<Vec<u8>, Failure> {
        let mut query = vec!["rev-list", target, "--not"];
        match (action, base) {
            (Action::FastForward, Some(base)) => query.push(base),
            // History that was held back earlier is as unchecked as new history.
            _ => query.extend(["--exclude=refs/hbridge/*", "--all"]),
        }
        self.quarantined.run(&query, Input::Nothing).await
    }

    /// Why the content of these commits keeps them from a branch.
    async fn objection(&self, commits: &[u8]) -> Result<Option<String>, String> {
        // Merges are compared with every parent, so nothing can hide in one.
        let list = [
            "diff-tree",
            "--stdin",
            "--no-commit-id",
            "--root",
            "-r",
            "-m",
            "--raw",
            "-z",
            "--no-renames",
            "--no-relative",
            "--ignore-submodules=none",
        ];
        let listing = self.quarantined.run(&list, Input::Text(commits)).await?;
        let changes = policy::parse_changes(&listing)?;
        let visible = self.baseline.visible.as_deref();
        let objection = policy::submodule_objection(&changes)
            .or_else(|| policy::protected_objection(&changes, &self.baseline.protected))
            .or_else(|| policy::workspace_objection(&changes, visible));
        if objection.is_some() {
            return Ok(objection);
        }
        if self.git.is_set(unicode_names::SETTING).await? {
            if let Some(objection) = policy::unicode_objection(&changes) {
                return Ok(Some(objection));
            }
        }
        Ok(self.filter_objection(&changes).await?)
    }

    /// Filters such as Git LFS or git-crypt did not run in the container, so what the agent committed is the
    /// content that the filter should have replaced.
    async fn filter_objection(&self, changes: &[Change]) -> Result<Option<String>, Failure> {
        let filters = [
            "config",
            "--name-only",
            "--get-regexp",
            r"^filter\..*\.(clean|process)$",
        ];
        let configured = match self.git.text(&filters).await {
            Err(failure) if failure.code == Some(1) => return Ok(None),
            configured => configured?,
        };
        let configured: Vec<&str> = configured
            .lines()
            .filter_map(|key| key.strip_prefix("filter.")?.rsplit_once('.'))
            .map(|(name, _)| name)
            .collect();
        let mut paths = Vec::new();
        for change in changes {
            paths.extend_from_slice(&change.path);
            paths.push(0);
        }
        // Attributes from the user's index, because the agent could have changed those in the workspace.
        let query = ["check-attr", "--cached", "-z", "--stdin", "filter"];
        let answer = self.git.run(&query, Input::Text(&paths)).await?;
        let fields: Vec<_> = answer
            .split(|byte| *byte == 0)
            .map(String::from_utf8_lossy)
            .collect();
        let found = fields
            .chunks_exact(3)
            .find(|answer| configured.contains(&answer[2].as_ref()));
        Ok(found.map(|answer| {
            format!(
                "it changes {}, which needs the Git filter \"{}\" that the container does not have",
                answer[0], answer[2]
            )
        }))
    }

    pub async fn apply(&self, decided: Decided, report: &mut Report) -> Result<(), String> {
        let git = HostGit::new(self.git_dir, UPDATE_LIMIT);
        let mut problems = Vec::new();
        for Decision {
            change,
            action,
            new_commits,
        } in &decided.changes
        {
            let base = self.baseline.snapshot.target(&change.name);
            let applied = match action {
                Action::FastForward => self.fast_forward(&git, change, base).await,
                Action::CreateBranch => self.create(&git, change, &decided.now).await,
                Action::Hold(reason) => Applied::Held(reason.clone()),
            };
            let reason = match applied {
                Applied::Done => {
                    report.imported(&self.baseline.root, change, base, *new_commits);
                    continue;
                }
                Applied::Held(reason) => reason,
                Applied::Broken(problem) => {
                    problems.push(problem);
                    continue;
                }
            };
            match self.hold(&git, change, &decided.now).await {
                Ok(kept_as) => report.held(&self.baseline.root, change, &kept_as, &reason),
                Err(failure) => problems.push(failure.message),
            }
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(problems.join("; "))
        }
    }

    /// Moves the checked-out branch and the index together, the index first. If hbridge is killed in between, Git shows the
    /// agent's changes as staged, and a repeated import continues from there. The other way round, Git would show the
    /// commits as staged for removal, and nothing would tell a repeated import that the index is old.
    async fn fast_forward(&self, git: &HostGit, change: &AgentRef, base: Option<&str>) -> Applied {
        let (name, target) = (change.name.as_str(), change.target.as_str());
        // The verification can take long enough for the user to switch branches.
        match read_head(git).await {
            Ok(head) if head == self.baseline.snapshot.head => {}
            Ok(_) => return Applied::Held(policy::SWITCHED.into()),
            Err(failure) => return Applied::Held(failure.message),
        }
        let index = self.git_dir.join("index");
        let index = match IndexUpdate::plan(git, index, base, target).await {
            Ok(update) => update,
            Err(failure) => {
                return Applied::Held(format!(
                    "your index cannot take the commits, usually because the same files are staged: {}",
                    failure.message
                ));
            }
        };
        match index.left_out(&self.baseline.root).await {
            Ok(None) => {}
            Ok(Some(file)) => {
                return Applied::Held(format!(
                    "it adds {file}, which is not in your sparse checkout; `git merge` can apply it"
                ));
            }
            Err(failure) => return Applied::Held(failure.message),
        }
        if let Err(failure) = index.apply().await {
            return Applied::Held(failure.message);
        }
        let Err(failure) = self.move_branch(git, name, base, target).await else {
            return Applied::Done;
        };
        match index.undo().await {
            Ok(()) => Applied::Held(failure.message),
            Err(undo) => Applied::Broken(format!(
                "the index has the new commits, but {name} could not be moved to them ({}), and the index could not \
                 be restored ({}); `{}` restores it",
                failure.message,
                undo.message,
                index.undo_command()
            )),
        }
    }

    /// Fails if the branch is not at `from`. `None` stands for a branch that does not exist.
    async fn move_branch(
        &self,
        git: &HostGit,
        name: &str,
        from: Option<&str>,
        to: &str,
    ) -> Result<(), Failure> {
        let message = self.log_message();
        let from = from.unwrap_or_default();
        let update = ["update-ref", "-m", &message, name, to, from];
        git.run(&update, Input::Nothing).await.map(drop)
    }

    async fn create(&self, git: &HostGit, change: &AgentRef, now: &Snapshot) -> Applied {
        let mut transaction = format!("create {}\0{}\0", change.name, change.target);
        if !change.name.is_ascii() {
            // Some file systems treat different encodings of a letter as the same name. Locking similar branches in
            // the same transaction lets the file system decide whether the new one would hide any of them.
            let similar = now
                .refs
                .iter()
                .filter(|(name, _)| name.starts_with(BRANCHES) && !name.is_ascii());
            for (name, target) in similar {
                transaction.push_str(&format!("verify {name}\0{target}\0"));
            }
        }
        let message = self.log_message();
        let update = ["update-ref", "-m", &message, "-z", "--stdin"];
        match git.run(&update, Input::Text(transaction.as_bytes())).await {
            Ok(_) => Applied::Done,
            Err(failure) => Applied::Held(failure.message),
        }
    }

    /// Returns the ref that keeps the commits reachable.
    async fn hold(
        &self,
        git: &HostGit,
        change: &AgentRef,
        now: &Snapshot,
    ) -> Result<String, Failure> {
        let kept_as = format!("refs/hbridge/{}/{}", self.id, change.held_name());
        // A repeated import finds the refs of the first attempt.
        if now.target(&kept_as) != Some(&change.target) {
            let update = [
                "update-ref",
                "-m",
                &self.log_message(),
                &kept_as,
                &change.target,
                "",
            ];
            git.run(&update, Input::Nothing).await?;
        }
        Ok(kept_as)
    }

    fn log_message(&self) -> String {
        format!("hbridge: commits of run {}", self.id)
    }
}

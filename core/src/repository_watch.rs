//! Finds the Git repositories in directories that an agent can write. Those that exist before the run are protected; see
//! `git_protection`. Those that appear during the run are pointed out, because their configuration can run commands on
//! the host, so the user should review them first. This module only reads.
use crate::git_pointers;
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::time::timeout;

/// Bounds one scan, so that huge or slow directories do not hold up a run. On a local disk, 100,000 files in 10,000
/// directories take about 0.1 seconds.
const SCAN_LIMITS: ScanLimits = ScanLimits {
    time: Duration::from_secs(2),
    entries: 1_000_000,
};
/// Extra time for a scan to notice its own limit before it is given up as stalled in the file system.
const STALL_GRACE: Duration = Duration::from_millis(500);
/// Waiting for the disk dominates, but more threads were not faster on a laptop with 10 cores.
const SCAN_THREADS: usize = 4;
/// Directories that a thread takes at once.
const SCAN_BATCH: usize = 16;
/// Keeps results small. A user who has to review more repositories than this needs a different tool.
const REPORT_LIMIT: usize = 100;

#[derive(Clone, Copy)]
struct ScanLimits {
    time: Duration,
    /// Directory entries read, which also bounds memory.
    entries: usize,
}

/// The state of the directories before the agent starts.
pub(crate) struct RepositoryWatch {
    directories: Vec<PathBuf>,
    before: Scan,
    /// In a fixed order.
    existing: Vec<PathBuf>,
}

impl RepositoryWatch {
    pub async fn start(directories: Vec<PathBuf>) -> Self {
        let before = Scan::of(&directories).await;
        let mut existing: Vec<PathBuf> = before.repositories.iter().cloned().collect();
        existing.sort();
        Self {
            directories,
            before,
            existing,
        }
    }

    /// Directories with a `.git` entry. There may be more if `finish` reports that it is not complete.
    pub fn existing(&self) -> &[PathBuf] {
        &self.existing
    }

    /// Compares the directories after the agent has stopped. `None` means that nothing was found and that
    /// nothing was left out, neither now nor before the run.
    pub async fn finish(self) -> Option<Value> {
        let after = Scan::of(&self.directories).await;
        after.new_since(&self.before).report()
    }

    /// The report for an agent that may still be running, so that comparing now would prove nothing.
    pub fn unchecked() -> Value {
        json!({"paths":[], "complete":false})
    }
}

struct NewRepositories {
    repositories: BTreeSet<PathBuf>,
    /// False when there may be more.
    complete: bool,
}

impl NewRepositories {
    fn report(self) -> Option<Value> {
        if self.repositories.is_empty() && self.complete {
            return None;
        }
        let complete = self.complete && self.repositories.len() <= REPORT_LIMIT;
        let paths = self.repositories.iter().take(REPORT_LIMIT);
        let paths: Vec<_> = paths.map(|path| path.to_string_lossy()).collect();
        Some(json!({"paths":paths, "complete":complete}))
    }
}

/// Directories with a `.git` entry, and the directories where that is unknown.
#[derive(Default)]
struct Scan {
    repositories: HashSet<PathBuf>,
    /// Those of `repositories` whose `.git` leads to a Git directory that does not exist.
    disconnected: HashSet<PathBuf>,
    /// Left out, together with everything below, although the agent may get there.
    skipped: HashSet<PathBuf>,
    /// Not accessible to this user, and so neither to the agent.
    unreadable: HashSet<PathBuf>,
}

impl Scan {
    async fn of(directories: &[PathBuf]) -> Self {
        let roots = directories.to_vec();
        let scan = tokio::task::spawn_blocking(move || Self::run(&roots, SCAN_LIMITS));
        match timeout(SCAN_LIMITS.time + STALL_GRACE, scan).await {
            Ok(Ok(scan)) => scan,
            // The threads end by themselves once the file system responds.
            Ok(Err(_)) | Err(_) => Self {
                skipped: directories.iter().cloned().collect(),
                ..Self::default()
            },
        }
    }

    /// Goes level by level, so that reaching a limit leaves out the deepest directories.
    fn run(roots: &[PathBuf], limits: ScanLimits) -> Self {
        let mut scan = Self::default();
        let budget = ScanBudget::new(limits);
        let mut level: Vec<PathBuf> = roots.to_vec();
        while !level.is_empty() {
            let mut next = Vec::new();
            for (directory, visit) in level.iter().zip(visit_all(&level, &budget)) {
                scan.record(directory, &visit);
                next.extend(visit.subdirectories);
            }
            // Directories can be inside each other.
            next.retain(|directory| !roots.contains(directory));
            level = next;
        }
        scan
    }

    fn record(&mut self, directory: &Path, visit: &Visit) {
        match visit.repository {
            None => {}
            Some(Repository::Connected) => {
                self.repositories.insert(directory.to_owned());
            }
            Some(Repository::Disconnected) => {
                self.repositories.insert(directory.to_owned());
                self.disconnected.insert(directory.to_owned());
            }
        }
        match visit.outcome {
            Outcome::Complete => {}
            Outcome::Skipped => {
                self.skipped.insert(directory.to_owned());
            }
            Outcome::Unreadable => {
                self.unreadable.insert(directory.to_owned());
            }
        }
    }

    fn new_since(&self, before: &Self) -> NewRepositories {
        let known_before =
            |path: &&PathBuf| !path.ancestors().any(|above| before.skipped.contains(above));
        let appeared = self.repositories.difference(&before.repositories);
        // Whoever creates a missing Git directory chooses its configuration.
        let connected = before.disconnected.difference(&self.disconnected);
        let connected = connected.filter(|path| self.repositories.contains(*path));
        NewRepositories {
            repositories: appeared
                .filter(known_before)
                .chain(connected)
                .cloned()
                .collect(),
            complete: before.skipped.is_empty()
                && self.skipped.is_empty()
                && self.unreadable.is_subset(&before.unreadable),
        }
    }
}

/// What a scan learned about one directory.
struct Visit {
    repository: Option<Repository>,
    outcome: Outcome,
    /// Without symlinks and what Git itself stores.
    subdirectories: Vec<PathBuf>,
}

enum Repository {
    Connected,
    /// Its Git directory does not exist.
    Disconnected,
}

enum Outcome {
    Complete,
    /// A limit was reached, or the permissions of the user's own directory are in the way.
    Skipped,
    Unreadable,
}

/// Visits directories in parallel. The visits have the order of the directories.
fn visit_all(directories: &[PathBuf], budget: &ScanBudget) -> Vec<Visit> {
    let visit = |directory: &PathBuf| Visit::of(directory, budget);
    if directories.len() <= SCAN_BATCH {
        return directories.iter().map(visit).collect();
    }
    let batches: Vec<&[PathBuf]> = directories.chunks(SCAN_BATCH).collect();
    let next = AtomicUsize::new(0);
    let work = || {
        let mut done = Vec::new();
        loop {
            let position = next.fetch_add(1, Ordering::Relaxed);
            let Some(batch) = batches.get(position) else {
                return done;
            };
            done.push((position, batch.iter().map(visit).collect::<Vec<_>>()));
        }
    };
    let mut done: Vec<_> = std::thread::scope(|scope| {
        let threads: Vec<_> = (0..SCAN_THREADS).map(|_| scope.spawn(work)).collect();
        let results = threads.into_iter().map(|thread| thread.join());
        // `Scan::of` treats a panic like a scan that did not finish.
        results
            .flat_map(|visits| visits.unwrap_or_else(|panic| std::panic::resume_unwind(panic)))
            .collect()
    });
    done.sort_by_key(|(position, _)| *position);
    done.into_iter().flat_map(|(_, visits)| visits).collect()
}

impl Visit {
    fn of(directory: &Path, budget: &ScanBudget) -> Self {
        let mut visit = Self {
            repository: None,
            outcome: Outcome::Skipped,
            subdirectories: Vec::new(),
        };
        if budget.exhausted() {
            return visit;
        }
        visit.repository = Repository::at(directory);
        visit.outcome = match visit.list(directory, budget) {
            // Something else on the host removed it in the meantime.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Outcome::Complete,
            Err(_) if can_be_opened(directory) => Outcome::Skipped,
            Err(_) => Outcome::Unreadable,
            Ok(outcome) => outcome,
        };
        visit
    }

    fn list(&mut self, directory: &Path, budget: &ScanBudget) -> std::io::Result<Outcome> {
        for entry in std::fs::read_dir(directory)? {
            if !budget.spend_entry() {
                return Ok(Outcome::Skipped);
            }
            let entry = entry?;
            if entry.file_type()?.is_dir() && entry.file_name() != ".git" {
                self.subdirectories.push(entry.path());
            }
        }
        Ok(Outcome::Complete)
    }
}

impl Repository {
    fn at(directory: &Path) -> Option<Self> {
        // Asking for the name follows the file system's own rules, such as ignoring case.
        let marker = directory.join(".git");
        let kind = marker.symlink_metadata().ok()?.file_type();
        // Git follows nothing else, such as a FIFO.
        let usable = kind.is_dir() || kind.is_file() || kind.is_symlink();
        usable.then(|| {
            if git_pointers::is_connected(&marker) {
                Self::Connected
            } else {
                Self::Disconnected
            }
        })
    }
}

/// Whether an unreadable directory is this user's own. The agent has the same ID, so it can change the permissions, and
/// restore them afterwards.
fn can_be_opened(directory: &Path) -> bool {
    // SAFETY: geteuid takes no arguments and cannot fail.
    let user = unsafe { libc::geteuid() };
    // If the owner is hidden as well, the permissions of a directory above are the reason.
    let visible = directory.ancestors().find_map(|path| path.metadata().ok());
    visible.is_some_and(|metadata| metadata.uid() == user)
}

struct ScanBudget {
    deadline: Instant,
    limit: usize,
    spent: AtomicUsize,
}

impl ScanBudget {
    fn new(limits: ScanLimits) -> Self {
        Self {
            deadline: Instant::now() + limits.time,
            limit: limits.entries,
            spent: AtomicUsize::new(0),
        }
    }

    fn exhausted(&self) -> bool {
        self.spent.load(Ordering::Relaxed) >= self.limit || Instant::now() >= self.deadline
    }

    fn spend_entry(&self) -> bool {
        !self.exhausted() && self.spent.fetch_add(1, Ordering::Relaxed) < self.limit
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const UNLIMITED: ScanLimits = ScanLimits {
        time: Duration::from_secs(60),
        entries: usize::MAX,
    };

    fn workspace(directories: &[&str]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        add(&root, directories);
        (dir, root)
    }

    fn add(root: &Path, directories: &[&str]) {
        for directory in directories {
            std::fs::create_dir_all(root.join(directory)).unwrap();
        }
    }

    #[tokio::test]
    async fn only_repositories_that_appeared_are_reported() {
        let (_dir, root) = workspace(&[".git", "existing/.git", "packages/app"]);
        let (_outside, elsewhere) = workspace(&[]);
        let watch = RepositoryWatch::start(vec![root.clone()]).await;
        add(&root, &["packages/app/deep/.git", "existing/inner"]);
        add(&elsewhere, &["repository/.git"]);
        std::fs::write(root.join("existing/inner/.git"), "gitdir: elsewhere").unwrap();
        std::os::unix::fs::symlink(&elsewhere, root.join("link")).unwrap();
        assert_eq!(
            watch.finish().await.unwrap(),
            json!({"paths":[root.join("existing/inner"), root.join("packages/app/deep")], "complete":true})
        );
        let unchanged = RepositoryWatch::start(vec![root]).await;
        assert_eq!(unchanged.finish().await, None);
    }

    #[test]
    fn repositories_in_directories_that_were_skipped_before_are_not_called_new() {
        let (_dir, root) = workspace(&["a/one/.git", "b/two/.git"]);
        let limits = ScanLimits {
            entries: 3,
            ..UNLIMITED
        };
        let before = Scan::run(std::slice::from_ref(&root), limits);
        assert!(before.repositories.is_empty() && !before.skipped.is_empty());
        add(&root, &[".git"]);
        let found = Scan::run(std::slice::from_ref(&root), UNLIMITED).new_since(&before);
        assert_eq!(found.repositories, BTreeSet::from([root]));
        assert!(!found.complete);
    }

    #[test]
    fn repositories_without_their_git_directory_are_new_once_it_exists() {
        let (_dir, root) = workspace(&["lost", "tree", "stores/tree"]);
        std::fs::write(root.join("lost/.git"), "gitdir: ../stores/lost\n").unwrap();
        std::fs::write(root.join("tree/.git"), "gitdir: ../stores/tree\n").unwrap();
        std::fs::write(root.join("stores/tree/commondir"), "../common\n").unwrap();
        let scan = || Scan::run(std::slice::from_ref(&root), UNLIMITED);
        let before = scan();
        assert_eq!(before.repositories.len(), 2);
        assert!(scan().new_since(&before).report().is_none());
        for (created, repository) in [("stores/lost", "lost"), ("stores/common", "tree")] {
            add(&root, &[created]);
            assert!(
                scan()
                    .new_since(&before)
                    .repositories
                    .contains(&root.join(repository))
            );
        }
    }

    #[test]
    fn large_and_overlapping_directories_are_scanned_completely_and_once() {
        let names: Vec<String> = (0..10 * SCAN_BATCH)
            .map(|n| format!("{n}/app/.git"))
            .collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let (_dir, root) = workspace(&names);
        let limits = ScanLimits {
            // One entry for each directory: the numbers, `app`, and `.git`.
            entries: 3 * names.len(),
            ..UNLIMITED
        };
        let scan = Scan::run(&[root.clone(), root.join("7"), root.join("7/app")], limits);
        assert_eq!(scan.repositories.len(), names.len());
        assert!(scan.skipped.is_empty() && scan.disconnected.is_empty());
    }

    #[test]
    fn an_incomplete_scan_is_reported_even_if_nothing_was_found() {
        let (_dir, root) = workspace(&["a", "b"]);
        let before = Scan::run(std::slice::from_ref(&root), UNLIMITED);
        let limits = ScanLimits {
            time: Duration::ZERO,
            ..UNLIMITED
        };
        let found = Scan::run(&[root], limits).new_since(&before);
        assert_eq!(found.report(), Some(RepositoryWatch::unchecked()));
    }

    #[test]
    fn only_newly_unreadable_directories_make_a_scan_incomplete() {
        let locked = || Scan {
            unreadable: HashSet::from([PathBuf::from("/work/locked")]),
            ..Scan::default()
        };
        assert!(locked().new_since(&locked()).report().is_none());
        assert!(!locked().new_since(&Scan::default()).complete);
    }

    #[test]
    fn unreadable_directories_count_as_skipped_if_the_agent_can_open_them() {
        let (_dir, root) = workspace(&["own/inner"]);
        assert!(can_be_opened(&root.join("own")));
        let set_mode = |mode| {
            let mode = std::os::unix::fs::PermissionsExt::from_mode(mode);
            std::fs::set_permissions(root.join("own"), mode).unwrap();
        };
        // Its entries can be listed, but nothing can be learned about them.
        set_mode(0o600);
        let hidden = can_be_opened(&root.join("own/inner"));
        set_mode(0o700);
        assert!(hidden);
        // SAFETY: geteuid takes no arguments and cannot fail.
        let is_root = unsafe { libc::geteuid() } == 0;
        assert_eq!(can_be_opened(Path::new("/")), is_root);
    }

    #[test]
    fn long_reports_are_truncated() {
        let repositories = (0..=REPORT_LIMIT).map(|n| format!("/work/{n:03}").into());
        let found = NewRepositories {
            repositories: repositories.collect(),
            complete: true,
        };
        let report = found.report().unwrap();
        assert_eq!(report["paths"].as_array().unwrap().len(), REPORT_LIMIT);
        assert_eq!(report["complete"], false);
    }
}

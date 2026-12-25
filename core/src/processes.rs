//! The operating system's process tree, and the processes a host run started in it.
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(any(test, not(any(target_os = "linux", target_os = "macos"))))]
mod ps;

#[cfg(target_os = "linux")]
use linux::processes;
#[cfg(target_os = "macos")]
use macos::processes;
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
use ps::processes;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::{Instant, Interval, MissedTickBehavior, timeout};

/// A process that is started and orphaned between two inspections cannot be attributed to its run.
const INSPECTION_INTERVAL: Duration = Duration::from_secs(1);
/// Bounds how long a run waits for the process table, including a scan that another run started.
const INSPECTION_LIMIT: Duration = Duration::from_secs(5);

/// One entry of the process table.
#[derive(Clone, Debug, PartialEq)]
struct Process {
    id: i32,
    parent: i32,
    /// Start time as the operating system reports it. Only equality has a meaning: with the same `id`,
    /// a different value is a later process that received a reused ID.
    started: String,
}

/// The process table at one moment, without init and hbridge itself, which never belong to a run.
struct Snapshot {
    began: Instant,
    processes: HashMap<i32, Process>,
    children: HashMap<i32, Vec<i32>>,
}

impl Snapshot {
    fn take() -> Result<Self, String> {
        let began = Instant::now();
        let listed = processes().map_err(|e| format!("could not read the process table: {e}"))?;
        let own = std::process::id() as i32;
        // An unmounted or foreign /proc must not pass for a run without descendants.
        if !listed.iter().any(|process| process.id == own) {
            return Err("the process table does not contain hbridge itself".into());
        }
        Ok(Self::index(
            began,
            listed
                .into_iter()
                .filter(|process| process.id > 1 && process.id != own),
        ))
    }

    fn index(began: Instant, listed: impl IntoIterator<Item = Process>) -> Self {
        let mut snapshot = Self {
            began,
            processes: HashMap::new(),
            children: HashMap::new(),
        };
        for process in listed {
            let siblings = snapshot.children.entry(process.parent).or_default();
            siblings.push(process.id);
            snapshot.processes.insert(process.id, process);
        }
        snapshot
    }

    fn is_running(&self, id: i32, started: &str) -> bool {
        self.processes
            .get(&id)
            .is_some_and(|process| process.started == started)
    }

    /// Everything below `roots`, without the roots.
    fn descendants(&self, roots: Vec<i32>) -> Vec<&Process> {
        let mut seen: HashSet<i32> = roots.iter().copied().collect();
        let mut parents = roots;
        let mut found = Vec::new();
        while let Some(parent) = parents.pop() {
            for child in self.children.get(&parent).into_iter().flatten() {
                if seen.insert(*child) {
                    parents.push(*child);
                    found.extend(self.processes.get(child));
                }
            }
        }
        found
    }
}

/// Lets concurrent runs use one scan of the process table.
struct SnapshotCache(Mutex<Option<Arc<Snapshot>>>);

impl SnapshotCache {
    const fn new() -> Self {
        Self(Mutex::const_new(None))
    }

    /// Returns a snapshot that began at or after `earliest`, scanning only when there is none yet.
    async fn since(&'static self, earliest: Instant) -> Result<Arc<Snapshot>, String> {
        let newest = async {
            let mut cached = self.0.lock().await;
            if let Some(snapshot) = cached.as_ref().filter(|s| s.began >= earliest) {
                return Ok(Arc::clone(snapshot));
            }
            // The blocking task owns the lock, so a stalled scan never occupies more than one thread.
            tokio::task::spawn_blocking(move || {
                let snapshot = Arc::new(Snapshot::take()?);
                *cached = Some(Arc::clone(&snapshot));
                Ok(snapshot)
            })
            .await
            .map_err(|e| format!("process inspection failed: {e}"))?
        };
        timeout(INSPECTION_LIMIT, newest)
            .await
            .map_err(|_| "process inspection timed out".to_owned())?
    }
}

static SNAPSHOTS: SnapshotCache = SnapshotCache::new();

/// The latest inspection time. All runs share these times, so that one snapshot serves every run.
fn latest_tick() -> Instant {
    static FIRST: OnceLock<Instant> = OnceLock::new();
    let first = *FIRST.get_or_init(Instant::now);
    let now = Instant::now();
    let since_tick = (now - first).as_nanos() % INSPECTION_INTERVAL.as_nanos();
    now - Duration::from_nanos(since_tick as u64)
}

/// Fires immediately, then at every shared inspection time.
pub(crate) fn inspection_timer() -> Interval {
    let mut timer = tokio::time::interval_at(latest_tick(), INSPECTION_INTERVAL);
    timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
    timer
}

/// Signals the process group of a command that hbridge started as the leader of its own group.
#[cfg(unix)]
pub(crate) fn signal_group(leader: u32, signal: i32) {
    // SAFETY: `kill` accesses no memory. No started command has the ID 0 or 1, whose negation would address hbridge's
    // own group or every process. The group keeps its ID while it has a member, even after its leader was reaped. An
    // empty group gives the ID up, but systems assign IDs in turn, and in practice they do not come round in the few
    // seconds between the end of a command and the last call for it.
    unsafe { libc::kill(-(leader as i32), signal) };
}

/// How recent the process information must be.
#[derive(Clone, Copy)]
pub(crate) enum Freshness {
    /// Not older than the latest inspection time. Enough to discover processes.
    LatestTick,
    /// Read after the call. Required for sending signals, because process IDs are reused.
    Now,
}

/// The processes that descend from a run's leader, including those that left its process group or whose
/// parent has exited.
pub(crate) struct Lineage {
    leader_started: Instant,
    /// Start identity by process ID.
    known: HashMap<i32, String>,
}

impl Lineage {
    /// Call after the leader was started: in an older snapshot its ID may belong to another process.
    pub fn of_started_leader() -> Self {
        Self {
            leader_started: Instant::now(),
            known: HashMap::new(),
        }
    }

    /// Records new descendants and returns the IDs of all that still run. The leader is not included.
    /// Pass no `leader` once it was reaped, because its ID may then belong to another process.
    pub async fn inspect(
        &mut self,
        leader: Option<u32>,
        freshness: Freshness,
    ) -> Result<Vec<i32>, String> {
        let earliest = match freshness {
            Freshness::LatestTick => latest_tick().max(self.leader_started),
            Freshness::Now => Instant::now(),
        };
        let snapshot = SNAPSHOTS.since(earliest).await?;
        Ok(self.update(leader.map(|id| id as i32), &snapshot))
    }

    fn update(&mut self, leader: Option<i32>, snapshot: &Snapshot) -> Vec<i32> {
        self.known
            .retain(|id, started| snapshot.is_running(*id, started));
        let roots = self.known.keys().copied().chain(leader).collect();
        for process in snapshot.descendants(roots) {
            self.known.insert(process.id, process.started.clone());
        }
        self.known.keys().copied().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Child, Command, Stdio};

    const LEADER: i32 = 100;

    fn process(id: i32, parent: i32, started: &str) -> Process {
        Process {
            id,
            parent,
            started: started.into(),
        }
    }

    fn snapshot(listed: impl IntoIterator<Item = Process>) -> Snapshot {
        Snapshot::index(Instant::now(), listed)
    }

    fn sorted(mut ids: Vec<i32>) -> Vec<i32> {
        ids.sort_unstable();
        ids
    }

    #[test]
    fn lineage_keeps_orphans_and_the_processes_they_start_later() {
        let mut lineage = Lineage::of_started_leader();
        let intact = snapshot([
            process(LEADER, 50, "1"),
            process(101, LEADER, "2"),
            process(102, 101, "3"),
            process(900, 1, "1"),
        ]);
        assert_eq!(sorted(lineage.update(Some(LEADER), &intact)), [101, 102]);

        let orphaned = snapshot([
            process(LEADER, 50, "1"),
            process(102, 1, "3"),
            process(103, 102, "4"),
            process(900, 1, "1"),
        ]);
        assert_eq!(sorted(lineage.update(Some(LEADER), &orphaned)), [102, 103]);

        let orphaned_twice = snapshot([process(103, 1, "4"), process(900, 1, "1")]);
        assert_eq!(lineage.update(None, &orphaned_twice), [103]);
    }

    #[test]
    fn recycled_and_vanished_ids_leave_the_lineage() {
        let mut lineage = Lineage::of_started_leader();
        let running = snapshot([
            process(101, LEADER, "2"),
            process(102, 101, "3"),
            process(103, LEADER, "3"),
        ]);
        assert_eq!(
            sorted(lineage.update(Some(LEADER), &running)),
            [101, 102, 103]
        );

        // 101 is now a stranger with a child, 102 ended, and 103 still runs.
        let recycled = snapshot([
            process(101, 1, "9"),
            process(104, 101, "9"),
            process(103, 1, "3"),
        ]);
        assert_eq!(lineage.update(None, &recycled), [103]);
    }

    #[test]
    fn a_reaped_leaders_id_does_not_adopt_strangers() {
        let strangers = snapshot([process(LEADER, 50, "9"), process(101, LEADER, "9")]);
        let mut lineage = Lineage::of_started_leader();
        assert_eq!(lineage.update(None, &strangers), Vec::<i32>::new());
    }

    async fn listed_by(source: fn() -> std::io::Result<Vec<Process>>) -> HashMap<i32, Process> {
        let listed = tokio::task::spawn_blocking(source).await.unwrap().unwrap();
        listed.into_iter().map(|p| (p.id, p)).collect()
    }

    /// Includes processes of other users, which a run must be able to look past.
    #[tokio::test]
    async fn native_process_table_agrees_with_ps() {
        let before = listed_by(ps::processes).await;
        let native = listed_by(processes).await;
        let after = listed_by(ps::processes).await;
        let unchanged: Vec<_> = before
            .values()
            .filter(|process| after.get(&process.id) == Some(process))
            .collect();
        assert!(
            unchanged
                .iter()
                .any(|process| process.id == std::process::id() as i32)
        );
        for process in unchanged {
            let found = native.get(&process.id).map(|p| (p.id, p.parent));
            assert_eq!(found, Some((process.id, process.parent)));
        }
    }

    struct KilledOnDrop(Child);
    impl Drop for KilledOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn shell(script: &str) -> KilledOnDrop {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]).stdout(Stdio::piped());
        KilledOnDrop(command.spawn().unwrap())
    }

    #[tokio::test]
    async fn start_identity_survives_exec_but_not_the_process() {
        let mut child = shell("read line; exec sleep 30");
        let id = child.0.id() as i32;
        let started = listed_by(processes).await[&id].started.clone();
        assert!(Snapshot::take().unwrap().is_running(id, &started));

        child.0.kill().unwrap();
        child.0.wait().unwrap();
        assert!(!Snapshot::take().unwrap().is_running(id, &started));
    }

    #[tokio::test]
    async fn concurrent_requests_share_one_scan_that_is_never_too_old() {
        static CACHE: SnapshotCache = SnapshotCache::new();
        let asked = Instant::now();
        let (first, second) = tokio::join!(CACHE.since(asked), CACHE.since(asked));
        let (first, second) = (first.unwrap(), second.unwrap());
        assert!(Arc::ptr_eq(&first, &second));
        assert!(first.began >= asked);

        let later = Instant::now();
        assert!(CACHE.since(later).await.unwrap().began >= later);
    }

    #[tokio::test]
    async fn runs_inspect_at_once_and_then_at_shared_times() {
        let mut early = inspection_timer();
        early.tick().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        let started = Instant::now();
        let mut late = inspection_timer();
        late.tick().await;
        assert!(started.elapsed() < INSPECTION_INTERVAL / 2);
        // The later run may have started after the next shared time.
        let (early, late) = (early.tick().await, late.tick().await);
        assert!(early == late || early + INSPECTION_INTERVAL == late);
    }
}

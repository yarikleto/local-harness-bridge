//! Where a session keeps its files. It is not in the system's temporary directory, because that may be emptied before
//! the user recovers kept commits.
use serde_json::{Value, json};
use std::fs::{self, DirBuilder, File};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::process::Stdio;
use std::time::Duration;
use tokio::time::{Instant, sleep, timeout_at};

/// For all directories of a run together.
const REMOVAL_LIMIT: Duration = Duration::from_secs(5);
const REMOVAL_PAUSE: Duration = Duration::from_millis(100);

/// A directory only this user can enter. Its lock ends with the process, so a later import can tell a run that is
/// still active from one that was killed.
pub(super) struct WorkDirectory {
    path: PathBuf,
    content: Content,
    lock: File,
}

#[derive(PartialEq)]
enum Content {
    /// Only what hbridge wrote. Dropping the directory removes it.
    Prepared,
    /// Possibly the only copy of an agent's commits. Only `remove` deletes it, so an interrupted run loses nothing.
    Work,
}

impl WorkDirectory {
    pub fn create(path: &Path) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        DirBuilder::new().mode(0o700).create(path)?;
        let mut directory = Self::open(path)?;
        directory.content = Content::Prepared;
        Ok(directory)
    }

    /// Takes over a directory that an earlier session left behind.
    pub fn open(path: &Path) -> io::Result<Self> {
        let path = path.canonicalize()?;
        let lock = File::open(&path)?;
        // SAFETY: `lock` keeps the descriptor open for the whole call, and flock accesses no memory of ours.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let problem = io::Error::last_os_error();
            return Err(match problem.kind() {
                io::ErrorKind::WouldBlock => io::Error::other("its run is still active"),
                _ => problem,
            });
        }
        Ok(Self {
            path,
            content: Content::Work,
            lock,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// From now on the agent can write here.
    pub fn hand_over(&mut self) {
        self.content = Content::Work;
    }

    /// Call this only after every container that used the directory is gone. Returns a cleanup issue if the
    /// directory still exists at the deadline.
    async fn remove(self, deadline: Instant) -> Option<Value> {
        let mut problem = "removal did not finish in time".to_owned();
        let removal = async {
            loop {
                let path = self.path.clone();
                match tokio::task::spawn_blocking(move || fs::remove_dir_all(path)).await {
                    Ok(Ok(())) => return,
                    Ok(Err(e)) if e.kind() == io::ErrorKind::NotFound => return,
                    Ok(Err(e)) => problem = e.to_string(),
                    Err(e) => problem = e.to_string(),
                }
                allow_deletion(&self.path).await;
                sleep(REMOVAL_PAUSE).await;
            }
        };
        if timeout_at(deadline, removal).await.is_ok() {
            return None;
        }
        Some(json!({
            "resource":"scratch", "name":self.path.to_string_lossy(), "message":problem
        }))
    }
}

/// Removes directories whose work has been imported. Returns cleanup issues.
pub(super) async fn remove_all(directories: Vec<WorkDirectory>) -> Vec<Value> {
    remove_until(directories, Instant::now() + REMOVAL_LIMIT).await
}

async fn remove_until(directories: Vec<WorkDirectory>, deadline: Instant) -> Vec<Value> {
    let mut issues = Vec::new();
    for directory in directories {
        issues.extend(directory.remove(deadline).await);
    }
    issues
}

/// Docker Desktop gives a directory on which it mounts something inside another mount the access rule "deny delete". It
/// lifts the rule some time after the container is gone, but never if the agent has renamed the directory.
#[cfg(target_os = "macos")]
async fn allow_deletion(directory: &Path) {
    // Never follows symbolic links, which the agent may have left. A failure shows in the next attempt to delete.
    let _ = tokio::process::Command::new("/bin/chmod")
        .args(["-R", "-P", "-N"])
        .arg(directory)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .kill_on_drop(true)
        .status()
        .await;
}

#[cfg(not(target_os = "macos"))]
async fn allow_deletion(_directory: &Path) {}

impl Drop for WorkDirectory {
    fn drop(&mut self) {
        if self.content == Content::Prepared {
            // A few files of hbridge remain if this fails, which harms nothing.
            let _ = fs::remove_dir_all(&self.path);
        }
        // Closing is not enough: a process that is just being started holds copies of all descriptors.
        // SAFETY: `lock` keeps the descriptor open for the whole call, and flock accesses no memory of ours.
        unsafe { libc::flock(self.lock.as_raw_fd(), libc::LOCK_UN) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A directory whose content cannot be deleted until `release`.
    fn refusing(parent: &Path) -> (WorkDirectory, PathBuf) {
        let directory = WorkDirectory::create(&parent.join("work")).unwrap();
        let locked = directory.path().join("locked");
        fs::create_dir_all(locked.join("mount-point")).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();
        (directory, locked)
    }

    fn release(locked: &Path) {
        fs::set_permissions(locked, fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn the_lock_ends_with_its_owner_even_if_a_process_has_a_copy() {
        let parent = tempfile::tempdir().unwrap();
        let mut directory = WorkDirectory::create(&parent.path().join("work")).unwrap();
        directory.hand_over();
        let path = directory.path().to_owned();
        assert!(WorkDirectory::open(&path).is_err());
        let _copy = directory.lock.try_clone().unwrap();
        drop(directory);
        WorkDirectory::open(&path).unwrap();
    }

    #[tokio::test]
    async fn removal_waits_until_the_directory_is_released() {
        let parent = tempfile::tempdir().unwrap();
        let (directory, locked) = refusing(parent.path());
        let path = directory.path().to_owned();
        let (issues, ()) = tokio::join!(remove_all(vec![directory]), async {
            sleep(3 * REMOVAL_PAUSE).await;
            assert!(locked.exists());
            release(&locked);
        });
        assert_eq!(issues, Vec::<Value>::new());
        assert!(!path.exists());
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn access_rules_of_mount_points_are_lifted_only_inside_the_directory() {
        let rules = |path: &Path, change: &[&str]| {
            let mut command = std::process::Command::new("/bin/chmod");
            assert!(command.args(change).arg(path).status().unwrap().success());
        };
        let parent = tempfile::tempdir().unwrap();
        let outside = parent.path().join("outside");
        fs::create_dir(&outside).unwrap();
        rules(&outside, &["+a", "everyone deny delete"]);
        let directory = WorkDirectory::create(&parent.path().join("work")).unwrap();
        let path = directory.path().to_owned();
        let renamed = path.join("moved/mount-point");
        fs::create_dir_all(&renamed).unwrap();
        rules(&renamed, &["+a", "everyone deny delete"]);
        std::os::unix::fs::symlink(&outside, path.join("link")).unwrap();
        assert!(fs::remove_dir(&renamed).is_err());

        assert_eq!(remove_all(vec![directory]).await, Vec::<Value>::new());
        assert!(!path.exists());
        assert!(fs::remove_dir(&outside).is_err(), "the link was followed");
        rules(&outside, &["-N"]);
    }

    #[tokio::test]
    async fn a_directory_that_stays_is_reported() {
        let parent = tempfile::tempdir().unwrap();
        let (directory, locked) = refusing(parent.path());
        let path = directory.path().to_owned();
        let issues = remove_until(vec![directory], Instant::now() + 3 * REMOVAL_PAUSE).await;
        release(&locked);
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0]["resource"], "scratch");
        assert_eq!(issues[0]["name"], path.to_string_lossy().as_ref());
        assert!(
            issues[0]["message"].as_str().unwrap().contains("denied"),
            "{issues:?}"
        );
    }
}

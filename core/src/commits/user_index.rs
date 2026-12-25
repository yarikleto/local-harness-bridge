//! Moves the user's index along with the checked-out branch, without looking at files in the working tree.
use super::host_git::{Failure, HostGit, Input};
use super::private_dir::{modified, restore_modified};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Editors often run Git in the background, which locks the index for a moment.
const LOCK_ATTEMPTS: usize = 15;
const LOCK_PAUSE: Duration = Duration::from_millis(200);

/// An update that is known to keep everything the user staged. Entries change only where the commits change files,
/// and only if the user has not staged something else for the same file.
pub(super) struct IndexUpdate<'a> {
    git: &'a HostGit,
    index: PathBuf,
    from: String,
    to: &'a str,
}

impl<'a> IndexUpdate<'a> {
    /// `from` is absent for a branch without commits. Fails, changing nothing, if staged content would be lost.
    pub async fn plan(
        git: &'a HostGit,
        index: PathBuf,
        from: Option<&str>,
        to: &'a str,
    ) -> Result<Self, Failure> {
        let from = match from {
            Some(commit) => commit.to_owned(),
            None => empty_tree(git).await?,
        };
        let update = Self {
            git,
            index,
            from,
            to,
        };
        update.read_tree(&["-n"], &update.from, to).await?;
        Ok(update)
    }

    /// A file that the update adds, but that is not in the working tree below `root` because the checkout is sparse. Git
    /// would show it as deleted: only commands that write files mark those that the patterns leave out.
    pub async fn left_out(&self, root: &Path) -> Result<Option<String>, Failure> {
        if !self.git.is_set("core.sparseCheckout").await? {
            return Ok(None);
        }
        let added = [
            "diff-tree",
            "-r",
            "-z",
            "--name-only",
            "--no-renames",
            "--diff-filter=A",
            &self.from,
            self.to,
        ];
        let added = self.git.run(&added, Input::Nothing).await?;
        let mut added = added
            .split(|byte| *byte == 0)
            .filter(|name| !name.is_empty());
        let missing = added.find(|name| {
            let file = root.join(OsStr::from_bytes(name));
            file.symlink_metadata().is_err()
        });
        Ok(missing.map(|name| String::from_utf8_lossy(name).into_owned()))
    }

    /// Changes nothing if the index is there already.
    pub async fn apply(&self) -> Result<(), Failure> {
        self.switch(&self.from, self.to).await
    }

    pub async fn undo(&self) -> Result<(), Failure> {
        self.switch(self.to, &self.from).await
    }

    async fn switch(&self, from: &str, to: &str) -> Result<(), Failure> {
        let written = modified(&self.index);
        self.read_tree(&[], from, to).await?;
        // Git has just written this file as the same user, so setting its time does not fail in practice. If it
        // did, only edits made in the same second as the user's last `git add` could go unnoticed.
        let _ = restore_modified(&self.index, written);
        Ok(())
    }

    /// What the user can run if `undo` fails.
    pub fn undo_command(&self) -> String {
        format!("git read-tree -m -i {} {}", self.to, self.from)
    }

    async fn read_tree(&self, options: &[&str], from: &str, to: &str) -> Result<(), Failure> {
        let args = [&["read-tree"], options, &["-m", "-i", from, to]].concat();
        let mut attempts = 1;
        loop {
            match self.git.run(&args, Input::Nothing).await {
                Err(failure)
                    if failure.message.contains("index.lock") && attempts < LOCK_ATTEMPTS =>
                {
                    attempts += 1;
                    tokio::time::sleep(LOCK_PAUSE).await;
                }
                outcome => return outcome.map(drop),
            }
        }
    }
}

async fn empty_tree(git: &HostGit) -> Result<String, Failure> {
    let name = ["hash-object", "-t", "tree", "--stdin"];
    let name = git.run(&name, Input::Text(b"")).await?;
    Ok(String::from_utf8_lossy(&name).trim().to_owned())
}

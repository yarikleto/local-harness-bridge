//! Git on the host, always for a Git directory that the agent cannot write. Hooks and the file system monitor are
//! off: a hook may call scripts in the workspace, which the agent could have changed.
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::time::timeout;

use crate::git_protection::{NO_FETCHES, REDIRECT_VARS};

const NO_COMMANDS: [&str; 4] = [
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "core.fsmonitor=false",
];
/// Enough for the names of hundreds of thousands of files. More is refused instead of buffered.
const OUTPUT_LIMIT: u64 = 64 * 1024 * 1024;

pub(super) enum Input<'a> {
    Nothing,
    Text(&'a [u8]),
    File(&'a Path),
}

#[derive(Debug)]
pub(super) struct Failure {
    /// Absent when Git did not finish by itself.
    pub code: Option<i32>,
    pub message: String,
}

impl Failure {
    fn new(message: impl ToString) -> Self {
        Self {
            code: None,
            message: message.to_string(),
        }
    }
}

impl From<Failure> for String {
    fn from(failure: Failure) -> Self {
        failure.message
    }
}

#[derive(Clone)]
pub(super) struct HostGit {
    git_dir: PathBuf,
    env: Vec<(&'static str, OsString)>,
    limit: Duration,
}

impl HostGit {
    /// `limit` bounds each command.
    pub fn new(git_dir: &Path, limit: Duration) -> Self {
        Self {
            git_dir: git_dir.to_owned(),
            env: Vec::new(),
            limit,
        }
    }

    /// Uses another index than the user's.
    pub fn with_index(mut self, index: &Path) -> Self {
        self.env.push(("GIT_INDEX_FILE", index.into()));
        self
    }

    /// Writes new objects to `directory` and still finds those in `objects`, the repository's own.
    pub fn with_quarantine(mut self, directory: &Path, objects: &Path) -> Self {
        self.env.push(("GIT_OBJECT_DIRECTORY", directory.into()));
        let mut quoted = OsString::from("\"");
        quoted.push(
            objects
                .to_string_lossy()
                .replace('\\', "\\\\")
                .replace('"', "\\\""),
        );
        quoted.push("\"");
        self.env.push(("GIT_ALTERNATE_OBJECT_DIRECTORIES", quoted));
        self
    }

    pub async fn run(&self, args: &[&str], input: Input<'_>) -> Result<Vec<u8>, Failure> {
        let mut command = Command::new("git");
        command
            .args(NO_COMMANDS)
            .arg("--git-dir")
            .arg(&self.git_dir)
            .args(args)
            .current_dir(&self.git_dir)
            .env("LC_ALL", "C")
            .env("GIT_TERMINAL_PROMPT", "0")
            // Objects are judged as they are, and missing ones are an error instead of a reason to fetch.
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .envs(NO_FETCHES)
            .stdin(match input {
                Input::Nothing => Stdio::null(),
                Input::Text(_) => Stdio::piped(),
                Input::File(path) => std::fs::File::open(path).map_err(Failure::new)?.into(),
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Ctrl-C in a terminal reaches its whole process group, but an import has to finish.
            .process_group(0)
            .kill_on_drop(true);
        for key in REDIRECT_VARS {
            command.env_remove(key);
        }
        command.envs(self.env.iter().map(|(key, value)| (key, value)));
        let mut child = command
            .spawn()
            .map_err(|e| Failure::new(format!("cannot run git: {e}")))?;
        let (stdin, stdout, stderr) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take());
        let feed = async {
            if let (Some(mut stdin), Input::Text(text)) = (stdin, input) {
                // Git may stop reading early. Its exit status tells whether that was an error.
                let _ = stdin.write_all(text).await;
            }
            Ok(())
        };
        let finished = async {
            tokio::try_join!(feed, read(stdout), read(stderr), async {
                child.wait().await.map_err(Failure::new)
            })
        };
        let name = args.iter().find(|arg| !arg.starts_with('-')).unwrap_or(&"");
        let ((), stdout, stderr, status) =
            timeout(self.limit, finished).await.map_err(|_| {
                Failure::new(format!(
                    "git {name} did not finish within {} seconds",
                    self.limit.as_secs()
                ))
            })??;
        if status.success() {
            return Ok(stdout);
        }
        let stderr = String::from_utf8_lossy(&stderr);
        Err(Failure {
            code: status.code(),
            message: format!("git {name} failed: {}", stderr.trim()),
        })
    }

    pub async fn text(&self, args: &[&str]) -> Result<String, Failure> {
        let output = self.run(args, Input::Nothing).await?;
        Ok(String::from_utf8_lossy(&output)
            .trim_end_matches('\n')
            .to_owned())
    }

    /// A boolean setting. One that is not set counts as false.
    pub async fn is_set(&self, setting: &str) -> Result<bool, Failure> {
        let query = ["config", "--type=bool", "--default=false", "--get", setting];
        Ok(self.text(&query).await? == "true")
    }

    /// The answer of a command that exits with 1 to say no.
    pub async fn holds(&self, args: &[&str]) -> Result<bool, Failure> {
        match self.run(args, Input::Nothing).await {
            Ok(_) => Ok(true),
            Err(failure) if failure.code == Some(1) => Ok(false),
            Err(failure) => Err(failure),
        }
    }
}

async fn read(pipe: Option<impl AsyncRead + Unpin>) -> Result<Vec<u8>, Failure> {
    let mut output = Vec::new();
    if let Some(pipe) = pipe {
        let size = pipe
            .take(OUTPUT_LIMIT + 1)
            .read_to_end(&mut output)
            .await
            .map_err(Failure::new)?;
        if size as u64 > OUTPUT_LIMIT {
            return Err(Failure::new(format!(
                "Git printed more than {OUTPUT_LIMIT} bytes, which hbridge does not process"
            )));
        }
    }
    Ok(output)
}

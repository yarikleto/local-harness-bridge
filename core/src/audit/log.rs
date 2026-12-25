//! The log file: where the operator put it, which files are acceptable, and how a line is added.
use serde_json::Value;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

const LOG_VARIABLE: &str = "HBRIDGE_AUDIT_LOG";
/// Records name clients, directories, and sessions, so only the service user may read them.
const LOG_MODE: u32 = 0o600;

#[derive(Clone)]
pub struct AuditLog {
    path: PathBuf,
}

impl AuditLog {
    /// Reads hbridge's own environment. A run's `env` belongs to the provider and is never consulted.
    /// An empty value is an error, because it is more likely a broken deployment than a decision.
    pub fn configured() -> Result<Option<Self>, String> {
        let Some(value) = std::env::var_os(LOG_VARIABLE) else {
            return Ok(None);
        };
        Self::at(PathBuf::from(value)).map(Some)
    }

    /// The log that a command needs in order to work at all.
    pub fn required() -> Result<Self, String> {
        Self::configured()?.ok_or_else(|| format!("{LOG_VARIABLE} is not set"))
    }

    pub fn at(path: PathBuf) -> Result<Self, String> {
        if path.is_absolute() {
            Ok(Self { path })
        } else {
            Err(format!("{LOG_VARIABLE} must be an absolute path"))
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn check_writable(&self) -> Result<(), String> {
        self.open_for_append().map(drop)
    }

    pub fn open_for_reading(&self) -> Result<File, String> {
        self.open(OpenOptions::new().read(true))
    }

    /// Adds one line with one write in append mode, so lines from other hbridge processes cannot land inside
    /// it. Opening the file each time lets external tools rotate it by renaming; the lock ends with the file.
    pub fn append(&self, record: &Value) -> Result<(), String> {
        let mut file = self.open_for_append()?;
        let failed = |e: io::Error| self.problem(&e.to_string());
        let mut line = Vec::new();
        // A full disk or a crash can leave a partial line. Ending it here keeps it from spoiling this record.
        // Without the lock, a line that another process is still writing would look the same.
        if ends_inside_line(&file).map_err(failed)? {
            line.push(b'\n');
        }
        line.extend(record.to_string().into_bytes());
        line.push(b'\n');
        let written = file.write(&line).map_err(failed)?;
        if written != line.len() {
            return Err(self.problem(&format!("wrote {written} of {} bytes", line.len())));
        }
        Ok(())
    }

    fn open_for_append(&self) -> Result<File, String> {
        let file = self.open(
            OpenOptions::new()
                .read(true)
                .append(true)
                .create(true)
                .mode(LOG_MODE),
        )?;
        lock(&file).map_err(|e| self.problem(&format!("could not lock the file: {e}")))?;
        Ok(file)
    }

    fn open(&self, options: &mut OpenOptions) -> Result<File, String> {
        // O_NONBLOCK keeps a FIFO from blocking the open. It has no effect on the regular files accepted below.
        let file = options
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(&self.path)
            .map_err(|e| match e.raw_os_error() {
                Some(libc::ELOOP) => self.problem("symbolic links are refused"),
                _ => self.problem(&e.to_string()),
            })?;
        let info = file.metadata().map_err(|e| self.problem(&e.to_string()))?;
        if info.is_file() {
            Ok(file)
        } else {
            Err(self.problem("not a regular file"))
        }
    }

    fn problem(&self, reason: &str) -> String {
        format!("audit log {}: {reason}", self.path.display())
    }
}

/// Waits until no other run holds the file. The lock belongs to this open file, so it also separates runs of
/// one process.
fn lock(file: &File) -> io::Result<()> {
    loop {
        // SAFETY: `file` keeps the descriptor open for the whole call, and flock accesses no memory of ours.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok(());
        }
        let problem = io::Error::last_os_error();
        if problem.kind() != io::ErrorKind::Interrupted {
            return Err(problem);
        }
    }
}

fn ends_inside_line(file: &File) -> io::Result<bool> {
    let length = file.metadata()?.len();
    if length == 0 {
        return Ok(false);
    }
    let mut last = [0];
    // The file may have been truncated since its length was read; it then ends wherever it ends now.
    let read = file.read_at(&mut last, length - 1)?;
    Ok(read == 1 && last[0] != b'\n')
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn creates_a_private_file_and_ends_a_partial_line() {
        let dir = tempfile::tempdir().unwrap();
        let log = AuditLog::at(dir.path().join("audit.jsonl")).unwrap();
        log.append(&json!({"n":1})).unwrap();
        let mode = std::fs::metadata(log.path()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let mut file = OpenOptions::new().append(true).open(log.path()).unwrap();
        file.write_all(b"{\"n\":").unwrap();
        log.append(&json!({"n":3})).unwrap();
        assert_eq!(
            std::fs::read_to_string(log.path()).unwrap(),
            "{\"n\":1}\n{\"n\":\n{\"n\":3}\n"
        );
    }
}

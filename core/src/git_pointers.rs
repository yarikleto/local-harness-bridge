//! Follows the files that lead from a checkout to its Git directories. Git itself gives up on a damaged repository
//! and may follow settings that an agent wrote.
use std::ffi::OsStr;
use std::fs::File;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// Git's pointer files hold one path; anything longer is not one.
const POINTER_LIMIT: u64 = 16 * 1024;

/// Reads the path stored in one of Git's pointer files, as Git does: up to the first NUL, in any encoding, and relative
/// to the file's directory. The path may lead through symlinks, or to nothing.
pub(crate) fn read(file: &Path, prefix: &str) -> Option<PathBuf> {
    // Opening a FIFO would block.
    if !file.is_file() {
        return None;
    }
    let mut content = Vec::new();
    File::open(file)
        .ok()?
        .take(POINTER_LIMIT)
        .read_to_end(&mut content)
        .ok()?;
    let text = content.split(|byte| *byte == 0).next()?;
    let path = text.strip_prefix(prefix.as_bytes())?;
    let line_end = path.iter().rposition(|byte| !b"\r\n".contains(byte))?;
    Some(file.parent()?.join(OsStr::from_bytes(&path[..=line_end])))
}

/// The Git directory that a `.git` entry stands for, and the one it shares with other worktrees if that is another.
/// Empty when the entry leads nowhere at all.
pub(crate) fn git_directories(marker: &Path) -> Vec<PathBuf> {
    let own = if marker.is_dir() {
        Some(marker.to_owned())
    } else {
        read(marker, "gitdir: ")
    };
    let shared = own
        .as_ref()
        .and_then(|own| read(&own.join("commondir"), ""));
    own.into_iter().chain(shared).collect()
}

/// Whether everything exists that a `.git` entry leads to. If not, whoever creates the rest decides what Git does.
pub(crate) fn is_connected(marker: &Path) -> bool {
    let directories = git_directories(marker);
    !directories.is_empty() && directories.iter().all(|directory| directory.exists())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pointers_are_read_like_git_reads_them() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join(".git");
        for (content, target) in [
            (&b"gitdir: ../store\n"[..], Some(&b"../store"[..])),
            (b"gitdir: ../store\r\n\n", Some(b"../store")),
            (b"gitdir: ../sto\xffre ", Some(b"../sto\xffre ")),
            (b"gitdir: ../store\0ignored", Some(b"../store")),
            (b"gitdir: \n", None),
            (b"../store", None),
            (b"", None),
        ] {
            std::fs::write(&marker, content).unwrap();
            let target = target.map(|path| dir.path().join(OsStr::from_bytes(path)));
            assert_eq!(read(&marker, "gitdir: "), target, "{content:?}");
        }
    }

    #[test]
    fn an_entry_is_connected_when_every_directory_it_needs_exists() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join(".git");
        assert!(!is_connected(&marker));
        std::fs::write(&marker, "gitdir: own").unwrap();
        assert!(!is_connected(&marker));
        let own = dir.path().join("own");
        std::fs::create_dir(&own).unwrap();
        assert!(is_connected(&marker));
        std::fs::write(own.join("commondir"), "../shared\n").unwrap();
        assert!(!is_connected(&marker));
        let shared = own.join("../shared");
        std::fs::create_dir(&shared).unwrap();
        assert!(is_connected(&marker));
        assert_eq!(git_directories(&marker), [own, shared]);
    }
}

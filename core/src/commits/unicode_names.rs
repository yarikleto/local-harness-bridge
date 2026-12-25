//! File names that macOS stores in decomposed Unicode, such as "й" as "и" and a breve.
//!
//! Git on macOS composes the names it finds on disk (`core.precomposeUnicode`), but Git in the container cannot. It
//! finds a tracked file by its composed name, because the shared file system accepts both forms, and then takes the
//! stored name for another file. `git add --all` would add the same file a second time.
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use unicode_normalization::UnicodeNormalization;

/// Git sets it in every repository that it creates on macOS.
pub(super) const SETTING: &str = "core.precomposeUnicode";

/// Whether Git on macOS would use a shorter, composed form of the name. Characters that normalization only replaces by
/// others, which Git leaves alone, do not count.
pub(super) fn is_decomposed(name: &[u8]) -> bool {
    !name.is_ascii()
        && std::str::from_utf8(name).is_ok_and(|name| name.nfc().count() < name.chars().count())
}

/// The form for comparisons. Names that are not UTF-8 stay as they are.
pub(super) fn composed(path: &Path) -> PathBuf {
    match path.to_str() {
        Some(path) if !path.is_ascii() => path.nfc().collect::<String>().into(),
        _ => path.to_owned(),
    }
}

/// Finds the tracked files that are stored below `root` under another form of their name, and returns those forms.
/// `tracked` has names that end in NUL.
pub(super) fn stored_differently(root: &Path, tracked: &[u8]) -> Vec<PathBuf> {
    let mut directories = Directories::default();
    tracked
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_ascii())
        .filter_map(|name| {
            let tracked = Path::new(OsStr::from_bytes(name));
            let stored = directories.stored_path(root, tracked)?;
            (stored != tracked).then_some(stored)
        })
        .collect()
}

/// Stored names of directories' entries by their composed form, each directory read once.
#[derive(Default)]
struct Directories(HashMap<PathBuf, HashMap<PathBuf, OsString>>);

impl Directories {
    fn stored_path(&mut self, root: &Path, tracked: &Path) -> Option<PathBuf> {
        let mut stored = PathBuf::new();
        for part in tracked {
            if part.as_bytes().is_ascii() {
                stored.push(part);
                continue;
            }
            let directory = root.join(&stored);
            let entries = self
                .0
                .entry(directory)
                .or_insert_with_key(|directory| entries(directory));
            stored.push(entries.get(&composed(Path::new(part)))?);
        }
        Some(stored)
    }
}

/// Empty if the directory cannot be read: then its files are not there for the agent either.
fn entries(directory: &Path) -> HashMap<PathBuf, OsString> {
    let entries = std::fs::read_dir(directory).into_iter().flatten().flatten();
    let names = entries.map(|entry| entry.file_name());
    let names = names.filter(|name| !name.as_bytes().is_ascii());
    names
        .map(|name| (composed(Path::new(&name)), name))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMPOSED: &str = "\u{439}";
    const DECOMPOSED: &str = "\u{438}\u{306}";

    #[test]
    fn only_names_that_git_would_compose_count_as_decomposed() {
        for name in [DECOMPOSED, "e\u{301}", "\u{1112}\u{1161}\u{11ab}"] {
            assert!(is_decomposed(name.as_bytes()), "{name}");
        }
        // The last two change under normalization, but Git keeps them.
        for name in ["plain", COMPOSED, "日本", "\u{212b}", "\u{f900}"] {
            assert!(!is_decomposed(name.as_bytes()), "{name}");
        }
        assert!(!is_decomposed(b"\xff"));
    }

    #[test]
    fn stored_names_are_found_in_every_part_of_a_path() {
        let dir = tempfile::tempdir().unwrap();
        let mixed = format!("{DECOMPOSED}/{COMPOSED}");
        for name in [DECOMPOSED.to_owned(), mixed.clone()] {
            std::fs::create_dir(dir.path().join(name)).unwrap();
        }
        let file = format!("{mixed}/{DECOMPOSED} a");
        std::fs::write(dir.path().join(&file), "").unwrap();
        std::fs::write(dir.path().join("日本"), "").unwrap();
        let tracked = format!(
            "plain\0日本\0{COMPOSED}/{COMPOSED}/{COMPOSED} a\0{COMPOSED}/absent{COMPOSED}\0"
        );
        assert_eq!(
            stored_differently(dir.path(), tracked.as_bytes()),
            [PathBuf::from(file)]
        );
    }
}

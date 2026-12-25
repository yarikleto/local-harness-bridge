//! Bind mounts for one container: nearest-ancestor access, mandatory read-only paths, and pinned parents.
use crate::sandbox::absolute;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Bind mounts of one container. Docker Desktop needs about 10 ms for each when a container starts, which has to stay
/// well below the 30 seconds that a start may take, and Linux less than 1 ms. All of them are arguments of one `docker`
/// command, which macOS limits to 1 MiB together with the environment.
const MOUNT_LIMIT: usize = 1000;

/// Refuses a run that needs more mounts than Docker can take, which only the protection of many repositories does.
pub(crate) fn check_limit(count: usize) -> Result<(), String> {
    if count <= MOUNT_LIMIT {
        return Ok(());
    }
    Err(format!(
        "protecting the Git repositories below the writable directories takes at least {count} mounts, and the limit \
         is {MOUNT_LIMIT}; choose directories with fewer repositories"
    ))
}

#[derive(Default)]
pub(crate) struct MountSet {
    mounts: BTreeMap<PathBuf, bool>,
    protective: HashSet<PathBuf>,
    /// Host paths of targets that show something other than the same path of the host.
    sources: HashMap<PathBuf, PathBuf>,
}

impl MountSet {
    pub fn add(&mut self, path: impl AsRef<Path>, writable: bool) -> Result<(), String> {
        let path = absolute(path);
        if writable {
            for protected in &self.protective {
                if path.starts_with(protected) {
                    return Err(mount_conflict(&path, protected));
                }
            }
        }
        self.mounts
            .entry(path)
            .and_modify(|w| *w |= writable)
            .or_insert(writable);
        Ok(())
    }

    /// Makes a path read-only and keeps it at that location for the container's lifetime.
    pub fn protect(&mut self, path: impl AsRef<Path>) -> Result<(), String> {
        let path = absolute(path);
        for (other, writable) in &self.mounts {
            if *writable && other.starts_with(&path) {
                return Err(mount_conflict(other, &path));
            }
        }
        self.protective.insert(path.clone());
        self.mounts.insert(path, false);
        Ok(())
    }

    /// Makes a directory inside a read-only one writable again. Call this after every `add` and `protect`.
    pub fn reopen(&mut self, path: impl AsRef<Path>) {
        self.mounts.insert(absolute(path), true);
    }

    /// Shows `source` at a path that belongs to something else, or to nothing, on the host. The container cannot
    /// move it away. Call this after every `add` and `protect`.
    pub fn substitute(
        &mut self,
        target: impl AsRef<Path>,
        source: impl AsRef<Path>,
        writable: bool,
    ) {
        let target = absolute(target);
        self.sources.insert(target.clone(), absolute(source));
        self.protective.insert(target.clone());
        self.mounts.insert(target, writable);
    }

    /// Targets inside another one, relative to it, with their host paths.
    pub fn below(&self, target: &Path) -> Vec<(PathBuf, PathBuf)> {
        let nested = self.mounts.keys().filter(|path| *path != target);
        nested
            .filter_map(|path| {
                Some((
                    path.strip_prefix(target).ok()?.to_owned(),
                    self.source(path).to_owned(),
                ))
            })
            .collect()
    }

    /// Fails if Docker cannot create these mounts, with a reason that names the directory instead of an argument.
    pub fn check(&self) -> Result<(), String> {
        // Each mount has two arguments.
        check_limit(self.flags().len() / 2)?;
        for path in self.mounts.keys().chain(&self.pinned_parents()) {
            let accepted = path
                .to_str()
                .is_some_and(|text| text.trim_end() == text && !text.contains("\r\n"));
            if !accepted {
                return Err(format!(
                    "Docker cannot mount {path:?}, because the name is not valid UTF-8 or ends with a space or a \
                     line break; rename it, or choose other directories"
                ));
            }
        }
        Ok(())
    }

    pub fn has_protected_paths(&self) -> bool {
        !self.protective.is_empty()
    }

    fn source<'a>(&'a self, target: &'a Path) -> &'a Path {
        self.sources.get(target).map_or(target, PathBuf::as_path)
    }

    pub fn flags(&self) -> Vec<String> {
        let pinned = self.pinned_parents();
        let mut requested = self.mounts.clone();
        for path in &pinned {
            requested.entry(path.clone()).or_insert(true);
        }
        let mut effective: Vec<(&Path, bool)> = Vec::new();
        let mut flags = Vec::new();
        for (path, writable) in &requested {
            let ancestor = effective
                .iter()
                .rev()
                .find(|(parent, _)| path.starts_with(parent));
            // A path below a substitute would show the substitute's content without a mount of its own.
            let redundant = !self.sources.contains_key(path)
                && ancestor.is_some_and(|(parent, access)| {
                    access == writable && !self.sources.contains_key(*parent)
                });
            if redundant && !pinned.contains(path) {
                continue;
            }
            effective.push((path, *writable));
            let source = csv_field(&format!("source={}", self.source(path).display()));
            let target = csv_field(&format!("target={}", path.display()));
            flags.extend([
                "--mount".to_owned(),
                format!(
                    "type=bind,{source},{target}{}",
                    if *writable { "" } else { ",readonly" }
                ),
            ]);
        }
        flags
    }

    /// Writable directories above a protected path. A read-only mount does not stop its parent from being
    /// renamed and replaced with an unprotected copy, but the kernel refuses to rename a mount point.
    fn pinned_parents(&self) -> BTreeSet<PathBuf> {
        let mut pinned = BTreeSet::new();
        for path in &self.protective {
            for parent in path.ancestors().skip(1) {
                match self.nearest(parent) {
                    // The host's directory at this path is not visible, and mounting it here would expose it.
                    Some(mount) if self.sources.contains_key(mount) => {}
                    Some(mount) => {
                        if self.mounts[mount] {
                            pinned.insert(parent.to_owned());
                        }
                    }
                    None => break,
                }
            }
        }
        pinned
    }

    /// The mount at or above a path that decides what the container sees there.
    fn nearest<'a>(&self, path: &'a Path) -> Option<&'a Path> {
        path.ancestors()
            .find(|parent| self.mounts.contains_key(*parent))
    }
}

fn mount_conflict(writable: &Path, protective: &Path) -> String {
    format!(
        "writable mount \"{}\" conflicts with mandatory read-only mount \"{}\"",
        writable.display(),
        protective.display()
    )
}

fn csv_field(text: &str) -> String {
    if text.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mounted(mounts: &MountSet) -> Vec<String> {
        mounts
            .flags()
            .into_iter()
            .filter(|flag| flag != "--mount")
            .collect()
    }

    #[test]
    fn protective_mounts_reject_writable_descendants_in_any_order() {
        let mut mounts = MountSet::default();
        mounts.add("/repo", true).unwrap();
        mounts.protect("/repo/.git/config").unwrap();
        assert!(mounts.add("/repo/.git/config/child", true).is_err());
        let mut inverse = MountSet::default();
        inverse.add("/repo/.git/hooks/custom", true).unwrap();
        assert!(inverse.protect("/repo/.git/hooks").is_err());
    }

    #[test]
    fn mount_access_uses_nearest_ancestor_and_csv_encoding() {
        let mut mounts = MountSet::default();
        mounts.add("/repo", true).unwrap();
        mounts.protect("/repo/.git").unwrap();
        mounts.add("/repo/.git/objects", false).unwrap();
        assert_eq!(mounts.flags().len(), 4);
        assert_eq!(csv_field("source=/tmp/a,\"b"), "\"source=/tmp/a,\"\"b\"");
    }

    #[test]
    fn writable_parents_of_protected_paths_become_mount_points() {
        let mut mounts = MountSet::default();
        mounts.add("/repo", true).unwrap();
        mounts.protect("/repo/vendor/lib/.git").unwrap();
        assert_eq!(
            mounted(&mounts),
            [
                "type=bind,source=/repo,target=/repo",
                "type=bind,source=/repo/vendor,target=/repo/vendor",
                "type=bind,source=/repo/vendor/lib,target=/repo/vendor/lib",
                "type=bind,source=/repo/vendor/lib/.git,target=/repo/vendor/lib/.git,readonly",
            ]
        );
    }

    #[test]
    fn substitutes_show_another_path_and_keep_nested_mounts() {
        let mut mounts = MountSet::default();
        mounts.add("/repo", true).unwrap();
        mounts.protect("/repo/.git").unwrap();
        mounts.protect("/repo/.git/modules/lib").unwrap();
        mounts.substitute("/repo/.git", "/private/git", true);
        mounts.substitute("/objects", "/repo/.git/objects", false);
        assert_eq!(
            mounted(&mounts),
            [
                "type=bind,source=/repo/.git/objects,target=/objects,readonly",
                "type=bind,source=/repo,target=/repo",
                "type=bind,source=/private/git,target=/repo/.git",
                "type=bind,source=/repo/.git/modules/lib,target=/repo/.git/modules/lib,readonly",
            ]
        );
        assert_eq!(
            mounts.below(Path::new("/repo/.git")),
            [("modules/lib".into(), "/repo/.git/modules/lib".into())]
        );
    }

    #[test]
    fn overlapping_workspaces_keep_the_inner_directory_pinned() {
        let mut mounts = MountSet::default();
        mounts.add("/work", true).unwrap();
        mounts.add("/work/repo", true).unwrap();
        mounts.protect("/work/repo/.git").unwrap();
        assert!(mounted(&mounts).contains(&"type=bind,source=/work/repo,target=/work/repo".into()));
    }

    #[test]
    fn checkouts_inside_a_protected_directory_can_be_writable_and_keep_their_own_protection() {
        let mut mounts = MountSet::default();
        mounts.add("/work", true).unwrap();
        for path in [
            "/work/repo.git",
            "/work/repo.git/main/.git",
            "/work/repo.git/main/a/lib/.git",
        ] {
            mounts.protect(path).unwrap();
        }
        mounts.reopen("/work/repo.git/main");
        let access: Vec<(PathBuf, bool)> = mounted(&mounts)
            .iter()
            .map(|flag| {
                let target = flag.split_once(",target=").unwrap().1;
                let path = target.trim_end_matches(",readonly");
                (path.into(), path == target)
            })
            .collect();
        let expected = [
            ("/work", true),
            ("/work/repo.git", false),
            ("/work/repo.git/main", true),
            ("/work/repo.git/main/.git", false),
            ("/work/repo.git/main/a", true),
            ("/work/repo.git/main/a/lib", true),
            ("/work/repo.git/main/a/lib/.git", false),
        ];
        assert_eq!(
            access,
            expected.map(|(path, writable)| (path.into(), writable))
        );
    }

    #[test]
    fn paths_that_docker_cannot_receive_are_refused_or_quoted() {
        use std::os::unix::ffi::OsStrExt;
        for name in [
            &b"/work/\xff/.git"[..],
            b"/work/a /.git",
            b"/work/a\n/.git",
            b"/work/a\r\nb/.git",
        ] {
            let mut mounts = MountSet::default();
            mounts.add("/work", true).unwrap();
            assert!(mounts.check().is_ok());
            mounts
                .protect(Path::new(std::ffi::OsStr::from_bytes(name)))
                .unwrap();
            let problem = mounts.check().unwrap_err();
            assert!(problem.contains("/work/"), "{problem}");
        }
        assert_eq!(csv_field("source=/a\nb"), "\"source=/a\nb\"");
    }
}

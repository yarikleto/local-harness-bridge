//! Builds the Git directory that the agent works with. It is a complete repository of its own, so nothing in it
//! refers to the original except the borrowed objects.
use super::Checkout;
use super::host_git::{Failure, HostGit, Input};
use super::policy::{Head, Snapshot};
use super::unicode_names;
use crate::git_protection;
use crate::mounts::MountSet;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Below the working directory of a session.
pub(super) const PRIVATE: &str = "git";
pub(super) const EMPTY: &str = "empty";
/// The refs at the start, as `<object> <name>` lines. The export compares the agent's refs with them.
pub(super) const REFS: &str = "refs";
/// Where containers find the borrowed objects.
const CONTAINER_OBJECTS: &str = "/hbridge/objects";
const COMMAND_LIMIT: Duration = Duration::from_secs(20);

/// Settings that decide what a commit contains. Everything else stays behind: hooks, filters, signing, aliases,
/// credentials, and remotes can run commands or reveal secrets.
const CARRIED_SETTINGS: [&str; 15] = [
    "user.name",
    "user.email",
    "author.name",
    "author.email",
    "committer.name",
    "committer.email",
    "core.filemode",
    "core.symlinks",
    "core.ignorecase",
    "core.autocrlf",
    "core.eol",
    "core.safecrlf",
    "core.sparsecheckout",
    "core.sparsecheckoutcone",
    "i18n.commitencoding",
];
/// Files that exist only while an operation waits for the user. Its state cannot be transferred.
const UNFINISHED: [&str; 5] = [
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "rebase-merge",
    "rebase-apply",
];

/// The user's repository when the run started.
pub(super) struct Baseline {
    pub root: PathBuf,
    /// Git directory shared by every worktree of the repository.
    pub common: PathBuf,
    pub git_dir: PathBuf,
    /// The repository's own object directory, then those it borrows from. Never empty.
    pub objects: Vec<PathBuf>,
    /// `sha1` or `sha256`.
    pub format: String,
    pub visible: Option<Vec<PathBuf>>,
    pub protected: Vec<PathBuf>,
    pub snapshot: Snapshot,
}

impl Baseline {
    pub fn to_json(&self) -> Value {
        json!({
            "root":self.root, "commonDir":self.common, "gitDir":self.git_dir, "objects":self.objects, "format":self.format,
            "visible":self.visible, "protected":self.protected, "head":self.snapshot.head.to_json()
        })
    }

    pub fn load(directory: &Path, saved: &Value) -> Result<Self, String> {
        let text = |value: &Value| {
            let text = value.as_str().map(str::to_owned);
            text.ok_or_else(|| "its manifest is incomplete".to_owned())
        };
        let paths = |value: &Value| -> Result<Vec<PathBuf>, String> {
            let items = value.as_array().ok_or("its manifest is incomplete")?;
            items.iter().map(|item| Ok(text(item)?.into())).collect()
        };
        let refs = fs::read(directory.join(REFS)).map_err(|e| e.to_string())?;
        let objects = paths(&saved["objects"])?;
        if objects.is_empty() {
            return Err("its manifest names no objects".into());
        }
        Ok(Self {
            root: text(&saved["root"])?.into(),
            common: text(&saved["commonDir"])?.into(),
            git_dir: text(&saved["gitDir"])?.into(),
            objects,
            format: text(&saved["format"])?,
            visible: match &saved["visible"] {
                Value::Null => None,
                visible => Some(paths(visible)?),
            },
            protected: paths(&saved["protected"])?,
            snapshot: Snapshot::parse(Head::from_json(&saved["head"])?, &refs),
        })
    }

    /// `id` keeps the objects of several repositories apart. `empty` is an empty file.
    pub fn mount_objects(&self, id: &str, mounts: &mut MountSet, empty: &Path) {
        for (index, objects) in self.objects.iter().enumerate() {
            let target = container_objects(id, index);
            mounts.substitute(&target, objects, false);
            // Names other directories by host paths. The private directory already borrows from all of them.
            let alternates = Path::new("info/alternates");
            if objects.join(alternates).exists() {
                mounts.substitute(target.join(alternates), empty, false);
            }
        }
    }
}

fn container_objects(id: &str, index: usize) -> PathBuf {
    Path::new(CONTAINER_OBJECTS)
        .join(id)
        .join(index.to_string())
}

/// Fills the working directory of the session `id`.
pub(super) async fn create(
    id: &str,
    directory: &Path,
    checkout: &Checkout,
) -> Result<Baseline, String> {
    refuse_foreign_checkout(checkout).await?;
    refuse_unfinished_operations(checkout)?;
    let git = HostGit::new(&checkout.git_dir, COMMAND_LIMIT);
    let settings = Settings::read(&git).await?;
    settings.refuse_partial_clone()?;
    let head = read_head(&git).await?;
    let refs = read_refs(&git).await?;
    let baseline = Baseline {
        root: checkout.root.clone(),
        common: checkout.common.clone(),
        git_dir: checkout.git_dir.clone(),
        objects: object_directories(&git, &checkout.common).await?,
        format: git.text(&["rev-parse", "--show-object-format"]).await?,
        visible: checkout.visible.clone(),
        protected: checkout.protected.clone(),
        snapshot: Snapshot::parse(head, &refs),
    };
    let private = PrivateFiles {
        configuration: settings.for_commits(&baseline),
        excludes: user_file(&git, "core.excludesFile", "ignore").await?,
        attributes: user_file(&git, "core.attributesFile", "attributes").await?,
        head: baseline.snapshot.head.file_content(),
        borrowed: (0..baseline.objects.len())
            .map(|index| format!("{}\n", container_objects(id, index).display()))
            .collect(),
        visible: checkout.visible.clone(),
        common: checkout.common.clone(),
        git_dir: checkout.git_dir.clone(),
        refs,
        duplicates: stored_duplicates(&git, &checkout.root).await?,
    };
    let target = directory.to_owned();
    // The index of a large repository has many megabytes.
    tokio::task::spawn_blocking(move || private.write(&target))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("cannot write {}: {e}", directory.display()))?;
    let index = checkout.git_dir.join("index");
    let written = modified(&index);
    adapt_index(&git, &directory.join(PRIVATE), checkout).await?;
    restore_modified(&directory.join(PRIVATE).join("index"), written)
        .map_err(|e| format!("cannot prepare the index: {e}"))?;
    Ok(baseline)
}

/// Tracked files that Git in the container would find a second time, under the names as they are stored.
async fn stored_duplicates(git: &HostGit, root: &Path) -> Result<Vec<PathBuf>, String> {
    if !git.is_set(unicode_names::SETTING).await? {
        return Ok(Vec::new());
    }
    let tracked = git.run(&["ls-files", "-z"], Input::Nothing).await?;
    let root = root.to_owned();
    // Reads the directories with such files.
    tokio::task::spawn_blocking(move || unicode_names::stored_differently(&root, &tracked))
        .await
        .map_err(|e| e.to_string())
}

/// `core.worktree` can place a checkout away from its Git directory. The private directory does not carry it over, so
/// Git would compare the wrong files with the index.
async fn refuse_foreign_checkout(checkout: &Checkout) -> Result<(), String> {
    let found = git_protection::git(&checkout.root, &["rev-parse", "--absolute-git-dir"]).await;
    match found {
        Ok(found) if Path::new(&found) == checkout.git_dir => Ok(()),
        _ => Err("core.worktree separates the checkout from its Git directory".into()),
    }
}

fn refuse_unfinished_operations(checkout: &Checkout) -> Result<(), String> {
    match UNFINISHED
        .iter()
        .find(|name| checkout.git_dir.join(name).exists())
    {
        None => Ok(()),
        Some(name) => Err(format!(
            "a merge, rebase, cherry-pick, or revert is in progress ({name} exists); finish or abort it"
        )),
    }
}

pub(super) async fn read_head(git: &HostGit) -> Result<Head, Failure> {
    match git.text(&["symbolic-ref", "--quiet", "HEAD"]).await {
        Ok(branch) => Ok(Head::Branch(branch)),
        Err(failure) if failure.code == Some(1) => {
            let commit = git.text(&["rev-parse", "--verify", "HEAD"]).await?;
            Ok(Head::Detached(commit))
        }
        Err(failure) => Err(failure),
    }
}

/// All refs except the stash, whose entries are in its log and therefore not usable from a ref alone.
pub(super) async fn read_refs(git: &HostGit) -> Result<Vec<u8>, Failure> {
    let format = "--format=%(objectname) %(refname)";
    let listing = git.run(&["for-each-ref", format], Input::Nothing).await?;
    Ok(listing
        .split_inclusive(|byte| *byte == b'\n')
        .filter(|line| !line.ends_with(b" refs/stash\n"))
        .flatten()
        .copied()
        .collect())
}

async fn object_directories(git: &HostGit, common: &Path) -> Result<Vec<PathBuf>, String> {
    let own = common.join("objects");
    let mut directories = vec![
        own.canonicalize()
            .map_err(|e| format!("{}: {e}", own.display()))?,
    ];
    if !own.join("info/alternates").exists() {
        return Ok(directories);
    }
    let listing = git
        .text(&["-c", "core.quotePath=false", "count-objects", "-v"])
        .await?;
    for path in listing
        .lines()
        .filter_map(|line| line.strip_prefix("alternate: "))
    {
        if path.starts_with('"') {
            return Err(format!(
                "it borrows objects from {path}, an unsupported path"
            ));
        }
        let resolved = Path::new(path)
            .canonicalize()
            .map_err(|e| format!("it borrows objects from {path}: {e}"))?;
        directories.push(resolved);
    }
    Ok(directories)
}

/// The content of a file that the user's configuration names, or that Git looks for by default.
async fn user_file(git: &HostGit, setting: &str, default: &str) -> Result<Option<Vec<u8>>, String> {
    let config_home = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|home| !home.is_empty())
        .unwrap_or_else(|| "~/.config".into());
    let default = format!("{config_home}/git/{default}");
    let path = git
        .text(&[
            "config",
            "--type=path",
            "--default",
            &default,
            "--get",
            setting,
        ])
        .await?;
    // Git ignores the file when it cannot read it, too.
    Ok(fs::read(path).ok())
}

/// The configuration that applies in the checkout, with the last value of each key.
struct Settings(HashMap<String, String>);

impl Settings {
    async fn read(git: &HostGit) -> Result<Self, Failure> {
        let listing = git
            .run(&["config", "--null", "--list"], Input::Nothing)
            .await?;
        let listing = String::from_utf8_lossy(&listing);
        let entries = listing.split_terminator('\0').map(|entry| {
            // A key without "=" is a true boolean.
            let (key, value) = entry.split_once('\n').unwrap_or((entry, "true"));
            (key.to_owned(), value.to_owned())
        });
        Ok(Self(entries.collect()))
    }

    fn refuse_partial_clone(&self) -> Result<(), String> {
        let promises = |key: &String| {
            key == "extensions.partialclone"
                || (key.starts_with("remote.") && key.ends_with(".promisor"))
        };
        if self.0.keys().any(promises) {
            return Err(
                "it is a partial clone, and the agent has no access to the remote that holds the missing objects; \
                 use a full or shallow clone"
                    .into(),
            );
        }
        Ok(())
    }

    fn for_commits(&self, baseline: &Baseline) -> String {
        let mut text = String::new();
        let mut set = |key: &str, value: &str| {
            let (section, name) = key.split_once('.').unwrap_or(("", key));
            text.push_str(&format!("[{section}]\n\t{name} = {}\n", quoted(value)));
        };
        if baseline.format == "sha1" {
            set("core.repositoryformatversion", "0");
        } else {
            set("core.repositoryformatversion", "1");
            set("extensions.objectformat", &baseline.format);
        }
        set("core.bare", "false");
        for key in CARRIED_SETTINGS {
            if let Some(value) = self.0.get(key) {
                set(key, value);
            }
        }
        if baseline.visible.is_some() {
            set("core.sparsecheckout", "true");
            set("core.sparsecheckoutcone", "false");
        }
        for (key, name) in [
            ("core.excludesfile", USER_EXCLUDES),
            ("core.attributesfile", USER_ATTRIBUTES),
        ] {
            set(key, &baseline.git_dir.join(name).to_string_lossy());
        }
        text
    }
}

fn quoted(value: &str) -> String {
    let escaped = value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\t', "\\t");
    format!("\"{escaped}\"")
}

const USER_EXCLUDES: &str = "info/user-exclude";
const USER_ATTRIBUTES: &str = "info/user-attributes";

struct PrivateFiles {
    configuration: String,
    /// The user's own ignore rules. Without them, `git add` would pick up files that the user never commits.
    excludes: Option<Vec<u8>>,
    attributes: Option<Vec<u8>>,
    head: String,
    /// Object directories, as the container sees them.
    borrowed: String,
    visible: Option<Vec<PathBuf>>,
    common: PathBuf,
    git_dir: PathBuf,
    refs: Vec<u8>,
    /// Files to ignore, because they are tracked under another form of the name.
    duplicates: Vec<PathBuf>,
}

impl PrivateFiles {
    fn write(&self, directory: &Path) -> io::Result<()> {
        fs::write(directory.join(REFS), &self.refs)?;
        fs::write(directory.join(EMPTY), "")?;
        let private = directory.join(PRIVATE);
        for name in [
            "objects/info",
            "objects/pack",
            "refs/heads",
            "refs/tags",
            "info",
        ] {
            fs::create_dir_all(private.join(name))?;
        }
        fs::write(private.join("HEAD"), &self.head)?;
        fs::write(private.join("config"), &self.configuration)?;
        fs::write(private.join("packed-refs"), &self.refs)?;
        fs::write(private.join("objects/info/alternates"), &self.borrowed)?;
        for (name, content) in [
            (USER_EXCLUDES, &self.excludes),
            (USER_ATTRIBUTES, &self.attributes),
        ] {
            fs::write(private.join(name), content.as_deref().unwrap_or_default())?;
        }
        for name in ["info/exclude", "info/attributes", "shallow"] {
            copy_if_present(&self.common.join(name), &private.join(name))?;
        }
        let mut exclude = fs::File::options()
            .append(true)
            .create(true)
            .open(private.join("info/exclude"))?;
        exclude.write_all(&ignore_patterns(&self.duplicates))?;
        let sparse = "info/sparse-checkout";
        match &self.visible {
            Some(visible) => fs::write(private.join(sparse), sparse_patterns(visible))?,
            None => copy_if_present(&self.git_dir.join(sparse), &private.join(sparse))?,
        }
        copy_if_present(&self.git_dir.join("index"), &private.join("index"))
    }
}

fn copy_if_present(from: &Path, to: &Path) -> io::Result<()> {
    match fs::copy(from, to) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        outcome => outcome.map(drop),
    }
}

/// Patterns that select exactly the given directories.
fn sparse_patterns(directories: &[PathBuf]) -> Vec<u8> {
    let mut patterns = Vec::new();
    for directory in directories {
        patterns.extend(literal_pattern(directory));
        patterns.extend(b"/\n");
    }
    patterns
}

/// Patterns that select exactly the given files. A line break cannot be part of a pattern.
fn ignore_patterns(files: &[PathBuf]) -> Vec<u8> {
    let mut patterns = b"\n".to_vec();
    for pattern in files.iter().map(|file| literal_pattern(file)) {
        if !pattern.contains(&b'\n') {
            patterns.extend(pattern);
            patterns.push(b'\n');
        }
    }
    patterns
}

/// A pattern for one path from the top of the checkout.
fn literal_pattern(path: &Path) -> Vec<u8> {
    let mut pattern = vec![b'/'];
    for byte in path.as_os_str().as_bytes() {
        // Git removes spaces at the end that are not escaped.
        if b"\\*?[ ".contains(byte) {
            pattern.push(b'\\');
        }
        pattern.push(*byte);
    }
    pattern
}

/// Makes the copied index independent of the original, and marks files that the agent does not have. They would
/// otherwise look deleted, and `git commit --all` would delete them.
async fn adapt_index(git: &HostGit, private: &Path, checkout: &Checkout) -> Result<(), Failure> {
    let index = private.join("index");
    if !index.exists() {
        return Ok(());
    }
    let git = git.clone().with_index(&index);
    if has_shared_index(&checkout.git_dir) {
        let unsplit = [
            "-c",
            "core.splitIndex=false",
            "update-index",
            "--no-split-index",
        ];
        git.run(&unsplit, Input::Nothing).await?;
    }
    let Some(visible) = &checkout.visible else {
        return Ok(());
    };
    let files = git.run(&["ls-files", "-z"], Input::Nothing).await?;
    let hidden: Vec<u8> = files
        .split_inclusive(|byte| *byte == 0)
        .filter(|name| !is_visible(&name[..name.len() - 1], visible))
        .flatten()
        .copied()
        .collect();
    let mark = [
        "-c",
        "index.sparse=false",
        "update-index",
        "-z",
        "--skip-worktree",
        "--stdin",
    ];
    git.run(&mark, Input::Text(&hidden)).await.map(drop)
}

/// When an index was written, or `None` if there is none.
///
/// Git compares this time with the files to find those that changed right after they were recorded. An index that
/// is copied or rewritten without looking at the files must keep its time, or such changes become invisible.
pub(super) fn modified(index: &Path) -> Option<SystemTime> {
    fs::metadata(index).ok()?.modified().ok()
}

pub(super) fn restore_modified(index: &Path, written: Option<SystemTime>) -> io::Result<()> {
    match written {
        None => Ok(()),
        Some(written) => fs::File::options()
            .write(true)
            .open(index)?
            .set_modified(written),
    }
}

fn has_shared_index(git_dir: &Path) -> bool {
    let entries = fs::read_dir(git_dir).into_iter().flatten().flatten();
    entries
        .map(|entry| entry.file_name())
        .any(|name| name.as_bytes().starts_with(b"sharedindex."))
}

/// Whether a file, named as in the index, is in one of the given directories.
pub(super) fn is_visible(file: &[u8], directories: &[PathBuf]) -> bool {
    let file = Path::new(std::ffi::OsStr::from_bytes(file));
    directories
        .iter()
        .any(|directory| file.starts_with(directory))
}

/// Creates the places inside the private directory where other paths will be mounted.
pub(super) fn create_mount_points(
    private: &Path,
    nested: Vec<(PathBuf, PathBuf)>,
) -> io::Result<()> {
    for (relative, source) in nested {
        let target = private.join(relative);
        if source.is_dir() {
            fs::create_dir_all(target)?;
        } else {
            fs::create_dir_all(target.parent().unwrap_or(private))?;
            fs::write(target, "")?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_survive_quoting() {
        assert_eq!(quoted("O'Neil \"Bo\" \\ x\n"), r#""O'Neil \"Bo\" \\ x\n""#);
    }

    #[test]
    fn patterns_select_only_the_named_directories() {
        let patterns = sparse_patterns(&["packages/app".into(), "odd[1]*".into()]);
        assert_eq!(patterns, b"/packages/app/\n/odd\\[1]\\*/\n");
        assert_eq!(
            ignore_patterns(&["a b ".into(), "line\nbreak".into()]),
            b"\n/a\\ b\\ \n"
        );
        let visible = [PathBuf::from("packages/app")];
        assert!(is_visible(b"packages/app/src/x", &visible));
        assert!(!is_visible(b"packages/application/x", &visible));
    }
}

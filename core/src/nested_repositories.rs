//! Reads repositories below the directories that an agent can write, so that `git_protection` can protect them.
//!
//! They may be damaged or belong to another user, and an earlier agent may have created them.
use crate::git_includes::{self, Configuration, LIST_SETTINGS, Settings};
use crate::git_pointers;
use crate::git_protection::{GitReader, LIST_INDEX, submodules_in};
use crate::sandbox::absolute;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

/// Repositories read at the same time. More did not finish earlier with 200 repositories on 10 cores.
const PARALLEL_READS: usize = 4;
/// A larger index is left to Git. This one has several hundred thousand files.
const INDEX_LIMIT: u64 = 64 * 1024 * 1024;

pub(crate) struct NestedRepository {
    /// The `.git` entry.
    pub marker: PathBuf,
    /// Where the entry leads; see `git_pointers::git_directories`.
    pub git_directories: Vec<PathBuf>,
    /// Absent when Git cannot read the configuration, and so runs nothing here either.
    pub contents: Option<Contents>,
}

pub(crate) struct Contents {
    pub configuration: Configuration,
    pub submodules: Vec<PathBuf>,
}

/// Reads the repositories of directories that have a `.git` entry, in the same order. Fails when Git does not answer.
pub(crate) async fn read_all(
    directories: impl IntoIterator<Item = PathBuf>,
) -> Result<Vec<NestedRepository>, String> {
    let permits = Arc::new(Semaphore::new(PARALLEL_READS));
    let mut reads = JoinSet::new();
    for (position, directory) in directories.into_iter().enumerate() {
        let permits = permits.clone();
        reads.spawn(async move {
            let _permit = permits.acquire().await;
            let shown = directory.display().to_string();
            let read = read(directory).await;
            (
                position,
                read.map_err(|e| format!("cannot protect the Git repository {shown}: {e}")),
            )
        });
    }
    let mut repositories = Vec::new();
    while let Some(read) = reads.join_next().await {
        let (position, repository) = read.map_err(|e| e.to_string())?;
        repositories.push((position, repository?));
    }
    repositories.sort_by_key(|(position, _)| *position);
    Ok(repositories
        .into_iter()
        .map(|(_, repository)| repository)
        .collect())
}

async fn read(directory: PathBuf) -> Result<NestedRepository, String> {
    let marker = directory.join(".git");
    let entry = marker.clone();
    let inspection = tokio::task::spawn_blocking(move || {
        let git_directories = git_pointers::git_directories(&entry);
        let own = git_directories.first();
        let submodules = own.is_some_and(|own| may_have_submodules(&own.join("index")));
        (git_directories, submodules)
    });
    let (git_directories, submodules) = inspection.await.map_err(|e| e.to_string())?;
    let contents = match git_directories.last() {
        None => None,
        Some(shared) => {
            let git = GitReader::of_entry(directory, &marker);
            read_contents(git, shared.join("hooks"), submodules).await?
        }
    };
    Ok(NestedRepository {
        marker,
        git_directories,
        contents,
    })
}

/// `git` starts in the directory with the `.git` entry. An ordinary repository costs one process.
async fn read_contents(
    mut git: GitReader,
    default_hooks: PathBuf,
    may_have_submodules: bool,
) -> Result<Option<Contents>, String> {
    let listing = git.output(&LIST_SETTINGS).await?;
    if !listing.status.success() {
        return Ok(None);
    }
    let settings = Settings::parse(&String::from_utf8_lossy(&listing.stdout), &git.directory);
    let mut hooks = default_hooks;
    if !settings.keep_default_layout() {
        let Some(layout) = Layout::ask(&git).await? else {
            return Ok(None);
        };
        // Git lists all submodules only from the top.
        git.directory = layout.top;
        hooks = layout.hooks;
    }
    let submodules = if may_have_submodules {
        // Git prints nothing if the index is damaged, and then runs in no submodule either.
        let index = git.output(&LIST_INDEX).await?;
        submodules_in(&index.stdout, &git.directory)
    } else {
        Vec::new()
    };
    Ok(Some(Contents {
        configuration: git_includes::follow(&git, settings, hooks).await?,
        submodules,
    }))
}

struct Layout {
    /// Top of the checkout, or the Git directory of a bare repository. Hooks run there.
    top: PathBuf,
    hooks: PathBuf,
}

impl Layout {
    /// `None` when Git cannot open the repository.
    async fn ask(git: &GitReader) -> Result<Option<Self>, String> {
        let query = ["rev-parse", "--is-bare-repository", "--git-path", "hooks"];
        let output = git.output(&query).await?;
        let answer = String::from_utf8_lossy(&output.stdout);
        let Some((bare, hooks)) = answer.trim_end_matches('\n').split_once('\n') else {
            return Ok(None);
        };
        let top = match bare {
            "true" => "--absolute-git-dir",
            _ => "--show-toplevel",
        };
        let top = absolute(git.text(&["rev-parse", top]).await?);
        Ok(Some(Self {
            hooks: top.join(hooks),
            top,
        }))
    }
}

/// Whether an index may list submodules, so that asking Git is worthwhile. In the index, every entry has its mode as
/// four bytes, and `link` marks one that continues in another file.
fn may_have_submodules(index: &Path) -> bool {
    const SUBMODULE_MODE: &[u8] = &0o160000_u32.to_be_bytes();
    match std::fs::metadata(index) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
        Ok(info) if info.is_file() && info.len() <= INDEX_LIMIT => {}
        _ => return true,
    }
    std::fs::read(index).map_or(true, |content| {
        let mut words = content.windows(SUBMODULE_MODE.len());
        words.any(|word| word == SUBMODULE_MODE || word == b"link")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn submodules_are_noticed_in_every_index_format() {
        let dir = tempfile::tempdir().unwrap();
        let index = dir.path().join(".git/index");
        assert!(!may_have_submodules(&index), "no index yet");
        let git = GitReader::discovering(dir.path());
        git.text(&["init", "-q"]).await.unwrap();
        std::fs::write(dir.path().join("file"), "").unwrap();
        git.text(&["add", "file"]).await.unwrap();
        assert!(!may_have_submodules(&index));
        let entry = "160000,1111111111111111111111111111111111111111,module";
        git.text(&["update-index", "--add", "--cacheinfo", entry])
            .await
            .unwrap();
        for version in ["2", "3", "4"] {
            git.text(&["update-index", "--index-version", version])
                .await
                .unwrap();
            assert!(may_have_submodules(&index), "version {version}");
        }
        git.text(&["update-index", "--split-index"]).await.unwrap();
        assert!(may_have_submodules(&index), "split");
    }
}

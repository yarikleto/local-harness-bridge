//! Follows Git configuration through includes and symlinks, so that no file Git may read later is left for the
//! agent to change.
use crate::git_protection::{GitReader, is_inside};
use crate::sandbox::absolute;
use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

/// Git refuses to follow includes nested deeper than this.
const MAX_INCLUDE_DEPTH: usize = 10;
/// Longest chain of symlinks followed, as in the Linux kernel.
const MAX_SYMLINKS: usize = 40;

/// The files that supply one checkout's configuration.
pub(crate) struct Configuration {
    /// Files with settings that Git reads by itself, such as `.git/config` and the global configuration.
    pub files: Vec<PathBuf>,
    /// Global files, listed even if they are missing or empty, because Git reads them once they have content.
    pub global: Vec<PathBuf>,
    pub includes: Vec<Include>,
    /// Directory with the hooks that Git runs, as `core.hooksPath` selects it.
    pub hooks: PathBuf,
    /// Whether other checkouts of the repository can have other settings.
    pub varies: bool,
}

impl Configuration {
    /// Every file that supplies settings now, or could do so later.
    pub fn paths(&self) -> impl Iterator<Item = &PathBuf> {
        let included = self.includes.iter();
        let included = included.flat_map(|include| include.source.iter().chain([&include.target]));
        self.files.iter().chain(&self.global).chain(included)
    }
}

/// One `include.path` or `includeIf.<condition>.path` entry. Conditions are not evaluated: a branch, a remote,
/// or a location that is inactive now can activate the entry later.
pub(crate) struct Include {
    /// File with the entry; `None` when it comes from the environment.
    source: Option<PathBuf>,
    /// As Git would open it, which may be a file that does not exist yet.
    target: PathBuf,
}

pub(crate) const LIST_SETTINGS: [&str; 4] = ["config", "--null", "--show-origin", "--list"];

pub(crate) struct Settings(Vec<Setting>);

/// A setting and the file it was read from.
struct Setting {
    file: Option<PathBuf>,
    key: String,
    value: String,
}

/// Lists the configuration that applies at `root`, the top of a checkout, together with every include it can reach.
pub(crate) async fn read(root: &Path) -> Result<Configuration, String> {
    let git = GitReader::discovering(root);
    // Git expands `~` here. A relative path starts at the checkout.
    let hooks = root.join(git.text(&["rev-parse", "--git-path", "hooks"]).await?);
    let settings = Settings::parse(&git.text(&LIST_SETTINGS).await?, root);
    follow(&git, settings, hooks).await
}

/// As `read`, for settings and a directory with hooks that are known already. `git` starts at the top of the checkout.
pub(crate) async fn follow(
    git: &GitReader,
    settings: Settings,
    hooks: PathBuf,
) -> Result<Configuration, String> {
    let files = settings.0.iter().filter_map(|s| s.file.clone());
    let mut followed: HashSet<PathBuf> = files.collect();
    let mut includes = Vec::new();
    // Git already followed the active includes. Only the others have to be read here.
    let mut found = direct_includes(git, &settings).await?;
    for _ in 0..MAX_INCLUDE_DEPTH {
        let mut nested = Vec::new();
        for include in &found {
            if followed.insert(include.target.clone()) && may_have_includes(&include.target)? {
                let file = include.target.to_string_lossy();
                let query = [&LIST_SETTINGS[..], &["--file", &file]].concat();
                let settings = Settings::parse(&git.text(&query).await?, &git.directory);
                nested.extend(direct_includes(git, &settings).await?);
            }
        }
        includes.append(&mut found);
        found = nested;
    }
    let varies = settings.0.iter().any(|setting| {
        setting.key == "extensions.worktreeconfig" || setting.key.starts_with("includeif.")
    });
    let included: HashSet<PathBuf> = includes.iter().map(|i| absolute(&i.target)).collect();
    let mut files: HashSet<PathBuf> = settings.0.into_iter().filter_map(|s| s.file).collect();
    files.retain(|file| !included.contains(&absolute(file)));
    Ok(Configuration {
        files: files.into_iter().collect(),
        global: global_files(&git.directory),
        includes,
        hooks,
        varies,
    })
}

/// Where Git looks for the user's own settings.
fn global_files(root: &Path) -> Vec<PathBuf> {
    let directory = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    if let Some(file) = std::env::var_os("GIT_CONFIG_GLOBAL") {
        // An empty value turns the global configuration off.
        let file = Some(file).filter(|file| !file.is_empty());
        return file.into_iter().map(|file| root.join(file)).collect();
    }
    let home = directory("HOME").map(PathBuf::from);
    let settings = directory("XDG_CONFIG_HOME").map(PathBuf::from);
    let settings = settings.or_else(|| Some(home.as_ref()?.join(".config")));
    let own = home.map(|home| home.join(".gitconfig"));
    let shared = settings.map(|settings| settings.join("git/config"));
    own.into_iter().chain(shared).collect()
}

/// Makes every configuration file that lies in a writable path read-only there. Fails when the agent could
/// still change which settings Git reads.
pub(crate) fn protect(
    configurations: &[Configuration],
    writable: &[PathBuf],
    read_only: &mut HashSet<PathBuf>,
) -> Result<(), String> {
    let real: Vec<PathBuf> = writable.iter().map(|path| real_path(path)).collect();
    // All repositories share the global files.
    let mut protected = HashSet::new();
    for configuration in configurations {
        protect_includes(&configuration.includes, &real, read_only)?;
        // A home directory inside a workspace has no link that leads there, and may stay without global files.
        let global = configuration.global.iter();
        let linked = global.filter(|file| !is_inside(&absolute(file), writable));
        for file in configuration.files.iter().chain(linked) {
            if !protected.insert(file) {
                continue;
            }
            protect_file(file, &real, read_only).map_err(|reason| {
                format!(
                    "unsupported Git configuration {}: {reason}",
                    absolute(file).display()
                )
            })?;
        }
    }
    Ok(())
}

fn protect_includes(
    includes: &[Include],
    writable: &[PathBuf],
    read_only: &mut HashSet<PathBuf>,
) -> Result<(), String> {
    for include in includes {
        for file in include.source.iter().chain([&include.target]) {
            protect_file(file, writable, read_only).map_err(|reason| {
                let source = match &include.source {
                    Some(source) => absolute(source).display().to_string(),
                    None => "the environment".into(),
                };
                format!(
                    "unsupported Git config include of {} in {source}: {reason}",
                    absolute(&include.target).display()
                )
            })?;
        }
    }
    Ok(())
}

pub(crate) fn protect_file(
    path: &Path,
    writable: &[PathBuf],
    read_only: &mut HashSet<PathBuf>,
) -> Result<(), String> {
    let route = Route::to(path)?;
    let file = &route.end;
    if is_inside(file, writable) && !is_inside(file, read_only.iter()) {
        let shown = file.display();
        if writable.contains(file) {
            return Err(format!(
                "{shown} is mounted writable; remove it from sandbox.mounts"
            ));
        }
        match std::fs::symlink_metadata(file) {
            Ok(meta) if meta.is_file() => read_only.insert(file.clone()),
            Ok(_) => {
                return Err(format!(
                    "{shown} is not a regular file, and the agent can write there; use a regular file, or keep \
                     it out of the writable directories"
                ));
            }
            Err(_) => {
                return Err(format!(
                    "{shown} does not exist, and the agent could create it; create the file yourself, \
                     or keep it out of the writable directories"
                ));
            }
        };
    }
    route.require_fixed(writable, read_only)
}

/// How the file system reaches a file or directory. Missing parts count as if they were created in place.
pub(crate) struct Route {
    /// Directories and symlinks on the way, each at its real location.
    steps: Vec<PathBuf>,
    pub end: PathBuf,
}

impl Route {
    pub fn to(path: &Path) -> Result<Self, String> {
        let mut steps = Vec::new();
        let mut links = 0;
        let mut current = PathBuf::new();
        let mut rest = path.to_owned();
        loop {
            let mut parts = rest.components();
            match parts.next() {
                None => break,
                Some(Component::ParentDir) => {
                    current.pop();
                }
                Some(Component::CurDir) => {}
                Some(Component::Normal(name)) => {
                    current.push(name);
                    if let Ok(target) = std::fs::read_link(&current) {
                        links += 1;
                        if links > MAX_SYMLINKS {
                            return Err(format!("{} is a symlink loop", path.display()));
                        }
                        steps.push(current.clone());
                        current.pop();
                        rest = target.join(parts.as_path());
                        continue;
                    }
                    // Case-insensitive file systems know the same directory by several names.
                    current = real_path(&current);
                    steps.push(current.clone());
                }
                Some(root) => current = PathBuf::from(root.as_os_str()),
            }
            rest = parts.as_path().to_owned();
        }
        Ok(Self {
            steps,
            end: current,
        })
    }

    /// What a commit would have to replace to change the content at the end: the end itself, or a symlink on the way.
    pub fn replaceable_parts(self) -> impl Iterator<Item = PathBuf> {
        let links = self.steps.into_iter().filter(|step| step.is_symlink());
        links.chain([self.end])
    }

    /// Fails when the agent could make the path lead somewhere else.
    pub fn require_fixed(
        &self,
        writable: &[PathBuf],
        read_only: &HashSet<PathBuf>,
    ) -> Result<(), String> {
        match self.replaceable(writable, read_only) {
            None => Ok(()),
            Some(step) => Err(format!(
                "the path leads through {}, which the agent could replace; point to {} directly",
                step.display(),
                self.end.display()
            )),
        }
    }

    /// The first step that the agent could swap for something else. Read-only mounts cannot be replaced, and
    /// neither can the directories above them; see `MountSet`.
    fn replaceable(&self, writable: &[PathBuf], read_only: &HashSet<PathBuf>) -> Option<&Path> {
        let fixed = |step: &Path| {
            read_only
                .iter()
                .any(|path| step.starts_with(path) || path.starts_with(step))
        };
        self.steps.iter().map(PathBuf::as_path).find(|step| {
            step.parent()
                .is_some_and(|parent| is_inside(parent, writable))
                && !fixed(step)
        })
    }
}

pub(crate) fn real_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned())
}

/// Whether Git needs to look into an included file. Section names cannot be escaped or split, so a file
/// without this word has no includes, and typical files that only set an identity cost no Git process.
fn may_have_includes(file: &Path) -> Result<bool, String> {
    const SECTION: &[u8] = b"include";
    if !file.is_file() {
        return Ok(false);
    }
    match std::fs::read(file) {
        Ok(text) => Ok(text
            .windows(SECTION.len())
            .any(|word| word.eq_ignore_ascii_case(SECTION))),
        // Git runs as the same user, so it cannot read the file either.
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::PermissionDenied) => {
            Ok(false)
        }
        Err(e) => Err(format!(
            "cannot read included Git configuration {}: {e}",
            file.display()
        )),
    }
}

impl Settings {
    /// Reads the output of `LIST_SETTINGS`, printed by Git in `directory`.
    pub fn parse(listing: &str, directory: &Path) -> Self {
        let mut fields = listing.split_terminator('\0');
        let mut settings = Vec::new();
        while let (Some(origin), Some(entry)) = (fields.next(), fields.next()) {
            // A key without "=" has no value and no separator.
            let (key, value) = entry.split_once('\n').unwrap_or((entry, ""));
            settings.push(Setting {
                file: origin
                    .strip_prefix("file:")
                    .map(|path| directory.join(path)),
                key: key.to_owned(),
                value: value.to_owned(),
            });
        }
        Self(settings)
    }

    /// Whether the hooks are in the Git directory, and the checkout is where its `.git` entry is.
    pub fn keep_default_layout(&self) -> bool {
        !self.0.iter().any(|setting| match setting.key.as_str() {
            "core.hookspath" | "core.worktree" => true,
            "core.bare" => setting.value != "false",
            _ => false,
        })
    }
}

async fn direct_includes(git: &GitReader, settings: &Settings) -> Result<Vec<Include>, String> {
    let root = git.directory.as_path();
    let mut includes = Vec::new();
    for setting in settings.0.iter().filter(|setting| names_include(setting)) {
        if setting.value.contains(char::REPLACEMENT_CHARACTER) {
            return Err(format!(
                "unsupported Git config include in {}: \"{}\" is not valid UTF-8",
                root.display(),
                setting.value
            ));
        }
        let Some(path) = expand(git, &setting.value).await? else {
            continue;
        };
        // Git resolves a relative path against the including file, and refuses one that has no file.
        let base = setting.file.as_deref().and_then(Path::parent);
        if base.is_none() && path.is_relative() {
            continue;
        }
        includes.push(Include {
            source: setting.file.clone(),
            target: base.unwrap_or(root).join(path),
        });
    }
    Ok(includes)
}

/// Git lists section and variable names in lowercase and keeps the condition between them as written.
fn names_include(setting: &Setting) -> bool {
    let conditional = setting.key.starts_with("includeif.") && setting.key.ends_with(".path");
    (setting.key == "include.path" || conditional) && !setting.value.is_empty()
}

/// Expands a configured path as Git does. `None` means that it names a user who does not exist.
async fn expand(git: &GitReader, value: &str) -> Result<Option<PathBuf>, String> {
    if let Some(rest) = value.strip_prefix("~/") {
        let home = std::env::var("HOME").ok();
        return Ok(home.map(|home| format!("{home}/{rest}").into()));
    }
    if !value.starts_with('~') && !value.starts_with("%(prefix)/") {
        return Ok(Some(value.into()));
    }
    let query = ["config", "--null", "--type=path", "--default", value];
    match git
        .text(&[&query[..], &["--get", "hbridge.path"]].concat())
        .await
    {
        Ok(path) => Ok(Some(path.trim_end_matches('\0').into())),
        Err(problem) if problem.contains("failed to expand") => Ok(None),
        Err(problem) => Err(format!(
            "cannot expand Git config include {value}: {problem}"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    /// A writable workspace next to a directory that the agent cannot reach.
    struct Layout {
        _dir: tempfile::TempDir,
        workspace: PathBuf,
        outside: PathBuf,
    }

    impl Layout {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let layout = Self {
                workspace: root.join("workspace"),
                outside: root.join("outside"),
                _dir: dir,
            };
            for path in [&layout.workspace.join("conf"), &layout.outside] {
                std::fs::create_dir_all(path).unwrap();
            }
            std::fs::write(layout.workspace.join("conf/shared.inc"), "").unwrap();
            layout
        }

        /// Files that become read-only so that Git can read `path`.
        fn protect(&self, path: &Path) -> Result<HashSet<PathBuf>, String> {
            let mut read_only = HashSet::new();
            let writable = std::slice::from_ref(&self.workspace);
            protect_file(path, writable, &mut read_only).map(|()| read_only)
        }
    }

    #[test]
    fn files_in_the_workspace_are_protected_at_their_real_location() {
        let layout = Layout::new();
        let shared = layout.workspace.join("conf/shared.inc");
        symlink(&layout.workspace, layout.outside.join("link")).unwrap();
        let mut names = vec![
            shared.clone(),
            layout.outside.join("link/conf/shared.inc"),
            layout.outside.join("../workspace/conf/shared.inc"),
        ];
        // The same file where the file system ignores case, as macOS does by default.
        names.extend(
            Some(layout.outside.join("../WORKSPACE/Conf/shared.inc")).filter(|p| p.exists()),
        );
        for path in names {
            assert_eq!(
                layout.protect(&path),
                Ok(HashSet::from([shared.clone()])),
                "{path:?}"
            );
        }
        let absent = layout.outside.join("absent/file");
        assert_eq!(layout.protect(&absent), Ok(HashSet::new()));
    }

    #[test]
    fn paths_that_the_agent_could_redirect_are_refused() {
        let layout = Layout::new();
        let target = layout.outside.join("safe.inc");
        std::fs::write(&target, "").unwrap();
        symlink(&target, layout.workspace.join("link.inc")).unwrap();
        for (path, reason) in [
            ("link.inc", "leads through"),
            ("conf/../../outside/safe.inc", "leads through"),
            ("conf", "not a regular file"),
            ("conf/absent.inc", "does not exist"),
        ] {
            let problem = layout.protect(&layout.workspace.join(path)).unwrap_err();
            assert!(problem.contains(reason), "{path}: {problem}");
        }
    }
}

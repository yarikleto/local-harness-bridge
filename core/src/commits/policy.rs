//! Decides what happens to each ref that the agent changed. Existing refs never lose anything: the checked-out
//! branch may move forward, new branches may be created, and everything else is held back.
use super::private_dir::is_visible;
use super::unicode_names::{composed, is_decomposed};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

const BRANCHES: &str = "refs/heads/";
const SUBMODULE_MODE: &str = "160000";
/// Why the branch that was checked out must stay as it is.
pub(super) const SWITCHED: &str =
    "another branch was checked out in your repository during the run";

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Head {
    /// Full name of the branch, which may not exist yet.
    Branch(String),
    Detached(String),
}

impl Head {
    pub fn branch(&self) -> Option<&str> {
        match self {
            Self::Branch(name) => Some(name),
            Self::Detached(_) => None,
        }
    }

    pub fn file_content(&self) -> String {
        match self {
            Self::Branch(name) => format!("ref: {name}\n"),
            Self::Detached(commit) => format!("{commit}\n"),
        }
    }

    pub fn to_json(&self) -> Value {
        match self {
            Self::Branch(name) => json!({"branch":name}),
            Self::Detached(commit) => json!({"commit":commit}),
        }
    }

    pub fn from_json(saved: &Value) -> Result<Self, String> {
        match (saved["branch"].as_str(), saved["commit"].as_str()) {
            (Some(name), _) => Ok(Self::Branch(name.into())),
            (None, Some(commit)) => Ok(Self::Detached(commit.into())),
            (None, None) => Err("its manifest names no HEAD".into()),
        }
    }
}

/// The refs of the user's repository at one moment.
pub(super) struct Snapshot {
    pub head: Head,
    pub refs: BTreeMap<String, String>,
}

impl Snapshot {
    /// `listing` has `<object> <name>` lines. Names that are not UTF-8 are left out; if the agent changes one of
    /// those refs, the export fails.
    pub fn parse(head: Head, listing: &[u8]) -> Self {
        let lines = listing.split(|byte| *byte == b'\n');
        let refs = lines
            .filter_map(|line| std::str::from_utf8(line).ok()?.split_once(' '))
            .map(|(object, name)| (name.to_owned(), object.to_owned()))
            .collect();
        Self { head, refs }
    }

    pub fn target(&self, name: &str) -> Option<&str> {
        self.refs.get(name).map(String::as_str)
    }
}

/// A ref as the agent left it. A detached HEAD has the name `HEAD`, and entries of the stash are `stash@{<n>}`.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct AgentRef {
    pub name: String,
    pub target: String,
}

impl AgentRef {
    /// Where the ref is held back, below `refs/hbridge/<id>/`.
    pub fn held_name(&self) -> String {
        match stash_entry(&self.name) {
            // Names of refs cannot contain `@{`.
            Some(entry) => format!("stash-{entry}"),
            None => {
                let name = &self.name;
                name.strip_prefix("refs/").unwrap_or(name).to_owned()
            }
        }
    }
}

/// The number in `stash@{<n>}`.
pub(super) fn stash_entry(name: &str) -> Option<u32> {
    name.strip_prefix("stash@{")?
        .strip_suffix('}')?
        .parse()
        .ok()
}

#[derive(Debug, PartialEq)]
pub(super) enum Action {
    /// Moves the checked-out branch, if the commits build on it.
    FastForward,
    CreateBranch,
    /// Keeps the commits below `refs/hbridge/` for this reason.
    Hold(String),
}

impl Action {
    fn hold(reason: impl Into<String>) -> Self {
        Self::Hold(reason.into())
    }
}

/// What the names and positions of refs allow. The content of the commits can still be a reason to hold them back.
pub(super) fn action(name: &str, before: &Snapshot, now: &Snapshot) -> Action {
    let Some(branch) = name.strip_prefix(BRANCHES) else {
        return Action::hold(match name {
            "HEAD" => "the commit is not on a branch",
            _ if stash_entry(name).is_some() => {
                "stash entries are not imported; it may contain changes that you had not committed"
            }
            _ => "tags are not imported",
        });
    };
    if before.head.branch() == Some(name) {
        return if now.head != before.head {
            Action::hold(SWITCHED)
        } else if now.target(name) != before.target(name) {
            Action::hold("the branch moved in your repository during the run")
        } else {
            Action::FastForward
        };
    }
    if before.refs.contains_key(name) {
        return Action::hold("only the checked-out branch and new branches are updated");
    }
    if branch.starts_with('-') || branch == "HEAD" {
        return Action::hold("Git commands would misread the branch name");
    }
    match now.refs.keys().find(|existing| clash(existing, name)) {
        Some(existing) => Action::hold(format!("the name clashes with {existing}")),
        None => Action::CreateBranch,
    }
}

/// Whether two refs cannot coexist, or could hide each other where the file system ignores case.
fn clash(one: &str, other: &str) -> bool {
    let (one, other) = (one.to_lowercase(), other.to_lowercase());
    let contains = |outer: &str, inner: &str| {
        inner
            .strip_prefix(outer)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    };
    contains(&one, &other) || contains(&other, &one)
}

/// One file that a commit changes compared to a parent.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Change {
    pub path: Vec<u8>,
    pub old_mode: String,
    pub new_mode: String,
}

impl Change {
    fn is_added(&self) -> bool {
        self.old_mode == "000000"
    }

    pub fn shown_path(&self) -> String {
        String::from_utf8_lossy(&self.path).into_owned()
    }
}

/// Reads `git diff-tree --raw -z`: `:<old mode> <new mode> <old> <new> <status>` and the path, each ending in NUL.
pub(super) fn parse_changes(listing: &[u8]) -> Result<Vec<Change>, String> {
    let mut fields = listing.split(|byte| *byte == 0);
    let mut changes = Vec::new();
    while let Some(entry) = fields.next().filter(|entry| !entry.is_empty()) {
        let entry = String::from_utf8_lossy(entry);
        let mut modes = entry.trim_start_matches(':').split(' ');
        let (Some(old_mode), Some(new_mode), Some(path)) =
            (modes.next(), modes.next(), fields.next())
        else {
            return Err("Git listed changes in an unknown format".into());
        };
        changes.push(Change {
            path: path.to_owned(),
            old_mode: old_mode.to_owned(),
            new_mode: new_mode.to_owned(),
        });
    }
    Ok(changes)
}

/// Why commits must not reach a branch. Git runs commands from the configuration of a repository at a submodule's
/// path, and the agent can create one there.
pub(super) fn submodule_objection(changes: &[Change]) -> Option<String> {
    changes.iter().find_map(|change| {
        if change.new_mode == SUBMODULE_MODE && change.old_mode != SUBMODULE_MODE {
            Some(format!("it adds the submodule {}", change.shown_path()))
        } else if change.path.eq_ignore_ascii_case(b".gitmodules") {
            Some("it changes .gitmodules".into())
        } else {
            None
        }
    })
}

/// The agent cannot change these paths by itself, but a checkout would bring the committed version into place, where
/// Git on the host runs it or takes settings from it. A new state of a submodule does neither.
pub(super) fn protected_objection(changes: &[Change], protected: &[PathBuf]) -> Option<String> {
    // Some file systems ignore case and the form of Unicode.
    let comparable = |path: &Path| PathBuf::from(composed(path).to_string_lossy().to_lowercase());
    let protected: Vec<PathBuf> = protected.iter().map(|path| comparable(path)).collect();
    let mut changes = changes
        .iter()
        .filter(|change| change.new_mode != SUBMODULE_MODE);
    let found = changes.find(|change| {
        let path = comparable(Path::new(OsStr::from_bytes(&change.path)));
        let mut protected = protected.iter();
        protected.any(|protected| path.starts_with(protected) || protected.starts_with(&path))
    })?;
    Some(format!(
        "it changes {}, which your Git uses for hooks, settings, or submodules",
        found.shown_path()
    ))
}

/// The user's Git would look for the file under the composed name, and show it as new even if it is there.
pub(super) fn unicode_objection(changes: &[Change]) -> Option<String> {
    let mut added = changes.iter().filter(|change| change.is_added());
    let found = added.find(|change| is_decomposed(&change.path))?;
    Some(format!(
        "it adds {} with the decomposed Unicode name that macOS stores, but your Git uses the composed name",
        found.shown_path()
    ))
}

/// The agent has no files outside the workspace, so its commits have no reason to change them. On the checked-out
/// branch, Git would also show each of them as a change that undoes the commit.
pub(super) fn workspace_objection(
    changes: &[Change],
    visible: Option<&[PathBuf]>,
) -> Option<String> {
    let visible = visible?;
    changes
        .iter()
        .find(|change| !is_visible(&change.path, visible))
        .map(|change| {
            format!(
                "it changes {}, which is outside the workspace",
                change.shown_path()
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(head: Head, refs: &[(&str, &str)]) -> Snapshot {
        let refs = refs.iter().map(|(n, t)| (n.to_string(), t.to_string()));
        Snapshot {
            head,
            refs: refs.collect(),
        }
    }

    fn on_main(refs: &[(&str, &str)]) -> Snapshot {
        snapshot(Head::Branch("refs/heads/main".into()), refs)
    }

    fn held(action: Action, reason: &str) {
        assert!(
            matches!(&action, Action::Hold(why) if why.contains(reason)),
            "{action:?}"
        );
    }

    #[test]
    fn only_the_checked_out_branch_moves_and_only_from_where_it_was() {
        let before = on_main(&[("refs/heads/main", "1"), ("refs/heads/other", "1")]);
        let main = |now: &Snapshot| action("refs/heads/main", &before, now);
        assert_eq!(main(&before), Action::FastForward);
        held(main(&on_main(&[("refs/heads/main", "2")])), "moved");
        held(main(&on_main(&[])), "moved");
        let elsewhere = Head::Branch("refs/heads/other".into());
        held(
            main(&snapshot(elsewhere, &[("refs/heads/main", "1")])),
            "another branch was checked out",
        );
        held(
            action("refs/heads/other", &before, &before),
            "only the checked-out",
        );
        // Deleted by the user meanwhile, so it must not come back either.
        held(
            action("refs/heads/other", &before, &on_main(&[])),
            "only the checked-out",
        );
    }

    #[test]
    fn the_first_commit_of_a_repository_is_a_fast_forward() {
        let empty = on_main(&[]);
        assert_eq!(
            action("refs/heads/main", &empty, &empty),
            Action::FastForward
        );
        let meanwhile = on_main(&[("refs/heads/main", "1")]);
        held(action("refs/heads/main", &empty, &meanwhile), "moved");
    }

    #[test]
    fn everything_but_branches_is_held_back() {
        let detached = snapshot(Head::Detached("1".into()), &[("refs/heads/main", "1")]);
        held(action("HEAD", &detached, &detached), "not on a branch");
        held(action("stash@{1}", &detached, &detached), "stash entries");
        held(action("refs/tags/v1", &detached, &detached), "tags");
        held(
            action("refs/heads/main", &detached, &detached),
            "only the checked-out",
        );
        assert_eq!(
            action("refs/heads/new", &detached, &detached),
            Action::CreateBranch
        );
    }

    #[test]
    fn new_branches_cannot_hide_or_resemble_existing_ones() {
        let before = on_main(&[("refs/heads/main", "1"), ("refs/heads/feature/a", "1")]);
        for name in ["feature/b", "mainline", "feature/ab", "проект"] {
            let name = format!("refs/heads/{name}");
            assert_eq!(
                action(&name, &before, &before),
                Action::CreateBranch,
                "{name}"
            );
        }
        for name in ["Main", "main/x", "feature", "FEATURE/A", "-f", "HEAD"] {
            let name = format!("refs/heads/{name}");
            assert!(
                matches!(action(&name, &before, &before), Action::Hold(_)),
                "{name}"
            );
        }
        let now = on_main(&[("refs/heads/main", "1"), ("refs/heads/new", "2")]);
        held(
            action("refs/heads/new", &before, &now),
            "clashes with refs/heads/new",
        );
    }

    #[test]
    fn submodules_may_change_but_not_appear() {
        let change = |old: &str, new: &str, path: &str| Change {
            path: path.into(),
            old_mode: old.into(),
            new_mode: new.into(),
        };
        let update = change("160000", "160000", "vendor/lib");
        assert_eq!(submodule_objection(std::slice::from_ref(&update)), None);
        for (added, reason) in [
            (
                change("000000", "160000", "nested"),
                "adds the submodule nested",
            ),
            (
                change("100644", "160000", "file"),
                "adds the submodule file",
            ),
            (
                change("100644", "100644", ".gitmodules"),
                "changes .gitmodules",
            ),
            (
                change("000000", "100644", ".GitModules"),
                "changes .gitmodules",
            ),
        ] {
            let problem = submodule_objection(&[update.clone(), added]).unwrap();
            assert!(problem.contains(reason), "{problem}");
        }
        let listing = b":000000 160000 0000 1111 A\0a b\0:100644 000000 1 0 D\0x\0";
        assert_eq!(
            parse_changes(listing).unwrap(),
            [
                change("000000", "160000", "a b"),
                change("100644", "000000", "x")
            ]
        );
        assert!(parse_changes(b":000000 160000 0 1 A").is_err());
    }

    #[test]
    fn changes_outside_the_workspace_are_noticed() {
        let change = Change {
            path: b"other/file".into(),
            old_mode: "100644".into(),
            new_mode: "100644".into(),
        };
        let changes = [change];
        assert_eq!(workspace_objection(&changes, None), None);
        assert_eq!(workspace_objection(&changes, Some(&["other".into()])), None);
        let problem = workspace_objection(&changes, Some(&["app".into()])).unwrap();
        assert!(problem.contains("other/file"), "{problem}");
    }

    #[test]
    fn files_that_git_uses_do_not_change_through_a_commit() {
        let changed = |path: &str, new_mode: &str| {
            let change = Change {
                path: path.into(),
                old_mode: "100644".into(),
                new_mode: new_mode.into(),
            };
            let protected = ["githooks", "Scripts/check", "scripts/\u{439}"];
            protected_objection(&[change], &protected.map(PathBuf::from))
        };
        // The last ones replace a directory on the way, or delete the file.
        for (path, mode) in [
            ("githooks/pre-push", "100755"),
            ("scripts/check", "100755"),
            ("Scripts/CHECK", "100755"),
            ("Scripts", "120000"),
            ("Scripts/check", "000000"),
            ("scripts/\u{438}\u{306}", "100755"),
        ] {
            let problem = changed(path, mode).unwrap();
            assert!(problem.contains(path), "{problem}");
        }
        for path in ["githooks-notes", "Scripts/checked", "Scripts/other"] {
            assert_eq!(changed(path, "100755"), None);
        }
        assert_eq!(changed("githooks", SUBMODULE_MODE), None);
    }
}

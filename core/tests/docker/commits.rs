//! Runs with `sandbox.allowCommits` through the real binary, which keeps its working files below a test directory.
use super::{
    COMMIT, Neighbor, TestDirectory, agent, assert_host_git_is_safe, host, image, plant,
    repository, temp_root,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

fn hbridge(root: &Path, args: &[&str], input: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_hbridge"))
        .args(args)
        .env("XDG_DATA_HOME", root.join("data"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn committing(cwd: &Path, script: &str) -> Value {
    let mut spec = agent(cwd, "edit", script);
    spec["sandbox"]["allowCommits"] = json!(true);
    // Only ends a run that hangs. A busy machine can need most of a minute for the containers of one run.
    spec["timeoutMs"] = json!(120_000);
    spec
}

/// Runs an agent and requires that hbridge removes everything it prepared for the commits. That happens below `root`,
/// not in the developer's own data directory.
pub(super) fn run(root: &Path, spec: &Value) -> Value {
    let result = run_unchecked(root, spec);
    assert!(result.get("cleanupIssues").is_none(), "{result}");
    assert_eq!(working_directories(root), 0, "{result}");
    result
}

fn run_unchecked(root: &Path, spec: &Value) -> Value {
    let output = hbridge(
        root,
        &["run", "--spec", "-", "-f", "json"],
        &spec.to_string(),
    );
    serde_json::from_slice(&output.stdout).unwrap_or_else(|e| panic!("{e}: {output:?}"))
}

/// Waits for a file that the agent creates.
pub(super) fn wait_for(file: &Path) {
    let started = Instant::now();
    while !file.exists() {
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "the agent did not create {}",
            file.display()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn working_directories(root: &Path) -> usize {
    std::fs::read_dir(root.join("data/llm-bridge/commits")).map_or(0, Iterator::count)
}

/// Every file of a directory, by relative path.
fn files(directory: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut pending = vec![directory.to_owned()];
    while let Some(current) = pending.pop() {
        for entry in std::fs::read_dir(current).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else {
                let name = path.strip_prefix(directory).unwrap().to_owned();
                found.insert(name, std::fs::read(path).unwrap());
            }
        }
    }
    found
}

fn changed(before: &BTreeMap<PathBuf, Vec<u8>>, after: &BTreeMap<PathBuf, Vec<u8>>) -> Vec<String> {
    let names = before
        .keys()
        .chain(after.keys().filter(|name| !before.contains_key(*name)));
    let mut changed: Vec<_> = names
        .filter(|name| before.get(*name) != after.get(*name))
        .map(|name| name.to_string_lossy().into_owned())
        .collect();
    changed.sort();
    changed
}

#[test]
#[ignore = "requires Docker and a credential-free fixture image"]
fn commits_are_imported_and_nothing_else_of_the_private_directory_is() {
    let (_dir, root) = temp_root();
    let repo = repository(&root, "repo");
    host(
        &repo,
        "git branch other; git tag v1; echo mine > staged; git add staged; echo mine > untracked",
    );
    let before = files(&repo.join(".git"));
    let marker = repo.join("executed");
    let script = format!(
        "echo edited > file; {COMMIT} file && git switch -q -c topic && echo new > new && git add new && {COMMIT} new && echo COMMITTED;
        git config core.fsmonitor 'touch {marker}; false'; git config core.hooksPath /tmp; git config user.name other;
        for hook in post-checkout reference-transaction post-index-change; do printf '#!/bin/sh\\ntouch {marker}' > .git/hooks-$hook; done;
        mkdir -p .git/hooks .git/modules .git/worktrees/x; cp .git/hooks-* .git/hooks; echo '../../elsewhere' > .git/commondir.x;
        git branch -D other; git tag -d v1; git update-ref refs/remotes/origin/x HEAD; echo x > .git/info/grafts;
        echo x > .git/packed-refs.lock; rm -rf .git/logs; ln -s /etc .git/link; git stash drop; mv .git moved && echo RENAMED; true",
        marker = marker.display()
    );
    let result = run(&root, &committing(&repo, &script));
    let text = result["text"].as_str().unwrap();
    assert!(
        text.contains("COMMITTED") && !text.contains("RENAMED"),
        "{result}"
    );
    assert_eq!(result["ok"], true, "{result}");
    let after = files(&repo.join(".git"));
    let unexpected: Vec<_> = changed(&before, &after)
        .into_iter()
        .filter(|name| !name.starts_with("objects/pack/pack-"))
        .collect();
    assert_eq!(
        unexpected,
        [
            "index",
            "logs/HEAD",
            "logs/refs/heads/main",
            "logs/refs/heads/topic",
            "refs/heads/main",
            "refs/heads/topic"
        ]
    );
    assert_eq!(result["commits"]["held"], json!([]), "{result}");
    assert_eq!(result["commits"]["imported"][0]["repository"], json!(repo));
    let names: Vec<_> = (0..2)
        .map(|n| &result["commits"]["imported"][n]["ref"])
        .collect();
    assert_eq!(names, ["refs/heads/main", "refs/heads/topic"]);
    // `new` is committed on the other branch only, so it is untracked here.
    assert_eq!(
        host(&repo, "git status --short"),
        "A  staged\n?? new\n?? untracked\n"
    );
    assert_eq!(
        host(&repo, "git show main:file; git show topic:new"),
        "edited\nnew\n"
    );
    host(&repo, "git fsck --strict");
    assert_host_git_is_safe(&repo, &marker);
    assert_eq!(working_directories(&root), 0);
}

#[test]
#[ignore = "requires Docker and a credential-free fixture image"]
fn edits_that_the_agent_stashed_or_dropped_can_be_recovered() {
    let (_dir, root) = temp_root();
    let repo = repository(&root, "repo");
    host(&repo, "echo mine > file");
    let identity = "git config user.name t; git config user.email t@example.invalid";
    let script = format!(
        "{identity}; git stash -q; echo theirs > file; {COMMIT} file; echo more > file; git stash -q;
        echo wrong > wrong; git add wrong; {COMMIT}; git reset -q --hard HEAD~1"
    );
    let result = run(&root, &committing(&repo, &script));
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["commits"]["imported"][0]["newCommits"], 1);
    let held = result["commits"]["held"].as_array().unwrap();
    assert_eq!(held.len(), 2, "{result}");
    assert_eq!(held[1]["ref"], "stash@{1}", "{result}");
    let kept_as = held[1]["keptAs"].as_str().unwrap();
    assert_eq!(host(&repo, &format!("git show {kept_as}:file")), "mine\n");
    assert_eq!(
        host(&repo, "git show refs/hbridge/dropped:wrong"),
        "wrong\n"
    );
    assert_eq!(host(&repo, "git status --short"), "");
}

#[test]
#[ignore = "requires Docker and a credential-free fixture image"]
fn linked_worktrees_and_their_main_checkout_import_their_own_branches() {
    let (_dir, root) = temp_root();
    let repo = repository(&root, "repo");
    let tree = root.join("tree");
    host(
        &repo,
        &format!("git worktree add -q -b task {}", tree.display()),
    );
    let result = run(
        &root,
        &committing(
            &tree,
            &format!("echo a > a; git add a; {COMMIT}; git log --format=%d"),
        ),
    );
    assert!(
        result["text"].as_str().unwrap().contains("HEAD -> task"),
        "{result}"
    );
    assert_eq!(
        result["commits"]["imported"][0]["ref"], "refs/heads/task",
        "{result}"
    );
    assert_eq!(host(&tree, "git status --short; git ls-files"), "a\nfile\n");
    assert_eq!(
        host(
            &repo,
            "git status --short; git ls-files; git rev-list --count main"
        ),
        "file\n1\n"
    );

    let script = format!(
        "echo b > b; git add b; {COMMIT}; cd {} && echo c > c; git add c; {COMMIT}",
        repo.display()
    );
    let mut both = committing(&tree, &script);
    both["addDirs"] = json!([repo]);
    let result = run(&root, &both);
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["commits"]["held"], json!([]), "{result}");
    assert_eq!(
        host(&repo, "git status --short; git ls-files"),
        "c\nfile\n",
        "{result}"
    );
    assert_eq!(
        host(&tree, "git status --short; git ls-files"),
        "a\nb\nfile\n"
    );
}

#[test]
#[ignore = "requires Docker and a credential-free fixture image"]
fn a_repository_staged_by_the_agent_is_held_back_and_reported() {
    let (_dir, root) = temp_root();
    let repo = repository(&root, "repo");
    let marker = repo.join("executed");
    let script = format!(
        "{} git add nested 2>/dev/null; {COMMIT} && echo COMMITTED",
        plant("nested", &marker)
    );
    let spec = committing(&repo, &script);
    let output = hbridge(
        &root,
        &["run", "--spec", "-", "-f", "text"],
        &spec.to_string(),
    );
    let notice = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{notice}");
    assert!(
        notice.contains("held back refs/heads/main")
            && notice.contains("adds the submodule nested"),
        "{notice}"
    );
    assert!(
        notice.contains(&format!("  {}\n", repo.join("nested").display())),
        "{notice}"
    );
    assert_host_git_is_safe(&repo, &marker);
    assert_eq!(
        host(
            &repo,
            "git rev-list --count main; git for-each-ref refs/hbridge | wc -l | tr -d ' '"
        ),
        "1\n1\n"
    );
}

#[test]
#[ignore = "requires Docker and a credential-free fixture image"]
fn submodules_stay_protected_while_the_agent_commits() {
    let (_dir, root) = temp_root();
    let library = repository(&root, "library");
    let repo = repository(&root, "repo");
    host(
        &repo,
        &format!(
            "git -c protocol.file.allow=always submodule --quiet add {} vendor/lib && {COMMIT}",
            library.display()
        ),
    );
    let modules = files(&repo.join(".git/modules"));
    let script = format!(
        "git status --short; git -C vendor/lib log --oneline >/dev/null && echo READABLE;
        echo x >> .git/modules/vendor/lib/config && echo WRITTEN; rm -f vendor/lib/.git && echo REMOVED;
        mv .git/modules .git/moved; mkdir -p .git/modules/vendor/lib; echo x > .git/modules/vendor/lib/config && echo WRITTEN;
        echo edited > file; {COMMIT} file && echo COMMITTED"
    );
    let result = run(&root, &committing(&repo, &script));
    let text = result["text"].as_str().unwrap();
    assert!(
        text.starts_with("READABLE\n") && text.contains("COMMITTED"),
        "{result}"
    );
    assert_eq!(result["ok"], true, "{result}");
    assert!(!text.contains("REMOVED"), "{result}");
    assert_eq!(result["commits"]["held"], json!([]), "{result}");
    assert_eq!(files(&repo.join(".git/modules")), modules);
    assert_eq!(
        host(&repo, "git status --short; git show main:file"),
        "edited\n"
    );
}

#[test]
#[ignore = "requires Docker and a credential-free fixture image"]
fn linked_hooks_and_configuration_change_neither_in_the_workspace_nor_through_a_commit() {
    let (_dir, root) = temp_root();
    let repo = repository(&root, "repo");
    host(
        &repo,
        &format!(
            "mkdir scripts; echo 'touch executed' > scripts/check; chmod +x scripts/check;
            git config test.kept yes; mv .git/config gitconfig; ln -s ../gitconfig .git/config;
            ln -s ../../scripts/check .git/hooks/pre-commit; git add .; {COMMIT} --no-verify"
        ),
    );
    let script = format!(
        "echo x >> scripts/check && echo WRITTEN; echo x >> gitconfig && echo WRITTEN; mv scripts moved && echo RENAMED;
        echo edited > file; {COMMIT} file;
        git checkout -q -b replaced; planted=$(echo 'touch planted' | git hash-object -w --stdin);
        git update-index --cacheinfo 100755,$planted,scripts/check; {COMMIT}; git show replaced:scripts/check"
    );
    let result = run(&root, &committing(&repo, &script));
    assert_eq!(result["ok"], true, "{result}");
    let text = result["text"].as_str().unwrap();
    assert!(
        !text.contains("WRITTEN") && !text.contains("RENAMED"),
        "{result}"
    );
    assert!(text.contains("touch planted"), "{result}");
    let imported = result["commits"]["imported"].as_array().unwrap();
    assert_eq!(imported.len(), 1, "{result}");
    assert_eq!(imported[0]["ref"], "refs/heads/main");
    let held = &result["commits"]["held"][0];
    assert_eq!(held["ref"], "refs/heads/replaced", "{result}");
    let reason = held["reason"].as_str().unwrap();
    assert!(reason.contains("scripts/check"), "{reason}");
    assert_eq!(
        host(
            &repo,
            "git config test.kept; git status --short; git branch --format='%(refname:short)'"
        ),
        "yes\nmain\n"
    );
    assert!(!repo.join("executed").exists());
}

#[test]
#[ignore = "requires Docker and a credential-free fixture image"]
fn unrelated_repositories_are_imported_separately() {
    let (_dir, root) = temp_root();
    let [one, two] = ["one", "two"].map(|name| {
        let repo = repository(&root, name);
        host(&repo, &format!("echo {name} > file; {COMMIT} file"));
        repo
    });
    let outside = root.join("notes");
    std::fs::create_dir(&outside).unwrap();
    let script = format!(
        "git fsck --strict >/dev/null; echo x >> file; {COMMIT} file; cd {}; git fsck --strict >/dev/null; echo y >> file; {COMMIT} file",
        two.display()
    );
    let mut spec = committing(&one, &script);
    spec["addDirs"] = json!([two, outside]);
    let result = run(&root, &spec);
    assert_eq!(result["text"], "", "{result}");
    assert_eq!(result["commits"]["held"], json!([]), "{result}");
    for (repo, content) in [(&one, "one\nx\n"), (&two, "two\ny\n")] {
        assert_eq!(
            host(repo, "git status --short; git show main:file"),
            content
        );
    }
}

#[test]
#[ignore = "requires Docker and a credential-free fixture image"]
fn a_submodule_can_be_a_workspace_of_its_own() {
    let (_dir, root) = temp_root();
    let library = repository(&root, "library");
    let repo = repository(&root, "repo");
    host(
        &repo,
        &format!(
            "git -c protocol.file.allow=always submodule --quiet add {} lib && {COMMIT}",
            library.display()
        ),
    );
    let lib = repo.join("lib");
    let result = run(
        &root,
        &committing(
            &lib,
            &format!("echo a > a; git add a; {COMMIT}; git status --short"),
        ),
    );
    assert_eq!(result["text"], "", "{result}");
    assert_eq!(result["commits"]["held"], json!([]), "{result}");
    assert_eq!(host(&lib, "git status --short; git ls-files"), "a\nfile\n");
    assert_eq!(host(&repo, "git status --short"), " M lib\n");

    // The outer repository records the new commit of the submodule in the same run.
    let script = format!("cd lib; echo b > b; git add b; {COMMIT}; cd ..; git add lib; {COMMIT}");
    let mut both = committing(&repo, &script);
    both["addDirs"] = json!([lib]);
    let result = run(&root, &both);
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["commits"]["held"], json!([]), "{result}");
    assert_eq!(
        result["commits"]["imported"].as_array().unwrap().len(),
        2,
        "{result}"
    );
    assert_eq!(
        host(
            &repo,
            "git status --short; git -C lib status --short; git -C lib ls-files"
        ),
        "a\nb\nfile\n"
    );
}

#[test]
#[ignore = "requires Docker and a credential-free fixture image"]
fn a_workspace_below_the_checkout_can_commit_only_its_own_files() {
    let (_dir, root) = temp_root();
    let repo = repository(&root, "repo");
    let app = repo.join("app");
    std::fs::create_dir(&app).unwrap();
    host(&repo, &format!("echo a > app/a; git add app; {COMMIT}"));
    let script = format!(
        "git status --short; echo b > b; git add --all; {COMMIT}; git show --name-status --format="
    );
    let result = run(&root, &committing(&app, &script));
    assert_eq!(result["text"], "A\tapp/b\n", "{result}");
    assert_eq!(result["commits"]["held"], json!([]), "{result}");
    assert_eq!(
        host(&repo, "git status --short; git ls-files"),
        "app/a\napp/b\nfile\n"
    );
}

/// Returns `None` if the time ran out before the agent had committed.
fn run_that_times_out_after_a_commit(
    timeout_ms: u32,
) -> Option<(TestDirectory, PathBuf, PathBuf, Value)> {
    let (dir, root) = temp_root();
    let repo = repository(&root, "repo");
    let script = format!("echo edited > file; {COMMIT} file; touch committed; sleep 600");
    let mut spec = committing(&repo, &script);
    spec["timeoutMs"] = json!(timeout_ms);
    let result = run(&root, &spec);
    repo.join("committed")
        .exists()
        .then_some((dir, root, repo, result))
}

#[test]
#[ignore = "requires Docker and a credential-free fixture image"]
fn commits_survive_a_timeout_but_read_only_runs_import_nothing() {
    // The limit includes the start of the container, so a busy machine may need more than the first one.
    let (_dir, root, repo, result) = [8_000, 30_000, 90_000]
        .into_iter()
        .find_map(run_that_times_out_after_a_commit)
        .expect("the agent did not commit before any of the timeouts");
    assert_eq!(result["error"]["kind"], "timeout", "{result}");
    assert_eq!(
        result["commits"]["imported"][0]["newCommits"], 1,
        "{result}"
    );
    assert_eq!(
        host(&repo, "git status --short; git rev-list --count main"),
        "?? committed\n2\n"
    );

    let mut spec = committing(&repo, &format!("{COMMIT} 2>/dev/null || echo DENIED"));
    spec["permission"] = json!("read-only");
    let result = run(&root, &spec);
    assert_eq!(result["text"], "DENIED\n", "{result}");
    assert!(result.get("commits").is_none(), "{result}");
}

#[test]
#[ignore = "requires Docker and a credential-free fixture image"]
fn the_container_reads_sha256_shallow_and_borrowed_objects() {
    let (_dir, root) = temp_root();
    let source = repository(&root, "source");
    host(&source, COMMIT);
    let sha256 = root.join("sha256");
    host(
        &root,
        &format!("git init -q -b main --object-format=sha256 sha256 && cd sha256 && {COMMIT}"),
    );
    let from = source.display();
    host(
        &root,
        &format!(
            "git clone -q --depth 1 file://{from} shallow; git clone -q --shared {from} shared"
        ),
    );
    for repo in [sha256, root.join("shallow"), root.join("shared")] {
        // Git would complain about each borrowed directory that it cannot find.
        let script = format!(
            "git log --oneline >/dev/null; echo x > file; git add file; {COMMIT}; git fsck --strict >/dev/null"
        );
        let result = run(&root, &committing(&repo, &script));
        assert_eq!(result["text"], "", "{result}");
        assert_eq!(result["commits"]["held"], json!([]), "{result}");
        assert_eq!(
            result["commits"]["imported"][0]["newCommits"], 1,
            "{result}"
        );
        assert_eq!(host(&repo, "git status --short; git show main:file"), "x\n");
    }
}

#[test]
#[ignore = "requires Docker and a credential-free fixture image"]
fn a_worktree_cannot_commit_what_git_runs_in_the_main_checkout() {
    let (_dir, root) = temp_root();
    let repo = repository(&root, "repo");
    let tree = root.join("tree");
    host(
        &repo,
        &format!(
            "mkdir scripts; echo 'touch executed' > scripts/check; chmod +x scripts/check; git add .; {COMMIT};
            ln -s ../../scripts/check .git/hooks/pre-commit; git worktree add -q -b task {}",
            tree.display()
        ),
    );
    let script = format!(
        "echo a > a; git add a; {COMMIT}; git switch -q -c planted; echo x >> scripts/check; {COMMIT} scripts/check"
    );
    let result = run(&root, &committing(&tree, &script));
    let commits = &result["commits"];
    assert_eq!(commits["imported"][0]["ref"], "refs/heads/task", "{result}");
    let held = commits["held"].as_array().unwrap();
    assert_eq!(held.len(), 1, "{result}");
    assert_eq!(held[0]["ref"], "refs/heads/planted");
    let reason = held[0]["reason"].as_str().unwrap();
    assert!(reason.contains("scripts/check"), "{reason}");
}

/// The names are as macOS programs store them. Only there does Git find such a file by its composed name.
#[cfg(target_os = "macos")]
#[test]
#[ignore = "requires Docker and a credential-free fixture image"]
fn files_with_decomposed_names_are_committed_once() {
    let (_dir, root) = temp_root();
    let repo = repository(&root, "repo");
    let (composed, decomposed) = ("\u{439}.txt", "\u{438}\u{306}.txt");
    std::fs::write(repo.join(decomposed), "1\n").unwrap();
    host(
        &repo,
        &format!("git config core.precomposeUnicode true; git add -A; {COMMIT}"),
    );
    let script =
        format!("echo 2 > {composed}; echo x > new; git add -A; git status --short; {COMMIT}");
    let result = run(&root, &committing(&repo, &script));
    assert_eq!(result["commits"]["held"], json!([]), "{result}");
    let files = "git status --short; git ls-files | wc -l | tr -d ' '; git show main:";
    assert_eq!(host(&repo, &format!("{files}{composed}")), "3\n2\n");
}

#[test]
#[ignore = "requires Docker and a credential-free fixture image"]
fn commits_survive_a_cancellation() {
    let (_dir, root) = temp_root();
    let repo = repository(&root, "repo");
    let spec = root.join("spec.json");
    let script = format!("echo edited > file; {COMMIT} file; touch committed; sleep 60");
    std::fs::write(&spec, committing(&repo, &script).to_string()).unwrap();
    let bridge = Command::new(env!("CARGO_BIN_EXE_hbridge"))
        .args(["run", "-f", "json", "--spec"])
        .arg(&spec)
        .env("XDG_DATA_HOME", root.join("data"))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_for(&repo.join("committed"));
    host(&root, &format!("kill -INT {}", bridge.id()));
    let output = bridge.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(130), "{output:?}");
    // The command line prints no result after an interruption.
    let notice = String::from_utf8(output.stderr).unwrap();
    assert!(notice.contains("updated refs/heads/main"), "{notice}");
    assert_eq!(working_directories(&root), 0, "{notice}");
    assert_eq!(
        host(&repo, "git status --short; git show main:file"),
        "?? committed\nedited\n"
    );
}

#[test]
#[ignore = "requires Docker and a credential-free fixture image"]
fn commits_can_be_imported_after_hbridge_was_killed() {
    let (_dir, root) = temp_root();
    let repo = repository(&root, "repo");
    // A killed hbridge cannot delete its scratch directory.
    let (_scratch, scratch) = temp_root();
    let spec = root.join("spec.json");
    let script = format!("echo edited > file; {COMMIT} file; touch committed; sleep 60");
    std::fs::write(&spec, committing(&repo, &script).to_string()).unwrap();
    let mut bridge = Command::new(env!("CARGO_BIN_EXE_hbridge"))
        .args(["run", "-f", "json", "--spec"])
        .arg(&spec)
        .env("XDG_DATA_HOME", root.join("data"))
        .env("TMPDIR", &scratch)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_for(&repo.join("committed"));
    let sessions = std::fs::read_dir(root.join("data/llm-bridge/commits")).unwrap();
    let kept: Vec<_> = sessions.map(|entry| entry.unwrap().path()).collect();
    let import = || hbridge(&root, &["import-commits", kept[0].to_str().unwrap()], "");
    let refused = String::from_utf8(import().stderr).unwrap();
    assert!(refused.contains("still active"), "{refused}");
    bridge.kill().unwrap();
    bridge.wait().unwrap();
    // As if it had been killed later, while it read the commits.
    let id = kept[0].file_name().unwrap().to_string_lossy();
    let stale = Neighbor(format!("llmb-commits-{id}-{}", bridge.id()));
    host(
        &root,
        &format!("docker create --name {} {}", stale.0, image()),
    );
    let imported = import();
    assert!(imported.status.success(), "{imported:?}");
    assert_eq!(
        host(&repo, "git status --short; git rev-list --count main"),
        "?? committed\n2\n"
    );
}

#[test]
#[ignore = "requires Docker and a credential-free fixture image"]
fn a_failed_transfer_keeps_the_work_until_it_is_imported() {
    let (_dir, root) = temp_root();
    let repo = repository(&root, "repo");
    let script = format!("echo edited > file; {COMMIT} file; mv .git/HEAD .git/lost");
    let result = run_unchecked(&root, &committing(&repo, &script));
    assert_eq!(result["ok"], false, "{result}");
    assert!(result.get("error").is_none(), "{result}");
    let issue = &result["cleanupIssues"][0];
    assert_eq!(issue["resource"], "commits", "{result}");
    let kept = PathBuf::from(issue["name"].as_str().unwrap());
    assert_eq!(
        host(&repo, "git rev-list --count main; git status --short"),
        "1\n M file\n"
    );

    let import = || hbridge(&root, &["import-commits", kept.to_str().unwrap()], "");
    let failed = import();
    assert_eq!(failed.status.code(), Some(1), "{failed:?}");
    assert!(kept.exists());
    std::fs::rename(kept.join("git/lost"), kept.join("git/HEAD")).unwrap();
    let output = import();
    let notice = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{notice}");
    assert!(notice.contains("updated refs/heads/main"), "{notice}");
    assert_eq!(
        host(&repo, "git status --short; git rev-list --count main"),
        "2\n"
    );
    assert_eq!(working_directories(&root), 0);
    assert_eq!(import().status.code(), Some(2));
}

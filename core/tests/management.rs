//! Offline regression coverage for native configuration and managed Git ownership.
mod protocol_schema;

use local_harness_bridge_core::config;
use protocol_schema::assert_described;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

fn temp_root() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("hbridge native management ")
        .tempdir()
        .unwrap()
}

fn git_output(repo: &Path, args: &[&str]) -> std::process::Output {
    std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .unwrap()
}

fn git(repo: &Path, args: &[&str]) -> String {
    let output = git_output(repo, args);
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .trim_end_matches('\n')
        .to_owned()
}

fn repository(root: &Path, name: &str) -> PathBuf {
    let repo = root.join(name);
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "--initial-branch=main"]);
    git(&repo, &["config", "user.name", "Native test"]);
    git(
        &repo,
        &["config", "user.email", "native-test@example.invalid"],
    );
    git(&repo, &["config", "core.hooksPath", "/dev/null"]);
    fs::write(repo.join("README.md"), "initial\n").unwrap();
    git(&repo, &["add", "README.md"]);
    git(&repo, &["commit", "-q", "-m", "initial"]);
    fs::canonicalize(repo).unwrap()
}

struct Rpc {
    child: Child,
    input: ChildStdin,
    output: Lines<BufReader<ChildStdout>>,
    next_id: u64,
}

impl Rpc {
    fn start(root: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_hbridge"))
            .arg("rpc")
            .current_dir(root)
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("HBRIDGE_CONFIG")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap()).lines();
        Self {
            child,
            input,
            output,
            next_id: 0,
        }
    }

    async fn call(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let request = json!({"version":1,"id":self.next_id,"method":method,"params":params});
        self.input
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        self.input.flush().await.unwrap();
        let line = tokio::time::timeout(Duration::from_secs(15), self.output.next_line())
            .await
            .unwrap_or_else(|_| panic!("native {method} request timed out"))
            .unwrap()
            .expect("native RPC closed before replying");
        let response: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(response["id"], self.next_id);
        assert_eq!(response["version"], 1);
        assert_described("Response", [&response]);
        if let Some(result) = response.get("result") {
            let definition = format!("Methods/properties/{method}/properties/result");
            assert_described(&definition, [result]);
        }
        response
    }

    async fn success(&mut self, method: &str, params: Value) -> Value {
        let response = self.call(method, params).await;
        assert!(response.get("error").is_none(), "{method}: {response}");
        response
            .get("result")
            .cloned()
            .unwrap_or_else(|| panic!("missing result: {response}"))
    }

    async fn failure(&mut self, method: &str, params: Value, needle: &str) {
        let response = self.call(method, params).await;
        let message = response["error"]["message"].as_str().unwrap_or("");
        assert!(
            message.contains(needle),
            "expected {needle:?}, got {response}"
        );
    }

    async fn close(mut self) {
        self.input.shutdown().await.unwrap();
        drop(self.input);
        let status = tokio::time::timeout(Duration::from_secs(10), self.child.wait())
            .await
            .unwrap()
            .unwrap();
        assert!(status.success());
    }
}

#[test]
fn config_layers_resolve_schema_and_paths_against_their_source() {
    let root = temp_root();
    let global = root.path().join("global");
    let project = root.path().join("project");
    fs::create_dir_all(&global).unwrap();
    fs::create_dir_all(&project).unwrap();
    fs::write(
        project.join("answer.schema.json"),
        r#"{"type":"object","properties":{"answer":{"type":"string"}}}"#,
    )
    .unwrap();
    let global_file = global.join("config.json");
    let project_file = project.join("config.json");
    fs::write(&global_file, json!({"defaults":{"harness":"codex","env":{"A":"global","B":"global"}},"profiles":{"review":{"cwd":"workspace","description":"Review changes","addDirs":["../shared"],"permission":"read-only"}}}).to_string()).unwrap();
    fs::write(&project_file, json!({"defaults":{"env":{"B":"project"}},"profiles":{"review":{"schema":"answer.schema.json","bin":"./tools/codex","sandbox":{"kind":"docker","mounts":["cache"]}}}}).to_string()).unwrap();
    let data = config::load(&[global_file.clone(), project_file.clone()], &[]).unwrap();
    assert_eq!(data["sources"], json!([global_file, project_file]));
    let resolved = config::resolve(
        &data["config"],
        Some("review"),
        &json!({"prompt":"review","env":{"C":"call"}}),
    )
    .unwrap();
    assert_eq!(
        resolved["env"],
        json!({"A":"global","B":"project","C":"call"})
    );
    assert_eq!(
        resolved["cwd"],
        global.join("workspace").to_string_lossy().as_ref()
    );
    assert_eq!(resolved["addDirs"], json!([root.path().join("shared")]));
    assert_eq!(
        resolved["bin"],
        project.join("tools/codex").to_string_lossy().as_ref()
    );
    assert_eq!(
        resolved["sandbox"]["mounts"],
        json!([project.join("cache")])
    );
    assert_eq!(resolved["schema"]["properties"]["answer"]["type"], "string");
    assert!(resolved.get("description").is_none());
}

#[tokio::test]
async fn native_config_rpc_rejects_bad_profiles_missing_files_and_schema_data() {
    let root = temp_root();
    let mut rpc = Rpc::start(root.path());
    let missing = root.path().join("missing.json");
    rpc.failure(
        "config.load",
        json!({"paths":[missing],"required":[missing]}),
        "cannot read",
    )
    .await;
    let config_file = root.path().join("config.json");
    fs::write(&config_file, r#"{"defaults":{"permisson":"full"}}"#).unwrap();
    rpc.failure(
        "config.load",
        json!({"paths":[config_file]}),
        "unknown profile key",
    )
    .await;
    fs::write(&config_file, r#"{"defaults":{"harness":"claude"},"profiles":{"invalid":{"sandbox":{"kind":"docker","hoem":"wrong"}}}}"#).unwrap();
    rpc.failure(
        "config.load",
        json!({"paths":[config_file]}),
        "unknown sandbox key",
    )
    .await;
    fs::write(&config_file, r#"{"defaults":{"harness":"claude"},"profiles":{"review":{"schema":"invalid.schema.json"}}}"#).unwrap();
    fs::write(root.path().join("invalid.schema.json"), "[]").unwrap();
    let loaded = rpc
        .success("config.load", json!({"paths":[config_file]}))
        .await;
    rpc.failure(
        "config.resolve",
        json!({"config":loaded["config"],"profile":"missing","overrides":{"prompt":"hi"}}),
        "unknown profile",
    )
    .await;
    rpc.failure(
        "config.resolve",
        json!({"config":loaded["config"],"profile":"review","overrides":{"prompt":"hi"}}),
        "schema must be a JSON object",
    )
    .await;
    rpc.close().await;
}

#[tokio::test]
async fn managed_worktrees_share_identity_reuse_branches_and_preserve_unmanaged_checkouts() {
    let root = temp_root();
    let repo = repository(root.path(), "repo with spaces");
    let mut rpc = Rpc::start(root.path());
    let tree = rpc
        .success(
            "worktree.add",
            json!({"repo":repo,"options":{"branch":"codex/native-review"}}),
        )
        .await;
    assert_eq!(tree["managed"], true);
    let path = PathBuf::from(tree["path"].as_str().unwrap());
    assert!(path.starts_with(fs::canonicalize(root.path().join("data")).unwrap()));
    assert_eq!(
        fs::read_to_string(path.join("README.md")).unwrap(),
        "initial\n"
    );
    let reused = rpc
        .success(
            "worktree.add",
            json!({"repo":repo,"options":{"branch":"codex/native-review"}}),
        )
        .await;
    assert_eq!(reused["path"], tree["path"]);
    let listed = rpc.success("worktree.list", json!({"repo":path})).await;
    assert!(
        listed
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["path"] == tree["path"] && item["managed"] == true)
    );
    rpc.failure(
        "worktree.add",
        json!({"repo":repo,"options":{"branch":"main"}}),
        "already checked out",
    )
    .await;
    rpc.failure(
        "worktree.remove",
        json!({"repo":repo,"path":repo}),
        "worktree was not created by hbridge; refusing to remove",
    )
    .await;
    let external = root.path().join("external checkout");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-b",
            "external",
            external.to_str().unwrap(),
        ],
    );
    rpc.failure(
        "worktree.remove",
        json!({"repo":repo,"path":external,"options":{"force":true}}),
        "refusing to remove",
    )
    .await;
    assert!(external.join("README.md").exists());
    rpc.success(
        "worktree.remove",
        json!({"repo":repo,"path":path,"options":{"deleteBranch":true}}),
    )
    .await;
    assert!(!path.exists());
    assert!(
        !git_output(
            &repo,
            &["show-ref", "--verify", "refs/heads/codex/native-review"]
        )
        .status
        .success()
    );
    assert!(repo.join("README.md").exists());
    rpc.close().await;
}

#[tokio::test]
async fn bare_repositories_are_listed_without_a_commit() {
    let root = temp_root();
    let source = repository(root.path(), "source");
    let bare = root.path().join("bare.git");
    let tree = root.path().join("tree");
    let (bare, tree) = (bare.to_str().unwrap(), tree.to_str().unwrap());
    git(&source, &["clone", "-q", "--bare", ".", bare]);
    git(Path::new(bare), &["worktree", "add", "-q", tree, "main"]);
    let mut rpc = Rpc::start(root.path());
    let listed = rpc.success("worktree.list", json!({"repo":tree})).await;
    assert!(listed[0].get("head").is_none(), "{listed}");
    assert_eq!(listed[1]["branch"], "main", "{listed}");
    assert!(listed[1]["head"].is_string(), "{listed}");
    rpc.close().await;
}

#[tokio::test]
async fn worktree_removal_requires_force_for_dirty_files_and_unmerged_commits() {
    let root = temp_root();
    let repo = repository(root.path(), "repo");
    let mut rpc = Rpc::start(root.path());
    let tree = rpc
        .success(
            "worktree.add",
            json!({"repo":repo,"options":{"branch":"codex/dirty"}}),
        )
        .await;
    let path = PathBuf::from(tree["path"].as_str().unwrap());
    fs::write(path.join("README.md"), "edited\n").unwrap();
    rpc.failure(
        "worktree.remove",
        json!({"repo":repo,"path":path}),
        "uncommitted changes",
    )
    .await;
    assert!(path.exists());
    rpc.success(
        "worktree.remove",
        json!({"repo":repo,"path":path,"options":{"force":true,"deleteBranch":true}}),
    )
    .await;
    assert!(!path.exists());
    let tree = rpc
        .success(
            "worktree.add",
            json!({"repo":repo,"options":{"branch":"codex/unmerged"}}),
        )
        .await;
    let path = PathBuf::from(tree["path"].as_str().unwrap());
    fs::write(path.join("branch.txt"), "unmerged\n").unwrap();
    git(&path, &["add", "branch.txt"]);
    git(&path, &["commit", "-q", "-m", "unmerged change"]);
    rpc.failure(
        "worktree.remove",
        json!({"repo":repo,"path":path,"options":{"deleteBranch":true}}),
        "unmerged commits",
    )
    .await;
    assert!(path.exists());
    assert!(
        git_output(
            &repo,
            &["show-ref", "--verify", "refs/heads/codex/unmerged"]
        )
        .status
        .success()
    );
    rpc.success(
        "worktree.remove",
        json!({"repo":repo,"path":path,"options":{"force":true,"deleteBranch":true}}),
    )
    .await;
    assert!(!path.exists());
    assert!(
        !git_output(
            &repo,
            &["show-ref", "--verify", "refs/heads/codex/unmerged"]
        )
        .status
        .success()
    );
    rpc.close().await;
}

#[cfg(unix)]
#[tokio::test]
async fn worktree_removal_never_runs_git_inside_a_planted_repository() {
    let root = temp_root();
    let repo = repository(root.path(), "repo");
    let mut rpc = Rpc::start(root.path());
    let tree = rpc
        .success(
            "worktree.add",
            json!({"repo":repo,"options":{"name":"task"}}),
        )
        .await;
    let path = PathBuf::from(tree["path"].as_str().unwrap());
    let executed = root.path().join("executed");
    let nested = path.join("nested");
    fs::create_dir(&nested).unwrap();
    git(&nested, &["init", "-q"]);
    git(&nested, &["config", "user.name", "Fixture"]);
    git(
        &nested,
        &["config", "user.email", "fixture@example.invalid"],
    );
    git(&nested, &["config", "commit.gpgsign", "false"]);
    git(&nested, &["commit", "-q", "--allow-empty", "-m", "nested"]);
    let command = format!("touch '{}'; false", executed.display());
    git(&nested, &["config", "core.fsmonitor", &command]);
    git(&path, &["add", "nested"]);
    let _ = fs::remove_file(&executed);
    rpc.failure(
        "worktree.remove",
        json!({"repo":repo,"path":path}),
        "nested repositories",
    )
    .await;
    assert!(!executed.exists());
    rpc.success(
        "worktree.remove",
        json!({"repo":repo,"path":path,"options":{"force":true}}),
    )
    .await;
    assert!(!executed.exists());
    assert!(!path.exists());
    rpc.close().await;
}

#[cfg(unix)]
#[tokio::test]
async fn managed_root_symlinks_are_rejected_without_touching_the_destination() {
    let root = temp_root();
    let repo = repository(root.path(), "repo");
    let mut rpc = Rpc::start(root.path());
    let tree = rpc
        .success(
            "worktree.add",
            json!({"repo":repo,"options":{"branch":"codex/first"}}),
        )
        .await;
    let path = PathBuf::from(tree["path"].as_str().unwrap());
    let managed_root = path.parent().unwrap().to_owned();
    rpc.success(
        "worktree.remove",
        json!({"repo":repo,"path":path,"options":{"deleteBranch":true}}),
    )
    .await;
    fs::remove_dir(&managed_root).unwrap();
    let destination = root.path().join("unrelated");
    fs::create_dir(&destination).unwrap();
    fs::write(destination.join("keep.txt"), "keep").unwrap();
    std::os::unix::fs::symlink(&destination, &managed_root).unwrap();
    rpc.failure(
        "worktree.add",
        json!({"repo":repo,"options":{"branch":"codex/second"}}),
        "symlink",
    )
    .await;
    rpc.failure("worktree.prune", json!({"repo":repo}), "symlink")
        .await;
    assert_eq!(
        fs::read_to_string(destination.join("keep.txt")).unwrap(),
        "keep"
    );
    assert!(
        !git_output(&repo, &["show-ref", "--verify", "refs/heads/codex/second"])
            .status
            .success()
    );
    rpc.close().await;
}

#[tokio::test]
async fn foreign_repository_checkouts_inside_a_managed_root_block_management() {
    let root = temp_root();
    let repo = repository(root.path(), "repo");
    let foreign = repository(root.path(), "foreign");
    let mut rpc = Rpc::start(root.path());
    let tree = rpc
        .success(
            "worktree.add",
            json!({"repo":repo,"options":{"branch":"codex/owned"}}),
        )
        .await;
    let path = PathBuf::from(tree["path"].as_str().unwrap());
    let outsider = path.parent().unwrap().join("foreign-checkout");
    git(
        &foreign,
        &[
            "worktree",
            "add",
            "-b",
            "external",
            outsider.to_str().unwrap(),
        ],
    );
    rpc.failure(
        "worktree.list",
        json!({"repo":repo}),
        "ambiguous worktree ownership",
    )
    .await;
    rpc.failure(
        "worktree.add",
        json!({"repo":repo,"options":{"branch":"codex/next"}}),
        "ambiguous worktree ownership",
    )
    .await;
    rpc.failure(
        "worktree.prune",
        json!({"repo":repo}),
        "ambiguous worktree ownership",
    )
    .await;
    assert_eq!(
        fs::read_to_string(outsider.join("README.md")).unwrap(),
        "initial\n"
    );
    assert!(path.join("README.md").exists());
    rpc.close().await;
}

/// Stands in for a busy daemon that is still removing an exited `--rm` container.
const SLOW_REMOVAL_DOCKER: &str = r#"#!/bin/sh
case "$*" in
  *--filter*) printf 'hbridge-claude-slow\t999999999\n' ;;
  "rm "*)
    echo attempt >>"$0.removals"
    echo "Error response from daemon: removal of container hbridge-claude-slow is already in progress" >&2
    exit 1
    ;;
  "ps "*) [ "$(wc -l <"$0.removals")" -ge 6 ] || echo hbridge-claude-slow ;;
esac
"#;

#[tokio::test]
async fn cleanup_waits_for_a_removal_the_daemon_already_started() {
    use std::os::unix::fs::PermissionsExt;
    let root = temp_root();
    let docker = root.path().join("docker");
    fs::write(&docker, SLOW_REMOVAL_DOCKER).unwrap();
    fs::set_permissions(&docker, fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:/usr/bin:/bin", root.path().display());
    let output = Command::new(env!("CARGO_BIN_EXE_hbridge"))
        .args(["docker", "gc"])
        .env("PATH", path)
        .output()
        .await
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let removed: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(removed, json!(["hbridge-claude-slow"]));
}

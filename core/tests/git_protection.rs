//! Git handling of Docker runs through the real binary, with a stand-in for the Docker client. Every process
//! gets its own HOME, so the developer's Git configuration is never read.
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// Records how the container would be created, and runs `AGENT` where the container would run the provider.
const DOCKER: &str = r#"#!/bin/sh
case "$1" in
  create) printf '%s\n' "$@" >"$DOCKER_ARGS" ;;
  start)
    (cd "$WORKSPACE" && sh -c "$AGENT") >&2
    echo '{"type":"result","subtype":"success","is_error":false,"result":"done"}' ;;
  rm) echo "$3" ;;
esac
"#;

struct Host {
    _dir: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
    repo: PathBuf,
    /// Extra variables that tell Git where its global configuration is.
    locations: Vec<(&'static str, PathBuf)>,
}

struct Run {
    result: Value,
    /// Paths below the test directory that the container gets read-only.
    read_only: Vec<PathBuf>,
}

impl Host {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let host = Self {
            home: root.join("home"),
            repo: root.join("home/work/repo"),
            root,
            locations: Vec::new(),
            _dir: dir,
        };
        fs::create_dir_all(&host.repo).unwrap();
        host.write("bin/docker", DOCKER);
        fs::set_permissions(
            host.root.join("bin/docker"),
            PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        host.git(&["init", "-q", "-b", "main"]);
        host
    }

    fn write(&self, path: impl AsRef<Path>, content: &str) {
        let path = self.root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn command(&self, program: &str) -> Command {
        let path = std::env::var("PATH").unwrap();
        let mut command = Command::new(program);
        command
            .env_clear()
            .env(
                "PATH",
                format!("{}:{path}", self.root.join("bin").display()),
            )
            .env("HOME", &self.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("DOCKER_ARGS", self.root.join("docker-args"))
            .env("WORKSPACE", &self.repo)
            .envs(self.locations.iter().cloned())
            .current_dir(&self.repo);
        command
    }

    fn git(&self, args: &[&str]) {
        let output = self.command("git").args(args).output().unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
    }

    /// Replaces `link` with a symlink to a path in the repository.
    fn link(&self, link: &str, target: &str) {
        let link = self.root.join(link);
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        let _ = fs::remove_file(&link);
        symlink(self.repo.join(target), link).unwrap();
    }

    fn include(&self, key: &str, target: &str) {
        self.git(&["config", key, target]);
    }

    fn hbridge(&self, format: &str, sandbox: Value, agent: &str) -> Output {
        let mut spec = json!({
            "harness":"claude", "prompt":"test", "cwd":self.repo, "permission":"edit",
            "requireSubscription":false, "timeoutMs":20000,
            "sandbox":{"kind":"docker", "network":"none"}
        });
        for (name, value) in sandbox.as_object().unwrap() {
            spec["sandbox"][name] = value.clone();
        }
        self.write("spec.json", &spec.to_string());
        self.command(env!("CARGO_BIN_EXE_hbridge"))
            .args(["run", "--format", format, "--spec"])
            .arg(self.root.join("spec.json"))
            .env("AGENT", agent)
            .output()
            .unwrap()
    }

    fn run_with(&self, sandbox: Value, agent: &str) -> Run {
        let output = self.hbridge("json", sandbox, agent);
        let args = fs::read_to_string(self.root.join("docker-args")).unwrap_or_default();
        let read_only = args
            .lines()
            .filter_map(|line| {
                line.strip_prefix("type=bind,source=")?
                    .strip_suffix(",readonly")
            })
            .map(|mount| mount.split_once(",target=").unwrap().0.into())
            .collect();
        Run {
            result: serde_json::from_slice(&output.stdout)
                .unwrap_or_else(|e| panic!("{e}: {output:?}")),
            read_only,
        }
    }

    fn run(&self) -> Run {
        self.run_with(json!({}), "true")
    }

    /// The message of a run that must not reach Docker.
    fn refusal(&self, sandbox: Value) -> String {
        let run = self.run_with(sandbox, "true");
        assert_eq!(run.result["error"]["kind"], "spawn", "{}", run.result);
        assert!(!self.root.join("docker-args").exists());
        run.result["error"]["message"].as_str().unwrap().to_owned()
    }
}

impl Run {
    fn assert_read_only(&self, expected: &[PathBuf]) {
        assert_eq!(self.result["ok"], true, "{}", self.result);
        assert_eq!(self.read_only, expected);
    }
}

#[test]
fn includes_in_the_users_configuration_do_not_affect_a_run() {
    let host = Host::new();
    host.write(
        "home/.gitconfig",
        "[include]\n path = git/common.inc\n path = ~/git/absent.inc\n\
         [includeIf \"gitdir:~/work/\"]\n path = git/work.inc\n\
         [includeIf \"gitdir:~/personal/\"]\n path = ~/git/personal.inc\n path = ~no-such-user/x.inc\n path = ~root/x.inc\n\
         [includeIf \"onbranch:release/**\"]\n path = git/absent.inc\n\
         [includeIf \"hasconfig:remote.*.url:https://example.invalid/**\"]\n path = git/work.inc\n",
    );
    host.write("home/git/common.inc", "[core]\n quotePath = false\n");
    host.write("home/git/work.inc", "[user]\n name = work\n");
    // Inactive, and still followed: circular includes must end.
    host.write(
        "home/git/personal.inc",
        "[include]\n path = personal.inc\n path = nested.inc\n",
    );
    host.write("home/git/nested.inc", "[include]\n path = personal.inc\n");
    host.run().assert_read_only(&[host.repo.join(".git")]);
}

#[test]
fn included_files_in_the_workspace_become_read_only() {
    let host = Host::new();
    host.include("include.path", "../active.inc");
    host.include("includeIf.onbranch:release.path", "../conf/inactive.inc");
    host.include("includeIf.gitdir:/elsewhere/.path", "~/git/outside.inc");
    host.include(
        "includeIf.onbranch:other.path",
        "absent-but-in-read-only-git.inc",
    );
    host.write("home/work/repo/active.inc", "[core]\n quotePath = false\n");
    host.write(
        "home/work/repo/conf/inactive.inc",
        "[include]\n path = nested.inc\n",
    );
    host.write("home/work/repo/conf/nested.inc", "[user]\n name = nested\n");
    host.write(
        "home/git/outside.inc",
        "[Include]\n path = ../work/repo/second.inc\n",
    );
    host.write("home/work/repo/second.inc", "");
    host.run().assert_read_only(
        &[
            ".git",
            "active.inc",
            "conf/inactive.inc",
            "conf/nested.inc",
            "second.inc",
        ]
        .map(|path| host.repo.join(path)),
    );
}

#[test]
fn configuration_linked_into_the_workspace_becomes_read_only() {
    const IDENTITY: &str = "[user]\n name = t\n";
    const INCLUDE: &str = "[include]\n path = ~/identity.inc\n";
    for (link, target, content) in [
        ("home/.gitconfig", "gitconfig", IDENTITY),
        ("home/.gitconfig", "gitconfig", INCLUDE),
        // Git reads an empty file too, once the agent has written to it.
        ("home/.gitconfig", "gitconfig", ""),
        ("home/.config/git/config", "gitconfig", IDENTITY),
        ("home/work/repo/.git/config", "gitconfig", IDENTITY),
    ] {
        let host = Host::new();
        host.write(host.repo.join(target), content);
        host.link(link, target);
        host.run()
            .assert_read_only(&[".git", target].map(|path| host.repo.join(path)));
    }
    // The usual layout of a dotfiles repository, where a directory is the link.
    let host = Host::new();
    host.write("home/work/repo/config/git/config", IDENTITY);
    host.link("home/.config", "config");
    host.run()
        .assert_read_only(&[".git", "config/git/config"].map(|path| host.repo.join(path)));
}

#[test]
fn global_configuration_that_the_agent_could_create_or_redirect_is_refused_with_advice() {
    // Nothing is there yet, so Git does not list these files.
    for (link, target, missing) in [
        ("home/.gitconfig", "gitconfig", "gitconfig"),
        ("home/.config", "config", "config/git/config"),
    ] {
        let host = Host::new();
        host.link(link, target);
        let message = host.refusal(json!({}));
        for expected in [host.root.join(link), host.repo.join(missing)] {
            assert!(message.contains(expected.to_str().unwrap()), "{message}");
        }
        assert!(message.contains("create the file yourself"), "{message}");
    }
    // The file itself is out of reach, but a link on the way to it is not.
    let host = Host::new();
    host.write("home/real", "[user]\n name = t\n");
    symlink(host.home.join("real"), host.repo.join("gitconfig")).unwrap();
    host.link("home/.gitconfig", "gitconfig");
    let message = host.refusal(json!({}));
    assert!(message.contains("leads through"), "{message}");
    assert!(
        message.contains(host.home.join("real").to_str().unwrap()),
        "{message}"
    );
}

#[test]
fn global_configuration_is_looked_up_where_git_looks_for_it() {
    let mut host = Host::new();
    host.link("home/.gitconfig", "absent");
    host.link("home/linked", "settings");
    host.locations = vec![("GIT_CONFIG_GLOBAL", host.home.join("chosen"))];
    host.run().assert_read_only(&[host.repo.join(".git")]);
    fs::remove_file(host.home.join(".gitconfig")).unwrap();
    for (name, location, missing) in [
        ("GIT_CONFIG_GLOBAL", "linked/chosen", "settings/chosen"),
        ("XDG_CONFIG_HOME", "linked", "settings/git/config"),
    ] {
        fs::remove_file(host.root.join("docker-args")).ok();
        host.locations = vec![(name, host.home.join(location))];
        let message = host.refusal(json!({}));
        let missing = host.repo.join(missing);
        assert!(message.contains(missing.to_str().unwrap()), "{message}");
    }
}

#[test]
fn a_home_directory_in_the_workspace_may_have_no_global_configuration() {
    let mut host = Host::new();
    host.home = host.repo.clone();
    host.run().assert_read_only(&[host.repo.join(".git")]);
}

#[test]
fn a_home_directory_with_repositories_can_be_a_workspace() {
    let mut host = Host::new();
    host.write("home/.gitconfig", "[user]\n name = t\n");
    host.repo = host.home.clone();
    host.run()
        .assert_read_only(&[".gitconfig", "work/repo/.git"].map(|path| host.home.join(path)));
}

#[test]
fn includes_that_the_agent_could_create_or_change_are_refused_with_advice() {
    let host = Host::new();
    host.write(
        "home/.gitconfig",
        "[includeIf \"gitdir:~/elsewhere/\"]\n path = work/repo/absent.inc\n",
    );
    let message = host.refusal(json!({}));
    for expected in [
        host.home.join(".gitconfig").to_str().unwrap(),
        host.repo.join("absent.inc").to_str().unwrap(),
        "does not exist",
        "create the file yourself",
    ] {
        assert!(message.contains(expected), "{message}");
    }

    host.write("home/.gitconfig", "[include]\n path = shared.inc\n");
    host.write("home/shared.inc", "");
    let message = host.refusal(json!({"mounts":[host.home.join("shared.inc")]}));
    assert!(
        message.contains("remove it from sandbox.mounts"),
        "{message}"
    );
}

#[test]
fn hooks_directories_linked_into_the_workspace_become_read_only() {
    for (link, hooks_path) in [
        ("home/hooks", Some("~/hooks")),
        ("home/work/repo/.git/hooks", None),
    ] {
        for exists in [true, false] {
            let host = Host::new();
            if let Some(path) = hooks_path {
                host.write("home/.gitconfig", &format!("[core]\n hooksPath = {path}\n"));
            } else {
                fs::remove_dir_all(host.root.join(link)).unwrap();
            }
            if exists {
                host.write("home/work/repo/githooks/pre-commit", "#!/bin/sh\n");
            }
            host.link(link, "githooks");
            host.run()
                .assert_read_only(&[".git", "githooks"].map(|path| host.repo.join(path)));
            assert!(host.repo.join("githooks").is_dir());
        }
    }
}

#[test]
fn hooks_linked_to_scripts_in_the_workspace_keep_working_and_become_read_only() {
    for directory in [
        "home/work/repo/.git/hooks",
        "home/work/repo/.githooks",
        "home/hooks",
    ] {
        let host = Host::new();
        fs::create_dir_all(host.root.join(directory)).unwrap();
        if !directory.ends_with(".git/hooks") {
            let path = host.root.join(directory);
            host.git(&["config", "core.hooksPath", path.to_str().unwrap()]);
        }
        host.write("home/work/repo/scripts/check", "#!/bin/sh\n");
        host.write("home/work/repo/scripts/unrelated", "#!/bin/sh\n");
        for hook in ["pre-commit", "commit-msg"] {
            host.link(&format!("{directory}/{hook}"), "scripts/check");
        }
        // Git runs none of these, so nothing needs them to be safe or even to exist.
        for other in ["pre-push.sample", "common.sh", "README.md"] {
            host.link(&format!("{directory}/{other}"), "scripts/absent");
        }
        let mut expected = vec![host.repo.join(".git"), host.repo.join("scripts/check")];
        if directory.ends_with(".githooks") {
            expected.insert(1, host.repo.join(".githooks"));
        }
        host.run().assert_read_only(&expected);
    }
}

#[test]
fn hooks_that_the_agent_could_create_or_redirect_are_refused_with_advice() {
    let missing = Host::new();
    missing.link("home/work/repo/.git/hooks/pre-commit", "scripts/absent");
    let message = missing.refusal(json!({}));
    for expected in [
        ".git/hooks/pre-commit: ",
        "scripts/absent does not exist",
        "create the file yourself",
    ] {
        assert!(message.contains(expected), "{message}");
    }

    let redirected = Host::new();
    redirected.write("home/work/repo/tools/hooks/pre-commit", "#!/bin/sh\n");
    redirected.link("home/work/repo/.githooks", "tools/hooks");
    redirected.git(&["config", "core.hooksPath", ".githooks"]);
    let message = redirected.refusal(json!({}));
    let advice = format!("point to {}", redirected.repo.join("tools/hooks").display());
    assert!(message.contains(&advice), "{message}");

    let shared = Host::new();
    shared.git(&["config", "core.hooksPath", "."]);
    let message = shared.refusal(json!({}));
    assert!(
        message.contains("use a separate directory for hooks"),
        "{message}"
    );
}

#[test]
fn hooks_outside_the_workspace_do_not_affect_a_run() {
    let host = Host::new();
    host.write("home/tools/check", "#!/bin/sh\n");
    fs::create_dir(host.home.join("hooks")).unwrap();
    symlink(
        host.home.join("tools/check"),
        host.home.join("hooks/pre-commit"),
    )
    .unwrap();
    symlink(host.home.join("absent"), host.home.join("hooks/pre-push")).unwrap();
    for path in ["~/hooks", "~/absent", "/dev/null"] {
        host.git(&["config", "core.hooksPath", path]);
        host.run().assert_read_only(&[host.repo.join(".git")]);
    }
}

#[test]
fn new_repositories_are_reported_without_failing_the_run() {
    let host = Host::new();
    fs::create_dir_all(host.repo.join("existing/.git")).unwrap();
    let agent =
        "mkdir -p nested/.git existing/changed; printf 'mkdir -p \"odd\\033name/.git\"' | sh";
    let run = host.run_with(json!({}), agent);
    assert_eq!(run.result["ok"], true, "{}", run.result);
    let paths = [host.repo.join("nested"), host.repo.join("odd\u{1b}name")];
    assert_eq!(
        run.result["newRepositories"],
        json!({"paths":paths, "complete":true})
    );
    let unchanged = host.run().result;
    assert!(unchanged.get("newRepositories").is_none(), "{unchanged}");

    let output = host.hbridge("text", json!({}), "mkdir -p \"$(printf 'more\\033')/.git\"");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.stdout, b"done\n");
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains(&format!("  {}/more\\u{{1b}}\n", host.repo.display())),
        "{stderr}"
    );
    assert!(
        !stderr.contains("nested") && !stderr.contains('\u{1b}'),
        "{stderr}"
    );
}

#[test]
fn long_reports_say_that_they_are_incomplete() {
    let host = Host::new();
    let agent = "for n in $(seq 101); do mkdir -p new/$n/.git; done";
    let found = host.run_with(json!({}), agent).result["newRepositories"].clone();
    assert_eq!(found["paths"].as_array().unwrap().len(), 100);
    assert_eq!(found["complete"], false);
    let output = host.hbridge(
        "text",
        json!({}),
        "for n in $(seq 101); do mkdir -p more/$n/.git; done",
    );
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("not every directory could be checked"),
        "{stderr}"
    );
}

#[test]
fn preparing_a_run_never_uses_configuration_that_an_earlier_agent_wrote() {
    let host = Host::new();
    let marker = host.root.join("executed");
    host.write("home/work/repo/file", "");
    host.git(&["add", "file"]);
    let command = format!("touch {}; false", marker.display());
    host.git(&["config", "core.fsmonitor", &command]);
    for commits in [false, true] {
        let run = host.run_with(json!({"allowCommits":commits}), "true");
        assert!(run.result["error"].is_null(), "{}", run.result);
        assert!(!marker.exists(), "the planted command ran");
    }
    host.git(&["status"]);
    assert!(marker.exists(), "the planted command is inert");
}

/// Turns `path` into a repository in which Git fetches missing objects with a command from its configuration.
fn plant_fetch(host: &Host, path: &Path, command: &str) {
    host.write(path.join("hidden/file"), "only here");
    host.write(path.join("shown/file"), "");
    let git = |args: &[&str]| host.git(&[&["-C", path.to_str().unwrap()], args].concat());
    host.git(&["init", "-q", path.to_str().unwrap()]);
    git(&["config", "user.name", "t"]);
    git(&["config", "user.email", "t@example.invalid"]);
    git(&["add", "."]);
    // hbridge asks Git for the whole index only if it may have submodules.
    let entry = "160000,1111111111111111111111111111111111111111,module";
    git(&["update-index", "--add", "--cacheinfo", entry]);
    git(&["commit", "-q", "--no-gpg-sign", "-m", "x"]);
    // The index names only the tree of `hidden`, so listing the files needs that object.
    git(&[
        "sparse-checkout",
        "set",
        "--cone",
        "--sparse-index",
        "shown",
    ]);
    let tree = host
        .command("git")
        .args(["rev-parse", "HEAD:hidden"])
        .current_dir(path)
        .output();
    let tree = String::from_utf8(tree.unwrap().stdout).unwrap();
    let (directory, name) = tree.trim().split_at(2);
    fs::remove_file(path.join(".git/objects").join(directory).join(name)).unwrap();
    git(&["config", "core.repositoryFormatVersion", "1"]);
    git(&["config", "extensions.partialClone", "origin"]);
    git(&["config", "remote.origin.promisor", "true"]);
    git(&["config", "protocol.ext.allow", "always"]);
    git(&["config", "remote.origin.url", &format!("ext::{command}")]);
}

#[test]
fn preparing_a_run_never_fetches_objects_for_a_repository_of_an_earlier_agent() {
    let host = Host::new();
    let marker = host.root.join("executed");
    let nested = host.repo.join("nested");
    plant_fetch(&host, &nested, &format!("touch {}", marker.display()));
    let _ = fs::remove_file(&marker);
    let run = host.run();
    assert_eq!(run.result["ok"], true, "{}", run.result);
    assert!(
        run.read_only.contains(&nested.join("module")),
        "{:?}",
        run.read_only
    );
    assert!(!marker.exists(), "the planted command ran");
    let _ = host
        .command("git")
        .args(["-C", "nested", "ls-files", "--stage"])
        .output();
    assert!(marker.exists(), "the planted command is inert");
}

#[test]
fn repositories_of_other_users_are_protected_like_the_users_own() {
    let mut host = Host::new();
    host.repo = host.root.join("home/projects");
    host.write("home/projects/shared/githooks/pre-commit", "#!/bin/sh\n");
    host.git(&["init", "-q", "shared"]);
    host.git(&["-C", "shared", "config", "core.hooksPath", "githooks"]);
    // Makes Git believe that somebody else owns every repository.
    host.locations = vec![("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1".into())];
    let refused = host
        .command("git")
        .args(["-C", "shared", "status"])
        .output()
        .unwrap();
    assert!(!refused.status.success(), "{refused:?}");
    host.run()
        .assert_read_only(&["shared/.git", "shared/githooks"].map(|path| host.repo.join(path)));
}

#[test]
fn directories_above_nested_repositories_cannot_be_renamed() {
    let mut host = Host::new();
    host.repo = host.root.join("home/projects");
    fs::create_dir_all(&host.repo).unwrap();
    host.git(&["init", "-q", "group/clone"]);
    host.run()
        .assert_read_only(&[host.repo.join("group/clone/.git")]);
    let args = fs::read_to_string(host.root.join("docker-args")).unwrap();
    for pinned in ["group", "group/clone"] {
        let path = host.repo.join(pinned);
        let mount = format!("type=bind,source={0},target={0}\n", path.display());
        assert!(args.contains(&mount), "{args}");
    }
}

#[test]
fn repositories_in_mounted_directories_are_protected_and_reported() {
    let host = Host::new();
    let cache = host.home.join("cache");
    fs::create_dir_all(&cache).unwrap();
    host.git(&["init", "-q", cache.join("clone").to_str().unwrap()]);
    let agent = format!("mkdir -p {}/new/.git", cache.display());
    let run = host.run_with(json!({"mounts":[cache]}), &agent);
    run.assert_read_only(&[cache.join("clone/.git"), host.repo.join(".git")]);
    let expected = json!({"paths":[cache.join("new")], "complete":true});
    assert_eq!(run.result["newRepositories"], expected);
}

#[test]
fn directories_that_only_the_agent_opened_are_reported_as_unchecked() {
    let host = Host::new();
    let locked = host.repo.join("locked");
    host.git(&["init", "-q", "locked/clone"]);
    let set_mode = |mode| fs::set_permissions(&locked, PermissionsExt::from_mode(mode)).unwrap();
    set_mode(0o000);
    // The agent has the user's ID, so it can open the directory and leave no trace of that.
    let agent = "chmod 755 locked && echo changed >locked/clone/.git/config && chmod 000 locked";
    let run = host.run_with(json!({}), agent);
    set_mode(0o755);
    let config = fs::read_to_string(locked.join("clone/.git/config")).unwrap();
    assert_eq!(config, "changed\n");
    let expected = json!({"paths":[], "complete":false});
    assert_eq!(run.result["newRepositories"], expected);
}

#[test]
fn a_missing_git_directory_that_the_agent_creates_is_reported() {
    let host = Host::new();
    host.write("home/work/repo/tree/.git", "gitdir: ../stores/tree\n");
    assert!(host.run().result.get("newRepositories").is_none());
    let run = host.run_with(json!({}), "git init -q --bare stores/tree");
    run.assert_read_only(&[".git", "tree/.git"].map(|path| host.repo.join(path)));
    let expected = json!({"paths":[host.repo.join("tree")], "complete":true});
    assert_eq!(run.result["newRepositories"], expected);
}

#[test]
fn git_finds_the_checkout_from_a_workspace_further_down() {
    let mut host = Host::new();
    host.git(&["config", "user.name", "t"]);
    host.git(&["config", "user.email", "t@example.invalid"]);
    host.git(&["commit", "-q", "--no-gpg-sign", "--allow-empty", "-m", "x"]);
    host.git(&["worktree", "add", "-q", "../tree"]);
    let main = host.repo.clone();
    let tree = main.with_file_name("tree");
    for (workspace, expected) in [
        (main.join("app"), vec![main.join(".git")]),
        (tree.join("app"), vec![main.join(".git"), tree.join(".git")]),
    ] {
        fs::create_dir_all(&workspace).unwrap();
        host.repo = workspace;
        host.run().assert_read_only(&expected);
        let args = fs::read_to_string(host.root.join("docker-args")).unwrap();
        assert!(
            args.contains("GIT_DISCOVERY_ACROSS_FILESYSTEM=1\n"),
            "{args}"
        );
    }
}

#[test]
fn commits_get_a_private_git_directory_that_only_reaches_the_original_objects() {
    let host = Host::new();
    host.include("include.path", "absent-but-unreachable.inc");
    // The stand-in answers every container alike, so the import fails and the directory is kept.
    let run = host.run_with(json!({"allowCommits":true}), "true");
    let issue = &run.result["cleanupIssues"][0];
    assert_eq!(issue["resource"], "commits", "{}", run.result);
    assert_eq!(run.result["ok"], false);
    let kept = PathBuf::from(issue["name"].as_str().unwrap());
    assert!(kept.starts_with(host.home.join(".local/share/llm-bridge/commits")));
    assert!(kept.join("git/HEAD").is_file());
    let mode = fs::metadata(&kept).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700);
    // The last container was the export, which gets files of hbridge and the objects, all read-only.
    assert_eq!(
        run.read_only,
        [
            kept.join("git"),
            host.repo.join(".git/objects"),
            kept.join("refs")
        ]
    );
}

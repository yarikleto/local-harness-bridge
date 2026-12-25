//! Which Docker home runs, login checks, `doctor`, and `docker login` use, without a Docker daemon:
//! a fake client records the home of every query and provider.
#![cfg(unix)]
mod protocol_schema;

use protocol_schema::assert_described;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// Logs `probe` for a container without a workspace, `check` for a login query in the container of a run, and
/// `run` once its provider has the prompt, each with the container's home.
const FAKE_DOCKER: &str = r#"#!/bin/sh
login="{\"loggedIn\":$FAKE_LOGIN,\"authMethod\":\"claude.ai\"}"
record() { echo "$1 $(cat "$FAKE_DOCKER_LOG-$2")" >>"$FAKE_DOCKER_LOG"; }
case "$1" in
create)
  kind=probe
  for argument; do
    case "$argument" in
    -w) kind=run ;;
    type=volume,source=hbridge-home-*) home=${argument#type=volume,source=hbridge-home-} ;;
    esac
  done
  echo "${home%%,*}" >"$FAKE_DOCKER_LOG-$3"
  [ $kind = run ] || record probe "$3" ;;
inspect) echo "running bridge" ;;
exec)
  # A refused run asks whether its container still accepts commands.
  [ "$3" != true ] || exit 0
  record check "$2"
  echo "$login" ;;
start)
  case "$2" in
  -a) echo "$login" ;;
  -ai)
    [ -n "$(head -c 1)" ] || exit 126
    record run "$3"
    echo "$FAKE_ANSWER" ;;
  esac ;;
rm) echo "$3" ;;
esac
"#;
const SUCCESS: &str = r#"{"type":"result","subtype":"success","is_error":false,"result":"OK"}"#;

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let client = root.join("bin/docker");
        std::fs::create_dir(root.join("bin")).unwrap();
        std::fs::write(&client, FAKE_DOCKER).unwrap();
        std::fs::set_permissions(&client, std::fs::Permissions::from_mode(0o755)).unwrap();
        Self { _dir: dir, root }
    }

    fn directory(&self, name: &str) -> PathBuf {
        let path = self.root.join(name);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    /// A repository `name` with a linked worktree next to it.
    fn repository(&self, name: &str) -> (PathBuf, PathBuf) {
        let repo = self.directory(name);
        let tree = self.root.join(format!("{name}-tree"));
        let script = "git init -q && git -c user.name=t -c user.email=t@example.invalid \
            -c commit.gpgsign=false commit -q --allow-empty -m initial && git worktree add -q \"$0\"";
        let status = Command::new("sh")
            .args(["-c", script])
            .arg(&tree)
            .current_dir(&repo)
            .status()
            .unwrap();
        assert!(status.success());
        (repo, tree)
    }

    fn hbridge(&self, cwd: &Path, logged_in: bool, answer: &str) -> Command {
        let path = std::env::var("PATH").unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_hbridge"));
        command
            .current_dir(cwd)
            .env(
                "PATH",
                format!("{}:{path}", self.root.join("bin").display()),
            )
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env_remove("HBRIDGE_CONFIG")
            .env("FAKE_DOCKER_LOG", self.root.join("log"))
            .env("FAKE_LOGIN", logged_in.to_string())
            .env("FAKE_ANSWER", answer)
            .stdin(Stdio::null());
        command
    }

    /// Queries and providers since the last call.
    fn activity(&self) -> Vec<String> {
        let log = self.root.join("log");
        let lines = std::fs::read_to_string(&log).unwrap_or_default();
        let _ = std::fs::remove_file(log);
        lines.lines().map(str::to_owned).collect()
    }
}

fn spec(cwd: Option<&Path>) -> Value {
    let mut spec = json!({"harness":"claude", "prompt":"hello", "timeoutMs":20000,
        "sandbox":{"kind":"docker","network":"bridge"}});
    if let Some(cwd) = cwd {
        spec["cwd"] = json!(cwd);
    }
    spec
}

/// Runs each spec in one core process, which keeps its login cache between them.
fn run_all(mut command: Command, specs: Vec<Value>) -> Vec<Value> {
    let mut core = command
        .arg("rpc")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = core.stdin.take().unwrap();
    let mut replies = BufReader::new(core.stdout.take().unwrap()).lines();
    let mut results = Vec::new();
    for (id, spec) in specs.into_iter().enumerate() {
        let request =
            json!({"version":1,"id":id,"method":"run","params":{"stream":false,"spec":spec}});
        writeln!(input, "{request}").unwrap();
        let reply: Value = serde_json::from_str(&replies.next().unwrap().unwrap()).unwrap();
        assert_described("Response", [&reply]);
        results.push(reply["event"]["result"].clone());
    }
    drop(input);
    assert!(core.wait().unwrap().success());
    results
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn each_project_has_its_own_home_and_login_check() {
    let fixture = Fixture::new();
    let (repo, tree) = fixture.repository("app");
    let other = fixture.directory("other/app");
    let mut explicit = spec(Some(&repo));
    explicit["sandbox"]["home"] = json!("coder");
    let results = run_all(
        fixture.hbridge(&repo, true, SUCCESS),
        vec![
            spec(Some(&repo)),
            spec(Some(&tree)),
            spec(Some(&other)),
            explicit,
            spec(None),
        ],
    );
    for result in &results {
        assert_eq!(result["ok"], true, "{result}");
    }
    let activity = fixture.activity();
    let home = activity[0].strip_prefix("check ").unwrap();
    let other = activity[3].strip_prefix("check ").unwrap();
    assert!(home.starts_with("app-") && other.starts_with("app-"));
    assert_ne!(home, other);
    // The worktree reuses the repository's cached login check; every other home needs its own.
    let expected = [
        format!("check {home}"),
        format!("run {home}"),
        format!("run {home}"),
        format!("check {other}"),
        format!("run {other}"),
        "check coder".into(),
        "run coder".into(),
        "check default".into(),
        "run default".into(),
    ];
    assert_eq!(activity, expected);
}

#[test]
fn failed_login_checks_doctor_and_login_agree_on_the_home() {
    let fixture = Fixture::new();
    let (repo, _) = fixture.repository("app");
    let subdirectory = fixture.directory("app/src");
    let result = run_all(
        fixture.hbridge(&fixture.root, false, SUCCESS),
        vec![spec(Some(&repo))],
    )
    .remove(0);
    assert_eq!(result["error"]["kind"], "auth", "{result}");
    let message = result["error"]["message"].as_str().unwrap();
    let activity = fixture.activity();
    let home = activity[0].strip_prefix("check ").unwrap();
    let command = format!("hbridge docker login claude --home {home}");
    assert_eq!(activity.len(), 1, "the provider must not start");
    assert!(
        message.contains(&command) && message.contains("--home default"),
        "{message}"
    );

    // Without a terminal, login names the command that it would have run.
    let mut login = fixture.hbridge(&subdirectory, false, SUCCESS);
    let login = login.args(["docker", "login", "claude"]).output().unwrap();
    assert!(
        stderr(&login).contains(&format!("`{command}`")),
        "{login:?}"
    );
    let mut login = fixture.hbridge(&subdirectory, false, SUCCESS);
    let login = login
        .args(["docker", "login", "codex", "--home", "default"])
        .output()
        .unwrap();
    assert!(
        stderr(&login).contains("`hbridge docker login codex --home default`"),
        "{login:?}"
    );

    let mut doctor = fixture.hbridge(&subdirectory, false, SUCCESS);
    let doctor = doctor.args(["doctor", "--json"]).output().unwrap();
    let reports: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    assert_described("Methods/properties/doctor/properties/result", [&reports]);
    for report in reports.as_array().unwrap() {
        assert_eq!(report["home"], home, "{report}");
    }
    assert!(reports[0]["problems"].to_string().contains(&command));
    let probe = format!("probe {home}");
    let activity = fixture.activity();
    assert!(!activity.is_empty() && activity.iter().all(|line| *line == probe));

    let mut doctor = fixture.hbridge(&subdirectory, false, SUCCESS);
    let doctor = doctor.args(["doctor", "--home", "coder"]).output().unwrap();
    assert!(String::from_utf8_lossy(&doctor.stdout).contains("home: coder"));
}

#[test]
fn a_missing_session_names_the_home_once() {
    let fixture = Fixture::new();
    let project = fixture.directory("app");
    let mut resumed = spec(Some(&project));
    resumed["resume"] = json!("00000000-0000-4000-8000-000000000001");
    let file = fixture.root.join("spec.json");
    std::fs::write(&file, resumed.to_string()).unwrap();
    let missing = r#"{"type":"result","subtype":"error_during_execution","is_error":true,"errors":["No conversation found with session ID: x"]}"#;
    let mut run = fixture.hbridge(&project, true, missing);
    let output = run.args(["run", "--spec"]).arg(file).output().unwrap();
    let events: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let home = fixture.activity()[0].replace("check ", "");
    let errors: Vec<&Value> = events.iter().filter(|e| e["type"] == "error").collect();
    assert_eq!(errors.len(), 1, "{events:?}");
    let problem = &events.last().unwrap()["result"]["error"];
    assert_eq!(*problem, errors[0]["error"]);
    assert_eq!(problem["kind"], "invalid_spec");
    let message = problem["message"].as_str().unwrap();
    assert!(
        message.contains(&home) && message.contains("--home"),
        "{message}"
    );
}

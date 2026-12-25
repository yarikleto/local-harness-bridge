//! The operator's audit log, exercised through the native binary because the log belongs to a whole process.
mod protocol_schema;

use local_harness_bridge_core::homes;
use protocol_schema::assert_described;
use serde_json::{Value, json};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::time::timeout;

const LIMIT: Duration = Duration::from_secs(30);
/// Stands for content that must never be recorded.
const MARKER: &str = "SENSITIVE-MARKER";

struct Fixture {
    dir: tempfile::TempDir,
    log: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("audit.jsonl");
        Self { dir, log }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_hbridge"));
        command
            .env("HBRIDGE_AUDIT_LOG", &self.log)
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env_remove("HBRIDGE_CONFIG")
            .env("PATH", "/usr/bin:/bin")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command
    }

    /// Runs one spec through the CLI and returns its final result and the process output.
    async fn run(&self, spec: &Value) -> (Value, Output) {
        let mut command = self.command();
        command.args(["run", "--spec", "-", "--format", "json"]);
        let output = finish(command, &spec.to_string()).await;
        let result = serde_json::from_slice(&output.stdout).unwrap();
        assert_described("RunResult", [&result]);
        (result, output)
    }

    async fn stats(&self, args: &[&str]) -> Output {
        let mut command = self.command();
        command.arg("stats").args(args);
        finish(command, "").await
    }

    fn records(&self) -> Vec<Value> {
        records(&self.log)
    }
}

fn records(log: &Path) -> Vec<Value> {
    std::fs::read_to_string(log)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {line}")))
        .collect()
}

async fn finish(mut command: Command, input: &str) -> Output {
    let mut child = command.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(input.as_bytes()).await.unwrap();
    drop(stdin);
    timeout(LIMIT, child.wait_with_output())
        .await
        .expect("hbridge did not finish")
        .unwrap()
}

/// A host run of the fake provider.
fn spec(mode: &str) -> Value {
    let provider = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-provider.py");
    json!({
        "harness":"claude", "prompt":"fixture request", "sandbox":false, "bin":provider,
        "requireSubscription":false, "timeoutMs":20000, "env":{"FAKE_MODE":mode}
    })
}

struct Rpc {
    child: Child,
    input: ChildStdin,
    output: Lines<BufReader<ChildStdout>>,
}

impl Rpc {
    fn start(fixture: &Fixture) -> Self {
        let mut command = fixture.command();
        command.arg("rpc").stderr(Stdio::inherit());
        let mut child = command.spawn().unwrap();
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap()).lines();
        Self {
            child,
            input,
            output,
        }
    }

    async fn submit(&mut self, id: u64, spec: &Value) {
        let request =
            json!({"version":1,"id":id,"method":"run","params":{"stream":false,"spec":spec}});
        self.input
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        self.input.flush().await.unwrap();
    }

    async fn result(&mut self) -> Value {
        let line = timeout(LIMIT, self.output.next_line())
            .await
            .expect("RPC response timed out")
            .unwrap()
            .expect("RPC closed without responding");
        let response: Value = serde_json::from_str(&line).unwrap();
        assert_described("Response", [&response]);
        response["event"]["result"].clone()
    }

    async fn close(self) {
        let Self {
            mut child, input, ..
        } = self;
        drop(input);
        let status = timeout(LIMIT, child.wait()).await.unwrap().unwrap();
        assert!(status.success());
    }
}

#[tokio::test]
async fn cli_and_rpc_runs_are_recorded_in_a_private_file() {
    let fixture = Fixture::new();
    let mut spec = spec("ok");
    spec["label"] = json!("client-a");
    spec["model"] = json!("some-model");
    spec["permission"] = json!("edit");
    spec["cwd"] = json!(fixture.dir.path());
    let (result, output) = fixture.run(&spec).await;
    assert_eq!(result["ok"], true, "{result}");
    assert!(output.status.success());
    let mut rpc = Rpc::start(&fixture);
    spec["label"] = json!("client-b");
    spec["env"]["FAKE_MODE"] = json!("no-terminal");
    rpc.submit(1, &spec).await;
    assert_eq!(rpc.result().await["error"]["kind"], "agent");
    rpc.close().await;

    let records = fixture.records();
    assert_eq!(records.len(), 2);
    let mut first = records[0].clone();
    let first = first.as_object_mut().unwrap();
    let started = first.remove("startedAt").unwrap();
    assert!(started.as_str().unwrap().ends_with('Z'));
    assert!(first.remove("durationMs").unwrap().as_u64().unwrap() > 0);
    assert_eq!(
        Value::from(first.clone()),
        json!({
            "version":1, "label":"client-a", "harness":"claude", "model":"some-model", "permission":"edit",
            "apiBillingAllowed":true, "sandbox":{"kind":"host"}, "cwd":fixture.dir.path(), "outcome":"ok",
            "exitCode":0, "sessionId":"00000000-0000-4000-8000-000000000001",
            "usage":{"inputTokens":1,"outputTokens":1,"cachedInputTokens":0}, "cleanupIssues":0
        })
    );
    assert_eq!(records[1]["label"], "client-b");
    assert_eq!(records[1]["outcome"], "agent");
    let mode = std::fs::metadata(&fixture.log)
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[tokio::test]
async fn processes_append_whole_lines_concurrently() {
    const PROCESSES: usize = 8;
    const RUNS: u64 = 100;
    let fixture = std::sync::Arc::new(Fixture::new());
    let mut sessions = tokio::task::JoinSet::new();
    for process in 0..PROCESSES {
        let fixture = fixture.clone();
        sessions.spawn(async move {
            let mut rpc = Rpc::start(&fixture);
            // Rejected runs reach the log without the cost of a provider. The long path makes long lines.
            let spec = json!({
                "harness":"claude", "prompt":"", "label":format!("client-{process}"),
                "cwd":format!("/{}", "d".repeat(4000))
            });
            for id in 0..RUNS {
                rpc.submit(id, &spec).await;
                assert_eq!(rpc.result().await["error"]["kind"], "invalid_spec");
            }
            rpc.close().await;
        });
    }
    while let Some(session) = sessions.join_next().await {
        session.unwrap();
    }
    let records = fixture.records();
    for process in 0..PROCESSES {
        let label = format!("client-{process}");
        let count = records
            .iter()
            .filter(|record| record["label"] == label.as_str())
            .count();
        assert_eq!(count, RUNS as usize);
    }
}

#[tokio::test]
async fn a_run_does_not_start_without_a_usable_log() {
    let mut fixture = Fixture::new();
    let target = fixture.path("target");
    std::fs::write(&target, "untouched").unwrap();
    symlink(&target, fixture.path("link")).unwrap();
    symlink(fixture.path("absent"), fixture.path("dangling")).unwrap();
    std::fs::create_dir(fixture.path("directory")).unwrap();
    let fifo = fixture.path("fifo");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    let dump = fixture.path("launched.json");
    let mut spec = spec("ok");
    spec["env"]["FAKE_DUMP"] = json!(dump);
    for (log, reason) in [
        (fixture.path("link"), "symbolic links are refused"),
        (fixture.path("dangling"), "symbolic links are refused"),
        (fixture.path("directory"), "directory"),
        (fifo, "not a regular file"),
        (fixture.path("missing/audit.jsonl"), "No such file"),
        (PathBuf::from("audit.jsonl"), "must be an absolute path"),
        (PathBuf::new(), "must be an absolute path"),
    ] {
        fixture.log = log;
        let (result, output) = fixture.run(&spec).await;
        assert_eq!(result["error"]["kind"], "spawn", "{result}");
        let message = result["error"]["message"].as_str().unwrap();
        assert!(message.contains(reason), "{message}");
        assert_eq!(output.status.code(), Some(1));
        assert!(!dump.exists(), "provider started without an audit log");
    }
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "untouched");
    assert!(!fixture.path("absent").exists());
}

#[tokio::test]
async fn rejected_and_cancelled_runs_are_recorded() {
    let fixture = Fixture::new();
    let mut command = fixture.command();
    command.args(["run", "-a", "codex", "-p", "root", "--label", "cli", "hi"]);
    let output = finish(command, "").await;
    assert_eq!(output.status.code(), Some(2));
    let last = String::from_utf8(output.stdout).unwrap();
    let done: Value = serde_json::from_str(last.lines().last().unwrap()).unwrap();
    assert_eq!(done["result"]["error"]["kind"], "invalid_spec");

    let pids = fixture.path("pids.json");
    let mut hanging = spec("hang");
    hanging["label"] = json!("disconnected");
    hanging["env"]["FAKE_PIDS"] = json!(pids);
    let mut rpc = Rpc::start(&fixture);
    rpc.submit(
        1,
        &json!({"harness":"other","prompt":"hi","label":"not valid"}),
    )
    .await;
    assert_eq!(rpc.result().await["ok"], false);
    rpc.submit(2, &hanging).await;
    timeout(LIMIT, async {
        while !pids.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("provider did not start");
    // The client leaves while its run is active.
    rpc.close().await;

    let records = fixture.records();
    assert_eq!(records.len(), 3, "{records:?}");
    assert_eq!(records[0]["label"], "cli");
    assert_eq!(records[0]["harness"], "codex");
    assert_eq!(records[0]["outcome"], "invalid_spec");
    assert_eq!(records[0]["sandbox"]["kind"], "docker");
    assert!(records[0].get("permission").is_none());
    assert_eq!(records[1]["outcome"], "invalid_spec");
    assert_eq!(records[1]["permission"], "read-only");
    assert!(records[1].get("harness").is_none() && records[1].get("label").is_none());
    assert_eq!(records[2]["label"], "disconnected");
    assert_eq!(records[2]["outcome"], "aborted");
}

#[tokio::test]
async fn sensitive_content_is_never_recorded() {
    let fixture = Fixture::new();
    // A failing Docker client keeps this test independent of the machine's daemon.
    let docker = fixture.path("bin/docker");
    std::fs::create_dir(docker.parent().unwrap()).unwrap();
    std::fs::write(&docker, format!("#!/bin/sh\necho {MARKER} >&2\nexit 1\n")).unwrap();
    std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut answered = spec("echo");
    answered["prompt"] = json!(MARKER);
    answered["systemPrompt"] = json!(MARKER);
    answered["schema"] = json!({"description":MARKER});
    answered["extraArgs"] = json!([format!("--{MARKER}")]);
    answered["env"][MARKER] = json!(MARKER);
    let mut failed = spec("fail");
    failed["env"]["FAKE_STDERR"] = json!(MARKER);
    let mut contained = spec("ok");
    contained["cwd"] = json!(fixture.path("bin"));
    contained["sandbox"] = json!({
        "kind":"docker", "image":"hbridge-absent", "dockerArgs":[format!("--env={MARKER}")]
    });
    let project_home = homes::resolve(None, contained["cwd"].as_str())
        .await
        .unwrap();
    let project_home = project_home.name();
    assert_ne!(project_home, homes::SHARED_HOME);
    let mut rejected = spec("ok");
    rejected[MARKER] = json!(MARKER);

    for (spec, outcome) in [
        (answered, "schema"),
        (failed, "agent"),
        (contained, "spawn"),
        (rejected, "invalid_spec"),
    ] {
        let mut command = fixture.command();
        command
            .args(["run", "--spec", "-", "--format", "json"])
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", fixture.path("bin").display()),
            );
        let output = finish(command, &spec.to_string()).await;
        let result = String::from_utf8(output.stdout).unwrap();
        assert!(result.contains(MARKER), "nothing to leak: {result}");
        assert_eq!(fixture.records().last().unwrap()["outcome"], outcome);
    }
    assert_eq!(fixture.records().len(), 4);
    let log = std::fs::read_to_string(&fixture.log).unwrap();
    assert!(!log.contains(MARKER), "{log}");
    assert_eq!(
        fixture.records()[2]["sandbox"],
        json!({"kind":"docker","image":"hbridge-absent","home":project_home,"network":{"restricted":true}})
    );
}

#[tokio::test]
async fn requests_cannot_redirect_the_log_or_pass_the_label_on() {
    let fixture = Fixture::new();
    let elsewhere = fixture.path("elsewhere.jsonl");
    let dump = fixture.path("dump.json");
    let mut redirecting = spec("ok");
    redirecting["label"] = json!("label-for-operator");
    redirecting["env"]["HBRIDGE_AUDIT_LOG"] = json!(elsewhere);
    redirecting["env"]["FAKE_DUMP"] = json!(dump);
    assert_eq!(fixture.run(&redirecting).await.0["ok"], true);
    let launched = std::fs::read_to_string(&dump).unwrap();
    assert!(!launched.contains("label-for-operator"), "{launched}");

    let mut disabling = spec("ok");
    disabling["auditLog"] = json!(false);
    assert_eq!(
        fixture.run(&disabling).await.0["error"]["kind"],
        "invalid_spec"
    );
    let outcomes: Vec<_> = fixture
        .records()
        .iter()
        .map(|record| record["outcome"].clone())
        .collect();
    assert_eq!(outcomes, ["ok", "invalid_spec"]);
    assert!(!elsewhere.exists());
}

#[tokio::test]
async fn a_lost_record_makes_the_result_unsuccessful() {
    let fixture = Fixture::new();
    let mut spec = spec("shell");
    let log = fixture.log.display();
    spec["prompt"] = json!(format!("rm '{log}' && mkdir '{log}' && printf finished"));
    let (result, output) = fixture.run(&spec).await;
    assert_eq!(result["text"], "finished");
    assert_eq!(result["ok"], false);
    assert!(result.get("error").is_none(), "{result}");
    let issues = result["cleanupIssues"].as_array().unwrap();
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0]["resource"], "audit");
    assert_eq!(issues[0]["name"], json!(fixture.log));
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("this run was not recorded"), "{stderr}");
}

#[tokio::test]
async fn renaming_the_log_starts_a_new_one_within_a_session() {
    let fixture = Fixture::new();
    let rotated = fixture.path("audit.jsonl.1");
    let mut rpc = Rpc::start(&fixture);
    let rejected = json!({"harness":"claude","prompt":""});
    rpc.submit(1, &rejected).await;
    rpc.result().await;
    std::fs::rename(&fixture.log, &rotated).unwrap();
    rpc.submit(2, &rejected).await;
    rpc.result().await;
    rpc.close().await;
    assert_eq!(records(&rotated).len(), 1);
    assert_eq!(fixture.records().len(), 1);
}

#[tokio::test]
async fn stats_summarizes_the_configured_log() {
    let fixture = Fixture::new();
    let mut labelled = spec("ok");
    labelled["label"] = json!("client-a");
    fixture.run(&labelled).await;
    fixture.run(&json!({"harness":"codex","prompt":""})).await;
    let mut log = std::fs::read_to_string(&fixture.log).unwrap();
    let old = log
        .lines()
        .next()
        .unwrap()
        .replacen("\"startedAt\":\"20", "\"startedAt\":\"19", 1);
    log += &format!("{old}\n{{\"version\":99}}\n{{\"version\":1,\"startedAt\":\"20");
    std::fs::write(&fixture.log, log).unwrap();

    let output = fixture.stats(&["--format", "json", "--since", "1h"]).await;
    assert!(output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["totals"]["runs"], 2);
    assert_eq!(report["totals"]["failures"], 1);
    assert_eq!(report["totals"]["usage"]["inputTokens"], 1);
    assert_eq!(report["skipped"], json!({"unknownVersion":1,"malformed":1}));
    let harnesses: Vec<_> = report["byHarness"].as_array().unwrap().iter().collect();
    assert_eq!(harnesses[0]["harness"], "claude");
    assert_eq!(harnesses[1]["failures"], 1);

    let table = fixture.stats(&[]).await;
    let table = String::from_utf8(table.stdout).unwrap();
    assert!(table.contains("label client-a"), "{table}");
    assert!(table.contains("outcome invalid_spec"), "{table}");

    let mut command = fixture.command();
    command.arg("stats").env_remove("HBRIDGE_AUDIT_LOG");
    let output = finish(command, "").await;
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("HBRIDGE_AUDIT_LOG is not set"));
}

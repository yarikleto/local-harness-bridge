//! Native regression coverage: provider subprocesses never depend on a JS runtime.
use harness_bridge_core::execution::execute;
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::mpsc,
    time::{Instant, sleep, timeout},
};
use tokio_util::sync::CancellationToken;

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-provider.py")
}

fn spec(harness: &str, mode: &str) -> Value {
    json!({"harness":harness,"prompt":"fixture request","sandbox":false,
        "bin":fixture(),"timeoutMs":8000,
        "env":{"FAKE_HARNESS":harness,"FAKE_MODE":mode,"FAKE_TEST_ID":uuid::Uuid::new_v4().to_string(),"PATH":"/usr/bin:/bin"}})
}

async fn run(spec: Value) -> Value {
    timeout(
        Duration::from_secs(15),
        execute(spec, None, CancellationToken::new()),
    )
    .await
    .expect("native execution did not finish")
}

async fn stream(spec: Value) -> (Vec<Value>, Value) {
    let (tx, mut rx) = mpsc::channel(256);
    let task = tokio::spawn(execute(spec, Some(tx), CancellationToken::new()));
    let mut events = vec![];
    while let Some(event) = timeout(Duration::from_secs(15), rx.recv())
        .await
        .expect("event stream did not finish")
    {
        events.push(event);
    }
    (events, task.await.unwrap())
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

async fn wait_marker(path: &Path) -> Value {
    let limit = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(bytes) = std::fs::read(path) {
            if let Ok(value) = serde_json::from_slice(&bytes) {
                return value;
            }
        }
        assert!(
            Instant::now() < limit,
            "provider did not write {}",
            path.display()
        );
        sleep(Duration::from_millis(10)).await;
    }
}

// Avoid leaving test fixture subprocesses behind even if an assertion fails.
struct PidGuard(PathBuf);
impl Drop for PidGuard {
    fn drop(&mut self) {
        if let Ok(bytes) = std::fs::read(&self.0) {
            if let Ok(value) = serde_json::from_slice::<Value>(&bytes) {
                for key in ["grandchild", "leader"] {
                    if let Some(pid) = value[key]
                        .as_i64()
                        .filter(|pid| *pid > 1 && *pid != std::process::id() as i64)
                    {
                        unsafe {
                            libc::kill(pid as i32, libc::SIGKILL);
                        }
                    }
                }
            }
        }
    }
}

async fn is_dead(pid: i32) -> bool {
    if unsafe { libc::kill(pid, 0) } != 0 {
        return true;
    }
    let output = Command::new("/bin/ps")
        .args(["-p", &pid.to_string(), "-o", "stat="])
        .output()
        .await
        .unwrap();
    let status = String::from_utf8_lossy(&output.stdout);
    !output.status.success() || status.trim().is_empty() || status.trim().starts_with('Z')
}

async fn assert_dead(pids: &Value) {
    for key in ["leader", "grandchild"] {
        let pid = pids[key].as_i64().unwrap() as i32;
        let deadline = Instant::now() + Duration::from_secs(3);
        while !is_dead(pid).await {
            assert!(
                Instant::now() < deadline,
                "{key} {pid} survived native cleanup"
            );
            sleep(Duration::from_millis(20)).await;
        }
    }
}

#[tokio::test]
async fn both_providers_stream_and_complete_after_scratch_cleanup() {
    for harness in ["claude", "codex"] {
        let dir = tempfile::tempdir().unwrap();
        let dump = dir.path().join("dump.json");
        let mut input = spec(harness, "echo");
        input["prompt"] = json!("--flag\nПривет 🧩");
        input["permission"] = json!("edit");
        input["env"]["FAKE_DUMP"] = json!(dump);
        let (events, result) = stream(input).await;
        assert_eq!(result["ok"], true, "{result}");
        assert_eq!(result["text"], "--flag\nПривет 🧩");
        assert_eq!(result["exitCode"], 0);
        assert!(events.iter().any(|event| event["type"] == "start"));
        assert!(events.iter().any(|event| event["type"] == "text"));
        assert_eq!(
            events
                .iter()
                .filter(|event| event["type"] == "done")
                .count(),
            1
        );
        assert_eq!(events.last().unwrap()["result"], result);
        let invocation = read_json(&dump);
        assert_eq!(invocation["stdin"], result["text"]);
        if harness == "codex" {
            let scratch = Path::new(invocation["env"]["TMPDIR"].as_str().unwrap());
            assert!(
                !scratch.exists(),
                "completion published before scratch cleanup"
            );
        }
    }
}

#[tokio::test]
async fn final_only_parses_more_than_eight_mib_without_event_replay() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("volume.json");
    let mut input = spec("claude", "volume");
    input["eventBufferBytes"] = json!(1);
    input["env"]["FAKE_VOLUME_MARKER"] = json!(marker);
    let result = run(input).await;
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["text"], "volume complete");
    assert_eq!(result["usage"]["outputTokens"], 1);
    assert!(read_json(&marker)["bytes"].as_u64().unwrap() > 8 * 1024 * 1024);
}

#[tokio::test]
async fn streaming_burst_does_not_overflow_an_actively_reading_consumer() {
    let mut input = spec("codex", "volume");
    input["env"]["FAKE_RECORDS"] = json!("1000");
    input["env"]["FAKE_PAYLOAD_CHARS"] = json!("32");
    let (events, result) = stream(input).await;
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(
        events
            .iter()
            .filter(|event| event["raw"]["type"] == "fake_progress")
            .count(),
        1000
    );
}

#[tokio::test]
async fn subscription_policy_blocks_keys_before_launch_and_checks_init() {
    let dir = tempfile::tempdir().unwrap();
    let dump = dir.path().join("unexpected-launch.json");
    let mut input = spec("codex", "ok");
    input["allowApiKeys"] = json!(true);
    input["requireSubscription"] = json!(true);
    input["env"]["OPENAI_API_KEY"] = json!("test-key");
    input["env"]["FAKE_DUMP"] = json!(dump);
    let result = run(input).await;
    assert_eq!(result["error"]["kind"], "billing", "{result}");
    assert!(
        !dump.exists(),
        "provider launched before API-key override was refused"
    );
    let result = run(spec("claude", "api-key")).await;
    assert_eq!(result["error"]["kind"], "billing", "{result}");
    let mut input = spec("claude", "ok");
    input["env"]["OPENAI_API_KEY"] = json!("sanitized");
    input["env"]["ANTHROPIC_API_KEY"] = json!("sanitized");
    input["env"]["FAKE_DUMP"] = json!(dump);
    assert_eq!(run(input).await["ok"], true);
    let child_env = read_json(&dump)["env"].clone();
    assert!(child_env.get("OPENAI_API_KEY").is_none());
    assert!(child_env.get("ANTHROPIC_API_KEY").is_none());
}

#[tokio::test]
async fn setup_token_is_subscription_only_with_verified_fallback() {
    let mut input = spec("claude", "ok");
    input["env"]["FAKE_AUTH_METHOD"] = json!("oauth_token");
    input["env"]["CLAUDE_CODE_OAUTH_TOKEN"] = json!("fixture-setup-token");
    assert_eq!(run(input.clone()).await["ok"], true);
    input["env"]["FAKE_TOKEN_IN_SETTINGS"] = json!("1");
    let result = run(input).await;
    assert_eq!(result["error"]["kind"], "billing", "{result}");
}

#[tokio::test]
async fn timeout_reaps_stubborn_descendants_that_leave_the_process_group() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("pids.json");
    let _guard = PidGuard(marker.clone());
    let mut input = spec("codex", "hang");
    input["permission"] = json!("edit");
    input["timeoutMs"] = json!(1200);
    input["requireSubscription"] = json!(false);
    input["env"]["FAKE_OWN_GROUP"] = json!("1");
    input["env"]["FAKE_STUBBORN"] = json!("1");
    input["env"]["FAKE_PIDS"] = json!(marker);
    let result = run(input).await;
    assert_eq!(result["error"]["kind"], "timeout", "{result}");
    let pids = read_json(&marker);
    assert_dead(&pids).await;
    assert!(!Path::new(pids["tmpdir"].as_str().unwrap()).exists());
}

#[tokio::test]
async fn cancellation_reaps_descendants_and_normal_exit_reaps_lingering_pipes() {
    for mode in ["hang", "linger"] {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("pids.json");
        let _guard = PidGuard(marker.clone());
        let mut input = spec("codex", mode);
        input["requireSubscription"] = json!(false);
        input["env"]["FAKE_OWN_GROUP"] = json!("1");
        input["env"]["FAKE_PIDS"] = json!(marker);
        let cancel = CancellationToken::new();
        let task = tokio::spawn(execute(input, None, cancel.clone()));
        let pids = wait_marker(&marker).await;
        if mode == "hang" {
            cancel.cancel();
        }
        let result = timeout(Duration::from_secs(12), task)
            .await
            .unwrap()
            .unwrap();
        if mode == "hang" {
            assert_eq!(result["error"]["kind"], "aborted", "{result}");
        } else {
            assert_eq!(result["ok"], true, "{result}");
        }
        assert_dead(&pids).await;
    }
}

#[tokio::test]
async fn invalid_specs_fail_without_spawning_and_always_publish_done() {
    for input in [
        Value::Null,
        json!({"harness":"unknown","prompt":"hi"}),
        json!({"harness":"claude","prompt":""}),
        json!({"harness":"claude","prompt":"hi","maxRecordBytes":0}),
        json!({"harness":"claude","prompt":"hi","sandbox":null}),
    ] {
        let (events, result) = stream(input).await;
        assert_eq!(result["error"]["kind"], "invalid_spec", "{result}");
        assert_eq!(result["exitCode"], Value::Null);
        assert_eq!(events.last().unwrap()["type"], "done");
        assert_eq!(
            events
                .iter()
                .filter(|event| event["type"] == "done")
                .count(),
            1
        );
    }
}

#[tokio::test]
async fn missing_and_malformed_terminals_remain_failures_with_partial_text() {
    for harness in ["claude", "codex"] {
        let result = run(spec(harness, "no-terminal")).await;
        assert_eq!(result["error"]["kind"], "agent", "{result}");
        assert_eq!(result["text"], "partial");
        let result = run(spec(harness, "malformed-terminal")).await;
        assert_eq!(result["error"]["kind"], "agent", "{result}");
        assert!(
            result["error"]["message"]
                .as_str()
                .unwrap()
                .contains("malformed terminal")
        );
    }
    let (events, result) = stream(spec("claude", "unknown")).await;
    assert_eq!(result["ok"], true);
    assert!(
        events
            .iter()
            .any(|event| event["raw"] == "provider diagnostic without JSON")
    );
    assert!(
        events
            .iter()
            .any(|event| event["raw"]["type"] == "future_extension")
    );
}

#[tokio::test]
async fn framing_handles_split_utf8_crlf_tail_and_enforces_byte_limit() {
    let mut input = spec("claude", "utf8-split");
    input["requireSubscription"] = json!(false);
    let result = run(input).await;
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["text"], "🧩 Привет");
    let mut input = spec("claude", "oversized");
    input["requireSubscription"] = json!(false);
    input["maxRecordBytes"] = json!(1024);
    input["env"]["FAKE_RECORD_CHARS"] = json!("300");
    let result = run(input).await;
    assert_eq!(result["error"]["kind"], "agent", "{result}");
    assert!(
        result["error"]["message"]
            .as_str()
            .unwrap()
            .contains("1024 UTF-8 bytes")
    );
}

#[tokio::test]
async fn native_cli_runs_with_only_system_tools_on_path() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_hbridge"))
        .args(["run", "--spec", "-", "--format", "json"])
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(spec("claude", "ok").to_string().as_bytes())
        .await
        .unwrap();
    let output = timeout(Duration::from_secs(12), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["ok"], true);
    assert_eq!(result["text"], "OK");
}

/// Runs `hbridge run` in `dir` against the fake Codex provider configured by `dir/config.json`.
async fn cli_run(dir: &Path, args: &[&str]) -> std::process::Output {
    let command = Command::new(env!("CARGO_BIN_EXE_hbridge"))
        .args(["run", "--format", "json"])
        .args(args)
        .current_dir(dir)
        .env("LLMB_CONFIG", dir.join("config.json"))
        .env("XDG_CONFIG_HOME", dir)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    timeout(Duration::from_secs(12), command)
        .await
        .expect("native CLI did not finish")
        .unwrap()
}

#[tokio::test]
async fn native_cli_attaches_images_relative_to_its_working_directory() {
    let tmp = tempfile::tempdir().unwrap();
    // The CLI reports resolved paths; macOS temporary directories are themselves behind a symlink.
    let dir = tmp.path().canonicalize().unwrap();
    let dump = dir.join("dump.json");
    let mut defaults = spec("codex", "ok");
    defaults.as_object_mut().unwrap().remove("prompt");
    defaults["env"]["FAKE_DUMP"] = json!(dump);
    std::fs::write(
        dir.join("config.json"),
        json!({"defaults":defaults}).to_string(),
    )
    .unwrap();
    for name in ["a.png", "b.jpg"] {
        std::fs::write(dir.join(name), b"image").unwrap();
    }

    let output = cli_run(
        &dir,
        &[
            "--attach-image",
            "a.png",
            "--attach-image",
            "b.jpg",
            "describe",
        ],
    )
    .await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let argv = read_json(&dump)["argv"].clone();
    let attached: Vec<&str> = argv
        .as_array()
        .unwrap()
        .windows(2)
        .filter(|pair| pair[0] == "-i")
        .map(|pair| pair[1].as_str().unwrap())
        .collect();
    assert_eq!(
        attached,
        [
            dir.join("a.png").to_str().unwrap(),
            dir.join("b.jpg").to_str().unwrap()
        ]
    );

    let conflict = cli_run(&dir, &["--spec", "run.json", "--attach-image", "a.png"]).await;
    assert_eq!(conflict.status.code(), Some(2));
    let message = String::from_utf8_lossy(&conflict.stderr);
    assert!(message.contains("--spec cannot be combined"), "{message}");
}

async fn rpc() -> (Child, ChildStdin, Lines<BufReader<ChildStdout>>) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_hbridge"))
        .arg("rpc")
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let input = child.stdin.take().unwrap();
    let output = BufReader::new(child.stdout.take().unwrap()).lines();
    (child, input, output)
}

async fn send(input: &mut ChildStdin, request: Value) {
    input
        .write_all(format!("{request}\n").as_bytes())
        .await
        .unwrap();
    input.flush().await.unwrap();
}

async fn receive(output: &mut Lines<BufReader<ChildStdout>>) -> Value {
    let line = timeout(Duration::from_secs(12), output.next_line())
        .await
        .expect("RPC response timed out")
        .unwrap()
        .expect("RPC closed without responding");
    serde_json::from_str(&line).expect("RPC stdout was not JSONL")
}

#[tokio::test]
async fn rpc_exposes_versioned_controls_and_finishes_after_scratch_cleanup() {
    let dir = tempfile::tempdir().unwrap();
    let dump = dir.path().join("dump.json");
    let (mut child, mut input, mut output) = rpc().await;
    send(
        &mut input,
        json!({"version":99,"id":"bad","method":"protocol.info"}),
    )
    .await;
    assert_eq!(receive(&mut output).await["error"]["kind"], "protocol");
    send(
        &mut input,
        json!({"version":1,"id":"info","method":"protocol.info"}),
    )
    .await;
    let info = receive(&mut output).await;
    assert_eq!(info["result"]["version"], 1);
    assert!(
        info["result"]["methods"]
            .as_array()
            .unwrap()
            .contains(&json!("run"))
    );
    let mut request_spec = spec("codex", "ok");
    request_spec["permission"] = json!("edit");
    request_spec["env"]["FAKE_DUMP"] = json!(dump);
    send(&mut input, json!({"version":1,"id":"run","method":"run","params":{"spec":request_spec,"stream":false}})).await;
    let done = receive(&mut output).await;
    assert_eq!(done["id"], "run");
    assert_eq!(done["event"]["type"], "done");
    assert_eq!(done["event"]["result"]["ok"], true, "{done}");
    let invocation = read_json(&dump);
    assert!(!Path::new(invocation["env"]["TMPDIR"].as_str().unwrap()).exists());
    send(
        &mut input,
        json!({"version":1,"id":"cancel","method":"cancel","params":{"runId":"missing"}}),
    )
    .await;
    assert_eq!(receive(&mut output).await["result"]["cancelled"], false);
    drop(input);
    assert!(
        timeout(Duration::from_secs(5), child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}

#[tokio::test]
async fn rpc_cancellation_completes_with_owned_processes_dead() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("pids.json");
    let _guard = PidGuard(marker.clone());
    let (mut child, mut input, mut output) = rpc().await;
    let mut request_spec = spec("codex", "hang");
    request_spec["permission"] = json!("edit");
    request_spec["env"]["FAKE_OWN_GROUP"] = json!("1");
    request_spec["env"]["FAKE_PIDS"] = json!(marker);
    send(
        &mut input,
        json!({"version":1,"id":"job","method":"run","params":{"spec":request_spec}}),
    )
    .await;
    let pids = wait_marker(&marker).await;
    send(
        &mut input,
        json!({"version":1,"id":"cancel","method":"cancel","params":{"runId":"job"}}),
    )
    .await;
    let mut acknowledged = false;
    let mut completed = false;
    while !acknowledged || !completed {
        let response = receive(&mut output).await;
        if response["id"] == "cancel" {
            assert_eq!(response["result"]["cancelled"], true);
            acknowledged = true;
        }
        if response["id"] == "job" && response["event"]["type"] == "done" {
            assert_eq!(
                response["event"]["result"]["error"]["kind"], "aborted",
                "{response}"
            );
            assert_dead(&pids).await;
            assert!(!Path::new(pids["tmpdir"].as_str().unwrap()).exists());
            completed = true;
        }
    }
    drop(input);
    assert!(
        timeout(Duration::from_secs(5), child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}

#[tokio::test]
async fn rpc_eof_cancels_active_runs_and_unknown_methods_report_errors() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("pids.json");
    let _guard = PidGuard(marker.clone());
    let (mut child, mut input, mut output) = rpc().await;
    send(
        &mut input,
        json!({"version":1,"id":"unknown","method":"unknown"}),
    )
    .await;
    assert!(receive(&mut output).await.get("error").is_some());
    let mut request_spec = spec("claude", "hang");
    request_spec["env"]["FAKE_OWN_GROUP"] = json!("1");
    request_spec["env"]["FAKE_PIDS"] = json!(marker);
    send(
        &mut input,
        json!({"version":1,"id":7,"method":"run","params":{"spec":request_spec}}),
    )
    .await;
    let pids = wait_marker(&marker).await;
    drop(input);
    while timeout(Duration::from_secs(8), output.next_line())
        .await
        .unwrap()
        .unwrap()
        .is_some()
    {}
    let status = timeout(Duration::from_secs(5), child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(status.success());
    assert_dead(&pids).await;
}

/// Build a credential-free image with Python and expose the fixture as `claude`.
/// Set HBRIDGE_TEST_DOCKER_IMAGE to that image before running ignored Docker tests.
#[tokio::test]
#[ignore = "requires Docker and a credential-free fixture image"]
async fn docker_read_only_mount_blocks_provider_writes() {
    let image = std::env::var("HBRIDGE_TEST_DOCKER_IMAGE").expect("set HBRIDGE_TEST_DOCKER_IMAGE");
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("protected.txt");
    std::fs::write(&target, "original").unwrap();
    let input = json!({"harness":"claude","prompt":"fixture","cwd":dir.path(),"permission":"read-only","requireSubscription":false,"sandbox":{"kind":"docker","image":image},"env":{"FAKE_MODE":"write","FAKE_WRITE_PATH":target.to_string_lossy()},"timeoutMs":10000});
    let result = run(input).await;
    assert_eq!(result["text"], "write denied", "{result}");
    assert_eq!(std::fs::read_to_string(target).unwrap(), "original");
}

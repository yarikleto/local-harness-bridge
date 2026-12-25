//! The native process must complete cancellation even when its caller stops reading stdout.
#![cfg(unix)]
mod protocol_schema;

use protocol_schema::assert_described;
use serde_json::{Value, json};
use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, Command},
    time::{Instant, sleep, timeout},
};

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-provider.py")
}

async fn rpc_with_unread_output() -> (Child, ChildStdin) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_hbridge"))
        .arg("rpc")
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let input = child.stdin.take().unwrap();
    // Keep child.stdout owned and unread. Dropping it would close the pipe and test EPIPE instead.
    (child, input)
}

async fn fill_protocol_replies(input: &mut ChildStdin) {
    // Several MiB of replies exceeds both fixed and automatically enlarged system pipe capacities.
    let request = json!({"version":0,"id":"x".repeat(256 * 1024),"method":"protocol.info"});
    let bytes = format!("{request}\n").into_bytes();
    timeout(Duration::from_secs(5), async {
        for _ in 0..20 {
            input.write_all(&bytes).await.unwrap();
        }
        input.flush().await.unwrap();
    })
    .await
    .expect("native RPC stopped reading input while stdout was blocked");
    sleep(Duration::from_millis(100)).await;
}

#[tokio::test]
async fn malformed_control_replies_do_not_block_sigterm_when_stdout_is_unread() {
    let (mut child, mut input) = rpc_with_unread_output().await;
    fill_protocol_replies(&mut input).await;
    unsafe {
        assert_eq!(libc::kill(child.id().unwrap() as i32, libc::SIGTERM), 0);
    }
    let status = timeout(Duration::from_secs(6), child.wait())
        .await
        .expect("native RPC ignored SIGTERM with blocked protocol replies")
        .unwrap();
    assert_eq!(status.code(), Some(2)); // Bounded output drain reports its failure on stderr.
}

#[tokio::test]
async fn malformed_control_replies_do_not_block_eof_when_stdout_is_unread() {
    let (mut child, mut input) = rpc_with_unread_output().await;
    fill_protocol_replies(&mut input).await;
    drop(input);
    let status = timeout(Duration::from_secs(6), child.wait())
        .await
        .expect("native RPC failed to read EOF with blocked protocol replies")
        .unwrap();
    assert_eq!(status.code(), Some(2));
}

#[tokio::test]
async fn scalar_envelopes_and_invalid_stream_parameters_report_errors_without_panicking() {
    let (mut child, mut input) = rpc_with_unread_output().await;
    let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
    for request in [
        Value::Null,
        json!([]),
        json!(42),
        json!("scalar"),
        json!({"version":1,"id":"params","method":"run","params":[]}),
        json!({"version":1,"id":"null","method":"run","params":{"stream":null}}),
        json!({"version":1,"id":"number","method":"run","params":{"stream":0}}),
        json!({"version":1,"id":"string","method":"run","params":{"stream":"false"}}),
    ] {
        input
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        let line = timeout(Duration::from_secs(3), output.next_line())
            .await
            .expect("invalid envelope hung native RPC")
            .unwrap()
            .expect("invalid envelope crashed native RPC");
        let response: Value = serde_json::from_str(&line).unwrap();
        assert_described("Response", [&response]);
        assert_eq!(response["error"]["kind"], "protocol", "{response}");
    }
    input
        .write_all(b"{\"version\":1,\"id\":\"healthy\",\"method\":\"protocol.info\"}\n")
        .await
        .unwrap();
    let line = timeout(Duration::from_secs(3), output.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let response: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(response["result"]["version"], 1);
    drop(input);
    assert!(
        timeout(Duration::from_secs(5), child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}

struct ProviderGuard(PathBuf);
impl Drop for ProviderGuard {
    fn drop(&mut self) {
        if let Ok(bytes) = std::fs::read(&self.0) {
            if let Ok(marker) = serde_json::from_slice::<Value>(&bytes) {
                for key in ["grandchild", "leader"] {
                    if let Some(pid) = marker[key]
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

async fn marker(path: &Path) -> Value {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(bytes) = std::fs::read(path) {
            if let Ok(marker) = serde_json::from_slice(&bytes) {
                return marker;
            }
        }
        assert!(
            Instant::now() < deadline,
            "provider did not create its PID marker"
        );
        sleep(Duration::from_millis(10)).await;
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

#[tokio::test]
async fn cli_sigterm_cleans_provider_and_detached_descendant_with_unread_stdout() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("pids.json");
    let _guard = ProviderGuard(pid_file.clone());
    let wrapper = dir.path().join("large-provider.py");
    // Reuse the standard fixture's hang behavior and PID marker, enlarging one preserved provider record.
    // The marker remains small and parseable; the event following it fills the CLI stdout pipe.
    let script = format!(
        r#"#!/usr/bin/env python3
import json,runpy
original=json.dumps
def dumps(value,*args,**kwargs):
    if isinstance(value,dict) and value.get('type')=='fake_pids':
        value=dict(value,payload='x'*1048576)
    return original(value,*args,**kwargs)
json.dumps=dumps
runpy.run_path({},run_name='__main__')
"#,
        serde_json::to_string(&fixture().to_string_lossy()).unwrap()
    );
    std::fs::write(&wrapper, script).unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    let spec = json!({
        "harness":"codex", "prompt":"fixture", "sandbox":false, "permission":"edit",
        "requireSubscription":false, "bin":wrapper,
        "env":{
            "PATH":"/usr/bin:/bin", "FAKE_HARNESS":"codex", "FAKE_MODE":"hang",
            "FAKE_OWN_GROUP":"1", "FAKE_STUBBORN":"1", "FAKE_PIDS":pid_file
        }
    });
    let mut child = Command::new(env!("CARGO_BIN_EXE_hbridge"))
        .args(["run", "--spec", "-", "--format", "jsonl"])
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
        .write_all(spec.to_string().as_bytes())
        .await
        .unwrap();
    let pids = marker(&pid_file).await;
    sleep(Duration::from_millis(150)).await;
    unsafe {
        assert_eq!(libc::kill(child.id().unwrap() as i32, libc::SIGTERM), 0);
    }
    timeout(Duration::from_secs(12), child.wait())
        .await
        .expect("CLI stdout backpressure prevented cancellation cleanup")
        .unwrap();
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
    assert!(!Path::new(pids["tmpdir"].as_str().unwrap()).exists());
}

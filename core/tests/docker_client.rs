//! What runs, `doctor`, and `docker login` make of the answers of a Docker client, without a daemon: a fake client
//! runs the provider's status command itself.
#![cfg(unix)]
mod protocol_schema;

use protocol_schema::assert_described;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// Files next to the client change its behavior: `failure` is why it creates no container and finds no image, and
/// `exit` is what the daemon reports for a provider whose container it cannot remove.
const FAKE_DOCKER: &str = r#"#!/bin/sh
here=${0%/*}
printf '%s\n' "$*" | tr '\n' ' ' >>"$here/calls"; echo >>"$here/calls"
fail() { cat "$here/failure" >&2; exit 1; }
# The provider sees a token only if the container has it.
provider() {
  grep -q -- '-e CLAUDE_CODE_OAUTH_TOKEN ' "$here/$1" || unset CLAUDE_CODE_OAUTH_TOKEN
  shift
  exec "$@"
}
case "$1 $2" in
"create "*)
  [ ! -e "$here/failure" ] || fail
  printf '%s ' "$@" >"$here/$3" ;;
"image inspect") [ ! -e "$here/failure" ] || fail ;;
"inspect "*) echo "running bridge" ;;
"exec --privileged") ;;
"exec "*)
  # A refused run asks whether its container still accepts commands.
  [ "$3" != true ] || exit 0
  container=$2
  while [ "$1" != /home/node ]; do shift; done
  shift
  provider "$container" "$@" ;;
"start -a")
  # Everything behind the image has no spaces, except for the script that looks for nft.
  command=$(sed 's/.* hbridge-agent //' "$here/$3")
  case $command in *nft*) exit ;; esac
  provider "$3" $command ;;
"start -ai")
  [ -n "$(head -c 1)" ] || exit 126
  echo '{"type":"result","subtype":"success","is_error":false,"result":"OK"}'
  [ -e "$here/exit" ] || exit 0
  echo 'level=error msg="Error waiting for container: Canceled: grpc: the client connection is closing"' >&2
  exit 125 ;;
"events "*)
  case "$*" in
  *event=die*) sed -n 's/^code //p' "$here/exit" ;;
  *event=oom*) grep -x oom "$here/exit" ;;
  esac ;;
"rm "*) echo "$3" ;;
esac
"#;

/// Claude as far as its login matters: a token wins, wherever it comes from. The rest is the ordinary fixture.
const FAKE_CLAUDE: &str = r#"#!/bin/sh
[ "$*" = "auth status --json" ] || exec "$PROVIDER_FIXTURE" "$@"
if [ -n "$ANTHROPIC_API_KEY" ]; then method=api_key
elif [ -n "$CLAUDE_CODE_OAUTH_TOKEN" ] || [ -e "${0%/*}/other-token" ]; then method=oauth_token
else echo '{"loggedIn":false,"authMethod":"none"}'; exit 1
fi
echo "{\"loggedIn\":true,\"authMethod\":\"$method\"}"
"#;

const TOKEN: &str = "fixture-setup-token";

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for (program, script) in [("docker", FAKE_DOCKER), ("claude", FAKE_CLAUDE)] {
            std::fs::write(root.join(program), script).unwrap();
            let executable = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(root.join(program), executable).unwrap();
        }
        Self { _dir: dir, root }
    }

    fn write(&self, name: &str, content: &str) {
        std::fs::write(self.root.join(name), content).unwrap();
    }

    fn remove(&self, name: &str) {
        std::fs::remove_file(self.root.join(name)).unwrap();
    }

    fn hbridge(&self) -> Command {
        let path = std::env::var("PATH").unwrap();
        let provider =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-provider.py");
        let mut command = Command::new(env!("CARGO_BIN_EXE_hbridge"));
        command
            .current_dir(&self.root)
            .env("PATH", format!("{}:{path}", self.root.display()))
            .env("PROVIDER_FIXTURE", provider)
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env_remove("HBRIDGE_CONFIG")
            .env_remove("HBRIDGE_CLAUDE_BIN")
            .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
            .stdin(Stdio::null());
        command
    }

    /// The Docker commands since the last call.
    fn calls(&self) -> Vec<String> {
        let log = self.root.join("calls");
        let calls = std::fs::read_to_string(&log).unwrap_or_default();
        let _ = std::fs::remove_file(log);
        calls.lines().map(str::to_owned).collect()
    }

    fn run(&self, sandbox: Value) -> Value {
        run(self.hbridge(), sandbox)
    }

    fn doctor(&self, sandbox: Value) -> Value {
        doctor(self.hbridge(), sandbox)
    }
}

/// Sends one request to a new core process, so that no login check is remembered.
fn request(mut hbridge: Command, method: &str, params: Value) -> Value {
    let mut core = hbridge
        .arg("rpc")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = core.stdin.take().unwrap();
    writeln!(
        input,
        "{}",
        json!({"version":1,"id":1,"method":method,"params":params})
    )
    .unwrap();
    let mut reply = String::new();
    BufReader::new(core.stdout.take().unwrap())
        .read_line(&mut reply)
        .unwrap();
    drop(input);
    assert!(core.wait().unwrap().success());
    let reply = serde_json::from_str(&reply).unwrap();
    assert_described("Response", [&reply]);
    reply
}

fn run(hbridge: Command, sandbox: Value) -> Value {
    let spec = json!({"harness":"claude","prompt":"hello","timeoutMs":60_000,"sandbox":sandbox});
    let reply = request(hbridge, "run", json!({"stream":false,"spec":spec}));
    reply["event"]["result"].clone()
}

fn doctor(hbridge: Command, sandbox: Value) -> Value {
    let params = json!({"harnesses":["claude"],"sandbox":sandbox});
    request(hbridge, "doctor", params)["result"][0].clone()
}

#[test]
fn doctor_judges_logins_like_runs() {
    let fixture = Fixture::new();
    let cases = [
        ("no login", false, false, Some("claude is not logged in")),
        ("setup token", true, false, None),
        ("unknown token", false, true, Some("would bill oauth_token")),
        ("both tokens", true, true, Some("would bill oauth_token")),
    ];
    for (name, setup_token, other_token, expected) in cases {
        if other_token {
            fixture.write("other-token", "");
        }
        for sandbox in [json!(false), json!({"kind":"docker"})] {
            let hbridge = || {
                let mut hbridge = fixture.hbridge();
                // Runs remove this key instead of refusing it, so it is no problem.
                hbridge.env("ANTHROPIC_API_KEY", "removed");
                if setup_token {
                    hbridge.env("CLAUDE_CODE_OAUTH_TOKEN", TOKEN);
                }
                hbridge
            };
            let result = run(hbridge(), sandbox.clone());
            let report = doctor(hbridge(), sandbox);
            let problems = report["problems"].as_array().unwrap();
            assert_eq!(result["ok"], expected.is_none(), "{name}: {result}");
            assert_eq!(report["installed"], true, "{name}: {report}");
            match expected {
                None => {
                    assert!(problems.is_empty(), "{name}: {report}");
                    assert_eq!(report["loggedIn"], true, "{name}: {report}");
                }
                Some(expected) => {
                    assert_eq!(problems.len(), 1, "{name}: {report}");
                    assert_eq!(problems[0], result["error"]["message"], "{name}");
                    let problem = problems[0].as_str().unwrap();
                    assert!(problem.contains(expected), "{name}: {problem}");
                }
            }
        }
        if other_token {
            fixture.remove("other-token");
        }
    }
}

#[test]
fn doctor_passes_the_setup_token_only_to_the_login_query_and_only_by_name() {
    let fixture = Fixture::new();
    let mut hbridge = fixture.hbridge();
    hbridge.env("CLAUDE_CODE_OAUTH_TOKEN", TOKEN);
    doctor(hbridge, json!({"kind":"docker"}));
    let calls = fixture.calls();
    assert!(calls.iter().all(|call| !call.contains(TOKEN)), "{calls:?}");
    let created = calls.iter().filter(|call| call.starts_with("create "));
    for call in created {
        assert_eq!(
            call.contains("-e CLAUDE_CODE_OAUTH_TOKEN"),
            call.contains("auth status"),
            "{call}"
        );
    }
}

/// Runs `docker login` in a terminal, which it requires.
fn login(fixture: &Fixture, image: &[&str]) -> Output {
    let (mut controller, mut terminal) = (-1, -1);
    let unset = std::ptr::null_mut();
    // SAFETY: openpty only stores two new descriptors, and null selects its defaults.
    let status = unsafe {
        libc::openpty(
            &mut controller,
            &mut terminal,
            unset,
            unset.cast(),
            unset.cast(),
        )
    };
    assert_eq!(status, 0);
    // SAFETY: openpty succeeded, and nothing else owns these descriptors.
    let (_controller, terminal) = unsafe {
        (
            OwnedFd::from_raw_fd(controller),
            OwnedFd::from_raw_fd(terminal),
        )
    };
    let mut hbridge = fixture.hbridge();
    hbridge.args(["docker", "login", "claude"]).args(image);
    hbridge.stdin(terminal).output().unwrap()
}

#[test]
fn a_missing_image_comes_with_advice() {
    let fixture = Fixture::new();
    let stderr = |output: Output| String::from_utf8(output.stderr).unwrap();
    for (image, advice) in [
        ("hbridge-agent", "; build it with `hbridge docker build`"),
        (
            "mine",
            "; build or pull it yourself, because hbridge never pulls images",
        ),
    ] {
        let missing = format!("Error response from daemon: No such image: {image}:latest");
        fixture.write("failure", &missing);
        let explained = format!("{missing}{advice}");
        let sandbox = json!({"kind":"docker","image":image});
        let result = fixture.run(sandbox.clone());
        assert_eq!(result["error"]["kind"], "spawn");
        assert_eq!(
            result["error"]["message"],
            format!("could not create the container: {explained}")
        );
        assert_eq!(fixture.doctor(sandbox)["problems"], json!([explained]));
        let output = login(&fixture, &["--image", image]);
        assert_eq!(output.status.code(), Some(2));
        assert_eq!(stderr(output), format!("hbridge: {explained}\n"));
    }
    let unavailable = "Cannot connect to the Docker daemon";
    fixture.write("failure", unavailable);
    let result = fixture.run(json!({"kind":"docker"}));
    let message = result["error"]["message"].as_str().unwrap();
    assert!(message.ends_with(unavailable), "{message}");

    fixture.remove("failure");
    fixture.calls();
    let output = login(&fixture, &[]);
    assert!(output.status.success(), "{output:?}");
    let calls = fixture.calls();
    assert!(
        calls.last().unwrap().contains("claude auth login"),
        "{calls:?}"
    );
}

#[test]
fn a_container_that_cannot_be_removed_keeps_the_exit_code_of_its_provider() {
    let fixture = Fixture::new();
    let run = |exit: &str| {
        fixture.write("exit", exit);
        let mut hbridge = fixture.hbridge();
        hbridge.env("CLAUDE_CODE_OAUTH_TOKEN", TOKEN);
        run(hbridge, json!({"kind":"docker"}))
    };
    let result = run("code 0\n");
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["exitCode"], 0, "{result}");
    let result = run("code 7\n");
    assert_eq!(result["ok"], false, "{result}");
    assert_eq!(result["exitCode"], 7, "{result}");
    let result = run("code 137\noom\n");
    assert_eq!(result["exitCode"], 137, "{result}");
    let message = result["error"]["message"].as_str().unwrap();
    assert!(message.contains("memory ran out"), "{message}");
    // The daemon may be gone. Then nobody knows how the provider ended, so the run is not successful.
    let result = run("");
    assert_eq!(result["ok"], false, "{result}");
    assert_eq!(result["exitCode"], 125, "{result}");
    let message = result["error"]["message"].as_str().unwrap();
    assert!(message.contains("Error waiting for container"), "{message}");
}

#[test]
fn the_command_line_says_when_work_would_be_lost() {
    let fixture = Fixture::new();
    fixture.write(
        "profile.json",
        r#"{"defaults":{"sandbox":{"kind":"docker","allowCommits":true}}}"#,
    );
    let notices = |arguments: &[&str]| {
        let mut hbridge = fixture.hbridge();
        hbridge
            .env("CLAUDE_CODE_OAUTH_TOKEN", TOKEN)
            .args(["run", "-a", "claude", "-f", "json"])
            .args(arguments)
            .arg("hello");
        let output = hbridge.output().unwrap();
        let result: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(result["ok"], true, "{result}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        stderr.lines().map(str::to_owned).collect::<Vec<_>>()
    };
    let commits = "no effect with read-only permission";
    let files = "without -C (cwd) the agent works in an empty temporary directory";
    for (arguments, expected) in [
        (&["--allow-commits"][..], commits),
        (&["--config", "profile.json", "-p", "read-only"], commits),
        (&["-p", "edit"], files),
        (&["-p", "full", "--allow-commits"], files),
    ] {
        let notices = notices(arguments);
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(notices[0].contains(expected), "{notices:?}");
    }
    for silent in [&["--allow-commits", "-p", "edit", "-C", "."][..], &[]] {
        assert_eq!(notices(silent), Vec::<String>::new());
    }
}

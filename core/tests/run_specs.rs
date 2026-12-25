//! What hbridge makes of each accepted and rejected request, through the real binary: the reported problem, or the
//! exact launch, plus the audit record. `fixtures/run-specs.jsonl` holds one request and its recorded outcome per
//! line. After an intended change, rewrite the outcomes with `HBRIDGE_RECORD=1` and review the difference.
#![cfg(unix)]
mod protocol_schema;

use protocol_schema::assert_described;
use regex::Regex;
use serde_json::{Map, Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Lines, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

/// Each worker has its own core process and directories.
const WORKERS: usize = 6;
/// The largest system prompt that is accepted, in bytes.
const ARGUMENT_LIMIT: usize = 100 * 1024;

/// Stands in for `docker` and for both providers. It writes what it was asked to do to `RECORD_DIR`.
const PROGRAM: &str = r#"#!/bin/sh
answer() {
  echo '{"type":"result","subtype":"success","is_error":false,"result":"{}","structured_output":{}}'
  echo '{"type":"item.completed","item":{"type":"agent_message","text":"{}"}}'
  echo '{"type":"turn.completed"}'
}
save_schema() {
  for schema in "$TMPDIR"/hbridge-*/output-schema.json "$TMPDIR/../output-schema.json"; do
    [ ! -f "$schema" ] || cp "$schema" "$RECORD_DIR/schema"
  done
}
case "$*" in
*"auth status --json") echo '{"loggedIn":true,"authMethod":"claude.ai"}'; exit ;;
*"login status") echo "Logged in using ChatGPT"; exit ;;
*--version) echo "fixture 1.0.0"; exit ;;
*--help) echo "--model --json"; exit ;;
esac
case "${0##*/} $1 $2" in
"docker create"*)
  printf '%s\0' "$@" >"$RECORD_DIR/args"
  previous=
  for argument; do
    [ "$previous" != --env-file ] || cp "$argument" "$RECORD_DIR/envFile"
    previous=$argument
  done ;;
"docker inspect"*) echo "running bridge" ;;
"docker exec --privileged") printf '%s\0' "$@" >"$RECORD_DIR/firewall" ;;
"docker start -a") echo "Logged in using ChatGPT" ;;
"docker start -ai")
  save_schema
  bytes=$(tr '\0' '\n' <"$RECORD_DIR/args" | sed -n '/^\/run\/hbridge\/environment$/{n;p;}')
  head -c "$bytes" >"$RECORD_DIR/stdin"
  answer ;;
"docker rm"*) echo "$3" ;;
docker*) ;;
*)
  save_schema
  printf '%s\0' "$0" "$@" >"$RECORD_DIR/args"
  env | grep -E '^(ANTHROPIC|CLAUDE|CODEX|CUSTOM|OPENAI|TMPDIR)' | sort >"$RECORD_DIR/env"
  pwd -P >"$RECORD_DIR/cwd"
  cat >"$RECORD_DIR/stdin"
  answer ;;
esac
"#;

struct Worker {
    _dir: tempfile::TempDir,
    root: PathBuf,
    core: Child,
    input: ChildStdin,
    replies: Lines<BufReader<ChildStdout>>,
    requests: usize,
}

impl Worker {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for directory in [
            "bin",
            "launch/work",
            "launch/mount",
            "launch/pics",
            "record",
            "tmp",
        ] {
            fs::create_dir_all(root.join(directory)).unwrap();
        }
        for program in [
            "bin/docker",
            "bin/claude",
            "bin/codex",
            "bin/other",
            "launch/provider",
        ] {
            fs::write(root.join(program), PROGRAM).unwrap();
            fs::set_permissions(root.join(program), PermissionsExt::from_mode(0o755)).unwrap();
        }
        for file in ["file.txt", "pics/a.png", "pics/B.JPG"] {
            fs::write(root.join("launch").join(file), "content").unwrap();
        }
        symlink("work", root.join("launch/link")).unwrap();
        let mut core = Command::new(env!("CARGO_BIN_EXE_hbridge"))
            .arg("rpc")
            .current_dir(root.join("launch"))
            .env_clear()
            .env("PATH", format!("{}/bin:/usr/bin:/bin", root.display()))
            .env("HOME", root.join("home"))
            .env("TMPDIR", root.join("tmp"))
            .env("RECORD_DIR", root.join("record"))
            .env("HBRIDGE_AUDIT_LOG", root.join("audit.jsonl"))
            .env("OPENAI_API_KEY", "from-caller")
            .env("ANTHROPIC_API_KEY", "from-caller")
            .env("CLAUDE_CODE_OAUTH_TOKEN", "from-caller")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        Self {
            input: core.stdin.take().unwrap(),
            replies: BufReader::new(core.stdout.take().unwrap()).lines(),
            core,
            root,
            requests: 0,
            _dir: dir,
        }
    }

    /// Sends one request and returns every reply to it.
    fn call(&mut self, method: &str, params: Value) -> Vec<Value> {
        self.requests += 1;
        let id = self.requests;
        writeln!(
            self.input,
            "{}",
            json!({"version":1,"id":id,"method":method,"params":params})
        )
        .unwrap();
        let mut replies = Vec::new();
        loop {
            let reply: Value =
                serde_json::from_str(&self.replies.next().unwrap().unwrap()).unwrap();
            assert_eq!(reply["id"], id, "{reply}");
            let last = reply
                .get("event")
                .is_none_or(|event| event["type"] == "done");
            replies.push(reply);
            if last {
                assert_described("Response", &replies);
                return replies;
            }
        }
    }

    fn control(&mut self, method: &str, params: Value) -> Value {
        let mut reply = self.call(method, params).remove(0);
        match reply.get("error") {
            Some(problem) => json!({"error":problem}),
            None => json!({"result":reply["result"].take()}),
        }
    }

    fn run(&mut self, spec: Value) -> Value {
        // Replay limits matter only while events are delivered.
        let streaming = spec.get("eventBufferBytes").is_some();
        let replies = self.call("run", json!({"stream":streaming,"spec":spec}));
        let result = &replies.last().unwrap()["event"]["result"];
        assert!(result.get("cleanupIssues").is_none(), "{result}");
        assert_eq!(result["ok"], result.get("error").is_none(), "{result}");
        let mut outcome = match result.get("error") {
            Some(problem) => json!({"error":problem}),
            None => json!({"launch":self.launch()}),
        };
        if streaming {
            let types = replies.iter().map(|reply| reply["event"]["type"].clone());
            outcome["events"] = types.collect();
        }
        outcome["audit"] = self.audit_record();
        fs::remove_dir_all(self.root.join("record")).unwrap();
        fs::create_dir(self.root.join("record")).unwrap();
        outcome
    }

    fn launch(&self) -> Value {
        let mut launch = Map::new();
        for name in ["args", "stdin", "schema", "envFile", "env", "cwd"] {
            if let Ok(bytes) = fs::read(self.root.join("record").join(name)) {
                let text = String::from_utf8(bytes).unwrap();
                let text = if name == "args" {
                    command_line(&text)
                } else {
                    text
                };
                launch.insert(name.into(), text.into());
            }
        }
        if let Ok(firewall) = fs::read_to_string(self.root.join("record/firewall")) {
            // The rest depends on this machine's addresses.
            let documentation =
                |range: &&str| range.starts_with("203.0.113.") || range.starts_with("2001:db8:");
            let ranges = firewall.split(['\0', ' ', ',']).filter(documentation);
            launch.insert("blocked".into(), ranges.collect::<Vec<_>>().into());
        }
        launch.into()
    }

    fn audit_record(&self) -> Value {
        let log = fs::read_to_string(self.root.join("audit.jsonl")).unwrap();
        let mut record: Map<String, Value> =
            serde_json::from_str(log.lines().last().unwrap()).unwrap();
        let varying = [
            "version",
            "startedAt",
            "durationMs",
            "cleanupIssues",
            "exitCode",
        ];
        record.retain(|name, _| !varying.contains(&name.as_str()));
        record.into()
    }

    fn outcome(&mut self, request: &Value) -> Value {
        let request = expand(&request.to_string(), &self.root);
        let (kind, input) = request.as_object().unwrap().iter().next().unwrap();
        let input = input.clone();
        let outcome = match kind.as_str() {
            "spec" => self.run(input),
            "profile" => {
                let file = self.root.join("launch/config.json");
                fs::write(&file, json!({"defaults":input}).to_string()).unwrap();
                self.control("config.load", json!({"paths":[file]}))
            }
            method => self.control(method, input),
        };
        normalize(&outcome.to_string(), &self.root)
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.core.kill();
        let _ = self.core.wait();
    }
}

/// Arguments separated by spaces, with those that every container shares under one name.
fn command_line(arguments: &str) -> String {
    let words: Vec<String> = arguments
        .split_terminator('\0')
        .map(|word| match word {
            include_str!("../docker/supervise.sh") => "$SUPERVISOR".into(),
            word if word.contains(char::is_whitespace) || word.is_empty() => {
                json!(word).to_string()
            }
            word => bind_mount(word).unwrap_or_else(|| word.to_owned()),
        })
        .collect();
    words
        .join(" ")
        .replace(
            "--rm -i --init --pull=never --cap-drop=ALL --security-opt=no-new-privileges --pids-limit=4096 \
             --oom-score-adj=500 --cpu-shares=512",
            "$LIMITS",
        )
        .replace(
            "-e CLAUDE_CONFIG_DIR=/home/node/.claude -e CODEX_HOME=/home/node/.codex",
            "$STATE",
        )
        .replace(
            "env -u ANTHROPIC_API_KEY -u ANTHROPIC_AUTH_TOKEN -u ANTHROPIC_BASE_URL -u OPENAI_API_KEY \
             -u OPENAI_BASE_URL -u CODEX_API_KEY",
            "$WITHOUT_KEYS",
        )
}

/// A directory that keeps its path in the container, as `read:PATH` or `write:PATH`.
fn bind_mount(word: &str) -> Option<String> {
    let (source, target) = word
        .strip_prefix("type=bind,source=")?
        .split_once(",target=")?;
    match target.strip_prefix(source)? {
        "" => Some(format!("write:{source}")),
        ",readonly" => Some(format!("read:{source}")),
        _ => None,
    }
}

fn expand(request: &str, root: &Path) -> Value {
    let request = request
        .replace("$ROOT", root.to_str().unwrap())
        .replace("$LONGEST", &"x".repeat(ARGUMENT_LIMIT));
    serde_json::from_str(&request).unwrap()
}

/// Replaces what differs between machines and runs.
fn normalize(outcome: &str, root: &Path) -> Value {
    let mut text = outcome
        .replace(root.to_str().unwrap(), "$ROOT")
        .replace(&"x".repeat(ARGUMENT_LIMIT), "$LONGEST");
    for (pattern, name) in [
        (r"\$ROOT/tmp/hbridge-env-\w+", "$$ENV_FILE"),
        (r"\$ROOT/tmp/hbridge-\w+", "$$SCRATCH"),
        (r"hbridge-(claude|codex)-[0-9a-f]{8}\b", "$$CONTAINER"),
        (r"\bhbridge\.pid=\d+", "hbridge.pid=$$PID"),
        // The prompt names images by their path, whose length differs. A wrong number shows in the recorded stdin.
        (r"(/run/hbridge/environment) \d+", "$1 $$PROMPT_BYTES"),
        (
            r"\b(file-txt|launch|mount|work)-[0-9a-f]{12}\b",
            "$1-$$HASH",
        ),
    ] {
        text = Regex::new(pattern)
            .unwrap()
            .replace_all(&text, name)
            .into_owned();
    }
    serde_json::from_str(&text).unwrap()
}

/// Requests with their outcomes, in the order of the fixture.
fn replay(lines: Vec<Value>) -> Vec<(Value, Value)> {
    std::thread::scope(|scope| {
        let chunks = lines.chunks(lines.len().div_ceil(WORKERS));
        let workers: Vec<_> = chunks
            .map(|lines| {
                scope.spawn(move || {
                    let mut worker = Worker::new();
                    let replayed = lines
                        .iter()
                        .map(|line| (line.clone(), worker.outcome(line)));
                    replayed.collect::<Vec<_>>()
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().unwrap())
            .collect()
    })
}

#[test]
fn requests_have_their_recorded_outcomes() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/run-specs.jsonl");
    let text = fs::read_to_string(&fixture).unwrap();
    let lines = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let replayed = replay(lines);
    if std::env::var_os("HBRIDGE_RECORD").is_some() {
        let recorded = replayed.into_iter().map(|(mut line, outcome)| {
            line["outcome"] = outcome;
            format!("{line}\n")
        });
        fs::write(&fixture, recorded.collect::<String>()).unwrap();
        return;
    }
    let mut changed = Vec::new();
    for (line, outcome) in replayed {
        // Compared as text, because the order of names is part of the outcome.
        let (recorded, actual) = (line["outcome"].to_string(), outcome.to_string());
        if recorded != actual {
            changed.push(format!("{line}\n  is now {actual}"));
        }
    }
    assert!(changed.is_empty(), "{}", changed.join("\n"));
}

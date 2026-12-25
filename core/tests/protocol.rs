//! `docs/protocol/v1.schema.json` agrees with the core: with the names, values, limits, and defaults that it
//! decodes, and with the requests that it accepts. Other tests check what the core emits, through
//! `protocol_schema::assert_described`.
#![cfg(unix)]
mod protocol_schema;

use jsonschema::Validator;
use local_harness_bridge_core::execution::RECORD_LIMIT;
use local_harness_bridge_core::limits::DEFAULT_RUN_TIME;
use local_harness_bridge_core::management;
use local_harness_bridge_core::problem::ErrorKind;
use local_harness_bridge_core::run_spec::{
    DockerOptions, Effort, Field, Harness, Permission, RunSpec, Sandbox, SandboxField,
    event_buffer_bytes,
};
use protocol_schema::{assert_described, document, validator};
use regex::Regex;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Lines, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

fn definition(name: &str) -> Value {
    document()["$defs"][name].clone()
}

fn property_names(definition: &Value) -> BTreeSet<&str> {
    let properties = definition["properties"].as_object().unwrap();
    properties.keys().map(String::as_str).collect()
}

fn texts(values: &Value) -> BTreeSet<&str> {
    let values = values.as_array().unwrap().iter();
    values.map(|value| value.as_str().unwrap()).collect()
}

fn set<'a>(names: &[&'a str]) -> BTreeSet<&'a str> {
    names.iter().copied().collect()
}

/// Every object in the schema that lists its members, with its location.
fn objects(schema: &Value, path: String, found: &mut Vec<(String, Value)>) {
    if schema["type"] == "object" && schema.get("properties").is_some() {
        found.push((path.clone(), schema.clone()));
    }
    for (name, member) in schema.as_object().into_iter().flatten() {
        objects(member, format!("{path}/{name}"), found);
    }
}

#[test]
fn the_schema_is_valid_and_says_where_unknown_members_are_errors() {
    let document = document();
    jsonschema::meta::validate(&document).unwrap();
    for name in document["$defs"].as_object().unwrap().keys() {
        validator(document.clone(), name);
    }
    let mut found = Vec::new();
    objects(&document["$defs"], String::new(), &mut found);
    for (path, object) in &found {
        let strict = ["/RunSpec", "/DockerSandbox", "/Profile"].contains(&path.as_str());
        assert_eq!(object["additionalProperties"], !strict, "{path}");
        let required = object.get("required").cloned().unwrap_or(json!([]));
        for name in texts(&required) {
            let described = object["properties"].get(name).is_some();
            assert!(described, "{path} requires {name} without describing it");
        }
    }
    assert!(found.len() > 30, "{} objects", found.len());
}

#[test]
fn the_command_line_prints_the_schema() {
    let output = Command::new(env!("CARGO_BIN_EXE_hbridge"))
        .args(["protocol", "schema"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let published = include_bytes!("../protocol/v1.schema.json");
    assert_eq!(output.stdout, published);
}

#[test]
fn names_match_the_core() {
    for (name, accepted) in [
        ("RunSpec", Field::NAMES),
        ("DockerSandbox", SandboxField::NAMES),
    ] {
        assert_eq!(property_names(&definition(name)), set(accepted), "{name}");
    }
    let mut profile = set(Field::NAMES);
    profile.remove(Field::Prompt.as_str());
    profile.insert("description");
    assert_eq!(property_names(&definition("Profile")), profile);
    for (name, values) in [
        ("Harness", Harness::NAMES),
        ("Permission", Permission::NAMES),
        ("Effort", Effort::NAMES),
        ("ErrorKind", ErrorKind::NAMES),
    ] {
        assert_eq!(texts(&definition(name)["enum"]), set(values), "{name}");
    }
}

#[tokio::test]
async fn methods_match_the_core() {
    let info = management::dispatch("protocol.info", &json!({})).await;
    let info = info.unwrap();
    let supported = texts(&info["methods"]);
    assert_eq!(property_names(&definition("Methods")), supported);
    let request = definition("Request");
    let requests = request["oneOf"].as_array().unwrap().iter();
    let requests: BTreeSet<&str> = requests
        .map(|request| {
            let method = request["properties"]["method"]["const"].as_str().unwrap();
            let params = &request["properties"]["params"]["$ref"];
            let expected = format!("#/$defs/Methods/properties/{method}/properties/params");
            assert_eq!(*params, expected);
            method
        })
        .collect();
    assert_eq!(requests, supported);
}

/// Rules of the core that JSON Schema cannot express, or only in a form that nobody could read. The second part
/// matches `REQUEST => PROBLEM`. The schema accepts these requests and describes the rule in words.
const BEYOND_THE_SCHEMA: &[(&str, &str)] = &[
    (
        "10.0 is an integer in JSON Schema",
        r"\b10\.0\b.* => (eventBufferBytes|maxRecordBytes) must be a positive safe integer$",
    ),
    (
        "sizes in bytes, while the schema counts characters",
        r" => (systemPrompt|schema) is \d+ bytes; at most 102400 fit ",
    ),
    (
        "the syntax of addresses and ranges",
        r#" => invalid sandbox\.blockedNetworks: ".*" (is not an IP address|has bits set)"#,
    ),
    (
        "a network option among dockerArgs",
        r#""dockerArgs".* => sandbox\.blockedNetworks has no effect with an explicit network"#,
    ),
    (
        "extraArgs that change what Claude bills",
        r#" => extraArgs ".*" can change subscription billing"#,
    ),
    (
        "whether files exist on this machine",
        r" => (not a directory: |sandbox mount does not exist: |image .*: No such file )",
    ),
];

/// Collects requests on which the schema and the core disagree, apart from the exceptions.
#[derive(Default)]
struct Comparison {
    disagreements: Vec<String>,
    needed: BTreeSet<&'static str>,
}

impl Comparison {
    fn add(&mut self, schema: &Validator, request: &Value, problem: Option<&str>) {
        let accepted = schema.is_valid(request);
        if accepted == problem.is_none() {
            return;
        }
        let outcome = format!("{request} => {}", problem.unwrap_or("accepted"));
        let exception = BEYOND_THE_SCHEMA
            .iter()
            .find(|(_, refusal)| accepted && Regex::new(refusal).unwrap().is_match(&outcome));
        match exception {
            Some((rule, _)) => {
                self.needed.insert(rule);
            }
            None => self.disagreements.push(outcome.chars().take(400).collect()),
        }
    }
}

/// Requests from `fixtures/run-specs.jsonl`, whose outcomes `run_specs.rs` keeps current.
fn compare_recorded_requests(comparison: &mut Comparison) {
    let recorded =
        include_str!("fixtures/run-specs.jsonl").replace("$LONGEST", &"x".repeat(102_400));
    let run_spec = validator(document(), "RunSpec");
    let profile = validator(document(), "Profile");
    for line in recorded.lines() {
        let line: Value = serde_json::from_str(line).unwrap();
        let error = &line["outcome"]["error"];
        // Other kinds of errors belong to runs that were accepted.
        let problem = error["message"].as_str();
        let problem = problem.filter(|_| error["kind"] == ErrorKind::InvalidSpec.as_str());
        if let Some(request) = line.get("spec") {
            comparison.add(&run_spec, request, problem);
        } else if let Some(request) = line.get("profile") {
            comparison.add(&profile, request, problem);
        }
    }
}

/// Requests with one field each, at and beyond every limit that the schema states for it.
fn compare_limits(comparison: &mut Comparison) {
    let schema = validator(document(), "RunSpec");
    let mut compare = |request: Value| {
        let problem = RunSpec::decode(&request).err();
        comparison.add(&schema, &request, problem.as_deref());
    };
    for (name, field) in definition("RunSpec")["properties"].as_object().unwrap() {
        for value in values_around_limits(field) {
            let mut request = json!({"harness":"claude","prompt":"hi"});
            request[name] = value;
            compare(request);
        }
    }
    for (name, field) in definition("DockerSandbox")["properties"]
        .as_object()
        .unwrap()
    {
        for value in values_around_limits(field) {
            let mut request = json!({"harness":"claude","prompt":"hi","sandbox":{"kind":"docker"}});
            request["sandbox"][name] = value;
            compare(request);
        }
    }
}

/// Values of every type, plus the allowed values and both sides of each limit.
fn values_around_limits(schema: &Value) -> Vec<Value> {
    let mut values = vec![
        json!(null),
        json!(true),
        json!(false),
        json!(-1),
        json!(0),
        json!(1.5),
        json!(10.0),
        json!(""),
        json!(" "),
        json!("x"),
        json!("x\0"),
        json!([]),
        json!({}),
        json!({"x":"x"}),
        json!({"x":1}),
        json!({"x":"\0"}),
        json!({"":"x"}),
        json!({"x=":"x"}),
    ];
    for (keyword, limit) in schema.as_object().into_iter().flatten() {
        match keyword.as_str() {
            "$ref" => {
                let target = document();
                let target = target.pointer(&limit.as_str().unwrap()[1..]).unwrap();
                values.extend(values_around_limits(target));
            }
            "enum" => values.extend(limit.as_array().unwrap().iter().cloned()),
            "const" => values.push(limit.clone()),
            "anyOf" => values.extend(
                limit
                    .as_array()
                    .unwrap()
                    .iter()
                    .flat_map(values_around_limits),
            ),
            "minimum" | "maximum" => values.extend(match limit.as_i64() {
                Some(limit) => [json!(limit - 1), json!(limit), json!(limit + 1)],
                None => [0.99, 1.0, 1.01].map(|share| json!(limit.as_f64().unwrap() * share)),
            }),
            "maxLength" => {
                let length = limit.as_u64().unwrap() as usize;
                values.extend(["x", "é"].map(|text| json!(text.repeat(length))));
                values.push(json!("x".repeat(length + 1)));
            }
            "items" => {
                let examples = limit["examples"].as_array().cloned().unwrap_or_default();
                let entries = values_around_limits(limit).into_iter().chain(examples);
                values.extend(entries.map(|entry| json!([entry])));
            }
            "maxItems" => {
                let length = limit.as_u64().unwrap() as usize;
                let entry = &schema["items"]["examples"][0];
                values.extend([length, length + 1].map(|length| json!(vec![entry; length])));
            }
            _ => {}
        }
    }
    values
}

#[test]
fn the_schema_accepts_the_same_runs_as_the_core() {
    let mut comparison = Comparison::default();
    compare_recorded_requests(&mut comparison);
    compare_limits(&mut comparison);
    let disagreements = comparison.disagreements;
    assert!(disagreements.is_empty(), "{}", disagreements.join("\n"));
    let exceptions = BEYOND_THE_SCHEMA.iter().map(|(rule, _)| *rule).collect();
    assert_eq!(comparison.needed, exceptions, "remove obsolete exceptions");
}

/// What a request means once the core has applied its defaults. A field that this pattern does not name fails to
/// compile, so its default is considered here.
fn effective(request: &Value) -> String {
    let RunSpec {
        task,
        sandbox,
        bin,
        // Compared with `DEFAULT_RUN_TIME`, because an explicit limit is reported differently.
        time_limit: _,
        max_record_bytes,
        label,
    } = RunSpec::decode(request).unwrap();
    let sandbox = match sandbox {
        Sandbox::Host => "host".to_owned(),
        Sandbox::Docker { home, options } => {
            let DockerOptions {
                image,
                network,
                limits,
                allow_commits,
                mounts,
                docker_args,
            } = options;
            let flags = limits.flags();
            format!(
                "{home:?} {image} {network:?} {flags:?} {allow_commits} {mounts:?} {docker_args:?}"
            )
        }
    };
    let record_bytes = max_record_bytes.unwrap_or(RECORD_LIMIT);
    let event_bytes = event_buffer_bytes(request);
    format!("{task:?} {sandbox} {bin:?} {label:?} {record_bytes} {event_bytes}")
}

#[test]
fn stated_defaults_change_nothing() {
    let minimal = json!({"harness":"claude","prompt":"hi","sandbox":{"kind":"docker"}});
    let unchanged = effective(&minimal);
    let assert_default = |request: Value| assert_eq!(effective(&request), unchanged, "{request}");
    for (name, field) in definition("RunSpec")["properties"].as_object().unwrap() {
        if let Some(default) = field.get("default") {
            let mut request = minimal.clone();
            request[name] = default.clone();
            assert_default(request);
        }
    }
    for (name, field) in definition("DockerSandbox")["properties"]
        .as_object()
        .unwrap()
    {
        if let Some(default) = field.get("default") {
            let mut request = minimal.clone();
            request["sandbox"][name] = default.clone();
            assert_default(request);
        }
    }
    assert_default(json!({"harness":"claude","prompt":"hi"}));
    let time = &definition("RunSpec")["properties"]["timeoutMs"]["default"];
    assert_eq!(time.as_u64().unwrap() as u128, DEFAULT_RUN_TIME.as_millis());
}

/// A core process that receives one request at a time.
struct Core {
    process: Child,
    input: ChildStdin,
    replies: Lines<BufReader<ChildStdout>>,
}

impl Core {
    fn start() -> Self {
        let mut process = Command::new(env!("CARGO_BIN_EXE_hbridge"))
            .arg("rpc")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        Self {
            input: process.stdin.take().unwrap(),
            replies: BufReader::new(process.stdout.take().unwrap()).lines(),
            process,
        }
    }

    /// Every response to a request, the last of which finishes it.
    fn answers(&mut self, request: &Value) -> Vec<Value> {
        writeln!(self.input, "{request}").unwrap();
        let mut answers = Vec::new();
        loop {
            let line = self.replies.next().unwrap().unwrap();
            let answer: Value = serde_json::from_str(&line).unwrap();
            let event = answer.get("event");
            let finished = event.is_none_or(|event| event["type"] == "done");
            answers.push(answer);
            if finished {
                return answers;
            }
        }
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

#[test]
fn the_schema_accepts_the_same_records_as_the_core() {
    let run = json!({"harness":"claude","prompt":"hi","sandbox":false,"requireSubscription":false,
        "bin":"/nonexistent/hbridge-test-claude"});
    let load = json!({"paths":[]});
    let accepted = [
        json!({"version":1,"id":"info","method":"protocol.info"}),
        json!({"version":1,"id":-7,"method":"protocol.info","params":{},"later":true}),
        json!({"version":1,"id":"run","method":"run","params":{"spec":run,"stream":false}}),
        json!({"version":1,"id":"known","method":"cancel","params":{"runId":"run"}}),
        json!({"version":1,"id":"none","method":"cancel","params":{"runId":8}}),
        json!({"version":1,"id":"doctor","method":"doctor","params":{"harnesses":[]}}),
        json!({"version":1,"id":"load","method":"config.load","params":load}),
        json!({"version":1,"id":"text","method":"config.schema","params":{"source":"{}"}}),
        json!({"version":1,"id":"resolve","method":"config.resolve","params":{
            "config":{"defaults":{"harness":"codex"},"profiles":{"p":{"schema":"{}"}}},
            "profile":"p","overrides":{"prompt":"hi"}}}),
    ];
    let refused = [
        json!(null),
        json!([]),
        json!("text"),
        json!({}),
        json!({"id":"a","method":"protocol.info"}),
        json!({"version":2,"id":"a","method":"protocol.info"}),
        json!({"version":"1","id":"a","method":"protocol.info"}),
        json!({"version":1,"method":"protocol.info"}),
        json!({"version":1,"id":null,"method":"protocol.info"}),
        json!({"version":1,"id":1.5,"method":"protocol.info"}),
        json!({"version":1,"id":["a"],"method":"protocol.info"}),
        json!({"version":1,"id":"a"}),
        json!({"version":1,"id":"a","method":""}),
        json!({"version":1,"id":"a","method":7}),
        json!({"version":1,"id":"a","method":"protocol.schema"}),
        json!({"version":1,"id":"a","method":"protocol.info","params":null}),
        json!({"version":1,"id":"a","method":"protocol.info","params":[]}),
        json!({"version":1,"id":"a","method":"run","params":{"spec":run,"stream":"yes"}}),
        json!({"version":1,"id":"no params","method":"run"}),
        json!({"version":1,"id":"no spec","method":"run","params":{"stream":false}}),
        json!({"version":1,"id":"a","method":"doctor","params":{"harnesses":["gemini"]}}),
        json!({"version":1,"id":"a","method":"doctor","params":{"sandbox":true}}),
        json!({"version":1,"id":"a","method":"doctor","params":{"cwd":1}}),
        json!({"version":1,"id":"a","method":"worktree.remove","params":{"repo":"/"}}),
        json!({"version":1,"id":"a","method":"config.load","params":{"paths":[1]}}),
        json!({"version":1,"id":"a","method":"config.schema","params":{}}),
    ];
    let schema = validator(document(), "Request");
    let mut core = Core::start();
    for (requests, valid) in [(accepted.as_slice(), true), (refused.as_slice(), false)] {
        for request in requests {
            assert_eq!(schema.is_valid(request), valid, "schema: {request}");
            let answers = core.answers(request);
            assert_described("Response", &answers);
            let answer = answers.last().unwrap();
            let kind = &answer["event"]["result"]["error"]["kind"];
            let fulfilled = answer.get("error").is_none() && kind != "invalid_spec";
            assert_eq!(fulfilled, valid, "core: {request} => {answer}");
        }
    }
}

/// What the command line prints while a provider writes a recorded transcript.
fn replay(transcript: &Path, format: &[&str]) -> Vec<Value> {
    let harness = transcript.parent().unwrap().file_name().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let provider = dir.path().join("provider");
    std::fs::write(
        &provider,
        "#!/bin/sh\ncat >/dev/null; cat \"$TRANSCRIPT\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&provider, PermissionsExt::from_mode(0o755)).unwrap();
    let spec = json!({"harness":harness.to_str(),"prompt":"hi","sandbox":false,"bin":provider,
        "requireSubscription":false,"env":{"TRANSCRIPT":transcript}});
    let file = dir.path().join("spec.json");
    std::fs::write(&file, spec.to_string()).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_hbridge"))
        .args(["run", "--spec"])
        .arg(file)
        .args(format)
        .output()
        .unwrap();
    let lines = output.stdout.split(|byte| *byte == b'\n');
    lines
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_slice(line).unwrap())
        .collect()
}

#[test]
fn every_event_of_recorded_providers_is_described() {
    let recordings = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/providers");
    let mut seen = BTreeSet::new();
    for harness in Harness::NAMES {
        for entry in std::fs::read_dir(recordings.join(harness)).unwrap() {
            let transcript = entry.unwrap().path();
            if transcript.extension().is_none_or(|kind| kind != "jsonl") {
                continue;
            }
            let events = replay(&transcript, &["--format", "jsonl", "--raw"]);
            assert_described("Event", &events);
            assert_described("Event", &replay(&transcript, &["--format", "jsonl"]));
            let types = events
                .iter()
                .map(|event| event["type"].as_str().unwrap().to_owned());
            seen.extend(types);
        }
    }
    // `native.rs` checks records that the core does not know.
    seen.insert("unknown".into());
    let events = definition("Event");
    let described = events["oneOf"].as_array().unwrap().iter().map(|event| {
        let name = event["$ref"].as_str().unwrap().rsplit('/').next().unwrap();
        let event = &definition(name)["properties"]["type"]["const"];
        event.as_str().unwrap().to_owned()
    });
    assert_eq!(seen, described.collect());
}

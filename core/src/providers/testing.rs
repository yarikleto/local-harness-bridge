//! Requests and recorded output for the tests of provider modules.
use super::{Invocation, LoginStatus, Outcome, Parser};
use crate::problem::Problem;
use crate::run_spec::{Placement, Session, Task, testing};
use serde_json::{Value, json};
use std::path::Path;

pub fn request(spec: &Value) -> (Task, Placement) {
    let mut spec = spec.clone();
    // These tests resume sessions with readable names instead of UUIDs.
    let resumed = spec.as_object_mut().unwrap().remove("resume");
    let docker = json!({"kind":"docker"});
    let placement = testing::placement(spec.get("sandbox").cloned().unwrap_or(docker));
    let mut task = testing::spec(spec).task;
    if let Some(id) = resumed {
        task.session = Session::Resumed(id.as_str().unwrap().to_owned());
    }
    (task, placement)
}

pub fn invocation(spec: &Value, scratch: &Path) -> Result<Invocation, String> {
    let (task, placement) = request(spec);
    task.provider.invocation(&task, &placement, scratch)
}

pub fn login_problem(spec: &Value, code: i32, stdout: &str, stderr: &str) -> Option<Problem> {
    let (task, placement) = request(spec);
    let status = LoginStatus {
        code,
        stdout: stdout.into(),
        stderr: stderr.into(),
    };
    task.provider.login_problem(&placement, &status)
}

pub fn parser_for(harness: &str, mut spec: Value) -> Parser {
    spec["harness"] = json!(harness);
    Parser::new(&request(&spec).0)
}

/// Recorded files of one provider with this extension, as name and content.
pub fn fixtures(harness: &str, extension: &str) -> Vec<(String, String)> {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/providers")
        .join(harness);
    let paths = std::fs::read_dir(&directory);
    let paths = paths.unwrap_or_else(|error| panic!("{}: {error}", directory.display()));
    let paths = paths.map(|entry| entry.unwrap().path());
    let found: Vec<_> = paths
        .filter(|path| path.extension().is_some_and(|found| found == extension))
        .map(|path| {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            (name, std::fs::read_to_string(path).unwrap())
        })
        .collect();
    assert!(!found.is_empty(), "no recordings of {harness}");
    found
}

pub fn fixture(harness: &str, name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/providers")
        .join(harness)
        .join(name);
    std::fs::read_to_string(path).unwrap()
}

/// Events and outcome of a recorded run.
pub fn replay(harness: &str, name: &str, spec: Value) -> (Vec<Value>, Outcome) {
    let mut parser = parser_for(harness, spec);
    let events = fixture(harness, name)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .flat_map(|line| parser.parse_line(line))
        .collect();
    (events, parser.finish())
}

pub fn kind(result: &Outcome) -> &str {
    result
        .problem
        .as_ref()
        .map_or("", |problem| problem.kind.as_str())
}

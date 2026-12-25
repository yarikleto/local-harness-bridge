//! Codex, run as `codex exec --json` with one JSON record per line.
use super::records::{
    Progress, State, content, copy_field, copy_number, copy_string, error_event, number, text,
    unknown_event,
};
use super::{
    ALLOW_API_BILLING, Invocation, Login, LoginStatus, Outcome, Provider, RecordReader,
    RequiredOptions, SessionVariables, SignIn, StateDirectory, chosen, effort_level,
};
use crate::problem::{ErrorKind, Problem};
use crate::run_spec::{Harness, Permission, Placement, Session, Task};
use regex::Regex;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::OnceLock;

const NAME: &str = Harness::Codex.as_str();

pub(super) static PROVIDER: Provider = Provider {
    name: NAME,
    executable: "codex",
    bin_variable: "HBRIDGE_CODEX_BIN",
    state: StateDirectory {
        variable: "CODEX_HOME",
        name: ".codex",
    },
    key_variables: &["OPENAI_API_KEY", "OPENAI_BASE_URL", "CODEX_API_KEY"],
    session_variables: SessionVariables {
        names: &[],
        prefixes: &[],
    },
    login: Login {
        host_args: &["login"],
        container_args: &["login", "--device-auth"],
        status_args: &["login", "status"],
        status_problem,
        environment_problem,
        setup_token: None,
    },
    required_options: &[
        RequiredOptions {
            help_args: &["exec", "--help"],
            options: &[
                "--json",
                "--skip-git-repo-check",
                "--sandbox",
                "--model",
                "--cd",
                "--add-dir",
                "--ephemeral",
                "--output-schema",
                "--config",
                "--dangerously-bypass-approvals-and-sandbox",
                "--ignore-user-config",
                "--ignore-rules",
            ],
        },
        RequiredOptions {
            help_args: &["exec", "resume", "--help"],
            options: &["--json"],
        },
    ],
    // `prepare` pins the model provider instead, which the user's configuration could otherwise replace.
    billing_options: &[],
    prepare,
    reader: |task| Box::new(Reader::new(task)),
    missing_session: "no rollout found",
    stderr_problem,
};

fn prepare(task: &Task, placement: &Placement, scratch: &Path) -> Result<Invocation, String> {
    let sandboxed = matches!(placement, Placement::Docker(_));
    let resumed = task.session.resumed();
    let images = task
        .images
        .iter()
        .flat_map(|path| ["-i".to_owned(), path.clone()]);
    let mut env = HashMap::new();
    let mut args = vec!["exec".to_owned()];
    // `exec -i` accepts several values, so the following `--json` closes the list before `-`.
    if resumed.is_none() {
        args.extend(images.clone());
    }
    args.extend(["--json", "--skip-git-repo-check", "--color", "never"].map(str::to_owned));
    args.extend(task.extra_args.iter().cloned());
    args.extend(permission_args(task.permission, sandboxed).map(str::to_owned));
    if task.billing.requires_subscription {
        args.extend(["-c".to_owned(), "model_provider=\"openai\"".to_owned()]);
    }
    if task.permission == Permission::Edit && !sandboxed {
        let temporary = writable_temporary_directory(scratch)?;
        args.extend(["--add-dir".to_owned(), temporary.clone()]);
        env.insert("TMPDIR".to_owned(), temporary);
    }
    if let Some(model) = chosen(&task.model) {
        args.extend(["-m".to_owned(), model.to_owned()]);
    }
    if let Some(effort) = task.effort.map(effort_level) {
        args.extend([
            "-c".to_owned(),
            format!("model_reasoning_effort={}", json!(effort)),
        ]);
    }
    if let Some(cwd) = &task.workspaces.cwd {
        args.extend(["-C".to_owned(), cwd.clone()]);
    }
    for dir in &task.workspaces.add_dirs {
        args.extend(["--add-dir".to_owned(), dir.clone()]);
    }
    if let Some(system) = chosen(&task.system_prompt) {
        args.extend([
            "-c".to_owned(),
            format!("developer_instructions={}", json!(system)),
        ]);
    }
    if task.session == Session::Ephemeral {
        args.push("--ephemeral".to_owned());
    }
    if let Some(schema) = &task.schema {
        args.extend(["--output-schema".to_owned(), schema_file(schema, scratch)?]);
    }
    if let Some(resumed) = resumed {
        args.extend(["resume".to_owned(), resumed.to_owned()]);
        // The resume subcommand takes its own single-value `-i` for the prompt sent after resuming.
        args.extend(images);
    }
    // Reads the prompt from stdin.
    args.push("-".to_owned());
    Ok(Invocation {
        args,
        env,
        prompt: task.prompt.clone(),
    })
}

fn permission_args(permission: Permission, sandboxed: bool) -> impl Iterator<Item = &'static str> {
    let args: &[&str] = match permission {
        // The container takes the place of Codex's own sandbox.
        _ if sandboxed => &[
            "--dangerously-bypass-approvals-and-sandbox",
            "--ignore-user-config",
            "--ignore-rules",
        ],
        Permission::ReadOnly => &["-s", "read-only", "-c", "approval_policy=\"never\""],
        Permission::Edit => &[
            "-s",
            "workspace-write",
            "-c",
            "approval_policy=\"never\"",
            "-c",
            "sandbox_workspace_write.exclude_slash_tmp=true",
            "-c",
            "sandbox_workspace_write.exclude_tmpdir_env_var=true",
        ],
        Permission::Full => &["--dangerously-bypass-approvals-and-sandbox"],
    };
    args.iter().copied()
}

/// Codex's sandbox excludes the shared temporary directories, so an edit run gets its own.
fn writable_temporary_directory(scratch: &Path) -> Result<String, String> {
    let directory = scratch.join("tmp");
    std::fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
    Ok(directory.to_string_lossy().into_owned())
}

fn schema_file(schema: &Value, scratch: &Path) -> Result<String, String> {
    let path = scratch.join("output-schema.json");
    std::fs::write(&path, schema.to_string()).map_err(|error| error.to_string())?;
    Ok(path.to_string_lossy().into_owned())
}

fn status_problem(status: &LoginStatus, sign_in: &SignIn) -> Option<Problem> {
    let printed = status.text();
    let says = |expected: fn(&str) -> bool| {
        let mut lines = printed.lines();
        status.code == 0 && lines.any(|line| expected(&line.trim().to_ascii_lowercase()))
    };
    if says(|line| line.starts_with("logged in using chatgpt")) {
        return None;
    }
    if says(|line| line.starts_with("logged in using") && line.contains("api key")) {
        return Some(Problem::new(
            ErrorKind::Billing,
            format!(
                "codex is logged in with an API key, which bills the API; run `{}` with ChatGPT, or {ALLOW_API_BILLING}",
                sign_in.command
            ),
        ));
    }
    let printed = if printed.is_empty() {
        "no status output"
    } else {
        &printed
    };
    Some(Problem::new(
        ErrorKind::Auth,
        format!("codex is not logged in ({printed}); {}", sign_in.advice),
    ))
}

/// Codex prefers these keys to its login, and its status does not mention them.
fn environment_problem(env: &HashMap<String, String>) -> Option<Problem> {
    let key = ["CODEX_API_KEY", "OPENAI_API_KEY"]
        .into_iter()
        .find(|key| env.contains_key(*key))?;
    Some(Problem::new(
        ErrorKind::Billing,
        format!("{key} is set, so codex would bill the API instead of the ChatGPT login"),
    ))
}

fn stderr_problem(stderr: &str) -> Option<Problem> {
    const USAGE_ERRORS: [&str; 4] = [
        "error: the argument",
        "error: unexpected argument",
        "error: invalid value",
        "error: unrecognized subcommand",
    ];
    stderr.lines().map(str::trim).find_map(|line| {
        if line.contains("ChatGPT login is required, but an API key is currently being used") {
            return Some(Problem::new(
                ErrorKind::Billing,
                format!(
                    "{line} Codex deleted its stored login: run `codex login` again, and keep API keys out of the child env whenever forced_login_method=\"chatgpt\" is passed"
                ),
            ));
        }
        if line.contains("API key login is required, but ChatGPT is currently being used") {
            return Some(Problem::new(ErrorKind::Auth, line));
        }
        if line.contains("no rollout found for thread id") {
            return Some(Problem::new(
                ErrorKind::InvalidSpec,
                format!("cannot resume: {line}"),
            ));
        }
        USAGE_ERRORS
            .iter()
            .any(|prefix| line.starts_with(prefix))
            .then(|| Problem::new(ErrorKind::InvalidSpec, line))
    })
}

struct Reader {
    progress: Progress,
    /// The requested model, because Codex's own records name none.
    model: Option<String>,
    /// The answer must be JSON, which Codex delivers as text.
    structured_output: bool,
    answer: String,
    last_error_message: Option<String>,
    announced_calls: HashSet<String>,
}

impl RecordReader for Reader {
    fn read(&mut self, raw: &Value) -> Vec<Value> {
        match text(&raw["type"]).unwrap_or("") {
            "thread.started" => {
                self.progress.session_id = text(&raw["thread_id"]).map(str::to_owned);
                let mut event = json!({"type":"start", "harness":NAME, "raw":raw});
                copy_string(&mut event, "sessionId", &raw["thread_id"]);
                if let Some(model) = &self.model {
                    event["model"] = json!(model);
                }
                vec![event]
            }
            "turn.started" => vec![],
            "item.started" => {
                let Some(mut event) = tool_call(&raw["item"]) else {
                    return vec![unknown_event(raw)];
                };
                self.announced_calls
                    .insert(text(&event["id"]).unwrap_or("").to_owned());
                event["raw"] = raw.clone();
                vec![event]
            }
            "item.updated" if is_tool(&raw["item"]) => vec![],
            "item.completed" => self.completed_item(raw),
            "turn.completed" => {
                self.progress.state = State::Success;
                if !raw["usage"].is_object() {
                    return vec![];
                }
                let usage = usage(&raw["usage"]);
                self.progress.usage = Some(usage.clone());
                vec![json!({"type":"usage", "usage":usage, "raw":raw})]
            }
            "turn.failed" => {
                let Some(message) = text(&raw["error"]["message"]) else {
                    return self.progress.malformed_result(NAME, "error.message", raw);
                };
                let failure = api_problem(message);
                self.progress.state = State::Failure(failure.clone());
                if self.last_error_message.as_deref() == Some(message) {
                    vec![]
                } else {
                    vec![error_event(failure, raw)]
                }
            }
            "error" => {
                let message = text(&raw["message"]).unwrap_or("error");
                let failure = api_problem(message);
                self.last_error_message = Some(message.to_owned());
                self.progress.last_error = Some(failure.clone());
                vec![error_event(failure, raw)]
            }
            _ => vec![unknown_event(raw)],
        }
    }

    fn outcome(&self) -> Outcome {
        let mut outcome = self.progress.outcome(&self.answer, None);
        if self.structured_output && matches!(self.progress.state, State::Success) {
            match serde_json::from_str(&self.answer) {
                Ok(answer) => outcome.structured = Some(answer),
                Err(_) => {
                    outcome.problem = Some(Problem::new(
                        ErrorKind::Schema,
                        "final answer is not valid JSON",
                    ));
                }
            }
        }
        outcome
    }
}

impl Reader {
    fn new(task: &Task) -> Self {
        Self {
            progress: Progress::default(),
            model: chosen(&task.model).map(str::to_owned),
            structured_output: task.schema.is_some(),
            answer: String::new(),
            last_error_message: None,
            announced_calls: HashSet::new(),
        }
    }

    fn completed_item(&mut self, raw: &Value) -> Vec<Value> {
        let item = &raw["item"];
        match text(&item["type"]).unwrap_or("") {
            "agent_message" => {
                let value = text(&item["text"]).unwrap_or("");
                self.answer = value.to_owned();
                vec![json!({"type":"text", "text":value, "raw":raw})]
            }
            "reasoning" => {
                vec![
                    json!({"type":"reasoning", "text":text(&item["text"]).unwrap_or(""), "raw":raw}),
                ]
            }
            "error" => {
                let message = text(&item["message"]).unwrap_or("error");
                vec![error_event(Problem::reported(message), raw)]
            }
            _ => self.finished_tool(raw),
        }
    }

    fn finished_tool(&self, raw: &Value) -> Vec<Value> {
        let item = &raw["item"];
        let Some(mut call) = tool_call(item) else {
            return vec![unknown_event(raw)];
        };
        let id = text(&call["id"]).unwrap_or("").to_owned();
        let mut events = vec![];
        if !self.announced_calls.contains(&id) {
            call["raw"] = raw.clone();
            events.push(call);
        }
        let ToolResult { output, is_error } = tool_result(item);
        events.push(
            json!({"type":"tool_result", "id":id, "output":output, "isError":is_error, "raw":raw}),
        );
        events
    }
}

fn is_tool(item: &Value) -> bool {
    tool_call(item).is_some()
}

fn tool_call(item: &Value) -> Option<Value> {
    let id = text(&item["id"]).unwrap_or("");
    let mut event = json!({"type":"tool_call", "id":id});
    let mut input = json!({});
    match text(&item["type"]).unwrap_or("") {
        "command_execution" => {
            event["name"] = json!("shell");
            copy_field(&mut input, "command", item.get("command"));
        }
        "file_change" => {
            event["name"] = json!("apply_patch");
            copy_field(&mut input, "changes", item.get("changes"));
        }
        "mcp_tool_call" => {
            event["name"] = json!(format!(
                "{}.{}",
                text(&item["server"]).unwrap_or("mcp"),
                text(&item["tool"]).unwrap_or("tool")
            ));
            if let Some(value) = item.get("arguments") {
                event["input"] = value.clone();
            }
            return Some(event);
        }
        "web_search" => {
            event["name"] = json!("web_search");
            copy_field(&mut input, "query", item.get("query"));
        }
        _ => return None,
    }
    event["input"] = input;
    Some(event)
}

struct ToolResult {
    output: String,
    is_error: bool,
}

fn tool_result(item: &Value) -> ToolResult {
    let failed = item["status"] == "failed" || item["status"] == "declined";
    let (output, is_error) = match text(&item["type"]).unwrap_or("") {
        "command_execution" => (
            text(&item["aggregated_output"]).unwrap_or("").to_owned(),
            failed || number(&item["exit_code"]).is_some_and(|code| code != 0.0),
        ),
        "file_change" => (changed_files(&item["changes"]), failed),
        "mcp_tool_call" => {
            let failure = text(&item["error"]["message"]);
            let output = failure.map(str::to_owned).unwrap_or_else(|| {
                if item["result"]["content"].is_array() {
                    content(item["result"].get("content"))
                } else {
                    item["result"].to_string()
                }
            });
            (output, failed || failure.is_some())
        }
        _ => (text(&item["status"]).unwrap_or("").to_owned(), failed),
    };
    ToolResult { output, is_error }
}

fn changed_files(changes: &Value) -> String {
    let changes = changes.as_array().into_iter().flatten();
    let lines = changes.map(|change| {
        let kind = text(&change["kind"]).unwrap_or("update");
        let path = text(&change["path"]).unwrap_or("");
        format!("{kind} {path}").trim().to_owned()
    });
    lines.collect::<Vec<_>>().join("\n")
}

fn usage(source: &Value) -> Value {
    let mut usage = json!({});
    for (field, key) in [
        ("inputTokens", "input_tokens"),
        ("cachedInputTokens", "cached_input_tokens"),
        ("outputTokens", "output_tokens"),
        ("reasoningTokens", "reasoning_output_tokens"),
    ] {
        copy_number(&mut usage, field, &source[key]);
    }
    usage
}

/// Interprets an error message, which often is the JSON body of a response from the API.
fn api_problem(message: &str) -> Problem {
    const STRICT_SCHEMA_HINT: &str = "codex only accepts strict JSON schemas: every object needs \"additionalProperties\": false and must list all of its properties in \"required\"";
    static MODEL: OnceLock<Regex> = OnceLock::new();
    let body: Value = serde_json::from_str(message).unwrap_or(Value::Null);
    let api = &body["error"];
    let Some(message) = text(&api["message"]) else {
        return Problem::reported(message);
    };
    let param = text(&api["param"]).unwrap_or("");
    let status = number(&body["status"]).or_else(|| number(&api["status"]));
    if api["code"] == "invalid_json_schema" || param.starts_with("text.format") {
        return Problem::new(
            ErrorKind::Schema,
            format!("{message} ({STRICT_SCHEMA_HINT})"),
        );
    }
    let model = MODEL
        .get_or_init(|| Regex::new(r"(?i)\bmodel\b.*\b(?:not supported|does not exist)").unwrap());
    if param == "reasoning.effort" || param == "model" || model.is_match(message) {
        return Problem::new(ErrorKind::InvalidSpec, message);
    }
    if status == Some(401.0) || status == Some(403.0) {
        return Problem::new(ErrorKind::Auth, message);
    }
    if status == Some(429.0) {
        return Problem::new(ErrorKind::RateLimit, message);
    }
    Problem::reported(message)
}

#[cfg(test)]
mod tests {
    use crate::problem::ErrorKind;
    use crate::providers::testing::{fixture, invocation, kind, login_problem, parser_for, replay};
    use crate::run_spec::Harness;
    use serde_json::{Value, json};

    #[test]
    fn captured_reply_and_usage() {
        let (events, result) = replay("codex", "reply-ok.jsonl", json!({}));
        assert_eq!(result.text, "OK");
        assert_eq!(
            result.session_id.unwrap(),
            "00000000-0000-4000-8000-000000000259"
        );
        assert_eq!(result.usage.unwrap()["inputTokens"], 17329);
        assert!(events[0].get("auth").is_none());
        let start = |model: &str| {
            let (mut events, _) = replay("codex", "reply-ok.jsonl", json!({"model":model}));
            events.remove(0)
        };
        assert_eq!(start("chosen")["model"], "chosen");
        assert!(start("").get("model").is_none());
    }

    #[test]
    fn captured_tools_reasoning_and_structured_answers() {
        let (events, _) = replay("codex", "tool-call.jsonl", json!({}));
        assert!(events.iter().any(|event| event["type"] == "tool_call"));
        assert!(events.iter().any(|event| event["type"] == "tool_result"));
        let (_, result) = replay("codex", "schema-ok.jsonl", json!({"schema":{}}));
        assert_eq!(
            result.structured.unwrap(),
            json!({"answer":"four", "count":4})
        );
        let (events, result) = replay("codex", "reasoning.jsonl", json!({}));
        assert!(events.iter().any(|event| event["type"] == "reasoning"));
        assert_eq!(result.usage.unwrap()["reasoningTokens"], 42);
    }

    #[test]
    fn captured_errors_preserve_terminal_authority() {
        for (file, expected) in [
            ("model-invalid.jsonl", "invalid_spec"),
            ("effort-unsupported.jsonl", "invalid_spec"),
            ("api-key-invalid.jsonl", "auth"),
            ("schema-not-strict.jsonl", "schema"),
        ] {
            let (_, result) = replay("codex", file, json!({}));
            assert_eq!(kind(&result), expected, "{file}");
        }
        let (events, _) = replay("codex", "schema-not-strict.jsonl", json!({}));
        assert_eq!(
            events
                .iter()
                .filter(|event| event["type"] == "error")
                .count(),
            1
        );
        let (_, result) = replay("codex", "aborted-mid-command.jsonl", json!({}));
        assert!(!result.saw_terminal_event);
        assert!(result.problem.is_none());
    }

    #[test]
    fn malformed_failures_count_and_recovered_errors_do_not() {
        for terminal in [
            json!({"type":"turn.failed"}),
            json!({"type":"turn.failed","error":{"message":1}}),
        ] {
            let mut parser = parser_for("codex", json!({}));
            parser.parse_line(&terminal.to_string());
            assert_eq!(kind(&parser.finish()), "agent");
        }
        let mut parser = parser_for("codex", json!({}));
        parser.parse_line(r#"{"type":"error","message":"Reconnecting... 1/5 (timeout)"}"#);
        parser.parse_line(r#"{"type":"turn.completed"}"#);
        assert!(parser.finish().problem.is_none());
    }

    #[test]
    fn invocation_permission_and_resume_order() {
        let tmp = tempfile::tempdir().unwrap();
        let started = invocation(&json!({"harness":"codex","sandbox":false,"permission":"edit","effort":"minimal","resume":"session","schema":{"type":"object"}}), tmp.path()).unwrap();
        let args = started.args;
        assert_eq!(&args[args.len() - 3..], &["resume", "session", "-"]);
        assert!(args.contains(&"model_reasoning_effort=\"low\"".to_owned()));
        assert_eq!(
            started.env["TMPDIR"],
            tmp.path().join("tmp").to_string_lossy()
        );
        assert!(tmp.path().join("output-schema.json").exists());
        let docker = json!({"harness":"codex","permission":"read-only"});
        let args = invocation(&docker, tmp.path()).unwrap().args;
        assert!(args.contains(&"--dangerously-bypass-approvals-and-sandbox".to_owned()));
        assert!(args.contains(&"--ignore-user-config".to_owned()));
    }

    #[test]
    fn codex_args_include_images() {
        let tmp = tempfile::tempdir().unwrap();
        let images = ["/photos/b.png", "/photos/a.jpg", "/other/c.webp"];
        let spec = json!({"harness":"codex","prompt":"Describe it","sandbox":false,"permission":"read-only","images":images});
        let started = invocation(&spec, tmp.path()).unwrap();
        assert_eq!(started.prompt, "Describe it");
        let args = started.args;
        let attached: Vec<&str> = args
            .windows(2)
            .filter(|pair| pair[0] == "-i")
            .map(|pair| pair[1].as_str())
            .collect();
        assert_eq!(attached, images);
        // `exec -i` takes several values: a flag must close it so the stdin marker stays the prompt.
        let last = args.iter().rposition(|arg| arg == "/other/c.webp").unwrap();
        assert!(args[last + 1].starts_with("--"));
        assert_eq!(args.last().unwrap(), "-");
        let args = invocation(
            &json!({"harness":"codex","sandbox":false,"resume":"session","images":["/photos/a.png"]}),
            tmp.path(),
        )
        .unwrap()
        .args;
        assert_eq!(
            &args[args.len() - 5..],
            &["resume", "session", "-i", "/photos/a.png", "-"]
        );
        assert_eq!(args.iter().filter(|arg| *arg == "-i").count(), 1);
    }

    #[test]
    fn codex_output_schema_keeps_key_order() {
        let tmp = tempfile::tempdir().unwrap();
        let schema = r#"{"type":"object","required":["zeta","mike","alpha"],"properties":{"zeta":{"type":"string"},"mike":{"type":"string"},"alpha":{"type":"string"}}}"#;
        let spec: Value = serde_json::from_str(&format!(
            r#"{{"harness":"codex","sandbox":false,"schema":{schema}}}"#
        ))
        .unwrap();
        invocation(&spec, tmp.path()).unwrap();
        let written = std::fs::read_to_string(tmp.path().join("output-schema.json")).unwrap();
        assert_eq!(written, schema);
    }

    #[test]
    fn only_a_chatgpt_login_uses_the_subscription() {
        let host = json!({"harness":"codex","sandbox":false});
        let problem = |code: i32, stderr: &str| login_problem(&host, code, "", stderr);
        assert!(problem(0, "Logged in using ChatGPT").is_none());
        assert_eq!(
            problem(1, "Logged in using ChatGPT").unwrap().kind,
            ErrorKind::Auth
        );
        assert_eq!(
            problem(0, "Logged in using an API key - sk-***")
                .unwrap()
                .kind,
            ErrorKind::Billing
        );
    }

    #[test]
    fn captured_startup_errors_are_explained() {
        for (file, expected) in [
            ("resume-missing.stderr.txt", ErrorKind::InvalidSpec),
            ("forced-login-logout.stderr.txt", ErrorKind::Billing),
        ] {
            let stderr = fixture("codex", file);
            let problem = Harness::Codex.provider().exit_problem(&stderr);
            assert_eq!(problem.unwrap().kind, expected, "{file}");
        }
    }
}

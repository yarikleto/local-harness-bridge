//! Claude Code, run as `claude -p` with one JSON record per line.
use super::records::{
    Progress, State, content, copy_field, copy_number, copy_string, error_event, number, text,
    unknown_event,
};
use super::{
    ALLOW_API_BILLING, Invocation, Login, LoginStatus, Outcome, Provider, RecordReader,
    RequiredOptions, SessionVariables, SetupToken, SignIn, StateDirectory, chosen, effort_level,
};
use crate::problem::{ErrorKind, Problem};
use crate::run_spec::{Harness, Permission, Placement, Session, Task};
use regex::Regex;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::path::Path;
use std::sync::OnceLock;

const NAME: &str = Harness::Claude.as_str();
const SETTING_SOURCES: &str = "--setting-sources";
const MISSING_SESSION: &str = "No conversation found with session ID";

pub(super) static PROVIDER: Provider = Provider {
    name: NAME,
    executable: "claude",
    bin_variable: "HBRIDGE_CLAUDE_BIN",
    state: StateDirectory {
        variable: "CLAUDE_CONFIG_DIR",
        name: ".claude",
    },
    key_variables: &[
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "ANTHROPIC_BASE_URL",
    ],
    session_variables: SessionVariables {
        names: &["CLAUDECODE", "CLAUDE_PID", "CLAUDE_EFFORT"],
        prefixes: &["CLAUDE_CODE_", "CLAUDE_AGENT_SDK_"],
    },
    login: Login {
        host_args: &["auth", "login"],
        container_args: &["auth", "login"],
        status_args: &["auth", "status", "--json"],
        status_problem,
        // The status already takes keys into account.
        environment_problem: |_| None,
        setup_token: Some(SetupToken {
            variable: "CLAUDE_CODE_OAUTH_TOKEN",
            is_shown: shows_token,
            is_absent: shows_no_token,
        }),
    },
    required_options: &[RequiredOptions {
        help_args: &["--help"],
        options: &[
            "--print",
            "--output-format",
            "--input-format",
            "--verbose",
            "--permission-mode",
            "--permission-prompts",
            "--tools",
            "--disallowedTools",
            "--strict-mcp-config",
            "--setting-sources",
            "--model",
            "--effort",
            "--add-dir",
            "--append-system-prompt",
            "--resume",
            "--no-session-persistence",
            "--json-schema",
        ],
    }],
    // Settings can name keys, key helpers, and endpoints, and `--bare` never reads the subscription login.
    billing_options: &["--settings", SETTING_SOURCES, "--bare"],
    prepare,
    reader: |_| Box::new(Reader::default()),
    missing_session: MISSING_SESSION,
    stderr_problem,
};

fn prepare(task: &Task, placement: &Placement, _scratch: &Path) -> Result<Invocation, String> {
    let sandboxed = matches!(placement, Placement::Docker(_));
    let mut args: Vec<String> = [
        "-p",
        "--output-format",
        "stream-json",
        "--verbose",
        "--input-format",
        "text",
    ]
    .map(str::to_owned)
    .to_vec();
    args.extend(task.extra_args.iter().cloned());
    args.extend(permission_args(task.permission, sandboxed).map(str::to_owned));
    // A repository's own settings can run hooks, so they are never loaded implicitly. A container's
    // home can be shared between projects, so settings found there are not trusted either.
    if !chooses_settings(&task.extra_args) {
        let sources = if sandboxed { "" } else { "user" };
        args.push(format!("{SETTING_SOURCES}={sources}"));
    }
    if sandboxed && task.permission != Permission::ReadOnly {
        args.push("--strict-mcp-config".to_owned());
    }
    for (flag, value) in [
        ("--model", chosen(&task.model)),
        ("--effort", task.effort.map(effort_level)),
        ("--append-system-prompt", chosen(&task.system_prompt)),
        ("--resume", task.session.resumed()),
    ] {
        if let Some(value) = value {
            args.push(format!("{flag}={value}"));
        }
    }
    // Read-only Claude reads only allowed directories; the prompt names the images themselves.
    let images = image_directories(&task.images);
    // Keep directory options separate even when a value starts with '-'.
    for dir in task.workspaces.add_dirs.iter().chain(&images) {
        args.push(format!("--add-dir={dir}"));
    }
    if task.session == Session::Ephemeral {
        args.push("--no-session-persistence".to_owned());
    }
    if let Some(schema) = &task.schema {
        args.push(format!("--json-schema={schema}"));
    }
    Ok(Invocation {
        args,
        env: HashMap::new(),
        prompt: prompt(task),
    })
}

fn permission_args(permission: Permission, sandboxed: bool) -> impl Iterator<Item = &'static str> {
    let args: &[&str] = match permission {
        Permission::ReadOnly => &[
            "--permission-mode",
            "dontAsk",
            "--permission-prompts",
            "none",
            "--tools=Read,Bash,WebFetch,WebSearch",
            "--disallowedTools=Write,Edit,NotebookEdit",
            "--strict-mcp-config",
        ],
        Permission::Edit if !sandboxed => &[
            "--permission-mode",
            "acceptEdits",
            "--permission-prompts",
            "none",
        ],
        Permission::Edit | Permission::Full => &[
            "--permission-mode",
            "bypassPermissions",
            "--permission-prompts",
            "none",
        ],
    };
    args.iter().copied()
}

fn chooses_settings(extra_args: &[String]) -> bool {
    extra_args
        .iter()
        .any(|arg| arg.split('=').next() == Some(SETTING_SOURCES))
}

/// Parent directories of the attached images, each once, in first-seen order.
fn image_directories(images: &[String]) -> Vec<String> {
    let mut directories: Vec<String> = Vec::new();
    for path in images {
        let Some(parent) = Path::new(path).parent() else {
            continue;
        };
        let parent = parent.to_string_lossy().into_owned();
        if !directories.contains(&parent) {
            directories.push(parent);
        }
    }
    directories
}

/// Claude has no option for images, so the prompt names them for its Read tool.
fn prompt(task: &Task) -> String {
    let Task { prompt, images, .. } = task;
    if images.is_empty() {
        return prompt.clone();
    }
    format!(
        "{prompt}\n\nAttached images (open each with your Read tool): {}",
        images.join(", ")
    )
}

/// The answer to a status query, or `None` if it is not one.
fn login_answer(status: &LoginStatus) -> Option<Value> {
    let answer: Value = serde_json::from_str(&status.stdout).ok()?;
    answer["loggedIn"].is_boolean().then_some(answer)
}

fn status_problem(status: &LoginStatus, sign_in: &SignIn) -> Option<Problem> {
    let Some(answer) = login_answer(status) else {
        let printed = status.text();
        let printed = if printed.is_empty() {
            "no output"
        } else {
            &printed
        };
        return Some(Problem::new(
            ErrorKind::Auth,
            format!("could not read `claude auth status`: {printed}"),
        ));
    };
    if status.code != 0 || answer["loggedIn"] != true {
        return Some(Problem::new(
            ErrorKind::Auth,
            format!("claude is not logged in; {}", sign_in.advice),
        ));
    }
    let method = text(&answer["authMethod"]).unwrap_or("unknown");
    if method == "claude.ai" {
        return None;
    }
    let provider = answer
        .get("apiProvider")
        .map(|value| {
            text(value)
                .map(str::to_owned)
                .unwrap_or_else(|| value.to_string())
        })
        .unwrap_or_else(|| "undefined".to_owned());
    Some(Problem::new(
        ErrorKind::Billing,
        format!(
            "claude would bill {method} via {provider}, not a claude.ai subscription; run `{}`, or {ALLOW_API_BILLING}",
            sign_in.command
        ),
    ))
}

const TOKEN_LOGIN: &str = "oauth_token";

fn shows_token(status: &LoginStatus) -> bool {
    status.code == 0
        && login_answer(status)
            .is_some_and(|answer| answer["loggedIn"] == true && answer["authMethod"] == TOKEN_LOGIN)
}

/// Claude exits with an error when it is logged out, which is a valid answer here.
fn shows_no_token(status: &LoginStatus) -> bool {
    login_answer(status).is_some_and(|answer| {
        (status.code == 0 || answer["loggedIn"] == false) && answer["authMethod"] != TOKEN_LOGIN
    })
}

fn stderr_problem(stderr: &str) -> Option<Problem> {
    static USAGE: OnceLock<Regex> = OnceLock::new();
    let usage = USAGE.get_or_init(|| {
        Regex::new(r"^error: (?:unknown option|option '[^']*' argument|too many arguments)")
            .unwrap()
    });
    let line = stderr.lines().find(|line| usage.is_match(line))?;
    Some(Problem::new(ErrorKind::InvalidSpec, line.trim()))
}

#[derive(Default)]
struct Reader {
    progress: Progress,
    /// The answer in the final record.
    answer: Option<String>,
    last_assistant_text: String,
    structured: Option<Value>,
}

impl RecordReader for Reader {
    fn read(&mut self, raw: &Value) -> Vec<Value> {
        if self.progress.session_id.is_none() {
            self.progress.session_id = text(&raw["session_id"]).map(str::to_owned);
        }
        match text(&raw["type"]).unwrap_or("") {
            "system" => system(raw),
            "assistant" => self.assistant(raw),
            "user" => tool_results(raw),
            "rate_limit_event" => rate_limit(raw),
            "result" => self.result(raw),
            _ => vec![unknown_event(raw)],
        }
    }

    fn outcome(&self) -> Outcome {
        self.progress
            .outcome(self.answer(), self.structured.clone())
    }
}

impl Reader {
    fn answer(&self) -> &str {
        self.answer.as_deref().unwrap_or(&self.last_assistant_text)
    }

    fn assistant(&mut self, raw: &Value) -> Vec<Value> {
        let blocks = raw["message"]["content"]
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        if let Some(code) = text(&raw["error"]).filter(|code| !code.is_empty()) {
            let failure = assistant_error(code, blocks);
            self.progress.last_error = Some(failure.clone());
            return vec![error_event(failure, raw)];
        }
        let main = raw.get("parent_tool_use_id").is_none_or(Value::is_null);
        let mut events = vec![];
        let mut unhandled = false;
        for block in blocks {
            match text(&block["type"]).unwrap_or("") {
                "text" => {
                    if let Some(value) = text(&block["text"]) {
                        if main {
                            self.last_assistant_text = value.to_owned();
                        }
                        events.push(json!({"type":"text", "text":value, "raw":raw}));
                    }
                }
                "thinking" => {
                    if let Some(value) =
                        text(&block["thinking"]).filter(|value| !value.trim().is_empty())
                    {
                        events.push(json!({"type":"reasoning", "text":value, "raw":raw}));
                    }
                }
                "redacted_thinking" => (),
                "tool_use" => {
                    let mut event = json!({"type":"tool_call", "id":text(&block["id"]).unwrap_or(""), "name":text(&block["name"]).unwrap_or(""), "raw":raw});
                    copy_field(&mut event, "input", block.get("input"));
                    events.push(event);
                }
                _ => unhandled = true,
            }
        }
        if unhandled {
            events.push(unknown_event(raw));
        }
        events
    }

    fn result(&mut self, raw: &Value) -> Vec<Value> {
        if !raw["is_error"].is_boolean() {
            return self.progress.malformed_result(NAME, "is_error", raw);
        }
        if !text(&raw["subtype"]).is_some_and(|value| !value.is_empty()) {
            return self.progress.malformed_result(NAME, "subtype", raw);
        }
        if raw.get("result").is_some_and(|value| !value.is_string()) {
            return self.progress.malformed_result(NAME, "result", raw);
        }
        if let Some(session) = text(&raw["session_id"]) {
            self.progress.session_id = Some(session.to_owned());
        }
        self.answer = text(&raw["result"]).map(str::to_owned);
        if let Some(value) = raw
            .get("structured_output")
            .filter(|value| !value.is_null())
        {
            self.structured = Some(value.clone());
        }
        if raw["usage"].is_object() {
            self.progress.usage = Some(usage(raw));
        }
        let mut events = vec![];
        if let Some(usage) = &self.progress.usage {
            events.push(json!({"type":"usage", "usage":usage, "raw":raw}));
        }
        if raw["is_error"] == false {
            self.progress.last_error = None;
        } else if self.progress.last_error.is_none() {
            let failure = self.result_error(raw);
            self.progress.last_error = Some(failure.clone());
            events.push(error_event(failure, raw));
        }
        self.progress.state = self
            .progress
            .last_error
            .clone()
            .map_or(State::Success, State::Failure);
        events
    }

    /// Describes a failed result that no earlier record explained.
    fn result_error(&self, raw: &Value) -> Problem {
        let subtype = text(&raw["subtype"]).unwrap_or("an error");
        let reported = raw["errors"]
            .as_array()
            .map(|values| {
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default();
        let answer = self.answer();
        let message = if !answer.is_empty() {
            answer.to_owned()
        } else if !reported.is_empty() {
            reported.clone()
        } else {
            format!("claude reported {subtype}")
        };
        if number(&raw["api_error_status"]) == Some(429.0) {
            Problem::new(ErrorKind::RateLimit, message)
        } else if reported.starts_with(MISSING_SESSION) {
            Problem::new(ErrorKind::InvalidSpec, message)
        } else if subtype == "error_max_structured_output_retries" {
            Problem::new(ErrorKind::Schema, message)
        } else {
            Problem::reported(&message)
        }
    }
}

fn system(raw: &Value) -> Vec<Value> {
    match text(&raw["subtype"]).unwrap_or("") {
        "init" => {
            let mut event = json!({"type":"start", "harness":NAME, "raw":raw});
            copy_string(&mut event, "sessionId", &raw["session_id"]);
            copy_string(&mut event, "model", &raw["model"]);
            if let Some(source) = text(&raw["apiKeySource"]) {
                event["auth"] = json!(if source == "none" {
                    "subscription"
                } else {
                    "api-key"
                });
            }
            vec![event]
        }
        "hook_started" | "hook_response" | "commands_changed" | "thinking_tokens"
        | "permission_denied" => vec![],
        _ => vec![unknown_event(raw)],
    }
}

fn tool_results(raw: &Value) -> Vec<Value> {
    let blocks = &raw["message"]["content"];
    if blocks.is_string() {
        return vec![];
    }
    let Some(blocks) = blocks.as_array() else {
        return vec![unknown_event(raw)];
    };
    let mut events = vec![];
    let mut unhandled = false;
    for block in blocks {
        if block["type"] == "tool_result" {
            events.push(json!({"type":"tool_result", "id":text(&block["tool_use_id"]).unwrap_or(""), "output":content(block.get("content")), "isError":block["is_error"] == true, "raw":raw}));
        } else if block["type"] != "text" {
            unhandled = true;
        }
    }
    if unhandled {
        events.push(unknown_event(raw));
    }
    events
}

fn rate_limit(raw: &Value) -> Vec<Value> {
    let info = &raw["rate_limit_info"];
    if !info.is_object() {
        return vec![unknown_event(raw)];
    }
    let mut utilization = Map::new();
    if let Some(windows) = info["unifiedWindows"].as_object() {
        for (window, value) in windows {
            if number(&value["utilization"]).is_some() {
                utilization.insert(window.clone(), value["utilization"].clone());
            }
        }
    }
    let mut normalized =
        json!({"status":text(&info["status"]).unwrap_or("unknown"), "utilization":utilization});
    copy_number(&mut normalized, "resetsAt", &info["resetsAt"]);
    vec![json!({"type":"rate_limit", "info":normalized, "raw":raw})]
}

fn assistant_error(code: &str, blocks: &[Value]) -> Problem {
    let message: String = blocks
        .iter()
        .filter_map(|block| text(&block["text"]))
        .collect();
    let described = if message.is_empty() { code } else { &message };
    let kind = match code {
        "authentication_failed" | "oauth_org_not_allowed" => ErrorKind::Auth,
        "rate_limit" => ErrorKind::RateLimit,
        "model_not_found" => ErrorKind::InvalidSpec,
        // An unknown code is not evidence of a kind; only the text is.
        _ => {
            return Problem::recognize(&message)
                .unwrap_or_else(|| Problem::new(ErrorKind::Agent, described));
        }
    };
    Problem::new(kind, described)
}

/// Claude counts cached input separately from the rest.
fn usage(raw: &Value) -> Value {
    let source = &raw["usage"];
    let input = number(&source["input_tokens"]).unwrap_or(0.0)
        + number(&source["cache_creation_input_tokens"]).unwrap_or(0.0)
        + number(&source["cache_read_input_tokens"]).unwrap_or(0.0);
    let cached = number(&source["cache_read_input_tokens"]).unwrap_or(0.0);
    let mut usage = json!({"inputTokens":input, "cachedInputTokens":cached});
    copy_number(&mut usage, "outputTokens", &source["output_tokens"]);
    copy_number(
        &mut usage,
        "reasoningTokens",
        &source["output_tokens_details"]["thinking_tokens"],
    );
    copy_number(&mut usage, "costUsd", &raw["total_cost_usd"]);
    usage
}

#[cfg(test)]
mod tests {
    use crate::problem::ErrorKind;
    use crate::providers::testing::{invocation, kind, login_problem, parser_for, replay};
    use serde_json::{Value, json};

    #[test]
    fn captured_reply_and_usage() {
        let (events, result) = replay("claude", "reply-ok.jsonl", json!({}));
        assert_eq!(result.text, "OK");
        assert!(result.saw_terminal_event);
        assert!(result.problem.is_none());
        assert_eq!(events[0]["auth"], "subscription");
        assert!(result.usage.unwrap()["inputTokens"].as_f64().unwrap() > 0.0);
    }

    #[test]
    fn captured_tools_and_structured_answers() {
        let (events, _) = replay("claude", "tool-call.jsonl", json!({}));
        assert!(events.iter().any(|event| event["type"] == "tool_call"));
        assert!(events.iter().any(|event| event["type"] == "tool_result"));
        let (_, result) = replay("claude", "schema.jsonl", json!({"schema":{}}));
        assert!(result.structured.is_some());
    }

    #[test]
    fn captured_errors_preserve_terminal_authority() {
        for (file, expected) in [
            ("auth-expired.jsonl", "auth"),
            ("error-model-not-found.jsonl", "invalid_spec"),
            ("error-resume-not-found.jsonl", "invalid_spec"),
        ] {
            let (_, result) = replay("claude", file, json!({}));
            assert_eq!(kind(&result), expected, "{file}");
        }
    }

    #[test]
    fn malformed_results_fail_and_missing_answers_use_the_last_text() {
        for terminal in [
            json!({"type":"result","subtype":"success"}),
            json!({"type":"result","subtype":"success","is_error":"false"}),
            json!({"type":"result","subtype":"","is_error":false}),
            json!({"type":"result","subtype":"success","is_error":false,"result":{}}),
        ] {
            let mut parser = parser_for("claude", json!({}));
            assert_eq!(parser.parse_line(&terminal.to_string())[0]["type"], "error");
            assert_eq!(kind(&parser.finish()), "agent");
            assert!(parser.finish().saw_terminal_event);
        }
        let mut parser = parser_for("claude", json!({}));
        parser.parse_line(
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"fallback"}]}}"#,
        );
        parser.parse_line(r#"{"type":"result","subtype":"success","is_error":false}"#);
        assert_eq!(parser.finish().text, "fallback");
        parser.parse_line(r#"{"type":"result","subtype":"success","is_error":false,"result":""}"#);
        assert_eq!(parser.finish().text, "");
    }

    #[test]
    fn an_error_code_without_text_is_only_an_agent_error() {
        // The code matches the wording of login failures, but nobody wrote it as an explanation.
        let record =
            json!({"type":"assistant","error":"oauth_service_down","message":{"content":[]}});
        let mut parser = parser_for("claude", json!({}));
        let events = parser.parse_line(&record.to_string());
        let error = json!({"kind":"agent","message":"oauth_service_down"});
        assert_eq!(events[0]["error"], error);
    }

    #[test]
    fn option_values_cannot_become_options_or_change_billing() {
        let tmp = tempfile::tempdir().unwrap();
        let args = invocation(&json!({"harness":"claude","sandbox":false,"permission":"read-only","systemPrompt":"-flag","model":"-model"}), tmp.path()).unwrap().args;
        assert!(args.contains(&"--append-system-prompt=-flag".to_owned()));
        assert!(args.contains(&"--model=-model".to_owned()));
        assert!(args.contains(&"--strict-mcp-config".to_owned()));
        assert!(
            invocation(
                &json!({"harness":"claude","extraArgs":["--settings=other"]}),
                tmp.path()
            )
            .is_err()
        );
    }

    #[test]
    fn billing_advice_is_enough_for_requests_that_require_a_subscription() {
        let tmp = tempfile::tempdir().unwrap();
        let start = |billing: Value| {
            let mut spec = billing;
            spec["harness"] = json!("claude");
            spec["extraArgs"] = json!(["--bare"]);
            invocation(&spec, tmp.path())
        };
        let advice = "set allowApiKeys without requireSubscription";
        for refused in [
            json!({}),
            json!({"requireSubscription":true}),
            json!({"requireSubscription":true,"allowApiKeys":true}),
        ] {
            let problem = start(refused).err().unwrap();
            assert!(problem.contains(advice), "{problem}");
        }
        assert!(start(json!({"allowApiKeys":true})).is_ok());
        let host = json!({"harness":"claude","sandbox":false});
        let billed = login_problem(&host, 0, r#"{"loggedIn":true,"authMethod":"api_key"}"#, "");
        assert!(billed.unwrap().message.ends_with(advice));
    }

    #[test]
    fn claude_never_loads_repository_or_shared_container_settings() {
        let tmp = tempfile::tempdir().unwrap();
        let sources = |spec: Value| -> Vec<String> {
            let args = invocation(&spec, tmp.path()).unwrap().args;
            args.into_iter()
                .filter(|arg| arg.starts_with("--setting-sources"))
                .collect()
        };
        for paid in [false, true] {
            let host = json!({"harness":"claude","sandbox":false,"allowApiKeys":paid});
            assert_eq!(sources(host), ["--setting-sources=user"]);
            let docker = json!({"harness":"claude","permission":"edit","allowApiKeys":paid});
            assert_eq!(sources(docker), ["--setting-sources="]);
        }
        let chosen = json!({"harness":"claude","allowApiKeys":true,"extraArgs":["--setting-sources=project"]});
        assert_eq!(sources(chosen), ["--setting-sources=project"]);
        let edit = json!({"harness":"claude","permission":"edit"});
        let args = invocation(&edit, tmp.path()).unwrap().args;
        assert!(args.contains(&"--strict-mcp-config".to_owned()));
    }

    #[test]
    fn claude_prompt_lists_images_and_adds_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let spec = json!({
            "harness":"claude","prompt":"Describe them","sandbox":false,"addDirs":["/work"],
            "images":["/photos/a.png","/other/b.webp","/photos/c.jpg"]
        });
        let started = invocation(&spec, tmp.path()).unwrap();
        let args = started.args;
        let dirs: Vec<&str> = args
            .iter()
            .filter_map(|arg| arg.strip_prefix("--add-dir="))
            .collect();
        assert_eq!(dirs, ["/work", "/photos", "/other"]);
        assert!(!args.iter().any(|arg| arg == "-i" || arg.contains("a.png")));
        assert_eq!(
            started.prompt,
            "Describe them\n\nAttached images (open each with your Read tool): /photos/a.png, /other/b.webp, /photos/c.jpg"
        );
        let plain = json!({"harness":"claude","prompt":"Describe them"});
        assert_eq!(
            invocation(&plain, tmp.path()).unwrap().prompt,
            "Describe them"
        );
    }

    #[test]
    fn only_a_claude_ai_login_uses_the_subscription() {
        let host = json!({"harness":"claude","sandbox":false});
        let problem = |stdout: &str| login_problem(&host, 0, stdout, "");
        assert!(problem(r#"{"loggedIn":true,"authMethod":"claude.ai"}"#).is_none());
        assert_eq!(problem("{}").unwrap().kind, ErrorKind::Auth);
        assert_eq!(
            problem(r#"{"loggedIn":true,"authMethod":"api_key"}"#)
                .unwrap()
                .kind,
            ErrorKind::Billing
        );
    }
}

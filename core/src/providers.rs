//! Provider invocation and normalized stream parsing. The public boundary is JSON.
use regex::Regex;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::OnceLock;

fn error(kind: &str, message: impl Into<String>) -> Value {
    json!({"kind": kind, "message": message.into()})
}

fn text(value: &Value) -> Option<&str> {
    value.as_str()
}

fn number(value: &Value) -> Option<f64> {
    value.as_f64().filter(|value| value.is_finite())
}

fn copy_field(target: &mut Value, name: &str, value: Option<&Value>) {
    if let Some(value) = value {
        target[name] = value.clone();
    }
}

fn copy_string(target: &mut Value, name: &str, value: &Value) {
    if value.is_string() {
        target[name] = value.clone();
    }
}

fn copy_number(target: &mut Value, name: &str, value: &Value) {
    if number(value).is_some() {
        target[name] = value.clone();
    }
}

fn content(value: Option<&Value>) -> String {
    match value {
        None => String::new(),
        Some(Value::String(value)) => value.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .map(|block| {
                text(&block["text"])
                    .map(str::to_owned)
                    .unwrap_or_else(|| block.to_string())
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Some(value) => value.to_string(),
    }
}

pub fn classify_message(message: &str) -> Option<Value> {
    static AUTH: OnceLock<Regex> = OnceLock::new();
    static RATE: OnceLock<Regex> = OnceLock::new();
    let message = message.trim();
    if message.is_empty() {
        return None;
    }
    if AUTH.get_or_init(|| Regex::new(r"(?i)not logged in|log ?in again|unauthori[sz]ed|\b401\b|authenticat|oauth|invalid api key|token (?:has )?expired").unwrap()).is_match(message) {
        return Some(error("auth", message));
    }
    if RATE
        .get_or_init(|| {
            Regex::new(r"(?i)rate.?limit|\b429\b|usage limit|quota|too many requests").unwrap()
        })
        .is_match(message)
    {
        return Some(error("rate_limit", message));
    }
    None
}

/// Provider-specific errors printed before a protocol stream starts.
pub fn classify_failure(harness: &str, stderr: &str) -> Option<Value> {
    if harness == "codex" {
        for line in stderr.lines() {
            let line = line.trim();
            if line.contains("ChatGPT login is required, but an API key is currently being used") {
                return Some(error(
                    "billing",
                    format!(
                        "{line} Codex deleted its stored login: run `codex login` again, and keep API keys out of the child env whenever forced_login_method=\"chatgpt\" is passed"
                    ),
                ));
            }
            if line.contains("API key login is required, but ChatGPT is currently being used") {
                return Some(error("auth", line));
            }
            if line.contains("no rollout found for thread id") {
                return Some(error("invalid_spec", format!("cannot resume: {line}")));
            }
            if [
                "error: the argument",
                "error: unexpected argument",
                "error: invalid value",
                "error: unrecognized subcommand",
            ]
            .iter()
            .any(|prefix| line.starts_with(prefix))
            {
                return Some(error("invalid_spec", line));
            }
        }
    } else {
        static USAGE: OnceLock<Regex> = OnceLock::new();
        let usage = USAGE.get_or_init(|| {
            Regex::new(r"^error: (?:unknown option|option '[^']*' argument|too many arguments)")
                .unwrap()
        });
        if let Some(line) = stderr.lines().find(|line| usage.is_match(line)) {
            return Some(error("invalid_spec", line.trim()));
        }
    }
    classify_message(stderr)
}

pub fn status_args(harness: &str) -> Vec<String> {
    let args = if harness == "claude" {
        vec!["auth", "status", "--json"]
    } else {
        vec!["login", "status"]
    };
    args.into_iter().map(str::to_owned).collect()
}

/// Interprets subscription eligibility. Environment overrides are checked by the runner.
/// A Claude oauth_token requires a separate status check without its setup-token env var.
pub fn login_problem(harness: &str, code: i32, stdout: &str, stderr: &str) -> Option<Value> {
    let combined = format!("{stdout}\n{stderr}");
    let combined = combined.trim();
    if harness == "codex" {
        let lines: Vec<_> = combined.lines().map(str::trim).collect();
        if code == 0
            && lines.iter().any(|line| {
                line.to_ascii_lowercase()
                    .starts_with("logged in using chatgpt")
            })
        {
            return None;
        }
        if code == 0
            && lines.iter().any(|line| {
                line.to_ascii_lowercase().starts_with("logged in using")
                    && line.to_ascii_lowercase().contains("api key")
            })
        {
            return Some(error(
                "billing",
                "codex is logged in with an API key, which bills the API; run `codex login` with ChatGPT or set allowApiKeys",
            ));
        }
        return Some(error(
            "auth",
            format!(
                "codex is not logged in ({}); run `codex login`",
                if combined.is_empty() {
                    "no status output"
                } else {
                    combined
                }
            ),
        ));
    }
    let status = serde_json::from_str::<Value>(stdout).ok();
    let Some(status) = status.filter(|value| value.is_object() && value["loggedIn"].is_boolean())
    else {
        return Some(error(
            "auth",
            format!(
                "could not read `claude auth status`: {}",
                if combined.is_empty() {
                    "no output"
                } else {
                    combined
                }
            ),
        ));
    };
    if code != 0 || status["loggedIn"] != true {
        return Some(error(
            "auth",
            "claude is not logged in; run `claude auth login`",
        ));
    }
    let method = text(&status["authMethod"]).unwrap_or("unknown");
    if method == "claude.ai" {
        return None;
    }
    let provider = status
        .get("apiProvider")
        .map(|value| {
            text(value)
                .map(str::to_owned)
                .unwrap_or_else(|| value.to_string())
        })
        .unwrap_or_else(|| "undefined".to_owned());
    Some(error(
        "billing",
        format!(
            "claude would bill {method} via {provider}, not a claude.ai subscription; run `claude auth login` or set allowApiKeys"
        ),
    ))
}

fn image_paths(spec: &Value) -> Vec<&str> {
    spec["images"]
        .as_array()
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

/// Parent directories of the attached images, each once, in first-seen order.
fn image_directories(spec: &Value) -> Vec<String> {
    let mut directories: Vec<String> = Vec::new();
    for path in image_paths(spec) {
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

/// The prompt text written to the provider's stdin. Claude has no image flag, so attached
/// images are named in the prompt for its Read tool; Codex receives them as `-i` arguments.
pub fn prompt(spec: &Value) -> String {
    let prompt = text(&spec["prompt"]).unwrap_or_default();
    let images = image_paths(spec);
    if spec["harness"] != "claude" || images.is_empty() {
        return prompt.to_owned();
    }
    format!(
        "{prompt}\n\nAttached images (open each with your Read tool): {}",
        images.join(", ")
    )
}

/// Builds argv and provider-specific environment additions. Prompts always use stdin.
pub fn invocation(
    spec: &Value,
    tmp: &Path,
) -> Result<(Vec<String>, HashMap<String, String>), String> {
    let harness = text(&spec["harness"]).ok_or("harness is required")?;
    let permission = text(&spec["permission"]).unwrap_or("read-only");
    let sandbox = spec
        .get("sandbox")
        .map(|value| value.is_object())
        .unwrap_or(true);
    let subscription = spec["requireSubscription"]
        .as_bool()
        .unwrap_or(spec["allowApiKeys"] != true);
    let extras: Vec<String> = spec["extraArgs"]
        .as_array()
        .map(|values| {
            values
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let mut env = HashMap::new();
    let mut args: Vec<String>;
    if harness == "claude" {
        if subscription {
            if let Some(flag) = extras.iter().find(|arg| {
                ["--settings", "--setting-sources", "--bare"]
                    .iter()
                    .any(|flag| arg.as_str() == *flag || arg.starts_with(&format!("{flag}=")))
            }) {
                return Err(format!(
                    "extraArgs \"{flag}\" can make claude bill something other than the subscription; set allowApiKeys to pass it"
                ));
            }
        }
        args = [
            "-p",
            "--output-format",
            "stream-json",
            "--verbose",
            "--input-format",
            "text",
        ]
        .iter()
        .map(|value| (*value).to_owned())
        .collect();
        args.extend(extras);
        let permission_args = match permission {
            "read-only" => vec![
                "--permission-mode",
                "dontAsk",
                "--permission-prompts",
                "none",
                "--tools=Read,Bash,WebFetch,WebSearch",
                "--disallowedTools=Write,Edit,NotebookEdit",
                "--strict-mcp-config",
            ],
            "edit" if !sandbox => vec![
                "--permission-mode",
                "acceptEdits",
                "--permission-prompts",
                "none",
            ],
            "edit" | "full" => vec![
                "--permission-mode",
                "bypassPermissions",
                "--permission-prompts",
                "none",
            ],
            _ => return Err("invalid permission".to_owned()),
        };
        args.extend(permission_args.into_iter().map(str::to_owned));
        if subscription {
            args.push("--setting-sources=user".to_owned());
        }
        for (key, flag) in [
            ("model", "--model"),
            ("effort", "--effort"),
            ("systemPrompt", "--append-system-prompt"),
            ("resume", "--resume"),
        ] {
            if let Some(value) = text(&spec[key]).filter(|value| !value.is_empty()) {
                let value = if key == "effort" && value == "minimal" {
                    "low"
                } else {
                    value
                };
                args.push(format!("{flag}={value}"));
            }
        }
        // Keep directory options separate even when a value starts with '-'.
        if let Some(dirs) = spec["addDirs"].as_array() {
            for dir in dirs.iter().filter_map(Value::as_str) {
                args.push(format!("--add-dir={dir}"));
            }
        }
        // Read-only Claude reads only allowed directories; the prompt names the files themselves.
        for dir in image_directories(spec) {
            args.push(format!("--add-dir={dir}"));
        }
        if spec["ephemeral"] == true {
            args.push("--no-session-persistence".to_owned());
        }
        if let Some(schema) = spec.get("schema").filter(|value| !value.is_null()) {
            args.push(format!("--json-schema={schema}"));
        }
    } else if harness == "codex" {
        let resume = text(&spec["resume"]).filter(|value| !value.is_empty());
        let image_args: Vec<String> = image_paths(spec)
            .into_iter()
            .flat_map(|path| ["-i".to_owned(), path.to_owned()])
            .collect();
        args = vec!["exec".to_owned()];
        // `exec -i` accepts several values, so the following `--json` closes the list before `-`.
        if resume.is_none() {
            args.extend(image_args.iter().cloned());
        }
        args.extend(
            ["--json", "--skip-git-repo-check", "--color", "never"]
                .iter()
                .map(|value| (*value).to_owned()),
        );
        args.extend(extras);
        let permission_args = if sandbox {
            vec!["--dangerously-bypass-approvals-and-sandbox"]
        } else {
            match permission {
                "read-only" => vec!["-s", "read-only", "-c", "approval_policy=\"never\""],
                "edit" => vec![
                    "-s",
                    "workspace-write",
                    "-c",
                    "approval_policy=\"never\"",
                    "-c",
                    "sandbox_workspace_write.exclude_slash_tmp=true",
                    "-c",
                    "sandbox_workspace_write.exclude_tmpdir_env_var=true",
                ],
                "full" => vec!["--dangerously-bypass-approvals-and-sandbox"],
                _ => return Err("invalid permission".to_owned()),
            }
        };
        args.extend(permission_args.into_iter().map(str::to_owned));
        if subscription {
            args.extend(["-c".to_owned(), "model_provider=\"openai\"".to_owned()]);
        }
        if permission == "edit" && !sandbox {
            let scratch = tmp.join("tmp");
            std::fs::create_dir_all(&scratch).map_err(|error| error.to_string())?;
            let scratch = scratch.to_string_lossy().into_owned();
            args.extend(["--add-dir".to_owned(), scratch.clone()]);
            env.insert("TMPDIR".to_owned(), scratch);
        }
        if let Some(model) = text(&spec["model"]).filter(|value| !value.is_empty()) {
            args.extend(["-m".to_owned(), model.to_owned()]);
        }
        if let Some(effort) = text(&spec["effort"]).filter(|value| !value.is_empty()) {
            let effort = if effort == "minimal" { "low" } else { effort };
            args.extend([
                "-c".to_owned(),
                format!("model_reasoning_effort={}", json!(effort)),
            ]);
        }
        if let Some(cwd) = text(&spec["cwd"]).filter(|value| !value.is_empty()) {
            args.extend(["-C".to_owned(), cwd.to_owned()]);
        }
        if let Some(dirs) = spec["addDirs"].as_array() {
            for dir in dirs.iter().filter_map(Value::as_str) {
                args.extend(["--add-dir".to_owned(), dir.to_owned()]);
            }
        }
        if let Some(system) = text(&spec["systemPrompt"]).filter(|value| !value.is_empty()) {
            args.extend([
                "-c".to_owned(),
                format!("developer_instructions={}", json!(system)),
            ]);
        }
        if spec["ephemeral"] == true {
            args.push("--ephemeral".to_owned());
        }
        if let Some(schema) = spec.get("schema").filter(|value| !value.is_null()) {
            let path = tmp.join("output-schema.json");
            std::fs::write(&path, schema.to_string()).map_err(|error| error.to_string())?;
            args.extend([
                "--output-schema".to_owned(),
                path.to_string_lossy().into_owned(),
            ]);
        }
        if let Some(resume) = resume {
            args.extend(["resume".to_owned(), resume.to_owned()]);
            // The resume subcommand takes its own single-value `-i` for the prompt sent after resuming.
            args.extend(image_args);
        }
        args.push("-".to_owned());
    } else {
        return Err(format!("unknown harness: {harness}"));
    }
    Ok((args, env))
}

#[derive(Clone)]
enum State {
    Incomplete,
    Success,
    Failure(Value),
}

pub struct Parser {
    harness: String,
    model: Option<String>,
    structured_output: bool,
    text: Option<String>,
    last_assistant_text: String,
    session_id: Option<String>,
    usage: Option<Value>,
    structured: Option<Value>,
    last_error: Option<Value>,
    last_error_message: Option<String>,
    state: State,
    announced_calls: HashSet<String>,
}

impl Parser {
    pub fn new(harness: &str, spec: &Value) -> Self {
        Self {
            harness: harness.to_owned(),
            model: text(&spec["model"]).map(str::to_owned),
            structured_output: spec.get("schema").is_some_and(|value| !value.is_null()),
            text: None,
            last_assistant_text: String::new(),
            session_id: None,
            usage: None,
            structured: None,
            last_error: None,
            last_error_message: None,
            state: State::Incomplete,
            announced_calls: HashSet::new(),
        }
    }

    pub fn parse_line(&mut self, line: &str) -> Vec<Value> {
        let raw = match serde_json::from_str::<Value>(line) {
            Ok(raw) if raw.is_object() => raw,
            _ => return vec![json!({"type":"unknown", "raw":line})],
        };
        if self.harness == "claude" {
            if self.session_id.is_none() {
                self.session_id = text(&raw["session_id"]).map(str::to_owned);
            }
            self.claude_line(&raw)
        } else {
            self.codex_line(&raw)
        }
    }

    pub fn finish(&self) -> Value {
        let mut final_error = match &self.state {
            State::Failure(value) => Some(value.clone()),
            State::Incomplete => self.last_error.clone(),
            State::Success => None,
        };
        let answer = self.text.as_deref().unwrap_or(&self.last_assistant_text);
        let mut structured = self.structured.clone();
        if self.harness == "codex"
            && self.structured_output
            && final_error.is_none()
            && matches!(self.state, State::Success)
        {
            match serde_json::from_str::<Value>(answer) {
                Ok(value) => structured = Some(value),
                Err(_) => final_error = Some(error("schema", "final answer is not valid JSON")),
            }
        }
        let mut result =
            json!({"text":answer, "sawTerminalEvent":!matches!(self.state, State::Incomplete)});
        if let Some(session) = &self.session_id {
            result["sessionId"] = json!(session);
        }
        if let Some(usage) = &self.usage {
            result["usage"] = usage.clone();
        }
        if let Some(structured) = structured {
            result["structured"] = structured;
        }
        if let Some(error) = final_error {
            result["error"] = error;
        }
        result
    }

    fn fail_protocol(&mut self, provider: &str, field: &str, raw: &Value) -> Vec<Value> {
        let failure = error(
            "agent",
            format!("{provider} reported a malformed terminal {field}"),
        );
        self.state = State::Failure(failure.clone());
        vec![json!({"type":"error", "error":failure, "raw":raw})]
    }

    fn claude_line(&mut self, raw: &Value) -> Vec<Value> {
        match text(&raw["type"]).unwrap_or("") {
            "system" => {
                let subtype = text(&raw["subtype"]).unwrap_or("");
                if subtype == "init" {
                    let mut event = json!({"type":"start", "harness":"claude", "raw":raw});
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
                } else if [
                    "hook_started",
                    "hook_response",
                    "commands_changed",
                    "thinking_tokens",
                    "permission_denied",
                ]
                .contains(&subtype)
                {
                    vec![]
                } else {
                    vec![json!({"type":"unknown", "raw":raw})]
                }
            }
            "assistant" => self.claude_assistant(raw),
            "user" => {
                let blocks = &raw["message"]["content"];
                if blocks.is_string() {
                    return vec![];
                }
                let Some(blocks) = blocks.as_array() else {
                    return vec![json!({"type":"unknown", "raw":raw})];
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
                    events.push(json!({"type":"unknown", "raw":raw}));
                }
                events
            }
            "rate_limit_event" => {
                let info = &raw["rate_limit_info"];
                if !info.is_object() {
                    return vec![json!({"type":"unknown", "raw":raw})];
                }
                let mut utilization = Map::new();
                if let Some(windows) = info["unifiedWindows"].as_object() {
                    for (window, value) in windows {
                        if number(&value["utilization"]).is_some() {
                            utilization.insert(window.clone(), value["utilization"].clone());
                        }
                    }
                }
                let mut normalized = json!({"status":text(&info["status"]).unwrap_or("unknown"), "utilization":utilization});
                copy_number(&mut normalized, "resetsAt", &info["resetsAt"]);
                vec![json!({"type":"rate_limit", "info":normalized, "raw":raw})]
            }
            "result" => self.claude_result(raw),
            _ => vec![json!({"type":"unknown", "raw":raw})],
        }
    }

    fn claude_assistant(&mut self, raw: &Value) -> Vec<Value> {
        let blocks = raw["message"]["content"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if let Some(code) = text(&raw["error"]).filter(|code| !code.is_empty()) {
            let message: String = blocks
                .iter()
                .filter_map(|block| text(&block["text"]))
                .collect();
            let kind = match code {
                "authentication_failed" | "oauth_org_not_allowed" => Some("auth"),
                "rate_limit" => Some("rate_limit"),
                "model_not_found" => Some("invalid_spec"),
                _ => None,
            };
            let failure = if let Some(kind) = kind {
                error(kind, if message.is_empty() { code } else { &message })
            } else {
                classify_message(&message).unwrap_or_else(|| {
                    error("agent", if message.is_empty() { code } else { &message })
                })
            };
            self.last_error = Some(failure.clone());
            return vec![json!({"type":"error", "error":failure, "raw":raw})];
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
            events.push(json!({"type":"unknown", "raw":raw}));
        }
        events
    }

    fn claude_result(&mut self, raw: &Value) -> Vec<Value> {
        if !raw["is_error"].is_boolean() {
            return self.fail_protocol("claude", "is_error", raw);
        }
        if !text(&raw["subtype"]).is_some_and(|value| !value.is_empty()) {
            return self.fail_protocol("claude", "subtype", raw);
        }
        if raw.get("result").is_some_and(|value| !value.is_string()) {
            return self.fail_protocol("claude", "result", raw);
        }
        if let Some(session) = text(&raw["session_id"]) {
            self.session_id = Some(session.to_owned());
        }
        self.text = text(&raw["result"]).map(str::to_owned);
        if let Some(value) = raw
            .get("structured_output")
            .filter(|value| !value.is_null())
        {
            self.structured = Some(value.clone());
        }
        if raw["usage"].is_object() {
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
            self.usage = Some(usage);
        }
        let mut events = vec![];
        if let Some(usage) = &self.usage {
            events.push(json!({"type":"usage", "usage":usage, "raw":raw}));
        }
        if raw["is_error"] == false {
            self.last_error = None;
        }
        if raw["is_error"] == true && self.last_error.is_none() {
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
            let answer = self.text.as_deref().unwrap_or(&self.last_assistant_text);
            let message = if !answer.is_empty() {
                answer.to_owned()
            } else if !reported.is_empty() {
                reported.clone()
            } else {
                format!("claude reported {subtype}")
            };
            let failure = if number(&raw["api_error_status"]) == Some(429.0) {
                error("rate_limit", message)
            } else if reported.starts_with("No conversation found with session ID") {
                error("invalid_spec", message)
            } else if subtype == "error_max_structured_output_retries" {
                error("schema", message)
            } else {
                classify_message(&message).unwrap_or_else(|| error("agent", message))
            };
            self.last_error = Some(failure.clone());
            events.push(json!({"type":"error", "error":failure, "raw":raw}));
        }
        self.state = self
            .last_error
            .clone()
            .map(State::Failure)
            .unwrap_or(State::Success);
        events
    }

    fn codex_line(&mut self, raw: &Value) -> Vec<Value> {
        match text(&raw["type"]).unwrap_or("") {
            "thread.started" => {
                self.session_id = text(&raw["thread_id"]).map(str::to_owned);
                let mut event = json!({"type":"start", "harness":"codex", "raw":raw});
                copy_string(&mut event, "sessionId", &raw["thread_id"]);
                if let Some(model) = &self.model {
                    event["model"] = json!(model);
                }
                vec![event]
            }
            "turn.started" => vec![],
            "item.started" => {
                if let Some(mut event) = tool_call(&raw["item"]) {
                    self.announced_calls
                        .insert(text(&event["id"]).unwrap_or("").to_owned());
                    event["raw"] = raw.clone();
                    vec![event]
                } else {
                    vec![json!({"type":"unknown", "raw":raw})]
                }
            }
            "item.updated" => {
                if is_tool(&raw["item"]) {
                    vec![]
                } else {
                    vec![json!({"type":"unknown", "raw":raw})]
                }
            }
            "item.completed" => self.codex_item(raw),
            "turn.completed" => {
                self.state = State::Success;
                if !raw["usage"].is_object() {
                    return vec![];
                }
                let source = &raw["usage"];
                let mut usage = json!({});
                for (field, key) in [
                    ("inputTokens", "input_tokens"),
                    ("cachedInputTokens", "cached_input_tokens"),
                    ("outputTokens", "output_tokens"),
                    ("reasoningTokens", "reasoning_output_tokens"),
                ] {
                    copy_number(&mut usage, field, &source[key]);
                }
                self.usage = Some(usage.clone());
                vec![json!({"type":"usage", "usage":usage, "raw":raw})]
            }
            "turn.failed" => {
                let Some(message) = text(&raw["error"]["message"]) else {
                    return self.fail_protocol("codex", "error.message", raw);
                };
                let failure = codex_error(message);
                self.state = State::Failure(failure.clone());
                if self.last_error_message.as_deref() == Some(message) {
                    vec![]
                } else {
                    vec![json!({"type":"error", "error":failure, "raw":raw})]
                }
            }
            "error" => {
                let message = text(&raw["message"]).unwrap_or("error");
                let failure = codex_error(message);
                self.last_error_message = Some(message.to_owned());
                self.last_error = Some(failure.clone());
                vec![json!({"type":"error", "error":failure, "raw":raw})]
            }
            _ => vec![json!({"type":"unknown", "raw":raw})],
        }
    }

    fn codex_item(&mut self, raw: &Value) -> Vec<Value> {
        let item = &raw["item"];
        match text(&item["type"]).unwrap_or("") {
            "agent_message" => {
                let value = text(&item["text"]).unwrap_or("");
                self.text = Some(value.to_owned());
                return vec![json!({"type":"text", "text":value, "raw":raw})];
            }
            "reasoning" => {
                return vec![
                    json!({"type":"reasoning", "text":text(&item["text"]).unwrap_or(""), "raw":raw}),
                ];
            }
            "error" => {
                let message = text(&item["message"]).unwrap_or("error");
                return vec![
                    json!({"type":"error", "error":classify_message(message).unwrap_or_else(|| error("agent",message)), "raw":raw}),
                ];
            }
            _ => (),
        }
        let Some(mut call) = tool_call(item) else {
            return vec![json!({"type":"unknown", "raw":raw})];
        };
        let id = text(&call["id"]).unwrap_or("").to_owned();
        let mut events = vec![];
        if !self.announced_calls.contains(&id) {
            call["raw"] = raw.clone();
            events.push(call);
        }
        let failed = item["status"] == "failed" || item["status"] == "declined";
        let (output, is_error) = match text(&item["type"]).unwrap_or("") {
            "command_execution" => (
                text(&item["aggregated_output"]).unwrap_or("").to_owned(),
                failed || number(&item["exit_code"]).is_some_and(|code| code != 0.0),
            ),
            "file_change" => (
                item["changes"]
                    .as_array()
                    .map(|changes| {
                        changes
                            .iter()
                            .map(|change| {
                                format!(
                                    "{} {}",
                                    text(&change["kind"]).unwrap_or("update"),
                                    text(&change["path"]).unwrap_or("")
                                )
                                .trim()
                                .to_owned()
                            })
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .unwrap_or_default(),
                failed,
            ),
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
        events.push(
            json!({"type":"tool_result", "id":id, "output":output, "isError":is_error, "raw":raw}),
        );
        events
    }
}

fn is_tool(item: &Value) -> bool {
    [
        "command_execution",
        "file_change",
        "mcp_tool_call",
        "web_search",
    ]
    .contains(&text(&item["type"]).unwrap_or(""))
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

fn codex_error(message: &str) -> Value {
    const STRICT_SCHEMA_HINT: &str = "codex only accepts strict JSON schemas: every object needs \"additionalProperties\": false and must list all of its properties in \"required\"";
    let body = if message.trim_start().starts_with('{') {
        serde_json::from_str::<Value>(message).ok()
    } else {
        None
    };
    let Some(body) = body.filter(|body| {
        body.is_object() && body["error"].is_object() && body["error"]["message"].is_string()
    }) else {
        return classify_message(message).unwrap_or_else(|| error("agent", message));
    };
    let api = &body["error"];
    let message = text(&api["message"]).unwrap();
    let param = text(&api["param"]).unwrap_or("");
    let status = number(&body["status"]).or_else(|| number(&api["status"]));
    if api["code"] == "invalid_json_schema" || param.starts_with("text.format") {
        return error("schema", format!("{message} ({STRICT_SCHEMA_HINT})"));
    }
    static MODEL: OnceLock<Regex> = OnceLock::new();
    if param == "reasoning.effort"
        || param == "model"
        || MODEL
            .get_or_init(|| {
                Regex::new(r"(?i)\bmodel\b.*\b(?:not supported|does not exist)").unwrap()
            })
            .is_match(message)
    {
        return error("invalid_spec", message);
    }
    if status == Some(401.0) || status == Some(403.0) {
        return error("auth", message);
    }
    if status == Some(429.0) {
        return error("rate_limit", message);
    }
    classify_message(message).unwrap_or_else(|| error("agent", message))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(harness: &str, name: &str, spec: Value) -> (Vec<Value>, Value) {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/providers")
            .join(harness)
            .join(name);
        let data = std::fs::read_to_string(path).unwrap();
        let mut parser = Parser::new(harness, &spec);
        let events = data
            .lines()
            .filter(|line| !line.trim().is_empty())
            .flat_map(|line| parser.parse_line(line))
            .collect();
        (events, parser.finish())
    }

    fn kind(result: &Value) -> &str {
        text(&result["error"]["kind"]).unwrap_or("")
    }

    #[test]
    fn captured_replies_and_usage() {
        let (events, result) = fixture("claude", "reply-ok.jsonl", json!({}));
        assert_eq!(result["text"], "OK");
        assert_eq!(result["sawTerminalEvent"], true);
        assert!(result.get("error").is_none());
        assert_eq!(events[0]["auth"], "subscription");
        assert!(result["usage"]["inputTokens"].as_f64().unwrap() > 0.0);
        let (events, result) = fixture("codex", "reply-ok.jsonl", json!({}));
        assert_eq!(result["text"], "OK");
        assert_eq!(result["sessionId"], "00000000-0000-4000-8000-000000000259");
        assert_eq!(result["usage"]["inputTokens"], 17329);
        assert!(events[0].get("auth").is_none());
    }

    #[test]
    fn captured_tools_reasoning_and_structured_answers() {
        for harness in ["claude", "codex"] {
            let (events, _) = fixture(harness, "tool-call.jsonl", json!({}));
            assert!(events.iter().any(|event| event["type"] == "tool_call"));
            assert!(events.iter().any(|event| event["type"] == "tool_result"));
        }
        let (_, result) = fixture("codex", "schema-ok.jsonl", json!({"schema":{}}));
        assert_eq!(result["structured"], json!({"answer":"four", "count":4}));
        let (_, result) = fixture("claude", "schema.jsonl", json!({"schema":{}}));
        assert!(result.get("structured").is_some());
        let (events, result) = fixture("codex", "reasoning.jsonl", json!({}));
        assert!(events.iter().any(|event| event["type"] == "reasoning"));
        assert_eq!(result["usage"]["reasoningTokens"], 42);
    }

    #[test]
    fn captured_errors_preserve_terminal_authority() {
        for (harness, file, expected) in [
            ("claude", "auth-expired.jsonl", "auth"),
            ("claude", "error-model-not-found.jsonl", "invalid_spec"),
            ("claude", "error-resume-not-found.jsonl", "invalid_spec"),
            ("codex", "model-invalid.jsonl", "invalid_spec"),
            ("codex", "effort-unsupported.jsonl", "invalid_spec"),
            ("codex", "api-key-invalid.jsonl", "auth"),
            ("codex", "schema-not-strict.jsonl", "schema"),
        ] {
            let (_, result) = fixture(harness, file, json!({}));
            assert_eq!(kind(&result), expected, "{harness}/{file}: {result}");
        }
        let (events, _) = fixture("codex", "schema-not-strict.jsonl", json!({}));
        assert_eq!(
            events
                .iter()
                .filter(|event| event["type"] == "error")
                .count(),
            1
        );
        let (_, result) = fixture("codex", "aborted-mid-command.jsonl", json!({}));
        assert_eq!(result["sawTerminalEvent"], false);
        assert!(result.get("error").is_none());
    }

    #[test]
    fn every_record_keeps_raw_provider_data() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/providers");
        for harness in ["claude", "codex"] {
            for entry in std::fs::read_dir(root.join(harness)).unwrap() {
                let path = entry.unwrap().path();
                if path
                    .extension()
                    .is_none_or(|extension| extension != "jsonl")
                {
                    continue;
                }
                let mut parser = Parser::new(harness, &json!({}));
                for line in std::fs::read_to_string(path)
                    .unwrap()
                    .lines()
                    .filter(|line| !line.trim().is_empty())
                {
                    let expected: Value = serde_json::from_str(line).unwrap();
                    for event in parser.parse_line(line) {
                        assert_eq!(event["raw"], expected);
                    }
                }
            }
        }
    }

    #[test]
    fn malformed_terminal_and_retry_recovery() {
        for terminal in [
            json!({"type":"result","subtype":"success"}),
            json!({"type":"result","subtype":"success","is_error":"false"}),
            json!({"type":"result","subtype":"","is_error":false}),
            json!({"type":"result","subtype":"success","is_error":false,"result":{}}),
        ] {
            let mut parser = Parser::new("claude", &json!({}));
            assert_eq!(parser.parse_line(&terminal.to_string())[0]["type"], "error");
            assert_eq!(kind(&parser.finish()), "agent");
            assert_eq!(parser.finish()["sawTerminalEvent"], true);
        }
        for terminal in [
            json!({"type":"turn.failed"}),
            json!({"type":"turn.failed","error":{"message":1}}),
        ] {
            let mut parser = Parser::new("codex", &json!({}));
            parser.parse_line(&terminal.to_string());
            assert_eq!(kind(&parser.finish()), "agent");
        }
        let mut parser = Parser::new("codex", &json!({}));
        parser.parse_line(r#"{"type":"error","message":"Reconnecting... 1/5 (timeout)"}"#);
        parser.parse_line(r#"{"type":"turn.completed"}"#);
        assert!(parser.finish().get("error").is_none());
        let mut parser = Parser::new("claude", &json!({}));
        parser.parse_line(
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"fallback"}]}}"#,
        );
        parser.parse_line(r#"{"type":"result","subtype":"success","is_error":false}"#);
        assert_eq!(parser.finish()["text"], "fallback");
        parser.parse_line(r#"{"type":"result","subtype":"success","is_error":false,"result":""}"#);
        assert_eq!(parser.finish()["text"], "");
    }

    #[test]
    fn invocation_permission_billing_and_resume_order() {
        let tmp =
            std::env::temp_dir().join(format!("hbridge-providers-test-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let (args, env) = invocation(&json!({"harness":"codex","sandbox":false,"permission":"edit","effort":"minimal","resume":"session","schema":{"type":"object"}}), &tmp).unwrap();
        assert_eq!(&args[args.len() - 3..], &["resume", "session", "-"]);
        assert!(args.contains(&"model_reasoning_effort=\"low\"".to_owned()));
        assert_eq!(env["TMPDIR"], tmp.join("tmp").to_string_lossy());
        assert!(tmp.join("output-schema.json").exists());
        let (args, _) = invocation(&json!({"harness":"claude","sandbox":false,"permission":"read-only","systemPrompt":"-flag","model":"-model"}), &tmp).unwrap();
        assert!(args.contains(&"--append-system-prompt=-flag".to_owned()));
        assert!(args.contains(&"--model=-model".to_owned()));
        assert!(args.contains(&"--strict-mcp-config".to_owned()));
        assert!(
            invocation(
                &json!({"harness":"claude","extraArgs":["--settings=other"]}),
                &tmp
            )
            .is_err()
        );
        let (args, _) =
            invocation(&json!({"harness":"codex","permission":"read-only"}), &tmp).unwrap();
        assert!(args.contains(&"--dangerously-bypass-approvals-and-sandbox".to_owned()));
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn codex_args_include_images() {
        let tmp = tempfile::tempdir().unwrap();
        let images = ["/photos/b.png", "/photos/a.jpg", "/other/c.webp"];
        let (args, _) = invocation(
            &json!({"harness":"codex","sandbox":false,"permission":"read-only","images":images}),
            tmp.path(),
        )
        .unwrap();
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
        let (args, _) = invocation(
            &json!({"harness":"codex","sandbox":false,"resume":"session","images":["/photos/a.png"]}),
            tmp.path(),
        )
        .unwrap();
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
    fn claude_prompt_lists_images_and_adds_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let spec = json!({
            "harness":"claude","prompt":"Describe them","sandbox":false,"addDirs":["/work"],
            "images":["/photos/a.png","/other/b.webp","/photos/c.jpg"]
        });
        let (args, _) = invocation(&spec, tmp.path()).unwrap();
        let dirs: Vec<&str> = args
            .iter()
            .filter_map(|arg| arg.strip_prefix("--add-dir="))
            .collect();
        assert_eq!(dirs, ["/work", "/photos", "/other"]);
        assert!(!args.iter().any(|arg| arg == "-i" || arg.contains("a.png")));
        assert_eq!(
            prompt(&spec),
            "Describe them\n\nAttached images (open each with your Read tool): /photos/a.png, /other/b.webp, /photos/c.jpg"
        );
        assert_eq!(
            prompt(&json!({"harness":"claude","prompt":"Describe them"})),
            "Describe them"
        );
        assert_eq!(
            prompt(&json!({"harness":"codex","prompt":"Describe it","images":["/photos/a.png"]})),
            "Describe it"
        );
    }

    #[test]
    fn login_and_stderr_interpretation() {
        assert!(
            login_problem(
                "claude",
                0,
                r#"{"loggedIn":true,"authMethod":"claude.ai"}"#,
                ""
            )
            .is_none()
        );
        assert_eq!(
            login_problem("claude", 0, "{}", "").unwrap()["kind"],
            "auth"
        );
        assert_eq!(
            login_problem(
                "claude",
                0,
                r#"{"loggedIn":true,"authMethod":"api_key"}"#,
                ""
            )
            .unwrap()["kind"],
            "billing"
        );
        assert!(login_problem("codex", 0, "", "Logged in using ChatGPT").is_none());
        assert_eq!(
            login_problem("codex", 1, "", "Logged in using ChatGPT").unwrap()["kind"],
            "auth"
        );
        assert_eq!(
            login_problem("codex", 0, "", "Logged in using an API key - sk-***").unwrap()["kind"],
            "billing"
        );
        for (file, expected) in [
            ("resume-missing.stderr.txt", "invalid_spec"),
            ("forced-login-logout.stderr.txt", "billing"),
        ] {
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/providers/codex")
                .join(file);
            assert_eq!(
                classify_failure("codex", &std::fs::read_to_string(path).unwrap()).unwrap()["kind"],
                expected
            );
        }
    }
}

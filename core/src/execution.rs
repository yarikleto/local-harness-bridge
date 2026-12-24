//! Native execution ownership: cancellation, billing checks, protocol framing and cleanup.
use crate::{images, providers, sandbox};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::time::{Instant, timeout};
use tokio_util::sync::CancellationToken;

pub const API_KEY_VARS: [&str; 6] = [
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
    "OPENAI_API_KEY",
    "OPENAI_BASE_URL",
    "CODEX_API_KEY",
];
const RECORD_LIMIT: usize = 4 * 1024 * 1024;
const STDERR_LIMIT: usize = 64 * 1024;

fn error(kind: &str, message: impl Into<String>) -> Value {
    json!({"kind":kind,"message":message.into()})
}

pub fn validate_spec(spec: &Value) -> Result<(), String> {
    let object = spec.as_object().ok_or("spec must be an object")?;
    if !matches!(spec["harness"].as_str(), Some("claude" | "codex")) {
        return Err("unknown harness; expected claude, codex".into());
    }
    if spec["prompt"].as_str().is_none_or(|s| s.trim().is_empty()) {
        return Err("prompt is empty".into());
    }
    let session_pattern =
        regex::Regex::new(r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$")
            .unwrap();
    for (name, value) in object {
        match name.as_str() {
            "model" | "cwd" | "systemPrompt" | "description" if !value.is_string() => {
                return Err(format!("{name} must be a string"));
            }
            "bin" if value.as_str().is_none_or(str::is_empty) => {
                return Err("bin must be a non-empty string".into());
            }
            "permission" if !matches!(value.as_str(), Some("read-only" | "edit" | "full")) => {
                return Err("unknown permission; expected read-only, edit, full".into());
            }
            "effort"
                if !matches!(
                    value.as_str(),
                    Some("minimal" | "low" | "medium" | "high" | "xhigh" | "max")
                ) =>
            {
                return Err(
                    "unknown effort; expected minimal, low, medium, high, xhigh, max".into(),
                );
            }
            "ephemeral" | "allowApiKeys" | "requireSubscription" if !value.is_boolean() => {
                return Err(format!("{name} must be a boolean"));
            }
            "timeoutMs"
                if value
                    .as_f64()
                    .is_none_or(|n| n <= 0.0 || n > 2_147_483_647.0) =>
            {
                return Err("timeoutMs must be greater than zero and at most 2147483647".into());
            }
            "eventBufferBytes" | "maxRecordBytes"
                if value
                    .as_u64()
                    .is_none_or(|n| n == 0 || n > 9_007_199_254_740_991) =>
            {
                return Err(format!("{name} must be a positive safe integer"));
            }
            "addDirs" | "extraArgs" if !is_string_array(value) => {
                return Err(format!("{name} must be an array of strings"));
            }
            "env"
                if value
                    .as_object()
                    .is_none_or(|env| env.values().any(|v| !v.is_string())) =>
            {
                return Err("env must be an object of string values".into());
            }
            "schema" if !value.is_object() => return Err("schema must be a JSON object".into()),
            "resume" => {
                if value.as_str().is_none_or(|s| !session_pattern.is_match(s)) {
                    return Err(
                        "resume must be a session id from an earlier run's result (a UUID)".into(),
                    );
                }
            }
            "images" => images::validate_list(value)?,
            "sandbox" => validate_sandbox(value)?,
            "signal" => {
                return Err(
                    "signal cannot cross the native protocol; use the cancel request".into(),
                );
            }
            _ => {}
        }
    }
    if spec.get("resume").is_some() && spec["ephemeral"] == true {
        return Err("resume and ephemeral are mutually exclusive".into());
    }
    for name in ["model", "cwd", "systemPrompt", "bin"] {
        if spec[name].as_str().is_some_and(|s| s.contains('\0')) {
            return Err("arguments and env values cannot contain NUL bytes".into());
        }
    }
    for name in ["addDirs", "extraArgs"] {
        if sandbox::strings(spec.get(name))
            .iter()
            .any(|s| s.contains('\0'))
        {
            return Err("arguments and env values cannot contain NUL bytes".into());
        }
    }
    if let Some(env) = spec["env"].as_object() {
        for (name, value) in env {
            if name.contains(['\0', '='])
                || name.is_empty()
                || value.as_str().is_some_and(|s| s.contains('\0'))
            {
                return Err("invalid environment variable name or NUL in value".into());
            }
        }
    }
    for name in ["systemPrompt", "schema"] {
        let size = if name == "schema" {
            spec.get(name).map(|v| v.to_string().len()).unwrap_or(0)
        } else {
            spec[name].as_str().map(str::len).unwrap_or(0)
        };
        if size > 100 * 1024 {
            return Err(format!(
                "{name} is {size} bytes; at most 102400 fit in a single command-line argument"
            ));
        }
    }
    Ok(())
}

fn is_string_array(value: &Value) -> bool {
    value
        .as_array()
        .is_some_and(|items| items.iter().all(Value::is_string))
}

fn validate_sandbox(value: &Value) -> Result<(), String> {
    if value == false {
        return Ok(());
    }
    let options = value
        .as_object()
        .filter(|_| value["kind"] == "docker")
        .ok_or("sandbox must be { kind: \"docker\", ... } or false for local execution")?;
    let home_pattern = regex::Regex::new(r"^[a-zA-Z0-9][a-zA-Z0-9_.-]*$").unwrap();
    for (name, val) in options {
        match name.as_str() {
            "kind" => {}
            "image" | "network" | "memory"
                if val
                    .as_str()
                    .is_some_and(|s| !s.is_empty() && !s.contains('\0')) => {}
            "home" if val.as_str().is_some_and(|s| home_pattern.is_match(s)) => {}
            "cpus" if val.as_f64().is_some_and(|n| n > 0.0) => {}
            "mounts" | "dockerArgs"
                if is_string_array(val)
                    && sandbox::strings(Some(val))
                        .iter()
                        .all(|s| !s.contains('\0')) => {}
            "image" | "network" | "memory" | "home" | "cpus" | "mounts" | "dockerArgs" => {
                return Err(format!("invalid sandbox.{name}"));
            }
            _ => return Err(format!("unknown sandbox key \"{name}\"")),
        }
    }
    Ok(())
}

pub fn normalize_spec(mut spec: Value) -> Result<Value, String> {
    validate_spec(&spec)?;
    if spec.get("permission").is_none() {
        spec["permission"] = "read-only".into();
    }
    let allow = spec["allowApiKeys"] == true;
    spec["allowApiKeys"] = allow.into();
    if spec.get("requireSubscription").is_none() {
        spec["requireSubscription"] = (!allow).into();
    }
    if spec.get("sandbox").is_none() {
        spec["sandbox"] = json!({"kind":"docker"});
    }
    if let Some(cwd) = spec["cwd"].as_str() {
        spec["cwd"] = sandbox::absolute(cwd).to_string_lossy().into_owned().into();
    }
    if let Some(bin) = spec["bin"].as_str().filter(|s| s.contains('/')) {
        spec["bin"] = sandbox::absolute(bin).to_string_lossy().into_owned().into();
    }
    if spec.get("addDirs").is_some() {
        spec["addDirs"] = sandbox::strings(spec.get("addDirs"))
            .iter()
            .map(|s| json!(sandbox::absolute(s).to_string_lossy()))
            .collect();
    }
    if spec.get("images").is_some() {
        spec["images"] = sandbox::strings(spec.get("images"))
            .iter()
            .map(|s| json!(sandbox::absolute(s).to_string_lossy()))
            .collect();
    }
    if spec["sandbox"].get("mounts").is_some() {
        spec["sandbox"]["mounts"] = sandbox::strings(spec["sandbox"].get("mounts"))
            .iter()
            .map(|s| json!(sandbox::absolute(s).to_string_lossy()))
            .collect();
    }
    Ok(spec)
}

pub fn build_child_env(parent: HashMap<String, String>, spec: &Value) -> HashMap<String, String> {
    let allow = spec["allowApiKeys"] == true;
    let blocked = [
        "GIT_DIR",
        "GIT_INDEX_FILE",
        "GIT_WORK_TREE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_PREFIX",
        "CLAUDECODE",
        "CLAUDE_PID",
        "CLAUDE_EFFORT",
        "AI_AGENT",
    ];
    let mut env: HashMap<String, String> = parent
        .into_iter()
        .filter(|(key, _)| {
            !blocked.contains(&key.as_str())
                && (allow || !API_KEY_VARS.contains(&key.as_str()))
                && (key == "CLAUDE_CODE_OAUTH_TOKEN"
                    || !key.starts_with("CLAUDE_CODE_") && !key.starts_with("CLAUDE_AGENT_SDK_"))
        })
        .collect();
    if let Some(extra) = spec["env"].as_object() {
        for (key, value) in extra {
            if allow || !API_KEY_VARS.contains(&key.as_str()) {
                if let Some(value) = value.as_str() {
                    env.insert(key.clone(), value.into());
                }
            }
        }
    }
    env
}

fn forward_names(spec: &Value, env: &HashMap<String, String>) -> Vec<String> {
    let mut names: HashSet<String> = spec["env"]
        .as_object()
        .map(|e| {
            e.keys()
                .filter(|key| env.contains_key(*key))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    if spec["harness"] == "claude" && env.contains_key("CLAUDE_CODE_OAUTH_TOKEN") {
        names.insert("CLAUDE_CODE_OAUTH_TOKEN".into());
    }
    if spec["allowApiKeys"] == true {
        for key in API_KEY_VARS {
            if env.contains_key(key) {
                names.insert(key.into());
            }
        }
    }
    let mut names: Vec<_> = names.into_iter().collect();
    names.sort();
    names
}

fn resolve_executable(bin: &str, env: &HashMap<String, String>) -> String {
    if bin.contains('/') {
        return sandbox::absolute(bin).to_string_lossy().into_owned();
    }
    if let Some(path) = env.get("PATH") {
        for dir in std::env::split_paths(path) {
            let candidate = dir.join(bin);
            if candidate.is_file() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if candidate
                        .metadata()
                        .is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
                    {
                        return sandbox::absolute(candidate).to_string_lossy().into_owned();
                    }
                }
                #[cfg(not(unix))]
                return sandbox::absolute(candidate).to_string_lossy().into_owned();
            }
        }
    }
    bin.into()
}

struct EventSender {
    sender: mpsc::UnboundedSender<(Value, usize)>,
    pending_bytes: Arc<AtomicUsize>,
    limit: usize,
}

fn emit(events: &Option<EventSender>, event: Value) -> Option<Value> {
    if let Some(events) = events {
        if events.sender.is_closed() {
            return None;
        }
        let size = event.to_string().len();
        let mut pending = events.pending_bytes.load(Ordering::Relaxed);
        loop {
            let Some(total) = pending
                .checked_add(size)
                .filter(|total| *total <= events.limit)
            else {
                return Some(error(
                    "event_overflow",
                    format!(
                        "event delivery budget exceeded ({} UTF-8 bytes)",
                        events.limit
                    ),
                ));
            };
            match events.pending_bytes.compare_exchange_weak(
                pending,
                total,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(current) => pending = current,
            }
        }
        if events.sender.send((event, size)).is_err() {
            events.pending_bytes.fetch_sub(size, Ordering::Relaxed);
        }
    }
    None
}

/// Final completion is published exactly once, after container and scratch cleanup.
pub async fn execute(
    spec: Value,
    events: Option<mpsc::Sender<Value>>,
    cancel: CancellationToken,
) -> Value {
    let started = Instant::now();
    let harness = spec["harness"].clone();
    let deadline = spec["timeoutMs"]
        .as_f64()
        .filter(|n| *n > 0.0 && *n <= 2_147_483_647.0)
        .map(|n| started + Duration::from_secs_f64(n / 1000.0));
    let mut cleanup_issues = Vec::new();
    let mut containers = Vec::new();
    let mut scratch = None;
    let mut last_emitted_error = None;
    let mut forwarding = None;
    let event_relay = events.as_ref().map(|target| {
        let target = target.clone();
        let limit = spec["eventBufferBytes"].as_u64().unwrap_or(8 * 1024 * 1024) as usize;
        let pending_bytes = Arc::new(AtomicUsize::new(0));
        let forwarding_bytes = pending_bytes.clone();
        let (sender, mut receiver) = mpsc::unbounded_channel::<(Value, usize)>();
        forwarding = Some(tokio::spawn(async move {
            while let Some((event, size)) = receiver.recv().await {
                let sent = target.send(event).await;
                forwarding_bytes.fetch_sub(size, Ordering::Relaxed);
                if sent.is_err() {
                    break;
                }
            }
        }));
        EventSender {
            sender,
            pending_bytes,
            limit,
        }
    });
    let mut result = match normalize_spec(spec) {
        Err(problem) => failure_result(&harness, error("invalid_spec", problem)),
        Ok(spec) => match tempfile::Builder::new().prefix("llmb-").tempdir() {
            Err(problem) => failure_result(
                &harness,
                error(
                    "spawn",
                    format!("could not create scratch directory: {problem}"),
                ),
            ),
            Ok(tmp) => {
                let result = execute_inner(
                    &spec,
                    tmp.path(),
                    &event_relay,
                    &cancel,
                    deadline,
                    &mut containers,
                    &mut cleanup_issues,
                    &mut last_emitted_error,
                )
                .await;
                scratch = Some(tmp);
                result
            }
        },
    };
    for name in containers {
        if let Some(issue) = sandbox::remove_container(&name).await {
            cleanup_issues.push(issue);
        }
    }
    if let Some(scratch) = scratch {
        let name = scratch.path().to_string_lossy().into_owned();
        match timeout(Duration::from_secs(5), tokio::task::spawn_blocking(move || scratch.close())).await {
            Ok(Ok(Ok(()))) => {},
            Ok(Ok(Err(e))) => cleanup_issues.push(json!({"resource":"scratch","name":name,"message":e.to_string()})),
            Ok(Err(e)) => cleanup_issues.push(json!({"resource":"scratch","name":name,"message":e.to_string()})),
            Err(_) => cleanup_issues.push(json!({"resource":"scratch","name":name,"message":"scratch cleanup exceeded 5000 ms"})),
        }
    }
    if result.get("error").is_some() && last_emitted_error.as_ref() != result.get("error") {
        emit(
            &event_relay,
            json!({"type":"error","error":result["error"]}),
        );
    }
    if !cleanup_issues.is_empty() {
        result["cleanupIssues"] = cleanup_issues.into();
        result["ok"] = false.into();
    }
    result["durationMs"] = (started.elapsed().as_millis() as u64).into();
    drop(event_relay);
    if let Some(forwarding) = forwarding {
        let _ = forwarding.await;
    }
    if let Some(tx) = events {
        let _ = tx.send(json!({"type":"done","result":result})).await;
    }
    result
}

fn failure_result(harness: &Value, problem: Value) -> Value {
    json!({"harness":harness,"ok":false,"text":"","error":problem,"exitCode":null,"signal":null,"stderr":"","durationMs":0})
}

fn stopped(cancel: &CancellationToken, deadline: Option<Instant>, spec: &Value) -> Option<Value> {
    if cancel.is_cancelled() {
        Some(error("aborted", "run was aborted"))
    } else if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
        Some(error(
            "timeout",
            format!("timed out after {} ms", spec["timeoutMs"]),
        ))
    } else {
        None
    }
}

// Ownership is explicit at this internal execution seam so early failures retain cleanup resources.
#[allow(clippy::too_many_arguments)]
async fn execute_inner(
    spec: &Value,
    tmp: &Path,
    events: &Option<EventSender>,
    cancel: &CancellationToken,
    deadline: Option<Instant>,
    containers: &mut Vec<String>,
    cleanup_issues: &mut Vec<Value>,
    last_emitted_error: &mut Option<Value>,
) -> Value {
    let harness = spec["harness"].as_str().unwrap();
    let fail = |problem| failure_result(&spec["harness"], problem);
    if let Some(problem) = stopped(cancel, deadline, spec) {
        return fail(problem);
    }
    for dir in spec["cwd"]
        .as_str()
        .into_iter()
        .map(str::to_owned)
        .chain(sandbox::strings(spec.get("addDirs")))
    {
        match timeout(Duration::from_secs(30), tokio::fs::metadata(&dir)).await {
            Ok(Ok(info)) if info.is_dir() => {}
            _ => return fail(error("invalid_spec", format!("not a directory: {dir}"))),
        }
    }
    for dir in sandbox::strings(spec["sandbox"].get("mounts")) {
        if !matches!(
            timeout(Duration::from_secs(30), tokio::fs::metadata(&dir)).await,
            Ok(Ok(_))
        ) {
            return fail(error(
                "invalid_spec",
                format!("sandbox mount does not exist: {dir}"),
            ));
        }
    }
    if let Err(problem) = images::validate_files(&sandbox::strings(spec.get("images"))).await {
        return fail(error("invalid_spec", problem));
    }
    if harness == "claude" && spec["requireSubscription"] == true {
        let billing_flags =
            regex::Regex::new(r"^--(?:settings|setting-sources|bare)(?:=|$)").unwrap();
        if let Some(flag) = sandbox::strings(spec.get("extraArgs"))
            .into_iter()
            .find(|flag| billing_flags.is_match(flag))
        {
            return fail(error(
                "invalid_spec",
                format!(
                    "extraArgs \"{flag}\" can change subscription billing; set allowApiKeys to pass it"
                ),
            ));
        }
    }
    let (args, invocation_env) = match providers::invocation(spec, tmp) {
        Ok(invocation) => invocation,
        Err(problem) => return fail(error("invalid_spec", problem)),
    };
    let base_env = build_child_env(std::env::vars().collect(), spec);
    let mut env = base_env.clone();
    env.extend(invocation_env);
    let docker = spec["sandbox"] != false;
    let bin = if docker {
        harness.into()
    } else {
        resolve_executable(
            spec["bin"]
                .as_str()
                .or_else(|| {
                    env.get(&format!("LLMB_{}_BIN", harness.to_uppercase()))
                        .map(String::as_str)
                })
                .unwrap_or(harness),
            &env,
        )
    };
    let forward = forward_names(spec, &env);
    if spec["requireSubscription"] == true {
        if let Some(problem) = verify_login(
            spec,
            tmp,
            &bin,
            &base_env,
            &forward,
            cancel,
            deadline,
            cleanup_issues,
        )
        .await
        {
            return fail(stopped(cancel, deadline, spec).unwrap_or(problem));
        }
    }
    if let Some(problem) = stopped(cancel, deadline, spec) {
        return fail(problem);
    }
    let (bin, args) = if docker {
        let plan = match timeout(
            Duration::from_secs(30),
            sandbox::plan_launch(
                spec,
                tmp,
                &args,
                &forward,
                spec["requireSubscription"] == true,
                false,
            ),
        )
        .await
        {
            Ok(Ok(plan)) => plan,
            Ok(Err(problem)) => return fail(error("spawn", problem)),
            Err(_) => return fail(error("spawn", "Docker preparation exceeded 30000 ms")),
        };
        containers.push(plan.name);
        // The daemon may allocate after an interrupted CLI. Settle create before removing its reserved name.
        if let Err(problem) =
            sandbox::docker_output(&plan.create_args, Some(&env), Duration::from_secs(60)).await
        {
            return fail(stopped(cancel, deadline, spec).unwrap_or_else(|| {
                error(
                    "spawn",
                    format!("could not create the container: {problem}"),
                )
            }));
        }
        ("docker".to_owned(), plan.start_args)
    } else {
        (bin, args)
    };
    if let Some(problem) = stopped(cancel, deadline, spec) {
        return fail(problem);
    }
    let mut parser = providers::Parser::new(harness, spec);
    let process = run_process(
        &bin,
        &args,
        &providers::prompt(spec),
        if docker {
            Some(tmp)
        } else {
            spec["cwd"].as_str().map(Path::new)
        },
        &env,
        spec["maxRecordBytes"]
            .as_u64()
            .map(|n| n as usize)
            .unwrap_or(RECORD_LIMIT),
        cancel,
        deadline,
        |line| {
            for event in parser.parse_line(line) {
                let billing = spec["requireSubscription"] == true
                    && event["type"] == "start"
                    && event["auth"] == "api-key";
                if event["type"] == "error" {
                    *last_emitted_error = event.get("error").cloned();
                }
                let overflow = emit(events, event);
                if billing {
                    return Some(error(
                        "billing",
                        format!("{harness} would bill an API key instead of the subscription"),
                    ));
                }
                if let Some(problem) = overflow {
                    return Some(problem);
                }
            }
            None
        },
    )
    .await;
    let outcome = parser.finish();
    let mut problem = process.problem.map(|problem| {
        if problem["kind"] == "timeout" {
            error(
                "timeout",
                format!("timed out after {} ms", spec["timeoutMs"]),
            )
        } else {
            problem
        }
    });
    if problem.is_none() {
        problem = outcome.get("error").cloned().filter(|v| !v.is_null());
    }
    if problem.is_none() && process.code != Some(0) {
        problem = providers::classify_failure(harness, &process.stderr).or_else(|| {
            Some(error(
                "agent",
                format!(
                    "{harness} exited with {}: {}",
                    process
                        .signal
                        .clone()
                        .unwrap_or_else(|| format!("code {:?}", process.code)),
                    last_line(&process.stderr)
                ),
            ))
        });
    }
    if problem.is_none() && outcome["sawTerminalEvent"] != true {
        problem = Some(error(
            "agent",
            format!(
                "{harness} exited without reporting a result: {}",
                last_line(&process.stderr)
            ),
        ));
    }
    if problem.is_none() && spec.get("schema").is_some() && outcome.get("structured").is_none() {
        problem = Some(error(
            "schema",
            "a schema was requested but the final answer was not valid JSON",
        ));
    }
    let mut result = json!({"harness":harness,"ok":problem.is_none(),"text":outcome["text"].as_str().unwrap_or(""),"exitCode":process.code,"signal":process.signal,"stderr":process.stderr,"durationMs":0});
    for field in ["sessionId", "structured", "usage"] {
        if let Some(value) = outcome.get(field) {
            result[field] = value.clone();
        }
    }
    if let Some(problem) = problem {
        result["error"] = problem;
    }
    result
}

fn last_line(stderr: &str) -> &str {
    stderr.trim().lines().last().unwrap_or("(no stderr)")
}

static LOGIN_CACHE: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();

// Login identity and cancellation/cleanup ownership are independent inputs shared with execution.
#[allow(clippy::too_many_arguments)]
async fn verify_login(
    spec: &Value,
    tmp: &Path,
    bin: &str,
    env: &HashMap<String, String>,
    forward: &[String],
    cancel: &CancellationToken,
    deadline: Option<Instant>,
    cleanup_issues: &mut Vec<Value>,
) -> Option<Value> {
    let harness = spec["harness"].as_str().unwrap();
    if harness == "codex" {
        if let Some(key) = ["CODEX_API_KEY", "OPENAI_API_KEY"]
            .into_iter()
            .find(|key| env.contains_key(*key) || forward.iter().any(|name| name == key))
        {
            return Some(error(
                "billing",
                format!("{key} is set, so codex would bill the API instead of the ChatGPT login"),
            ));
        }
    }
    let key = format!(
        "{:x}",
        Sha256::digest(
            json!([
                harness,
                bin,
                spec["sandbox"],
                forward,
                env.iter().collect::<BTreeMap<_, _>>()
            ])
            .to_string()
        )
    );
    let cache = LOGIN_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    {
        let mut cache = cache.lock().unwrap();
        cache.retain(|_, expiry| *expiry > Instant::now());
        if cache.contains_key(&key) {
            return None;
        }
    }
    let previous_issues = cleanup_issues.len();
    let status = ask_status(
        spec,
        tmp,
        bin,
        env,
        forward,
        cancel,
        deadline,
        cleanup_issues,
    )
    .await;
    if let Some(problem) = status.problem {
        return Some(problem);
    }
    let mut problem = providers::login_problem(
        harness,
        status.code.unwrap_or(-1),
        &status.stdout,
        &status.stderr,
    );
    if problem.is_some()
        && harness == "claude"
        && env.contains_key("CLAUDE_CODE_OAUTH_TOKEN")
        && status.code == Some(0)
    {
        let login: Value = serde_json::from_str(&status.stdout).unwrap_or(Value::Null);
        if login["loggedIn"] == true && login["authMethod"] == "oauth_token" {
            let mut without_env = env.clone();
            without_env.remove("CLAUDE_CODE_OAUTH_TOKEN");
            let without_forward: Vec<_> = forward
                .iter()
                .filter(|name| name.as_str() != "CLAUDE_CODE_OAUTH_TOKEN")
                .cloned()
                .collect();
            let fallback = ask_status(
                spec,
                tmp,
                bin,
                &without_env,
                &without_forward,
                cancel,
                deadline,
                cleanup_issues,
            )
            .await;
            if let Some(failure) = fallback.problem {
                return Some(failure);
            }
            if let Ok(fallback_login) = serde_json::from_str::<Value>(&fallback.stdout) {
                if fallback_login["loggedIn"].is_boolean()
                    && (fallback.code == Some(0) || fallback_login["loggedIn"] == false)
                    && fallback_login["authMethod"] != "oauth_token"
                {
                    problem = None;
                }
            }
        }
    }
    if problem.is_none() && cleanup_issues.len() == previous_issues && !cancel.is_cancelled() {
        let mut cache = cache.lock().unwrap();
        if cache.len() >= 256 {
            if let Some(oldest) = cache
                .iter()
                .min_by_key(|(_, expiry)| *expiry)
                .map(|(key, _)| key.clone())
            {
                cache.remove(&oldest);
            }
        }
        cache.insert(key, Instant::now() + Duration::from_secs(60));
    }
    problem
}

struct StatusOutput {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    problem: Option<Value>,
}

// This bounded preflight subprocess uses the same target and ownership inputs as its caller.
#[allow(clippy::too_many_arguments)]
async fn ask_status(
    spec: &Value,
    tmp: &Path,
    bin: &str,
    env: &HashMap<String, String>,
    forward: &[String],
    cancel: &CancellationToken,
    deadline: Option<Instant>,
    cleanup_issues: &mut Vec<Value>,
) -> StatusOutput {
    let harness = spec["harness"].as_str().unwrap();
    let mut container = None;
    let mut args = providers::status_args(harness);
    let mut bin = bin.to_owned();
    if spec["sandbox"] != false {
        let plan = match sandbox::plan_launch(spec, tmp, &args, forward, true, true).await {
            Ok(plan) => plan,
            Err(problem) => {
                return StatusOutput {
                    code: None,
                    stdout: String::new(),
                    stderr: String::new(),
                    problem: Some(error("spawn", problem)),
                };
            }
        };
        container = Some(plan.name);
        let created =
            sandbox::docker_output(&plan.create_args, Some(env), Duration::from_secs(60)).await;
        if let Err(problem) = created {
            if let Some(issue) = sandbox::remove_container(container.as_ref().unwrap()).await {
                cleanup_issues.push(issue);
            }
            return StatusOutput {
                code: None,
                stdout: String::new(),
                stderr: String::new(),
                problem: Some(error(
                    "spawn",
                    format!("could not create the login-check container: {problem}"),
                )),
            };
        }
        args = plan.start_args;
        bin = "docker".into();
    }
    let status_deadline = std::cmp::min(
        deadline.unwrap_or(Instant::now() + Duration::from_secs(30)),
        Instant::now() + Duration::from_secs(30),
    );
    let mut stdout = Vec::new();
    let output = run_process(
        &bin,
        &args,
        "",
        None,
        env,
        RECORD_LIMIT,
        cancel,
        Some(status_deadline),
        |line| {
            append_tail(&mut stdout, line.as_bytes(), 1024 * 1024);
            append_tail(&mut stdout, b"\n", 1024 * 1024);
            None
        },
    )
    .await;
    if let Some(name) = container {
        if let Some(issue) = sandbox::remove_container(&name).await {
            cleanup_issues.push(issue);
        }
    }
    let problem = output.problem.map(|problem| {
        if problem["kind"] == "timeout" {
            error(
                "auth",
                format!("could not verify the login: {harness} status timed out"),
            )
        } else {
            problem
        }
    });
    StatusOutput {
        code: output.code,
        stdout: String::from_utf8_lossy(&stdout).into(),
        stderr: output.stderr,
        problem,
    }
}

struct ProcessOutput {
    code: Option<i32>,
    signal: Option<String>,
    stderr: String,
    problem: Option<Value>,
}

struct RecordFramer {
    data: Vec<u8>,
    after_cr: bool,
    limit: usize,
}
impl RecordFramer {
    fn write(
        &mut self,
        chunk: &[u8],
        mut line: impl FnMut(&str) -> Option<Value>,
    ) -> Option<Value> {
        for byte in chunk {
            if self.after_cr {
                self.after_cr = false;
                if *byte == b'\n' {
                    continue;
                }
            }
            if *byte == b'\n' || *byte == b'\r' {
                let text = String::from_utf8_lossy(&self.data);
                if !text.trim().is_empty() {
                    if let Some(problem) = line(&text) {
                        return Some(problem);
                    }
                }
                self.data.clear();
                self.after_cr = *byte == b'\r';
            } else {
                if self.data.len() == self.limit {
                    self.data.clear();
                    return Some(error(
                        "agent",
                        format!(
                            "protocol record exceeded maxRecordBytes ({} UTF-8 bytes)",
                            self.limit
                        ),
                    ));
                }
                self.data.push(*byte);
            }
        }
        None
    }
    fn end(&mut self, mut line: impl FnMut(&str) -> Option<Value>) -> Option<Value> {
        let text = String::from_utf8_lossy(&self.data);
        if text.trim().is_empty() {
            None
        } else {
            line(&text)
        }
    }
}

fn append_tail(output: &mut Vec<u8>, bytes: &[u8], limit: usize) {
    if bytes.len() >= limit {
        output.clear();
        output.extend_from_slice(&bytes[bytes.len() - limit..]);
    } else {
        let excess = (output.len() + bytes.len()).saturating_sub(limit);
        if excess > 0 {
            output.drain(..excess);
        }
        output.extend_from_slice(bytes);
    }
}

#[derive(Clone)]
struct ProcessEntry {
    pid: i32,
    parent: i32,
    started: String,
}

async fn process_listing() -> Result<Vec<ProcessEntry>, String> {
    let mut command = Command::new("ps");
    command
        .args(["-A", "-o", "pid=,ppid=,lstart="])
        .env("LC_ALL", "C")
        .kill_on_drop(true);
    let listing = timeout(Duration::from_secs(5), command.output())
        .await
        .map_err(|_| "process inspection timed out".to_owned())?
        .map_err(|e| e.to_string())?;
    if !listing.status.success() {
        return Err(String::from_utf8_lossy(&listing.stderr).trim().into());
    }
    Ok(String::from_utf8_lossy(&listing.stdout)
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            Some(ProcessEntry {
                pid: parts.next()?.parse().ok()?,
                parent: parts.next()?.parse().ok()?,
                started: parts.collect::<Vec<_>>().join(" "),
            })
        })
        .collect())
}

fn descendants(roots: &HashSet<i32>, listing: &[ProcessEntry]) -> Vec<ProcessEntry> {
    let mut found = roots.clone();
    let mut children = Vec::new();
    loop {
        let previous = found.len();
        for entry in listing {
            if found.contains(&entry.parent) && found.insert(entry.pid) {
                children.push(entry.clone());
            }
        }
        if found.len() == previous {
            break;
        }
    }
    children
}

#[derive(Default)]
struct Descendants {
    known: HashMap<i32, String>,
    failure: Option<String>,
}
impl Descendants {
    async fn survivors(&mut self, leader: i32, stderr: &mut Vec<u8>) -> Vec<i32> {
        let listing = match process_listing().await {
            Ok(listing) => {
                if self.failure.take().is_some() {
                    append_tail(
                        stderr,
                        b"\n[llmb] Descendant tracking recovered.\n",
                        STDERR_LIMIT,
                    );
                }
                listing
            }
            Err(message) => {
                if self.failure.as_ref() != Some(&message) {
                    append_tail(stderr, format!("\n[llmb] Descendant tracking degraded: {message}; process-group termination remains available.\n").as_bytes(), STDERR_LIMIT);
                    self.failure = Some(message);
                }
                return Vec::new();
            }
        };
        for entry in descendants(&HashSet::from([leader]), &listing) {
            self.known.insert(entry.pid, entry.started);
        }
        let live: HashSet<i32> = listing
            .iter()
            .filter(|entry| self.known.get(&entry.pid) == Some(&entry.started))
            .map(|entry| entry.pid)
            .collect();
        let all: HashSet<i32> = live
            .iter()
            .copied()
            .chain(
                descendants(&live, &listing)
                    .into_iter()
                    .map(|entry| entry.pid),
            )
            .collect();
        all.into_iter()
            .filter(|pid| *pid > 1 && *pid != std::process::id() as i32)
            .collect()
    }
}

fn signal_processes(leader: Option<u32>, children: &[i32], signal: i32) {
    #[cfg(unix)]
    unsafe {
        if let Some(leader) = leader {
            libc::kill(-(leader as i32), signal);
        }
        for pid in children {
            libc::kill(*pid, signal);
        }
    }
    #[cfg(not(unix))]
    let _ = (leader, children, signal);
}

struct ProcessGroupGuard(Option<u32>);
impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        signal_processes(self.0, &[], libc::SIGKILL);
    }
}

// Keep the private subprocess seam explicit for filesystem, environment, framing and lifecycle tests.
#[allow(clippy::too_many_arguments)]
async fn run_process(
    bin: &str,
    args: &[String],
    stdin: &str,
    cwd: Option<&Path>,
    env: &HashMap<String, String>,
    max_record_bytes: usize,
    cancel: &CancellationToken,
    deadline: Option<Instant>,
    mut on_line: impl FnMut(&str) -> Option<Value>,
) -> ProcessOutput {
    let mut command = Command::new(bin);
    command
        .args(args)
        .env_clear()
        .envs(env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    #[cfg(unix)]
    command.process_group(0);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(problem) => {
            return ProcessOutput {
                code: None,
                signal: None,
                stderr: String::new(),
                problem: Some(error("spawn", format!("could not start {bin}: {problem}"))),
            };
        }
    };
    let pid = child.id();
    let _group = ProcessGroupGuard(pid);
    let mut input = child.stdin.take().unwrap();
    let prompt = stdin.as_bytes().to_vec();
    let input_task = tokio::spawn(async move {
        let _ = input.write_all(&prompt).await;
        let _ = input.shutdown().await;
    });
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr_reader = child.stderr.take().unwrap();
    let mut out_buf = [0; 8192];
    let mut err_buf = [0; 8192];
    let mut stderr = Vec::new();
    let mut framer = RecordFramer {
        data: Vec::new(),
        after_cr: false,
        limit: max_record_bytes,
    };
    let mut out_open = true;
    let mut err_open = true;
    let mut status: Option<ExitStatus> = None;
    let mut problem = None;
    let mut tracker = Descendants::default();
    let mut poll = tokio::time::interval(Duration::from_secs(1));
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let far = Instant::now() + Duration::from_secs(365 * 86400);
    let mut kill_at = None;
    let mut drain_at = None;
    loop {
        if status.is_some() && !out_open && !err_open {
            break;
        }
        tokio::select! {
            received = stdout.read(&mut out_buf), if out_open => {
                match received {
                    Ok(0) | Err(_) => { out_open = false; if problem.is_none() { problem = framer.end(&mut on_line); } },
                    Ok(size) => { if problem.is_none() { problem = framer.write(&out_buf[..size], &mut on_line); } },
                }
            },
            received = stderr_reader.read(&mut err_buf), if err_open => {
                match received { Ok(0) | Err(_) => err_open = false, Ok(size) => append_tail(&mut stderr, &err_buf[..size], STDERR_LIMIT) }
            },
            exited = child.wait(), if status.is_none() => {
                match exited { Ok(exited) => status = Some(exited), Err(e) => { problem.get_or_insert_with(|| error("agent",e.to_string())); break; } }
                let children = if let Some(pid) = pid { tracker.survivors(pid as i32, &mut stderr).await } else { Vec::new() };
                signal_processes(pid, &children, libc::SIGKILL);
                kill_at = None;
                drain_at = Some(Instant::now() + Duration::from_secs(1));
            },
            _ = cancel.cancelled(), if status.is_none() && problem.is_none() => { problem = Some(error("aborted","run was aborted")); },
            _ = tokio::time::sleep_until(deadline.unwrap_or(far)), if status.is_none() && problem.is_none() => { problem = Some(error("timeout","run deadline exceeded")); },
            _ = tokio::time::sleep_until(kill_at.unwrap_or(far)), if kill_at.is_some() => {
                let children = if let Some(pid) = pid { tracker.survivors(pid as i32, &mut stderr).await } else { Vec::new() };
                signal_processes(pid, &children, libc::SIGKILL);
                let _ = child.start_kill();
                kill_at = None;
            },
            _ = tokio::time::sleep_until(drain_at.unwrap_or(far)), if drain_at.is_some() => { break; },
            _ = poll.tick(), if status.is_none() => { if let Some(pid) = pid { tracker.survivors(pid as i32, &mut stderr).await; } },
        }
        if problem.is_some() && status.is_none() && kill_at.is_none() {
            let children = if let Some(pid) = pid {
                tracker.survivors(pid as i32, &mut stderr).await
            } else {
                Vec::new()
            };
            signal_processes(pid, &children, libc::SIGTERM);
            #[cfg(not(unix))]
            {
                let _ = child.start_kill();
            }
            kill_at = Some(Instant::now() + Duration::from_secs(3));
        }
    }
    input_task.abort();
    if out_open && problem.is_none() {
        problem = framer.end(&mut on_line);
    }
    let code = status.as_ref().and_then(ExitStatus::code);
    #[cfg(unix)]
    let signal = {
        use std::os::unix::process::ExitStatusExt;
        status
            .as_ref()
            .and_then(ExitStatusExt::signal)
            .map(|n| match n {
                libc::SIGTERM => "SIGTERM".into(),
                libc::SIGKILL => "SIGKILL".into(),
                libc::SIGINT => "SIGINT".into(),
                _ => format!("SIG{n}"),
            })
    };
    #[cfg(not(unix))]
    let signal = None;
    ProcessOutput {
        code,
        signal,
        stderr: String::from_utf8_lossy(&stderr).into(),
        problem,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn images_validated() {
        let tmp = tempfile::tempdir().unwrap();
        let path = |name: &str| tmp.path().join(name).to_string_lossy().into_owned();
        std::fs::write(path("ok.png"), b"png").unwrap();
        std::fs::write(path("upper.JPEG"), b"jpeg").unwrap();
        std::fs::write(path("photo.gif"), b"gif").unwrap();
        std::fs::create_dir(path("folder.png")).unwrap();
        let large = std::fs::File::create(path("large.webp")).unwrap();
        large.set_len(crate::images::MAX_IMAGE_BYTES + 1).unwrap();
        let cases = [
            (vec![path("ok.png"); 11], "at most 10".to_owned()),
            (
                vec![path("ok.png"), path("missing.jpg")],
                path("missing.jpg"),
            ),
            (vec![path("photo.gif")], path("photo.gif")),
            (vec![path("folder.png")], path("folder.png")),
            (vec![path("large.webp")], path("large.webp")),
        ];
        for (images, named) in cases {
            // A missing provider binary keeps a validation gap from ever reaching a real harness.
            let spec = json!({"harness":"codex","prompt":"look","sandbox":false,"requireSubscription":false,
                "bin":"/nonexistent/hbridge-test-codex","images":images});
            let result = execute(spec, None, CancellationToken::new()).await;
            assert_eq!(
                result["error"]["kind"], "invalid_spec",
                "{images:?}: {result}"
            );
            let message = result["error"]["message"].as_str().unwrap();
            assert!(message.contains(&named), "{message} should name {named}");
        }
        for images in [json!("ok.png"), json!([1]), json!(["a\0.png"])] {
            let spec = json!({"harness":"codex","prompt":"look","images":images});
            assert!(validate_spec(&spec).is_err(), "{images}");
        }
        let accepted = vec![path("ok.png"), path("upper.JPEG")];
        let spec = json!({"harness":"codex","prompt":"look","images":accepted});
        assert!(validate_spec(&spec).is_ok());
        assert!(crate::images::validate_files(&accepted).await.is_ok());
        let relative =
            normalize_spec(json!({"harness":"codex","prompt":"look","images":["pics/a.png"]}))
                .unwrap();
        let expected = std::env::current_dir().unwrap().join("pics/a.png");
        assert_eq!(relative["images"], json!([expected.to_string_lossy()]));
    }

    #[test]
    fn env_sanitizing_keeps_subscription_token_and_explicit_extras() {
        let parent = HashMap::from([
            ("OPENAI_API_KEY".into(), "secret".into()),
            ("GIT_DIR".into(), "other".into()),
            ("CLAUDE_CODE_PARENT".into(), "nested".into()),
            ("CLAUDE_CODE_OAUTH_TOKEN".into(), "subscription".into()),
        ]);
        let env = build_child_env(
            parent,
            &json!({"env":{"OPENAI_API_KEY":"also-secret","CUSTOM":"explicit"}}),
        );
        assert!(!env.contains_key("OPENAI_API_KEY"));
        assert!(!env.contains_key("GIT_DIR"));
        assert!(!env.contains_key("CLAUDE_CODE_PARENT"));
        assert_eq!(env["CLAUDE_CODE_OAUTH_TOKEN"], "subscription");
        assert_eq!(env["CUSTOM"], "explicit");
    }

    #[test]
    fn defaults_preserve_independent_billing_choices() {
        let default = normalize_spec(json!({"harness":"claude","prompt":"hi"})).unwrap();
        assert_eq!(default["sandbox"]["kind"], "docker");
        assert_eq!(default["permission"], "read-only");
        assert_eq!(default["requireSubscription"], true);
        let explicit = normalize_spec(json!({"harness":"codex","prompt":"hi","allowApiKeys":true,"requireSubscription":true,"sandbox":false})).unwrap();
        assert_eq!(explicit["requireSubscription"], true);
        assert_eq!(explicit["sandbox"], false);
        assert!(
            validate_spec(&json!({"harness":"claude","prompt":"hi","maxRecordBytes":0})).is_err()
        );
    }

    #[test]
    fn framing_bounds_utf8_bytes_and_accepts_split_crlf() {
        let mut framer = RecordFramer {
            data: Vec::new(),
            after_cr: false,
            limit: 4,
        };
        let mut records = Vec::new();
        assert!(
            framer
                .write("é\r".as_bytes(), |line| {
                    records.push(line.to_owned());
                    None
                })
                .is_none()
        );
        assert!(
            framer
                .write(b"\nxyz\n", |line| {
                    records.push(line.to_owned());
                    None
                })
                .is_none()
        );
        assert_eq!(records, vec!["é", "xyz"]);
        assert!(framer.write("ééé".as_bytes(), |_| None).is_some());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_terminates_native_process_group() {
        let cancel = CancellationToken::new();
        let started = Instant::now();
        let output = run_process(
            "/bin/sh",
            &["-c".into(), "sleep 30 & wait".into()],
            "",
            None,
            &std::env::vars().collect(),
            RECORD_LIMIT,
            &cancel,
            Some(started + Duration::from_millis(100)),
            |_| None,
        )
        .await;
        assert_eq!(output.problem.unwrap()["kind"], "timeout");
        assert!(started.elapsed() < Duration::from_secs(8));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn native_runner_drains_final_record_and_bounds_stderr() {
        let mut lines = Vec::new();
        let output = run_process(
            "/bin/sh",
            &[
                "-c".into(),
                "printf 'one\\r\\ntwo'; head -c 100000 /dev/zero >&2".into(),
            ],
            "",
            None,
            &std::env::vars().collect(),
            RECORD_LIMIT,
            &CancellationToken::new(),
            None,
            |line| {
                lines.push(line.to_owned());
                None
            },
        )
        .await;
        assert_eq!(lines, vec!["one", "two"]);
        assert_eq!(output.code, Some(0));
        assert!(output.stderr.len() <= STDERR_LIMIT);
    }
}

//! Native execution ownership: cancellation, billing checks, protocol framing and cleanup.
use crate::commits::CommitSessions;
use crate::environment::{ContainerEnv, build_child_env};
use crate::problem::{ErrorKind, Problem};
#[cfg(unix)]
use crate::processes::signal_group;
use crate::processes::{Freshness, Lineage, inspection_timer};
use crate::providers::{Invocation, LoginStatus, Parser, Provider};
use crate::repository_watch::RepositoryWatch;
use crate::run_spec::{self, DockerOptions, Placement, RunSpec, Sandbox, Task, Workspaces};
use crate::subscription::{StatusQuery, SubscriptionLogin};
use crate::{
    audit::AuditEntry,
    container_events, container_login,
    digest::sha256_hex,
    homes, images,
    limits::{self, ContainerLimits, Deadline},
    sandbox,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::pin::Pin;
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;
use tokio::time::{Instant, timeout};
use tokio_util::sync::CancellationToken;

/// Bytes of one provider record when the request sets no limit.
pub const RECORD_LIMIT: usize = 4 * 1024 * 1024;
const STDERR_LIMIT: usize = 64 * 1024;
/// Bounds host path checks so an unresponsive mount cannot stall a run.
pub(crate) const PATH_LIMIT: Duration = Duration::from_secs(30);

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

fn emit(events: &Option<EventSender>, event: Value) -> Option<Problem> {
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
                return Some(Problem::new(
                    ErrorKind::EventOverflow,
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
    execute_since(Instant::now(), spec, events, cancel).await
}

/// `started` is when the run's time limit begins.
async fn execute_since(
    started: Instant,
    spec: Value,
    events: Option<mpsc::Sender<Value>>,
    cancel: CancellationToken,
) -> Value {
    let harness = spec["harness"].clone();
    let mut cleanup_issues = Vec::new();
    let mut leftovers = Leftovers::default();
    let mut scratch = None;
    let mut forwarding = None;
    let event_relay = events.as_ref().map(|target| {
        let target = target.clone();
        let limit = run_spec::event_buffer_bytes(&spec);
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
    let audit = AuditEntry::open(&spec).await;
    let admitted = match &audit {
        Err(problem) => Err(Problem::new(ErrorKind::Spawn, problem)),
        Ok(_) => RunSpec::decode(&spec)
            .map(RunSpec::with_absolute_paths)
            .map_err(|problem| Problem::new(ErrorKind::InvalidSpec, problem)),
    };
    // The decoded run has its own copy of the prompt, which can be large.
    drop(spec);
    let mut result = match admitted {
        Err(problem) => failure_result(harness, problem),
        Ok(spec) => match tempfile::Builder::new().prefix("hbridge-").tempdir() {
            Err(problem) => failure_result(
                harness,
                Problem::new(
                    ErrorKind::Spawn,
                    format!("could not create scratch directory: {problem}"),
                ),
            ),
            Ok(tmp) => {
                let control = Control {
                    cancel: &cancel,
                    deadline: spec.time_limit.deadline(started),
                };
                let result =
                    execute_inner(spec, tmp.path(), &event_relay, &control, &mut leftovers).await;
                scratch = Some(tmp);
                result
            }
        },
    };
    let Leftovers {
        containers,
        watch,
        commits,
        last_emitted_error,
    } = leftovers;
    for name in containers {
        if let Some(issue) = sandbox::remove_container(&name).await {
            cleanup_issues.push(issue);
        }
    }
    let agent_stopped = cleanup_issues.is_empty();
    let new_repositories = match watch {
        None => None,
        Some(_) if !agent_stopped => Some(RepositoryWatch::unchecked()),
        Some(watch) => watch.finish().await,
    };
    if let Some(new_repositories) = new_repositories {
        result["newRepositories"] = new_repositories;
    }
    if let Some(commits) = commits.finish(agent_stopped, &mut cleanup_issues).await {
        result["commits"] = commits;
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
    if let Ok(Some(audit)) = audit {
        audit.close(&mut result).await;
    }
    drop(event_relay);
    if let Some(forwarding) = forwarding {
        let _ = forwarding.await;
    }
    if let Some(tx) = events {
        let _ = tx.send(json!({"type":"done","result":result})).await;
    }
    result
}

/// A run with everything settled that depends on this machine.
struct ResolvedRun {
    task: Task,
    placement: Placement,
}

impl ResolvedRun {
    async fn new(mut task: Task, sandbox: Sandbox) -> Result<Self, String> {
        if matches!(sandbox, Sandbox::Docker { .. }) {
            task.workspaces = without_symlinks(task.workspaces).await;
        }
        let placement = homes::place(sandbox, task.workspaces.cwd.as_deref()).await?;
        Ok(Self { task, placement })
    }
}

/// Resolves symlinks in workspace paths, such as macOS `/tmp`, so mounts and Git agree on one location.
async fn without_symlinks(mut workspaces: Workspaces) -> Workspaces {
    for path in workspaces.cwd.iter_mut().chain(&mut workspaces.add_dirs) {
        if let Ok(Ok(resolved)) = timeout(PATH_LIMIT, tokio::fs::canonicalize(&*path)).await {
            *path = resolved.to_string_lossy().into_owned();
        }
    }
    workspaces
}

fn failure_result(harness: impl Into<Value>, problem: Problem) -> Value {
    json!({"harness":harness.into(),"ok":false,"text":"","error":Value::from(problem),"exitCode":null,"signal":null,"stderr":"","durationMs":0})
}

/// What ends a process early: its caller, or a deadline.
struct Control<'a> {
    cancel: &'a CancellationToken,
    deadline: Option<Deadline>,
}

impl Control<'_> {
    fn stopped(&self) -> Option<Problem> {
        if self.cancel.is_cancelled() {
            return Some(Problem::new(ErrorKind::Aborted, "run was aborted"));
        }
        let deadline = self.deadline.as_ref();
        deadline
            .filter(|deadline| Instant::now() >= deadline.at)
            .map(|deadline| deadline.problem.clone())
    }
}

/// What a run leaves behind for its caller to settle, however early it fails.
#[derive(Default)]
struct Leftovers {
    containers: Vec<String>,
    watch: Option<RepositoryWatch>,
    commits: CommitSessions,
    /// The error that clients have already received as an event.
    last_emitted_error: Option<Value>,
}

async fn execute_inner(
    spec: RunSpec,
    tmp: &Path,
    events: &Option<EventSender>,
    control: &Control<'_>,
    leftovers: &mut Leftovers,
) -> Value {
    let provider = spec.task.provider;
    let fail = |problem| failure_result(provider.name, problem);
    if let Some(problem) = control.stopped() {
        return fail(problem);
    }
    for dir in spec.task.workspaces.iter() {
        match timeout(PATH_LIMIT, tokio::fs::metadata(dir)).await {
            Ok(Ok(info)) if info.is_dir() => {}
            _ => {
                return fail(Problem::new(
                    ErrorKind::InvalidSpec,
                    format!("not a directory: {dir}"),
                ));
            }
        }
    }
    if let Sandbox::Docker { options, .. } = &spec.sandbox {
        for dir in &options.mounts {
            if !matches!(
                timeout(PATH_LIMIT, tokio::fs::metadata(dir)).await,
                Ok(Ok(_))
            ) {
                return fail(Problem::new(
                    ErrorKind::InvalidSpec,
                    format!("sandbox mount does not exist: {dir}"),
                ));
            }
        }
    }
    let ResolvedRun { task, placement } = match ResolvedRun::new(spec.task, spec.sandbox).await {
        Ok(run) => run,
        Err(problem) => return fail(Problem::new(ErrorKind::Spawn, problem)),
    };
    if let Err(problem) = images::validate_files(&task.images).await {
        return fail(Problem::new(ErrorKind::InvalidSpec, problem));
    }
    let Invocation {
        args,
        env: invocation_env,
        prompt,
    } = match provider.invocation(&task, &placement, tmp) {
        Ok(invocation) => invocation,
        Err(problem) => return fail(Problem::new(ErrorKind::InvalidSpec, problem)),
    };
    let caller_env: HashMap<String, String> = std::env::vars().collect();
    let base_env = build_child_env(caller_env.clone(), &task.env, task.billing.api_keys);
    let container_env = ContainerEnv::new(&task, &caller_env);
    let mut env = base_env.clone();
    env.extend(invocation_env);
    let bin = match &placement {
        Placement::Docker(_) => provider.executable.into(),
        Placement::Host => {
            let requested = spec.bin.as_ref();
            let bin = requested.or_else(|| env.get(provider.bin_variable));
            resolve_executable(bin.map_or(provider.executable, String::as_str), &env)
        }
    };
    let login = if task.billing.requires_subscription {
        match LoginCheck::required(provider, &placement, &bin, &base_env) {
            Ok(login) => login,
            Err(problem) => return fail(problem),
        }
    } else {
        None
    };
    if let Some(problem) = control.stopped() {
        return fail(problem);
    }
    let (bin, args, input) = match &placement {
        Placement::Docker(container) => {
            if let Err(problem) = sandbox::share_scratch(tmp) {
                return fail(Problem::new(
                    ErrorKind::Spawn,
                    format!("could not prepare the scratch directory: {problem}"),
                ));
            }
            // Repositories that exist already have to be known before the container and its mounts are created.
            let writable = sandbox::writable_directories(&task, &container.options);
            let watch = RepositoryWatch::start(writable).await;
            let command = sandbox::ContainerCommand::Provider {
                task: &task,
                args: &args,
                prompt_bytes: prompt.len(),
                scratch: tmp,
                existing_repositories: watch.existing(),
            };
            let mut plan = match timeout(
                Duration::from_secs(30),
                sandbox::plan_launch(provider, container, command, &container_env),
            )
            .await
            {
                Ok(Ok(plan)) => plan,
                Ok(Err(problem)) => return fail(Problem::new(ErrorKind::Spawn, problem)),
                Err(_) => {
                    return fail(Problem::new(
                        ErrorKind::Spawn,
                        "Docker preparation exceeded 30000 ms",
                    ));
                }
            };
            leftovers.containers.push(plan.name.clone());
            // The daemon may allocate after an interrupted CLI. Settle create before removing its reserved name.
            if let Err(problem) = plan.create().await {
                return fail(control.stopped().unwrap_or_else(|| {
                    Problem::new(
                        ErrorKind::Spawn,
                        format!("could not create the container: {problem}"),
                    )
                }));
            }
            leftovers.watch = Some(watch);
            leftovers.commits = std::mem::take(&mut plan.commits).hand_over();
            // The Docker client keeps the caller's own settings; the run's `env` belongs to the container.
            env = caller_env;
            let input = ProcessInput::Supervised {
                prompt,
                ready: launch_gate(
                    &container.options,
                    plan.name.clone(),
                    login,
                    control.cancel.clone(),
                ),
            };
            ("docker".to_owned(), plan.start_args, input)
        }
        Placement::Host => {
            if let Some(login) = login {
                let host = StatusTarget::Host {
                    bin: bin.clone(),
                    env: base_env,
                };
                if let Err(problem) = login.verify(host, control).await {
                    return fail(control.stopped().unwrap_or(problem));
                }
            }
            (bin, args, ProcessInput::UntilEof(prompt))
        }
    };
    if let Some(problem) = control.stopped() {
        return fail(problem);
    }
    let mut parser = Parser::new(&task);
    let agent = Process {
        bin: &bin,
        args: &args,
        input,
        cwd: match &placement {
            Placement::Docker(_) => Some(tmp),
            Placement::Host => task.workspaces.cwd.as_deref().map(Path::new),
        },
        env: &env,
        max_record_bytes: spec.max_record_bytes.unwrap_or(RECORD_LIMIT),
    };
    let mut process = run_process(agent, control, |line| {
        for mut event in parser.parse_line(line) {
            let billing = task.billing.requires_subscription
                && event["type"] == "start"
                && event["auth"] == "api-key";
            if let Some(problem) = Problem::from_json(&event["error"]) {
                let problem = Value::from(homes::explain_missing_session(problem, &placement));
                leftovers.last_emitted_error = Some(problem.clone());
                event["error"] = problem;
            }
            let overflow = emit(events, event);
            if billing {
                return Some(Problem::new(
                    ErrorKind::Billing,
                    format!(
                        "{} would bill an API key instead of the subscription",
                        provider.name
                    ),
                ));
            }
            if let Some(problem) = overflow {
                return Some(problem);
            }
        }
        None
    })
    .await;
    let outcome = parser.finish();
    let mut problem = process.problem;
    if let (None, Placement::Docker(container), Some(name)) =
        (&problem, &placement, leftovers.containers.last())
    {
        process.code = container_events::exit_code(name, process.code).await;
        let limits = &container.options.limits;
        problem = limits::out_of_memory(name, process.code, provider.name, limits)
            .await
            .map(|message| Problem::new(ErrorKind::Agent, message));
    }
    if problem.is_none() {
        problem = outcome.problem;
    }
    if problem.is_none() && matches!(placement, Placement::Docker(_)) {
        problem = sandbox::launch_problem(process.code, &process.stderr)
            .map(|message| Problem::new(ErrorKind::Spawn, message));
    }
    if problem.is_none() && process.code != Some(0) {
        problem = provider.exit_problem(&process.stderr).or_else(|| {
            Some(Problem::new(
                ErrorKind::Agent,
                format!(
                    "{} exited with {}: {}",
                    provider.name,
                    process
                        .signal
                        .clone()
                        .or_else(|| process.code.map(|code| format!("code {code}")))
                        .unwrap_or_else(|| "an unknown status".into()),
                    last_line(&process.stderr)
                ),
            ))
        });
    }
    problem = problem.map(|problem| homes::explain_missing_session(problem, &placement));
    if problem.is_none() && !outcome.saw_terminal_event {
        problem = Some(Problem::new(
            ErrorKind::Agent,
            format!(
                "{} exited without reporting a result: {}",
                provider.name,
                last_line(&process.stderr)
            ),
        ));
    }
    if problem.is_none() && task.schema.is_some() && outcome.structured.is_none() {
        problem = Some(Problem::new(
            ErrorKind::Schema,
            "a schema was requested but the final answer was not valid JSON",
        ));
    }
    let mut result = json!({"harness":provider.name,"ok":problem.is_none(),"text":outcome.text,"exitCode":process.code,"signal":process.signal,"stderr":process.stderr,"durationMs":0});
    if let Some(session) = outcome.session_id {
        result["sessionId"] = session.into();
    }
    if let Some(structured) = outcome.structured {
        result["structured"] = structured;
    }
    if let Some(usage) = outcome.usage {
        result["usage"] = usage;
    }
    if let Some(problem) = problem {
        result["error"] = problem.into();
    }
    result
}

fn last_line(stderr: &str) -> &str {
    stderr.trim().lines().last().unwrap_or("(no stderr)")
}

/// Resolves once the provider may receive its prompt, or explains why it must not.
type LaunchGate = Pin<Box<dyn Future<Output = Result<(), Problem>> + Send>>;

/// How long the Docker client may take to exit after its container ended.
const EXIT_REPORT_LIMIT: Duration = Duration::from_secs(30);

/// Opens when the container passed its launch checks. A container that ends during the checks makes them fail too,
/// but its own exit status and stderr describe that failure, so the gate then leaves the report to its process.
fn launch_gate(
    options: &DockerOptions,
    container: String,
    login: Option<LoginCheck>,
    cancel: CancellationToken,
) -> LaunchGate {
    let checks = launch_checks(options, container.clone(), login, cancel);
    Box::pin(async move {
        let Err(refusal) = checks.await else {
            return Ok(());
        };
        if !sandbox::accepts_commands(&container).await {
            tokio::time::sleep(EXIT_REPORT_LIMIT).await;
        }
        Err(refusal)
    })
}

/// Restricts the network of the run's container, then confirms the login in that same container.
fn launch_checks(
    options: &DockerOptions,
    container: String,
    login: Option<LoginCheck>,
    cancel: CancellationToken,
) -> LaunchGate {
    let restricted = options.network.is_restricted();
    let network = sandbox::prepare_network(&options.network, &container);
    let limits = options.limits.clone();
    Box::pin(async move {
        network
            .await
            .map_err(|message| Problem::new(ErrorKind::Spawn, message))?;
        let Some(login) = login else {
            return Ok(());
        };
        // Restricting the network has already waited for the container.
        if !restricted {
            sandbox::wait_for_start(&container)
                .await
                .map_err(|problem| {
                    Problem::new(
                        ErrorKind::Spawn,
                        format!("could not check the login: {problem}"),
                    )
                })?;
        }
        let target = StatusTarget::Container {
            name: container,
            limits,
        };
        // The run's own deadline stops the container, and this query with it.
        let control = Control {
            cancel: &cancel,
            deadline: None,
        };
        login.verify(target, &control).await
    })
}

static LOGIN_CACHE: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
/// Bounds one status query, which includes a slow entrypoint of a custom image.
const STATUS_LIMIT: Duration = Duration::from_secs(30);

/// A subscription login that must be confirmed before the provider receives its prompt.
struct LoginCheck {
    provider: &'static Provider,
    placement: Placement,
    login: SubscriptionLogin,
    cache_key: String,
}

impl LoginCheck {
    /// Refuses an environment that would bill an API key. Returns `None` while an earlier success is fresh.
    fn required(
        provider: &'static Provider,
        placement: &Placement,
        bin: &str,
        env: &HashMap<String, String>,
    ) -> Result<Option<Self>, Problem> {
        let login = SubscriptionLogin::required(provider, env)?;
        // Debug output names every option, and the key never leaves this process.
        let sorted_env: BTreeMap<_, _> = env.iter().collect();
        let cache_key = sha256_hex(format!("{:?}", (provider.name, bin, placement, sorted_env)));
        let mut cache = LOGIN_CACHE
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap();
        cache.retain(|_, expiry| *expiry > Instant::now());
        if cache.contains_key(&cache_key) {
            return Ok(None);
        }
        Ok(Some(Self {
            provider,
            placement: placement.clone(),
            login,
            cache_key,
        }))
    }

    /// Asks the provider which login it would use, and remembers an eligible one.
    async fn verify(self, target: StatusTarget, control: &Control<'_>) -> Result<(), Problem> {
        let query = RunStatusQuery {
            provider: self.provider,
            target,
            control,
        };
        let verdict = self.login.verify(&self.placement, &query).await?;
        if let Some(problem) = verdict.problem {
            return Err(problem);
        }
        if !control.cancel.is_cancelled() {
            self.remember();
        }
        Ok(())
    }

    fn remember(self) {
        let mut cache = LOGIN_CACHE
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap();
        if cache.len() >= 256 {
            if let Some(oldest) = cache
                .iter()
                .min_by_key(|(_, expiry)| *expiry)
                .map(|(key, _)| key.clone())
            {
                cache.remove(&oldest);
            }
        }
        cache.insert(self.cache_key, Instant::now() + Duration::from_secs(60));
    }
}

/// Where the provider answers a status query.
enum StatusTarget {
    Host {
        bin: String,
        env: HashMap<String, String>,
    },
    /// The run's own container, which still waits for its prompt.
    Container {
        name: String,
        limits: ContainerLimits,
    },
}

struct RunStatusQuery<'a> {
    provider: &'static Provider,
    target: StatusTarget,
    control: &'a Control<'a>,
}

impl StatusQuery for RunStatusQuery<'_> {
    type Error = Problem;

    async fn ask(&self, unset: &[&str]) -> Result<LoginStatus, Problem> {
        ask_status(self.provider, &self.target, unset, self.control).await
    }
}

/// Runs the provider's status command without the variables in `unset`.
async fn ask_status(
    provider: &Provider,
    target: &StatusTarget,
    unset: &[&str],
    control: &Control<'_>,
) -> Result<LoginStatus, Problem> {
    let (bin, args, input, env) = match target {
        StatusTarget::Host { bin, env } => {
            let mut env = env.clone();
            env.retain(|name, _| !unset.contains(&name.as_str()));
            let input = ProcessInput::UntilEof(String::new());
            let status_args = provider.login.status_args;
            let status_args = status_args.iter().map(|arg| (*arg).into()).collect();
            (bin.as_str(), status_args, input, env)
        }
        StatusTarget::Container { name, .. } => {
            let args = container_login::query_args(name, provider, unset);
            let env = std::env::vars().collect();
            ("docker", args, ProcessInput::Unattached, env)
        }
    };
    let limit = Instant::now() + STATUS_LIMIT;
    let run_deadline = control.deadline.as_ref();
    let control = Control {
        cancel: control.cancel,
        deadline: Some(Deadline {
            at: run_deadline.map_or(limit, |run| run.at.min(limit)),
            problem: Problem::new(
                ErrorKind::Auth,
                format!(
                    "could not verify the login: {} status timed out",
                    provider.name
                ),
            ),
        }),
    };
    let mut stdout = Vec::new();
    let query = Process {
        bin,
        args: &args,
        input,
        cwd: None,
        env: &env,
        max_record_bytes: RECORD_LIMIT,
    };
    let output = run_process(query, &control, |line| {
        append_tail(&mut stdout, line.as_bytes(), 1024 * 1024);
        append_tail(&mut stdout, b"\n", 1024 * 1024);
        None
    })
    .await;
    if let Some(problem) = output.problem {
        return Err(problem);
    }
    if let StatusTarget::Container { name, limits } = target {
        if let Some(message) = limits::out_of_memory(name, output.code, provider.name, limits).await
        {
            return Err(Problem::new(ErrorKind::Agent, message));
        }
    }
    Ok(LoginStatus {
        code: output.code.unwrap_or(-1),
        stdout: String::from_utf8_lossy(&stdout).into(),
        stderr: output.stderr,
    })
}

struct ProcessOutput {
    code: Option<i32>,
    signal: Option<String>,
    stderr: String,
    problem: Option<Problem>,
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
        mut line: impl FnMut(&str) -> Option<Problem>,
    ) -> Option<Problem> {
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
                    return Some(Problem::new(
                        ErrorKind::Agent,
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
    fn end(&mut self, mut line: impl FnMut(&str) -> Option<Problem>) -> Option<Problem> {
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

struct Descendants {
    /// None for a Docker client: the daemon owns the provider's processes.
    lineage: Option<Lineage>,
    failure: Option<String>,
}
impl Descendants {
    async fn survivors(
        &mut self,
        leader: Option<u32>,
        freshness: Freshness,
        stderr: &mut Vec<u8>,
    ) -> Vec<i32> {
        let Some(lineage) = &mut self.lineage else {
            return Vec::new();
        };
        match lineage.inspect(leader, freshness).await {
            Ok(survivors) => {
                if self.failure.take().is_some() {
                    append_tail(
                        stderr,
                        b"\n[hbridge] Descendant tracking recovered.\n",
                        STDERR_LIMIT,
                    );
                }
                survivors
            }
            Err(message) => {
                if self.failure.as_ref() != Some(&message) {
                    append_tail(stderr, format!("\n[hbridge] Descendant tracking degraded: {message}; process-group termination remains available.\n").as_bytes(), STDERR_LIMIT);
                    self.failure = Some(message);
                }
                Vec::new()
            }
        }
    }
}

/// `children` must come from an inspection with `Freshness::Now`.
fn signal_processes(leader: Option<u32>, children: &[i32], signal: i32) {
    #[cfg(unix)]
    {
        if let Some(leader) = leader {
            signal_group(leader, signal);
        }
        for pid in children {
            // SAFETY: `kill` accesses no memory. The IDs are from an inspection that just ended. It omits init and
            // hbridge itself, and drops a known ID that a later process received.
            unsafe { libc::kill(*pid, signal) };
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

/// How a process receives its prompt.
enum ProcessInput {
    /// The provider reads its prompt to end of file.
    UntilEof(String),
    /// The container supervisor waits until `ready` succeeds and the prompt arrives. Stdin then stays
    /// open, because its end tells the supervisor that hbridge is gone.
    Supervised { prompt: String, ready: LaunchGate },
    /// A Docker client that runs a command which reads nothing.
    Unattached,
}

impl ProcessInput {
    /// Feeds the process. Returns only when nothing more will be written.
    async fn deliver(
        self,
        mut stdin: tokio::process::ChildStdin,
        failed: oneshot::Sender<Problem>,
    ) {
        match self {
            Self::UntilEof(prompt) => {
                let _ = stdin.write_all(prompt.as_bytes()).await;
                let _ = stdin.shutdown().await;
            }
            Self::Supervised { prompt, ready } => {
                if let Err(problem) = ready.await {
                    let _ = failed.send(problem);
                } else {
                    let _ = stdin.write_all(prompt.as_bytes()).await;
                    let _ = stdin.flush().await;
                }
                // After a failure too, or the supervisor's exit could be reported instead of the reason.
                std::future::pending::<()>().await;
            }
            Self::Unattached => {}
        }
    }
}

/// A process that reports one record per line of output.
struct Process<'a> {
    bin: &'a str,
    args: &'a [String],
    input: ProcessInput,
    cwd: Option<&'a Path>,
    /// The whole environment: nothing else is inherited.
    env: &'a HashMap<String, String>,
    max_record_bytes: usize,
}

/// Runs until the process and its descendants are gone. `on_line` ends the run early by returning a problem.
async fn run_process(
    process: Process<'_>,
    control: &Control<'_>,
    mut on_line: impl FnMut(&str) -> Option<Problem>,
) -> ProcessOutput {
    let Process {
        bin,
        args,
        input,
        cwd,
        env,
        max_record_bytes,
    } = process;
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
                problem: Some(Problem::new(
                    ErrorKind::Spawn,
                    format!("could not start {bin}: {problem}"),
                )),
            };
        }
    };
    let pid = child.id();
    let _group = ProcessGroupGuard(pid);
    let mut tracker = Descendants {
        lineage: matches!(input, ProcessInput::UntilEof(_)).then(Lineage::of_started_leader),
        failure: None,
    };
    let (launch_failed, mut launch_failure) = oneshot::channel();
    let mut awaiting_launch = true;
    let mut launch_refused = false;
    // Dropping the set stops delivery and closes stdin.
    let mut delivery = JoinSet::new();
    delivery.spawn(input.deliver(child.stdin.take().unwrap(), launch_failed));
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
    let mut poll = inspection_timer();
    let far = Instant::now() + Duration::from_secs(365 * 86400);
    let deadline = control.deadline.as_ref();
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
                match exited { Ok(exited) => status = Some(exited), Err(e) => { problem.get_or_insert_with(|| Problem::new(ErrorKind::Agent, e.to_string())); break; } }
                let children = tracker.survivors(child.id(), Freshness::Now, &mut stderr).await;
                signal_processes(pid, &children, libc::SIGKILL);
                kill_at = None;
                drain_at = Some(Instant::now() + Duration::from_secs(1));
            },
            _ = control.cancel.cancelled(), if status.is_none() && problem.is_none() => { problem = Some(Problem::new(ErrorKind::Aborted, "run was aborted")); },
            _ = tokio::time::sleep_until(deadline.map_or(far, |deadline| deadline.at)), if status.is_none() && problem.is_none() => { problem = deadline.map(|deadline| deadline.problem.clone()); },
            _ = tokio::time::sleep_until(kill_at.unwrap_or(far)), if kill_at.is_some() => {
                let children = tracker.survivors(child.id(), Freshness::Now, &mut stderr).await;
                signal_processes(pid, &children, libc::SIGKILL);
                let _ = child.start_kill();
                kill_at = None;
            },
            _ = tokio::time::sleep_until(drain_at.unwrap_or(far)), if drain_at.is_some() => { break; },
            // A process that already exited was not stopped by its gate, so its own status stands.
            failure = &mut launch_failure, if awaiting_launch && status.is_none() => {
                awaiting_launch = false;
                if let Ok(failure) = failure { launch_refused = true; problem.get_or_insert(failure); }
            },
            _ = poll.tick(), if status.is_none() && tracker.lineage.is_some() => { tracker.survivors(child.id(), Freshness::LatestTick, &mut stderr).await; },
        }
        if problem.is_some() && status.is_none() && kill_at.is_none() {
            let children = tracker
                .survivors(child.id(), Freshness::Now, &mut stderr)
                .await;
            signal_processes(pid, &children, libc::SIGTERM);
            #[cfg(not(unix))]
            {
                let _ = child.start_kill();
            }
            kill_at = Some(Instant::now() + Duration::from_secs(3));
        }
    }
    drop(delivery);
    if out_open && problem.is_none() {
        problem = framer.end(&mut on_line);
    }
    // A provider that never received its prompt has no exit status; this one is the supervisor's.
    let status = status.filter(|_| !launch_refused);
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
mod unlisted_provider_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run_spec::{ApiKeys, Permission};

    fn until_done(cancel: &CancellationToken) -> Control<'_> {
        Control {
            cancel,
            deadline: None,
        }
    }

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
            assert!(RunSpec::decode(&spec).is_err(), "{images}");
        }
        let accepted = vec![path("ok.png"), path("upper.JPEG")];
        let spec = json!({"harness":"codex","prompt":"look","images":accepted});
        assert!(RunSpec::decode(&spec).is_ok());
        assert!(crate::images::validate_files(&accepted).await.is_ok());
        let relative =
            RunSpec::decode(&json!({"harness":"codex","prompt":"look","images":["pics/a.png"]}))
                .unwrap()
                .with_absolute_paths();
        let expected = std::env::current_dir().unwrap().join("pics/a.png");
        assert_eq!(relative.task.images, [expected.to_string_lossy()]);
    }

    #[test]
    fn defaults_preserve_independent_billing_choices() {
        let default = RunSpec::decode(&json!({"harness":"claude","prompt":"hi"})).unwrap();
        assert!(matches!(default.sandbox, Sandbox::Docker { .. }));
        assert_eq!(default.task.permission, Permission::ReadOnly);
        assert!(default.task.billing.requires_subscription);
        let explicit = RunSpec::decode(&json!({"harness":"codex","prompt":"hi","allowApiKeys":true,"requireSubscription":true,"sandbox":false})).unwrap();
        assert!(explicit.task.billing.requires_subscription);
        assert_eq!(explicit.task.billing.api_keys, ApiKeys::Allowed);
        assert!(matches!(explicit.sandbox, Sandbox::Host));
        assert!(
            RunSpec::decode(&json!({"harness":"claude","prompt":"hi","maxRecordBytes":0})).is_err()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_default_deadline_stops_a_run_unless_the_caller_removes_it() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-provider.py");
        let spec = |mode: &str| {
            json!({"harness":"claude","prompt":"hi","sandbox":false,"requireSubscription":false,
                "bin":fixture,"env":{"FAKE_MODE":mode}})
        };
        // The run began long ago, so the default 60 minutes end almost at once.
        let started = Instant::now() - Duration::from_secs(60 * 60) + Duration::from_millis(500);
        let run = execute_since(started, spec("hang"), None, CancellationToken::new());
        let result = timeout(Duration::from_secs(20), run)
            .await
            .expect("no default deadline applied");
        assert_eq!(result["error"]["kind"], "timeout", "{result}");
        let message = result["error"]["message"].as_str().unwrap();
        assert!(message.contains("60 minutes, the default"), "{message}");
        let mut unlimited = spec("ok");
        unlimited["timeoutMs"] = json!(0);
        let started = started - Duration::from_secs(60 * 60);
        let result = execute_since(started, unlimited, None, CancellationToken::new()).await;
        assert_eq!(result["ok"], true, "{result}");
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
        let started = Instant::now();
        let output = run_process(
            Process {
                bin: "/bin/sh",
                args: &["-c".into(), "sleep 30 & wait".into()],
                input: ProcessInput::UntilEof(String::new()),
                cwd: None,
                env: &std::env::vars().collect(),
                max_record_bytes: RECORD_LIMIT,
            },
            &Control {
                cancel: &CancellationToken::new(),
                deadline: Some(Deadline {
                    at: started + Duration::from_millis(100),
                    problem: Problem::new(ErrorKind::Timeout, "too slow"),
                }),
            },
            |_| None,
        )
        .await;
        assert_eq!(output.problem.unwrap().kind, ErrorKind::Timeout);
        assert!(started.elapsed() < Duration::from_secs(8));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_refused_launch_reports_its_reason_and_withholds_the_prompt() {
        let tmp = tempfile::tempdir().unwrap();
        // Like the supervisor, this process exits as soon as its input ends or its prompt arrives.
        let supervisor = "read -r prompt && touch prompted; exit 126";
        let refusal = Problem::new(ErrorKind::Auth, "not logged in");
        let output = run_process(
            Process {
                bin: "/bin/sh",
                args: &["-c".into(), supervisor.into()],
                input: ProcessInput::Supervised {
                    prompt: "secret\n".into(),
                    ready: Box::pin(std::future::ready(Err(refusal.clone()))),
                },
                cwd: Some(tmp.path()),
                env: &std::env::vars().collect(),
                max_record_bytes: RECORD_LIMIT,
            },
            &until_done(&CancellationToken::new()),
            |_| None,
        )
        .await;
        assert_eq!(output.problem, Some(refusal));
        assert_eq!((output.code, output.signal), (None, None));
        assert!(!tmp.path().join("prompted").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn native_runner_drains_final_record_and_bounds_stderr() {
        let mut lines = Vec::new();
        let output = run_process(
            Process {
                bin: "/bin/sh",
                args: &[
                    "-c".into(),
                    "printf 'one\\r\\ntwo'; head -c 100000 /dev/zero >&2".into(),
                ],
                input: ProcessInput::UntilEof(String::new()),
                cwd: None,
                env: &std::env::vars().collect(),
                max_record_bytes: RECORD_LIMIT,
            },
            &until_done(&CancellationToken::new()),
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

//! Docker ownership and filesystem protection shared by every language client.
use crate::agent_image;
use crate::commits::CommitSessions;
use crate::container_login;
use crate::environment::{ContainerEnv, api_key_variables};
use crate::git_protection::{self, AgentAccess};
use crate::homes::Home;
use crate::mounts::MountSet;
use crate::network_policy::{self, BlockedRanges, NetworkChoice};
#[cfg(unix)]
use crate::processes::signal_group;
use crate::providers::Provider;
use crate::run_spec::{Container, DockerOptions, Permission, Task};
use regex::Regex;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::future::Future;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::time::Duration;
use tempfile::NamedTempFile;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::time::{Instant, timeout};

pub const DEFAULT_IMAGE: &str = "hbridge-agent";
/// Persistent volume with provider logins and sessions.
pub const CONTAINER_HOME: &str = "/home/node";
const SUPERVISOR: &str = include_str!("../docker/supervise.sh");
/// Exit code the supervisor uses when it does not start the provider.
const SUPERVISOR_REFUSED: i32 = 126;
const FIREWALL: &str = include_str!("../docker/firewall.sh");
/// The daemon may be slow to allocate, and create must settle before its name can be removed.
const CREATE_LIMIT: Duration = Duration::from_secs(60);
const START_LIMIT: Duration = Duration::from_secs(30);
const START_POLL: Duration = Duration::from_millis(20);
const REMOVAL_ATTEMPTS: u32 = 3;
/// Part of the daemon's answer while another request, such as its own `--rm` cleanup, removes a container.
const REMOVAL_IN_PROGRESS: &str = "is already in progress";
const REMOVAL_POLL: Duration = Duration::from_millis(100);
/// Docker rejects `env` file lines of 64 KiB.
const ENV_FILE_LINE_LIMIT: usize = 60 * 1024;
/// Applied to every container; `dockerArgs` follow and may override the numeric limits.
/// The process limit stops fork bombs. The scores make the host prefer its own services over an agent
/// when memory or CPU runs out. `limits` adds the caller's memory and CPU limits or their defaults.
const CONTAINER_LIMITS: [&str; 9] = [
    "--rm",
    "-i",
    "--init",
    "--pull=never",
    "--cap-drop=ALL",
    "--security-opt=no-new-privileges",
    "--pids-limit=4096",
    "--oom-score-adj=500",
    "--cpu-shares=512",
];

pub(crate) fn absolute(path: impl AsRef<Path>) -> PathBuf {
    let path = path.as_ref();
    let joined = if path.is_absolute() {
        path.to_owned()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let mut clean = PathBuf::new();
    for part in joined.components() {
        match part {
            Component::ParentDir => {
                clean.pop();
            }
            Component::CurDir => {}
            part => clean.push(part.as_os_str()),
        }
    }
    clean
}

/// A container ready to be created. Its `env` file lives until the plan is dropped.
pub struct DockerPlan {
    pub name: String,
    pub create_args: Vec<String>,
    pub start_args: Vec<String>,
    image: String,
    /// Values too irregular for an `env` file, handed over through the Docker client's environment.
    client_env: HashMap<String, String>,
    pub(crate) commits: CommitSessions,
    _env_file: Option<NamedTempFile>,
}

impl DockerPlan {
    pub async fn create(&self) -> Result<(), String> {
        docker_output(&self.create_args, Some(&self.client_env), CREATE_LIMIT)
            .await
            .map(drop)
            .map_err(|problem| agent_image::explain_missing(problem, &self.image))
    }
}

/// What the container runs.
pub enum ContainerCommand<'a> {
    /// The provider, supervised so that it cannot outlive hbridge.
    Provider {
        task: &'a Task,
        args: &'a [String],
        prompt_bytes: usize,
        /// Files prepared for this run, at the same path as on the host.
        scratch: &'a Path,
        /// Directories with a `.git` entry below `writable_directories`.
        existing_repositories: &'a [PathBuf],
    },
    /// A short query such as login status. It gets the login but no workspace.
    Probe {
        program: &'a str,
        args: &'a [String],
    },
}

/// Resolves once the container may receive its prompt.
pub type Readiness = Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;

pub async fn plan_launch(
    provider: &Provider,
    container: &Container,
    command: ContainerCommand<'_>,
    env: &ContainerEnv,
) -> Result<DockerPlan, String> {
    let options = &container.options;
    let harness = provider.name;
    let name = format!(
        "hbridge-{harness}-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    );
    let mut args = vec!["create".to_owned(), "--name".into(), name.clone()];
    args.extend(CONTAINER_LIMITS.map(str::to_owned));
    args.extend(options.limits.flags());
    args.extend(ownership_labels(harness));
    args.extend(home_mount(&container.home));
    let mut client_env = HashMap::new();
    let env_file = environment_flags(env, &mut args, &mut client_env)?;
    if let NetworkChoice::Named(network) = &options.network {
        args.extend(["--network".into(), network.clone()]);
    }
    let mut commits = CommitSessions::default();
    if let ContainerCommand::Provider {
        task,
        scratch,
        existing_repositories,
        ..
    } = command
    {
        args.push(container_login::ENVIRONMENT_MOUNT.into());
        let flags = workspace_flags(task, options, scratch, existing_repositories, &mut commits);
        args.extend(flags.await?);
    }
    args.extend(options.docker_args.iter().cloned());
    args.push(options.image.clone());
    let (program, program_args, attach_flag) = match command {
        ContainerCommand::Provider {
            task,
            args: provider_args,
            prompt_bytes,
            ..
        } => {
            args.extend(["sh", "-c", SUPERVISOR, "hbridge"].map(str::to_owned));
            args.push(container_login::ENVIRONMENT_FILE.into());
            args.push(prompt_bytes.to_string());
            args.extend(required_access(task));
            args.extend(
                commits
                    .container_paths()
                    .map(|path| format!("write:{path}")),
            );
            args.push("--".into());
            if task.billing.requires_subscription {
                args.extend(without_api_keys());
            }
            (provider.executable, provider_args, "-ai")
        }
        ContainerCommand::Probe {
            program,
            args: query,
        } => {
            args.extend(without_api_keys());
            (program, query, "-a")
        }
    };
    args.push(program.into());
    args.extend_from_slice(program_args);
    Ok(DockerPlan {
        start_args: vec!["start".into(), attach_flag.into(), name.clone()],
        name,
        create_args: args,
        image: options.image.clone(),
        client_env,
        commits,
        _env_file: env_file,
    })
}

/// Creates a container that applies one of hbridge's own scripts to files of an agent. It has no network, login, or
/// workspace, and Docker does not log its output. The caller appends the arguments for `sh`.
pub(crate) fn offline_container(
    name: &str,
    options: &DockerOptions,
    mounts: &MountSet,
) -> Vec<String> {
    let mut args = vec!["create".to_owned(), "--name".into(), name.into()];
    args.extend(CONTAINER_LIMITS.map(str::to_owned));
    args.extend(options.limits.flags());
    args.extend(ownership_labels("commits"));
    args.extend(["--network=none", "--log-driver=none", "--entrypoint=sh"].map(str::to_owned));
    args.extend(mounts.flags());
    args.push(options.image.clone());
    args
}

/// Starts a command without the provider keys an image or its entrypoint may define.
pub(crate) fn without_api_keys() -> Vec<String> {
    let mut args = vec!["env".to_owned()];
    for key in api_key_variables() {
        args.extend(["-u".into(), key.to_owned()]);
    }
    args
}

/// `hbridge docker gc` finds abandoned containers by these labels.
fn ownership_labels(harness: &str) -> Vec<String> {
    vec![
        "--label".into(),
        "hbridge=1".into(),
        "--label".into(),
        format!("hbridge.pid={}", std::process::id()),
        "--label".into(),
        format!("hbridge.harness={harness}"),
    ]
}

fn home_mount(home: &Home) -> Vec<String> {
    vec![
        "--mount".into(),
        format!(
            "type=volume,source={},target={CONTAINER_HOME}",
            home.volume()
        ),
    ]
}

/// `HOME` is fresh for each run, so shell and tool startup files cannot carry over between projects.
/// Only provider logins and sessions persist, in the volume.
fn default_environment() -> Vec<(&'static str, String)> {
    let mut variables = vec![("HOME", "/tmp".to_owned())];
    variables.extend(Provider::all().map(|provider| {
        let state = &provider.state;
        (state.variable, format!("{CONTAINER_HOME}/{}", state.name))
    }));
    variables
}

/// Passes variables without exposing values in process arguments or changing the Docker client itself:
/// a run's `PATH` or `DOCKER_HOST` belongs to the container, not to the `docker` command on the host.
fn environment_flags(
    env: &ContainerEnv,
    args: &mut Vec<String>,
    client_env: &mut HashMap<String, String>,
) -> Result<Option<NamedTempFile>, String> {
    for (name, value) in default_environment() {
        if !env.explicit.contains_key(name) {
            args.extend(["-e".into(), format!("{name}={value}")]);
        }
    }
    for name in &env.inherited {
        args.extend(["-e".into(), name.clone()]);
    }
    let mut lines = String::new();
    for (name, value) in &env.explicit {
        if fits_env_file(name, value) {
            lines.push_str(&format!("{name}={value}\n"));
        } else {
            args.extend(["-e".into(), name.clone()]);
            client_env.insert(name.clone(), value.clone());
        }
    }
    if lines.is_empty() {
        return Ok(None);
    }
    let failed = |e: std::io::Error| format!("could not write the container environment: {e}");
    let mut file = NamedTempFile::with_prefix("hbridge-env-").map_err(failed)?;
    file.write_all(lines.as_bytes()).map_err(failed)?;
    args.extend([
        "--env-file".into(),
        file.path().to_string_lossy().into_owned(),
    ]);
    Ok(Some(file))
}

/// Docker reads one variable per line, trims leading space, treats `#` as a comment, and limits line length.
fn fits_env_file(name: &str, value: &str) -> bool {
    !name.starts_with('#')
        && !name.contains(char::is_whitespace)
        && !value.contains(['\n', '\r'])
        && name.len() + value.len() < ENV_FILE_LINE_LIMIT
}

/// Access the supervisor checks before starting the provider, so an ownership mismatch is reported
/// up front instead of surfacing as failed reads or edits.
fn required_access(task: &Task) -> Vec<String> {
    let access = match task.permission {
        Permission::ReadOnly => "read",
        Permission::Edit | Permission::Full => "write",
    };
    let workspaces = task.workspaces.iter();
    let mut paths = vec![format!("write:{CONTAINER_HOME}")];
    paths.extend(workspaces.map(|path| format!("{access}:{path}")));
    paths
}

/// The agent's user can differ from the caller's, for example when hbridge runs as root. A strict umask must
/// not hide the files prepared for the agent, such as the output schema.
pub(crate) fn share_scratch(tmp: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(tmp, std::fs::Permissions::from_mode(0o755))?;
    for entry in std::fs::read_dir(tmp)? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            std::fs::set_permissions(entry.path(), std::fs::Permissions::from_mode(0o644))?;
        }
    }
    Ok(())
}

/// Directories of the host that the agent can change: its workspaces, then those in `sandbox.mounts`.
pub(crate) fn writable_directories(task: &Task, options: &DockerOptions) -> Vec<PathBuf> {
    let workspaces = match task.permission {
        Permission::ReadOnly => None,
        Permission::Edit | Permission::Full => Some(task.workspaces.iter()),
    };
    let workspaces = workspaces.into_iter().flatten();
    let paths = workspaces.chain(&options.mounts).map(absolute);
    paths.filter(|path| path.is_dir()).collect()
}

async fn workspace_flags(
    task: &Task,
    options: &DockerOptions,
    tmp: &Path,
    existing_repositories: &[PathBuf],
    commits: &mut CommitSessions,
) -> Result<Vec<String>, String> {
    let writable = task.permission != Permission::ReadOnly;
    let workspaces: Vec<String> = task.workspaces.iter().cloned().collect();
    let mut mounts = MountSet::default();
    mounts.add(tmp, true)?;
    for dir in &workspaces {
        mounts.add(dir, writable)?;
    }
    // Providers read attached images at their host path, so each file appears there read-only.
    for image in &task.images {
        mounts.add(image, false)?;
    }
    for dir in &options.mounts {
        mounts.add(dir, true)?;
    }
    let git = git_protection::plan(&AgentAccess {
        workspaces: &workspaces,
        extra_mounts: &options.mounts,
        scratch: tmp,
        writable_workspaces: writable,
        allow_commits: options.allow_commits,
        existing_repositories,
    })
    .await?;
    for path in git.metadata {
        mounts.add(path, false)?;
    }
    for path in &git.read_only {
        mounts.protect(path)?;
    }
    *commits = CommitSessions::prepare(git.commit_checkouts, options).await?;
    commits.mount(&mut mounts)?;
    let forbidden = Regex::new(
        r"^(--(mount|volume|volumes-from|privileged|cap-add|device|security-opt)(=|$)|-v)",
    )
    .unwrap();
    if mounts.has_protected_paths()
        && options
            .docker_args
            .iter()
            .any(|arg| forbidden.is_match(arg))
    {
        return Err(
            "dockerArgs mount or privilege overrides are unsupported with Git protection".into(),
        );
    }
    for path in &git.reopened {
        mounts.reopen(path);
    }
    mounts.check()?;
    let mut flags = mounts.flags();
    if git.has_checkout {
        // The top of the checkout is not a mount if the workspace is further down, so Git has to look beyond it.
        flags.extend(["-e".into(), "GIT_DISCOVERY_ACROSS_FILESYSTEM=1".into()]);
    }
    let cwd = task.workspaces.cwd.clone();
    flags.extend([
        "-w".into(),
        cwd.unwrap_or_else(|| tmp.to_string_lossy().into_owned()),
    ]);
    Ok(flags)
}

/// Blocks the host, private networks, cloud metadata, and configured ranges before the agent receives its prompt.
pub fn prepare_network(network: &NetworkChoice, container: &str) -> Readiness {
    match network {
        NetworkChoice::Named(_) | NetworkChoice::DockerArgs => Box::pin(std::future::ready(Ok(()))),
        NetworkChoice::Restricted { blocked } => restrict_network(
            container.to_owned(),
            network_policy::blocked_ranges(blocked),
        ),
    }
}

fn restrict_network(container: String, blocked: Result<BlockedRanges, String>) -> Readiness {
    Box::pin(async move {
        let applied = match blocked {
            Ok(blocked) => apply_firewall(&container, &blocked).await,
            Err(problem) => Err(problem),
        };
        applied.map_err(|problem| format!("could not restrict the container network: {problem}"))
    })
}

async fn apply_firewall(container: &str, blocked: &BlockedRanges) -> Result<(), String> {
    let network = wait_for_start(container).await?;
    // These rules must never be applied to a namespace shared with the host.
    if !matches!(network.as_str(), "bridge" | "default") {
        return Err(format!("unexpected network \"{network}\""));
    }
    let apply = [
        "exec",
        "--privileged",
        "--user",
        "0",
        container,
        "sh",
        "-c",
        FIREWALL,
        "hbridge",
        &blocked.ipv4,
        &blocked.ipv6,
    ]
    .map(str::to_owned);
    docker_output(&apply, None, START_LIMIT).await.map(drop)
}

/// Waits until the container runs, which `docker exec` requires, and returns its network mode.
pub(crate) async fn wait_for_start(container: &str) -> Result<String, String> {
    let deadline = Instant::now() + START_LIMIT;
    let state = "{{.State.Status}} {{.HostConfig.NetworkMode}}";
    let inspect = ["inspect", "--format", state, container].map(str::to_owned);
    loop {
        let status = docker_output(&inspect, None, START_LIMIT).await?;
        match status.trim().split_once(' ') {
            Some(("running", network)) => return Ok(network.to_owned()),
            Some(("created", _)) if Instant::now() < deadline => {
                tokio::time::sleep(START_POLL).await;
            }
            _ => return Err(format!("unexpected state \"{}\"", status.trim())),
        }
    }
}

/// Whether the container still runs. Only a new process inside proves that: when a container ends, the daemon reports
/// the end of the commands in it before it stops calling the container itself running.
pub(crate) async fn accepts_commands(container: &str) -> bool {
    let probe = ["exec", container, "true"].map(str::to_owned);
    docker_output(&probe, None, START_LIMIT).await.is_ok()
}

/// The supervisor's own diagnostic, when it refused to start the provider.
pub fn launch_problem(code: Option<i32>, stderr: &str) -> Option<String> {
    if code != Some(SUPERVISOR_REFUSED) {
        return None;
    }
    stderr
        .lines()
        .find_map(|line| line.strip_prefix("hbridge: "))
        .map(str::to_owned)
}

/// Runs a Docker client command with finite buffers and a drain deadline. The client inherits hbridge's
/// environment, plus `extra_env`.
pub async fn docker_output(
    args: &[String],
    extra_env: Option<&HashMap<String, String>>,
    budget: Duration,
) -> Result<String, String> {
    let mut command = Command::new("docker");
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(env) = extra_env {
        command.envs(env);
    }
    #[cfg(unix)]
    {
        command.process_group(0);
    }
    let mut child = command
        .spawn()
        .map_err(|e| format!("could not start docker: {e}"))?;
    let pid = child.id();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let mut output_task = tokio::spawn(read_bounded(stdout, 16 * 1024 * 1024, false));
    let mut error_task = tokio::spawn(read_bounded(stderr, 64 * 1024, true));
    let _guard = CaptureGuard {
        pid,
        tasks: vec![output_task.abort_handle(), error_task.abort_handle()],
    };
    let status = timeout(budget, child.wait()).await;
    if status.is_err() {
        #[cfg(unix)]
        if let Some(pid) = pid {
            signal_group(pid, libc::SIGKILL);
        }
        let _ = timeout(Duration::from_secs(1), child.kill()).await;
    }
    #[cfg(unix)]
    if let Some(pid) = pid {
        signal_group(pid, libc::SIGKILL);
    }
    let output = timeout(Duration::from_secs(1), async {
        tokio::join!(&mut output_task, &mut error_task)
    })
    .await;
    let (stdout, stderr) = match output {
        Ok((a, b)) => (
            a.map_err(|e| e.to_string())??,
            b.map_err(|e| e.to_string())??,
        ),
        Err(_) => {
            output_task.abort();
            error_task.abort();
            return Err("docker output drain timed out".into());
        }
    };
    let status = status
        .map_err(|_| "docker command timed out".to_owned())?
        .map_err(|e| e.to_string())?;
    if !status.success() {
        return Err(String::from_utf8_lossy(&stderr).trim().to_owned());
    }
    Ok(String::from_utf8_lossy(&stdout).into())
}

struct CaptureGuard {
    pid: Option<u32>,
    tasks: Vec<tokio::task::AbortHandle>,
}
impl Drop for CaptureGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.pid {
            signal_group(pid, libc::SIGKILL);
        }
        for task in &self.tasks {
            task.abort();
        }
    }
}

pub(crate) async fn read_bounded<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    limit: usize,
    tail: bool,
) -> Result<Vec<u8>, String> {
    let mut output = Vec::new();
    let mut buf = [0; 8192];
    let mut overflow = false;
    loop {
        let size = reader.read(&mut buf).await.map_err(|e| e.to_string())?;
        if size == 0 {
            break;
        }
        if overflow {
            continue;
        }
        output.extend_from_slice(&buf[..size]);
        if output.len() > limit {
            if tail {
                output.drain(..output.len() - limit);
            } else {
                overflow = true;
                output.clear();
            }
        }
    }
    if overflow {
        Err(format!("docker output exceeded {limit} bytes"))
    } else {
        Ok(output)
    }
}

/// Removal and authoritative absence probes share one total twenty-second budget. A removal the daemon already
/// started, because the container exited, is awaited instead of counting as a failed attempt.
pub async fn remove_container(name: &str) -> Option<Value> {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut message = "cleanup budget exhausted".to_owned();
    let mut attempts = 0;
    while attempts < REMOVAL_ATTEMPTS {
        let mut in_progress = false;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match docker_output(&["rm".into(), "-f".into(), name.into()], None, remaining).await {
            Ok(output) if output.lines().any(|line| line.trim() == name) => return None,
            Ok(_) => message = "Docker did not confirm removal".into(),
            Err(error) => {
                in_progress = error.contains(REMOVAL_IN_PROGRESS);
                message = error;
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match docker_output(
            &[
                "ps".into(),
                "-a".into(),
                "--format".into(),
                "{{.Names}}".into(),
            ],
            None,
            remaining,
        )
        .await
        {
            Ok(listing) if !listing.lines().any(|line| line.trim() == name) => return None,
            Ok(_) => {}
            Err(error) => message.push_str(&format!("; could not verify absence: {error}")),
        }
        if in_progress {
            tokio::time::sleep(REMOVAL_POLL).await;
        } else {
            attempts += 1;
        }
    }
    Some(json!({"resource":"container", "name":name, "message":message}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run_spec::{Harness, testing};

    #[tokio::test]
    async fn docker_mounts_images_readonly() {
        // Edit permission makes workspaces writable; attached images stay read-only regardless.
        let spec = json!({
            "harness":"codex", "permission":"edit", "sandbox":{"kind":"docker"},
            "images":["/photos/a.png", "/other/b.jpg"]
        });
        let container = testing::container(spec["sandbox"].clone());
        let command = ContainerCommand::Provider {
            task: &testing::spec(spec).task,
            args: &[],
            prompt_bytes: 0,
            scratch: Path::new("/tmp/test"),
            existing_repositories: &[],
        };
        let env = ContainerEnv::default();
        let plan = plan_launch(Harness::Codex.provider(), &container, command, &env)
            .await
            .unwrap();
        let mounts: Vec<&str> = plan
            .create_args
            .windows(2)
            .filter(|pair| pair[0] == "--mount")
            .map(|pair| pair[1].as_str())
            .collect();
        for image in ["/photos/a.png", "/other/b.jpg"] {
            let expected = format!("type=bind,source={image},target={image},readonly");
            assert!(mounts.contains(&expected.as_str()), "{mounts:?}");
        }
    }

    #[tokio::test]
    async fn secret_values_never_appear_in_arguments() {
        let spec = json!({
            "harness":"claude", "permission":"read-only", "sandbox":{"kind":"docker"},
            "env":{"CUSTOM":"single-secret","PEM":"line one\nline two","HOME":"/work"}
        });
        let caller = HashMap::from([("CLAUDE_CODE_OAUTH_TOKEN".into(), "token-secret".into())]);
        let container = testing::container(spec["sandbox"].clone());
        let env = ContainerEnv::new(&testing::spec(spec).task, &caller);
        let args = ["auth".to_owned(), "status".to_owned()];
        let command = ContainerCommand::Probe {
            program: "claude",
            args: &args,
        };
        let plan = plan_launch(Harness::Claude.provider(), &container, command, &env)
            .await
            .unwrap();
        let has = |pair: [&str; 2]| plan.create_args.windows(2).any(|args| args == pair);
        assert!(has(["-e", "CLAUDE_CODE_OAUTH_TOKEN"]));
        assert!(has(["-e", "PEM"]));
        assert!(has(["-u", "OPENAI_API_KEY"]));
        assert!(!has(["-e", "HOME=/tmp"]), "an explicit HOME wins");
        let arguments = plan.create_args.join(" ");
        assert!(!arguments.contains("secret") && !arguments.contains("line one"));
        assert_eq!(plan.client_env["PEM"], "line one\nline two");
        let file = plan._env_file.as_ref().unwrap().path();
        assert_eq!(
            std::fs::read_to_string(file).unwrap(),
            "CUSTOM=single-secret\nHOME=/work\n"
        );
        assert_eq!(plan.start_args[1], "-a");
        for limit in container.options.limits.flags() {
            assert!(plan.create_args.contains(&limit), "probes lack {limit}");
        }
    }

    #[tokio::test]
    async fn restrictions_that_cannot_be_prepared_fail_before_docker_is_asked() {
        let unusable = network_policy::decode_ranges(&json!(["203.0.113.0/33"]));
        let blocked = unusable.and_then(|ranges| network_policy::blocked_ranges(&ranges));
        let problem = restrict_network("no-such-container".into(), blocked)
            .await
            .unwrap_err();
        assert!(
            problem.starts_with("could not restrict the container network: ")
                && problem.contains("203.0.113.0/33"),
            "{problem}"
        );
    }

    #[test]
    fn a_strict_umask_does_not_hide_scratch_files_from_the_agent() {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let tmp = tempfile::tempdir().unwrap();
        let schema = tmp.path().join("output-schema.json");
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&schema)
            .unwrap();
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        share_scratch(tmp.path()).unwrap();
        let mode = |path: &Path| path.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(tmp.path()), mode(&schema)), (0o755, 0o644));
    }

    #[test]
    fn only_supervisor_refusals_are_launch_problems() {
        let refusal = "noise\nhbridge: /repo is not writable by the agent (uid 1000)\n";
        assert_eq!(
            launch_problem(Some(126), refusal).unwrap(),
            "/repo is not writable by the agent (uid 1000)"
        );
        assert!(launch_problem(Some(1), refusal).is_none());
        assert!(launch_problem(Some(126), "permission denied").is_none());
    }
}

use clap::{Args, Parser, Subcommand};
use local_harness_bridge_core::limits::ContainerLimits;
use local_harness_bridge_core::problem::{ErrorKind, Problem};
use local_harness_bridge_core::run_spec::{self, Harness, Permission, RunSpec};
use local_harness_bridge_core::stop_signals::cancel_on_signal;
use local_harness_bridge_core::{
    agent_image, audit, commits, config, execution, homes, management, rpc, sandbox, terminal,
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

#[derive(Parser)]
#[command(
    name = "hbridge",
    version,
    about = "Run Claude Code / Codex through your own subscription"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}
#[derive(Subcommand)]
enum Commands {
    /// Execute an agent and return normalized events or a final result.
    Run(Box<Run>),
    /// Serve version 1 JSONL requests on stdin/stdout for applications in any language.
    Rpc,
    /// Describe the messages of `hbridge rpc`.
    Protocol {
        #[command(subcommand)]
        command: Protocol,
    },
    /// Check provider binaries, login status, and required flags.
    Doctor {
        /// Print the reports as JSON.
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        sandbox: Sandbox,
    },
    /// List configuration profiles.
    Profiles {
        /// Print the merged configuration as JSON.
        #[arg(long)]
        json: bool,
        /// Configuration file layered over the user configuration.
        #[arg(long)]
        config: Option<String>,
    },
    /// Build the agent image, sign in, or remove leftover containers.
    Docker {
        #[command(subcommand)]
        command: Docker,
    },
    /// Manage isolated Git checkouts.
    Worktree {
        #[command(subcommand)]
        command: Worktree,
    },
    /// Import commits that a run with --allow-commits could not transfer.
    ImportCommits {
        /// The directory named in the run's message.
        directory: PathBuf,
    },
    /// Summarize the audit log named by HBRIDGE_AUDIT_LOG.
    Stats {
        /// Only include runs that started within this time, such as 30m or 24h.
        #[arg(long)]
        since: Option<String>,
        /// Output: a table or one JSON object.
        #[arg(short = 'f', long, default_value = "text", value_parser = ["text", "json"])]
        format: String,
    },
}
#[derive(Args, Default)]
struct Sandbox {
    /// Run on this machine without Docker isolation.
    #[arg(long,conflicts_with_all=["docker","home","image"])]
    local: bool,
    /// Run in Docker (the default); overrides a local profile.
    #[arg(long)]
    docker: bool,
    /// Docker home that stores logins and sessions; each project has its own unless you name one.
    #[arg(long)]
    home: Option<String>,
    /// Docker image that contains the provider CLIs.
    #[arg(long)]
    image: Option<String>,
}
impl Sandbox {
    fn value(&self) -> Value {
        if self.local {
            json!(false)
        } else {
            let mut value = json!({"kind":"docker"});
            if let Some(home) = &self.home {
                value["home"] = json!(home);
            }
            if let Some(image) = &self.image {
                value["image"] = json!(image);
            }
            value
        }
    }
}
#[derive(Args)]
struct Run {
    #[arg(short = 'a', long, help = format!("Provider to run: {}", harness_names()))]
    harness: Option<String>,
    /// Named configuration profile.
    #[arg(short = 'P', long)]
    profile: Option<String>,
    /// Provider model ID or alias.
    #[arg(short = 'm', long)]
    model: Option<String>,
    /// Reasoning effort: minimal, low, medium, high, xhigh, or max.
    #[arg(short = 'e', long)]
    effort: Option<String>,
    /// Access level: read-only (default), edit, or full.
    #[arg(short = 'p', long)]
    permission: Option<String>,
    /// Workspace directory. Without it, a Docker run gets an empty one and a host run uses the current directory.
    #[arg(short = 'C', long)]
    cwd: Option<String>,
    /// Extra directory the agent may access (repeatable).
    #[arg(long)]
    add_dir: Vec<String>,
    /// Image to attach to the prompt (repeatable).
    #[arg(long)]
    attach: Vec<String>,
    /// Instructions appended to the provider system prompt.
    #[arg(short = 's', long)]
    system: Option<String>,
    /// Session UUID from an earlier run.
    #[arg(short = 'r', long)]
    resume: Option<String>,
    /// JSON Schema for the answer: a filename or an inline object.
    #[arg(long)]
    schema: Option<String>,
    /// Do not persist the session; conflicts with --resume.
    #[arg(long)]
    ephemeral: bool,
    /// Stop deadline such as 90s, 10m, or 1h; defaults to 60m. 0 removes it.
    #[arg(short = 't', long)]
    timeout: Option<String>,
    /// Extra provider environment variable as KEY=VALUE, or KEY to copy it from this shell (repeatable).
    #[arg(long)]
    env: Vec<String>,
    /// Name of the application or task for the audit log; the provider never receives it.
    #[arg(long)]
    label: Option<String>,
    /// Permit API-key billing; subscriptions are required by default.
    #[arg(long)]
    allow_api_keys: bool,
    /// Output: every event, the final result, or only the answer text.
    #[arg(short='f',long,default_value="jsonl",value_parser=["jsonl","json","text"])]
    format: String,
    /// Include original provider records in JSONL events.
    #[arg(long)]
    raw: bool,
    /// Configuration file layered over the user configuration.
    #[arg(long)]
    config: Option<String>,
    /// Read the complete RunSpec JSON from a file, or '-' for stdin.
    #[arg(long)]
    spec: Option<String>,
    #[command(flatten)]
    sandbox: Sandbox,
    /// Let the agent commit; needs edit or full permission. New commits are checked and imported after the run; your
    /// `.git` stays read-only.
    #[arg(long, conflicts_with = "local")]
    allow_commits: bool,
    /// Address or CIDR range the agent must not reach, besides those blocked by default (repeatable).
    #[arg(long, value_name = "ADDRESS", conflicts_with = "local")]
    block_network: Vec<String>,
    /// Task for the agent; read from stdin when omitted.
    #[arg(num_args=0..)]
    prompt: Vec<String>,
    /// Trusted arguments passed directly to the provider CLI.
    #[arg(last = true)]
    harness_args: Vec<String>,
}
#[derive(Subcommand)]
enum Docker {
    /// Build the agent image from the embedded Dockerfile.
    Build {
        /// Name of the image to build.
        #[arg(long, default_value = "hbridge-agent")]
        image: String,
    },
    /// Sign in to a provider for Docker runs of the project in the current directory.
    Login {
        #[arg(help = format!("Provider to sign in to: {}", harness_names()))]
        harness: String,
        /// Sign in to this home instead; projects can share `default`.
        #[arg(long)]
        home: Option<String>,
        /// Image that contains the provider CLI.
        #[arg(long, default_value = "hbridge-agent")]
        image: String,
    },
    /// Remove containers left behind by interrupted runs.
    Gc,
}
#[derive(Subcommand)]
enum Protocol {
    /// Print the JSON Schema of every request and response.
    Schema,
}
#[derive(Subcommand)]
enum Worktree {
    /// Create a managed worktree.
    Add {
        /// Any directory in the repository.
        repo: String,
        /// Branch to check out; created if it does not exist. Without it, a new branch gets a unique name.
        #[arg(long)]
        branch: Option<String>,
        /// Commit or branch that a new branch starts from; defaults to HEAD.
        #[arg(long)]
        base: Option<String>,
        /// Name to include in a generated branch name.
        #[arg(long)]
        name: Option<String>,
    },
    /// List every checkout of a repository and mark the managed ones.
    Ls {
        /// Any directory in the repository.
        repo: String,
    },
    /// Remove a managed worktree; refuses to discard work unless forced.
    Rm {
        /// Any directory in the repository.
        repo: String,
        /// Directory of the worktree.
        path: String,
        /// Also delete its branch; refused for unmerged commits unless forced.
        #[arg(long)]
        delete_branch: bool,
        /// Discard uncommitted changes, submodules, and, with --delete-branch, unmerged commits.
        #[arg(long)]
        force: bool,
    },
    /// Remove stale managed worktree directories.
    Prune {
        /// Any directory in the repository.
        repo: String,
    },
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let code = match main_command(cli.command).await {
        Ok(code) => code,
        Err(message) => {
            terminal::notice(&format!("hbridge: {message}\n")).await;
            2
        }
    };
    std::process::exit(code);
}
async fn stdin_text() -> Result<String, String> {
    let mut bytes = Vec::new();
    tokio::io::stdin()
        .take(16 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|e| e.to_string())?;
    if bytes.len() > 16 * 1024 * 1024 {
        return Err("stdin exceeds 16 MiB".into());
    }
    String::from_utf8(bytes).map_err(|e| e.to_string())
}
fn load_profiles(explicit: Option<&str>) -> Result<Value, String> {
    let paths = config::paths(explicit);
    let required = if explicit.is_some() || std::env::var("HBRIDGE_CONFIG").is_ok() {
        paths.last().cloned().into_iter().collect::<Vec<_>>()
    } else {
        vec![]
    };
    config::load(&paths, &required)
}
fn duration(text: &str) -> Result<f64, String> {
    let pattern = regex::Regex::new(r"^(\d+(?:\.\d+)?)(ms|s|m|h)?$").unwrap();
    let captures = pattern
        .captures(text.trim())
        .ok_or("bad duration; use 90s, 10m, 1h")?;
    let value = captures[1].parse::<f64>().map_err(|e| e.to_string())?;
    Ok(value
        * match captures.get(2).map(|x| x.as_str()).unwrap_or("s") {
            "ms" => 1.0,
            "m" => 60000.0,
            "h" => 3600000.0,
            _ => 1000.0,
        })
}
async fn run_spec(run: &Run) -> Result<Value, String> {
    if let Some(source) = &run.spec {
        if !run.prompt.is_empty()
            || run.profile.is_some()
            || run.harness.is_some()
            || run.model.is_some()
            || run.effort.is_some()
            || run.permission.is_some()
            || run.cwd.is_some()
            || !run.add_dir.is_empty()
            || !run.attach.is_empty()
            || run.system.is_some()
            || run.resume.is_some()
            || run.schema.is_some()
            || run.ephemeral
            || run.timeout.is_some()
            || !run.env.is_empty()
            || run.label.is_some()
            || run.allow_api_keys
            || run.config.is_some()
            || run.sandbox.local
            || run.sandbox.docker
            || run.sandbox.home.is_some()
            || run.sandbox.image.is_some()
            || run.allow_commits
            || !run.block_network.is_empty()
            || !run.harness_args.is_empty()
        {
            return Err("--spec cannot be combined with run/profile overrides".into());
        }
        let text = if source == "-" {
            stdin_text().await?
        } else {
            std::fs::read_to_string(source).map_err(|e| e.to_string())?
        };
        return serde_json::from_str(&text).map_err(|e| e.to_string());
    }
    let prompt = run.prompt.join(" ");
    let prompt = if prompt.is_empty() || prompt == "-" {
        use std::io::IsTerminal;
        if std::io::stdin().is_terminal() {
            return Err("no prompt given; pass it as an argument or pipe it on stdin".into());
        }
        stdin_text().await?
    } else {
        prompt
    };
    let mut overrides = json!({"prompt":prompt});
    for (key, value) in [
        ("harness", &run.harness),
        ("model", &run.model),
        ("effort", &run.effort),
        ("permission", &run.permission),
        ("cwd", &run.cwd),
        ("systemPrompt", &run.system),
        ("resume", &run.resume),
        ("label", &run.label),
    ] {
        if let Some(value) = value {
            overrides[key] = json!(value);
        }
    }
    if !run.add_dir.is_empty() {
        overrides["addDirs"] = json!(run.add_dir);
    }
    if !run.attach.is_empty() {
        overrides["images"] = json!(run.attach);
    }
    if !run.harness_args.is_empty() {
        overrides["extraArgs"] = json!(run.harness_args);
    }
    if let Some(source) = &run.schema {
        overrides["schema"] = config::schema(source)?;
    }
    if run.ephemeral {
        overrides["ephemeral"] = json!(true);
    }
    if run.allow_api_keys {
        overrides["allowApiKeys"] = json!(true);
    }
    if let Some(timeout) = &run.timeout {
        overrides["timeoutMs"] = json!(duration(timeout)?);
    }
    if !run.env.is_empty() {
        let mut env = HashMap::new();
        for pair in &run.env {
            let (key, value) = match pair.split_once('=') {
                Some((key, value)) => (key, value.to_owned()),
                None => (
                    pair.as_str(),
                    std::env::var(pair).map_err(|_| format!("--env {pair} is not set"))?,
                ),
            };
            if key.is_empty() {
                return Err("--env key is empty".into());
            }
            env.insert(key, value);
        }
        overrides["env"] = json!(env);
    }
    let data = load_profiles(run.config.as_deref())?;
    // The run validates its own spec, so a rejected one still ends with a final result and an audit record.
    let mut spec = config::layer(&data["config"], run.profile.as_deref(), &overrides)?;
    if run.sandbox.local {
        spec["sandbox"] = json!(false);
    } else if run.sandbox.docker || run.sandbox.home.is_some() || run.sandbox.image.is_some() {
        let existing = spec
            .get("sandbox")
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or_else(|| json!({}));
        spec["sandbox"] = existing;
        config::merge(&mut spec["sandbox"], &run.sandbox.value());
    }
    if run.allow_commits {
        docker_options(&mut spec, "--allow-commits")?["allowCommits"] = json!(true);
    }
    if !run.block_network.is_empty() {
        let options = docker_options(&mut spec, "--block-network")?;
        // Added to the profile's ranges, so a flag never unblocks what the profile blocks.
        let configured = options["blockedNetworks"].as_array().cloned();
        let mut blocked = configured.unwrap_or_default();
        blocked.extend(run.block_network.iter().map(|range| json!(range)));
        options["blockedNetworks"] = blocked.into();
    }
    Ok(spec)
}
fn harness_names() -> String {
    Harness::NAMES.join(" or ")
}
/// `login` and `doctor` use the home of runs in the current directory, unless the caller named one.
fn in_current_project(mut spec: Value) -> Result<Value, String> {
    if spec["sandbox"] == false || spec["sandbox"]["home"].is_string() {
        return Ok(spec);
    }
    let directory = std::env::current_dir()
        .map_err(|e| format!("cannot read the current directory: {e}; pass --home"))?;
    let directory = directory
        .to_str()
        .ok_or("the current directory is not valid UTF-8; pass --home")?;
    spec["cwd"] = json!(directory);
    Ok(spec)
}
/// The run's Docker options, for a flag that has no meaning on the host.
fn docker_options<'a>(spec: &'a mut Value, flag: &str) -> Result<&'a mut Value, String> {
    if spec["sandbox"] == false {
        return Err(format!("{flag} applies to Docker runs only"));
    }
    if spec.get("sandbox").is_none() {
        spec["sandbox"] = json!({"kind":"docker"});
    }
    Ok(&mut spec["sandbox"])
}
/// On Linux, bind mounts keep host ownership, so the agent user must match the person running hbridge.
/// Docker Desktop maps ownership itself. Agents never run as root.
fn agent_user_args() -> Vec<String> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: getuid and getgid take no arguments and cannot fail.
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        if uid != 0 {
            return vec![
                "--build-arg".into(),
                format!("AGENT_UID={uid}"),
                "--build-arg".into(),
                format!("AGENT_GID={gid}"),
            ];
        }
    }
    Vec::new()
}
fn exit_code(result: &Value) -> i32 {
    if result["ok"] == true {
        0
    } else {
        match Problem::from_json(&result["error"]).map(|problem| problem.kind) {
            Some(ErrorKind::Auth | ErrorKind::Billing) => 3,
            Some(ErrorKind::RateLimit) => 4,
            Some(ErrorKind::Timeout) => 124,
            Some(ErrorKind::Aborted) => 130,
            Some(ErrorKind::InvalidSpec) => 2,
            Some(
                ErrorKind::Spawn | ErrorKind::Schema | ErrorKind::EventOverflow | ErrorKind::Agent,
            )
            | None => 1,
        }
    }
}
async fn write_json(value: &Value) -> Result<(), String> {
    let mut bytes = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    bytes.push(b'\n');
    write_stdout(&bytes).await
}
async fn write_stdout(bytes: &[u8]) -> Result<(), String> {
    let mut stdout = tokio::io::stdout();
    stdout.write_all(bytes).await.map_err(|e| e.to_string())?;
    stdout.flush().await.map_err(|e| e.to_string())
}
async fn stats(since: Option<&str>, format: &str) -> Result<(), String> {
    let since = since
        .map(|text| {
            std::time::Duration::try_from_secs_f64(duration(text)? / 1000.0)
                .map_err(|e| e.to_string())
        })
        .transpose()?;
    let report = audit::stats::report(since).await?;
    if format == "json" {
        write_json(&report.to_json()).await
    } else {
        write_stdout(report.to_string().as_bytes()).await
    }
}
/// Tells the user what to review. An interrupted run needs this too, so it is bounded instead of cancelled.
async fn report_new_repositories(result: &Value) {
    let found = &result["newRepositories"];
    let mut notice = String::new();
    for path in found["paths"].as_array().into_iter().flatten() {
        // The agent chose these names, so control characters must not reach the terminal.
        let path = terminal::printable(path.as_str().unwrap_or_default());
        notice.push_str(&format!("  {path}\n"));
    }
    if !notice.is_empty() {
        notice.insert_str(
            0,
            "hbridge: new Git repositories; review their .git/config before using Git there or staging them:\n",
        );
    }
    if found["complete"] == false {
        notice.push_str(
            "hbridge: not every directory could be checked for Git repositories; more may be new, and those that \
             existed before may not have been protected\n",
        );
    }
    terminal::notice(&notice).await;
}
/// Points out Docker runs whose work goes nowhere. They are valid, because a profile can combine its options with any
/// others, and some callers want only the answer.
fn lost_work_notices(spec: &Value) -> String {
    let mut notices = String::new();
    // A request that cannot be decoded is reported by the run.
    let Ok(RunSpec {
        task,
        sandbox: run_spec::Sandbox::Docker { options, .. },
        ..
    }) = RunSpec::decode(spec)
    else {
        return notices;
    };
    let read_only = task.permission == Permission::ReadOnly;
    if !read_only && task.workspaces.cwd.is_none() {
        notices.push_str(
            "hbridge: without -C (cwd) the agent works in an empty temporary directory, and files that it leaves there \
             are lost; use -C . for the current directory\n",
        );
    }
    if read_only && options.allow_commits {
        notices.push_str(
            "hbridge: --allow-commits (sandbox.allowCommits) has no effect with read-only permission; use --permission \
             edit\n",
        );
    }
    notices
}
async fn main_command(command: Commands) -> Result<i32, String> {
    match command {
        Commands::Rpc => {
            rpc::serve().await?;
            Ok(0)
        }
        Commands::Run(run) => {
            let spec = run_spec(&run).await?;
            terminal::notice(&lost_work_notices(&spec)).await;
            let stop = CancellationToken::new();
            let _signals = cancel_on_signal(&stop)?;
            let result = if run.format == "jsonl" {
                let (tx, mut rx) = tokio::sync::mpsc::channel(4);
                let job = tokio::spawn(execution::execute(spec, Some(tx), stop.clone()));
                while let Some(mut event) = rx.recv().await {
                    if !run.raw && event["type"] != "unknown" {
                        event.as_object_mut().map(|obj| obj.remove("raw"));
                    }
                    if tokio::select! { _ = stop.cancelled() => true, outcome = write_json(&event) => outcome.is_err() }
                    {
                        stop.cancel();
                        break;
                    }
                }
                drop(rx);
                job.await.map_err(|e| e.to_string())?
            } else {
                execution::execute(spec, None, stop.clone()).await
            };
            // An interrupted run prints no result, but its user has to know what the agent left behind.
            if run.format == "text" || stop.is_cancelled() {
                report_new_repositories(&result).await;
                terminal::notice(&commits::notice(&result)).await;
            }
            if stop.is_cancelled() {
                return Ok(exit_code(&result));
            }
            if run.format == "json" {
                tokio::select! { _ = stop.cancelled() => {}, outcome = write_json(&result) => {outcome?;} };
            } else if run.format == "text" {
                let text = result["text"].as_str().unwrap_or("");
                if !text.is_empty() {
                    let line = if text.ends_with('\n') {
                        text.to_owned()
                    } else {
                        format!("{text}\n")
                    };
                    let output = async {
                        let mut stdout = tokio::io::stdout();
                        stdout
                            .write_all(line.as_bytes())
                            .await
                            .map_err(|e| e.to_string())?;
                        stdout.flush().await.map_err(|e| e.to_string())
                    };
                    tokio::select! { _ = stop.cancelled() => {}, outcome = output => {outcome?;} };
                }
                if result["ok"] != true {
                    let problem = Problem::from_json(&result["error"]);
                    let message =
                        problem.map_or("required cleanup failed".into(), |problem| problem.message);
                    terminal::notice(&format!("hbridge: {message}\n")).await;
                }
            }
            Ok(exit_code(&result))
        }
        Commands::Doctor { json, sandbox } => {
            let target = in_current_project(json!({"sandbox":sandbox.value()}))?;
            let reports = management::doctor(&target).await?;
            if json {
                write_json(&reports).await?;
            } else {
                for report in reports.as_array().unwrap() {
                    println!(
                        "{}: {}",
                        report["harness"].as_str().unwrap(),
                        if report["problems"].as_array().unwrap().is_empty() {
                            "ok"
                        } else {
                            "PROBLEM"
                        }
                    );
                    println!("  bin: {}", report["bin"].as_str().unwrap());
                    if let Some(home) = report["home"].as_str() {
                        println!("  home: {home}");
                    }
                    for problem in report["problems"].as_array().unwrap() {
                        println!("  ! {}", problem.as_str().unwrap_or("diagnostic failed"));
                    }
                }
            }
            Ok(
                if reports
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|r| r["problems"].as_array().unwrap().is_empty())
                {
                    0
                } else {
                    1
                },
            )
        }
        Commands::Profiles { json, config } => {
            let data = load_profiles(config.as_deref())?;
            if json {
                let mut output = data["config"].clone();
                output["sources"] = data["sources"].clone();
                write_json(&output).await?;
            } else {
                for (name, profile) in data["config"]["profiles"].as_object().unwrap() {
                    println!(
                        "  {name}  {}",
                        profile["description"].as_str().unwrap_or("")
                    );
                }
            }
            Ok(0)
        }
        Commands::Worktree { command } => {
            let value = match command {
                Worktree::Add {
                    repo,
                    branch,
                    base,
                    name,
                } => {
                    let mut opts = json!({});
                    if let Some(branch) = branch {
                        opts["branch"] = json!(branch);
                    }
                    if let Some(base) = base {
                        opts["base"] = json!(base);
                    }
                    if let Some(name) = name {
                        opts["name"] = json!(name);
                    }
                    management::worktree_add(&PathBuf::from(repo), &opts).await?
                }
                Worktree::Ls { repo } => management::worktree_list(Path::new(&repo)).await?,
                Worktree::Rm {
                    repo,
                    path,
                    delete_branch,
                    force,
                } => {
                    management::worktree_remove(
                        Path::new(&repo),
                        &config::absolute(Path::new("."), &path),
                        &json!({"deleteBranch":delete_branch,"force":force}),
                    )
                    .await?
                }
                Worktree::Prune { repo } => management::worktree_prune(Path::new(&repo)).await?,
            };
            write_json(&value).await?;
            Ok(0)
        }
        Commands::Protocol {
            command: Protocol::Schema,
        } => {
            write_stdout(rpc::SCHEMA.as_bytes()).await?;
            Ok(0)
        }
        Commands::ImportCommits { directory } => {
            let result = commits::import_kept(&directory).await?;
            terminal::notice(&commits::notice(&result)).await;
            write_json(&result).await?;
            Ok(exit_code(&result))
        }
        Commands::Stats { since, format } => {
            stats(since.as_deref(), &format).await?;
            Ok(0)
        }
        Commands::Docker { command } => {
            let mut cmd = tokio::process::Command::new("docker");
            cmd.stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit());
            let context;
            match command {
                Docker::Build { image } => {
                    context = tempfile::tempdir().map_err(|e| e.to_string())?;
                    std::fs::write(
                        context.path().join("Dockerfile"),
                        include_str!("../docker/Dockerfile"),
                    )
                    .map_err(|e| e.to_string())?;
                    cmd.args(["build", "-t", &image])
                        .args(agent_user_args())
                        .arg(context.path());
                }
                Docker::Login {
                    harness,
                    home,
                    image,
                } => {
                    let harness = Harness::parse(&harness)
                        .ok_or_else(|| format!("expected {}", harness_names()))?;
                    let provider = harness.provider();
                    let mut spec = json!({"harness":harness.as_str(),"prompt":"login",
                        "sandbox":{"kind":"docker","image":image}});
                    if let Some(home) = home {
                        spec["sandbox"]["home"] = json!(home);
                    }
                    let run = RunSpec::decode(&in_current_project(spec)?)?;
                    let cwd = run.task.workspaces.cwd.as_deref();
                    let placement = homes::place(run.sandbox, cwd).await?;
                    let home = placement.home().ok_or("docker login needs a container")?;
                    use std::io::IsTerminal;
                    if !std::io::stdin().is_terminal() {
                        return Err(format!(
                            "docker login is interactive; run `{}` in a terminal",
                            provider.sign_in(&placement).command
                        ));
                    }
                    agent_image::require(&image).await?;
                    eprintln!(
                        "hbridge: signing in to {} in the Docker home \"{}\"",
                        harness.as_str(),
                        home.name()
                    );
                    cmd.args(["run", "--rm", "-it", "--pull=never"]);
                    cmd.args(ContainerLimits::default().flags());
                    cmd.args([
                        "-v",
                        &format!("{}:{}", home.volume(), sandbox::CONTAINER_HOME),
                        &image,
                        provider.executable,
                    ]);
                    cmd.args(provider.login.container_args);
                }
                Docker::Gc => {
                    write_json(&management::docker_gc().await?).await?;
                    return Ok(0);
                }
            }
            Ok(cmd
                .status()
                .await
                .map_err(|e| e.to_string())?
                .code()
                .unwrap_or(1))
        }
    }
}

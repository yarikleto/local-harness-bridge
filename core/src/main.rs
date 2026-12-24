use clap::{Args, Parser, Subcommand};
use harness_bridge_core::{config, execution, management, rpc};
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
    /// Serve version 1 JSONL requests on stdin/stdout for any language SDK.
    Rpc,
    /// Check provider binaries, login status, and required flags.
    Doctor {
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        sandbox: Sandbox,
    },
    /// List configuration profiles.
    Profiles {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        config: Option<String>,
    },
    /// Build/login/collect Docker resources.
    Docker {
        #[command(subcommand)]
        command: Docker,
    },
    /// Manage isolated Git checkouts.
    Worktree {
        #[command(subcommand)]
        command: Worktree,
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
    /// Named Docker home that stores logins and sessions.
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
    /// Provider to run: claude or codex.
    #[arg(short = 'a', long)]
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
    /// Workspace directory.
    #[arg(short = 'C', long)]
    cwd: Option<String>,
    /// Extra directory the agent may access (repeatable).
    #[arg(long)]
    add_dir: Vec<String>,
    /// Image file attached to the prompt (repeatable, at most 10).
    #[arg(long, value_name = "FILE")]
    attach_image: Vec<String>,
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
    /// Stop deadline such as 90s, 10m, or 1h.
    #[arg(short = 't', long)]
    timeout: Option<String>,
    /// Extra provider environment variable as KEY=VALUE (repeatable).
    #[arg(long)]
    env: Vec<String>,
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
        #[arg(long, default_value = "llmb-agent")]
        image: String,
    },
    /// Sign in to a provider inside a named Docker home.
    Login {
        harness: String,
        #[arg(long, default_value = "default")]
        home: String,
        #[arg(long, default_value = "llmb-agent")]
        image: String,
    },
    /// Remove containers left behind by interrupted runs.
    Gc,
}
#[derive(Subcommand)]
enum Worktree {
    /// Create a managed worktree.
    Add {
        repo: String,
        #[arg(long)]
        branch: Option<String>,
        #[arg(long)]
        base: Option<String>,
        #[arg(long)]
        name: Option<String>,
    },
    /// List managed worktrees.
    Ls { repo: String },
    /// Remove a managed worktree; refuses to discard work unless forced.
    Rm {
        repo: String,
        path: String,
        #[arg(long)]
        delete_branch: bool,
        #[arg(long)]
        force: bool,
    },
    /// Remove stale managed worktree directories.
    Prune { repo: String },
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let code = match main_command(cli.command).await {
        Ok(code) => code,
        Err(message) => {
            eprintln!("hbridge: {message}");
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
    let required = if explicit.is_some() || std::env::var("LLMB_CONFIG").is_ok() {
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
            || !run.attach_image.is_empty()
            || run.system.is_some()
            || run.resume.is_some()
            || run.schema.is_some()
            || run.ephemeral
            || run.timeout.is_some()
            || !run.env.is_empty()
            || run.allow_api_keys
            || run.config.is_some()
            || run.sandbox.local
            || run.sandbox.docker
            || run.sandbox.home.is_some()
            || run.sandbox.image.is_some()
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
    ] {
        if let Some(value) = value {
            overrides[key] = json!(value);
        }
    }
    if !run.add_dir.is_empty() {
        overrides["addDirs"] = json!(run.add_dir);
    }
    if !run.attach_image.is_empty() {
        overrides["images"] = json!(run.attach_image);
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
            let (key, value) = pair.split_once('=').ok_or("--env requires KEY=VALUE")?;
            if key.is_empty() {
                return Err("--env key is empty".into());
            }
            env.insert(key, value);
        }
        overrides["env"] = json!(env);
    }
    let data = load_profiles(run.config.as_deref())?;
    let mut spec = config::resolve(&data["config"], run.profile.as_deref(), &overrides)?;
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
    Ok(spec)
}
fn exit_code(result: &Value) -> i32 {
    if result["ok"] == true {
        0
    } else {
        match result["error"]["kind"].as_str().unwrap_or("") {
            "auth" | "billing" => 3,
            "rate_limit" => 4,
            "timeout" => 124,
            "aborted" => 130,
            "invalid_spec" => 2,
            _ => 1,
        }
    }
}
async fn write_json(value: &Value) -> Result<(), String> {
    let mut bytes = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    bytes.push(b'\n');
    let mut stdout = tokio::io::stdout();
    stdout.write_all(&bytes).await.map_err(|e| e.to_string())?;
    stdout.flush().await.map_err(|e| e.to_string())
}
async fn main_command(command: Commands) -> Result<i32, String> {
    match command {
        Commands::Rpc => {
            rpc::serve().await?;
            Ok(0)
        }
        Commands::Run(run) => {
            let spec = run_spec(&run).await?;
            let stop = CancellationToken::new();
            let signal_stop = stop.clone();
            let signal = tokio::spawn(async move {
                #[cfg(unix)]
                {
                    let mut term =
                        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                            .unwrap();
                    tokio::select! {_=tokio::signal::ctrl_c()=>{},_=term.recv()=>{}};
                }
                #[cfg(not(unix))]
                {
                    let _ = tokio::signal::ctrl_c().await;
                }
                signal_stop.cancel();
            });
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
            if stop.is_cancelled() {
                signal.abort();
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
                    eprintln!(
                        "hbridge: {}",
                        result["error"]["message"]
                            .as_str()
                            .unwrap_or("required cleanup failed")
                    );
                }
            }
            signal.abort();
            Ok(exit_code(&result))
        }
        Commands::Doctor { json, sandbox } => {
            let reports = management::doctor(&json!({"sandbox":sandbox.value()})).await?;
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
                    cmd.args(["build", "-t", &image]).arg(context.path());
                }
                Docker::Login {
                    harness,
                    home,
                    image,
                } => {
                    if !["codex", "claude"].contains(&harness.as_str()) {
                        return Err("expected claude or codex".into());
                    }
                    execution::validate_spec(
                        &json!({"harness":harness,"prompt":"login","sandbox":{"kind":"docker","home":home}}),
                    )?;
                    use std::io::IsTerminal;
                    if !std::io::stdin().is_terminal() {
                        return Err("docker login is interactive; run it in a terminal".into());
                    }
                    cmd.args([
                        "run",
                        "--rm",
                        "-it",
                        "--pull=never",
                        "-v",
                        &format!("llmb-home-{home}:/home/node"),
                        &image,
                        &harness,
                    ]);
                    if harness == "codex" {
                        cmd.args(["login", "--device-auth"]);
                    } else {
                        cmd.args(["auth", "login"]);
                    }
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

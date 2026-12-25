use crate::environment::{ContainerEnv, build_child_env};
use crate::problem::ErrorKind;
#[cfg(unix)]
use crate::processes::signal_group;
use crate::providers::{LoginStatus, Provider, RequiredOptions};
use crate::run_spec::{ApiKeys, Container, Harness, Placement, RunSpec};
use crate::sandbox::ContainerCommand;
use crate::subscription::{StatusQuery, SubscriptionLogin, Verdict};
use crate::{config, digest::sha256_hex, git_protection, homes, sandbox};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    env, fs,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::process::Command;

pub async fn command(
    bin: &str,
    args: &[String],
    cwd: Option<&Path>,
    envs: Option<&HashMap<String, String>>,
) -> Result<(i32, String, String), String> {
    let mut cmd = Command::new(bin);
    cmd.args(args).stdin(Stdio::null()).kill_on_drop(true);
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    let clean = build_child_env(env::vars().collect(), &BTreeMap::new(), ApiKeys::Allowed);
    cmd.env_clear()
        .envs(envs.unwrap_or(&clean))
        .env("LC_ALL", "C");
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run {bin}: {e}"))?;
    let pid = child.id();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    use tokio::io::AsyncReadExt;
    async fn read(mut pipe: impl tokio::io::AsyncRead + Unpin) -> Result<String, String> {
        let mut bytes = vec![];
        (&mut pipe)
            .take(16 * 1024 * 1024 + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(|e| e.to_string())?;
        if bytes.len() > 16 * 1024 * 1024 {
            return Err("command output limit exceeded".into());
        }
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }
    let out = tokio::spawn(read(stdout));
    let err = tokio::spawn(read(stderr));
    let status = tokio::time::timeout(Duration::from_secs(30), child.wait()).await;
    #[cfg(unix)]
    if let Some(pid) = pid {
        signal_group(pid, libc::SIGKILL);
    }
    let code = match status {
        Ok(Ok(status)) => status.code().unwrap_or(1),
        Ok(Err(e)) => {
            out.abort();
            err.abort();
            return Err(e.to_string());
        }
        Err(_) => {
            let _ = child.kill().await;
            out.abort();
            err.abort();
            return Err(format!("{bin} command timed out"));
        }
    };
    let stdout = tokio::time::timeout(Duration::from_secs(1), out)
        .await
        .map_err(|_| "stdout drain timed out")?
        .map_err(|e| e.to_string())??;
    let stderr = tokio::time::timeout(Duration::from_secs(1), err)
        .await
        .map_err(|_| "stderr drain timed out")?
        .map_err(|e| e.to_string())??;
    Ok((code, stdout, stderr))
}

async fn git(repo: &Path, args: &[&str]) -> Result<String, String> {
    let (code, out, err) = command(
        "git",
        &args.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
        Some(repo),
        None,
    )
    .await?;
    if code != 0 {
        return Err(format!("git {} failed: {}", args.join(" "), err.trim()));
    }
    Ok(out)
}
fn git_path(output: String) -> PathBuf {
    PathBuf::from(output.strip_suffix('\n').unwrap_or(&output))
}
async fn identity(repo: &Path) -> Result<(PathBuf, PathBuf, PathBuf), String> {
    let top = fs::canonicalize(git_path(
        git(repo, &["rev-parse", "--show-toplevel"]).await?,
    ))
    .map_err(|e| e.to_string())?;
    let common = fs::canonicalize(git_path(
        git(
            &top,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )
        .await?,
    ))
    .map_err(|e| e.to_string())?;
    let root = root_for(common.parent().unwrap_or(&top), &common);
    Ok((top, common, root))
}
/// Where hbridge keeps files that outlive a run.
pub(crate) fn data_directory() -> PathBuf {
    let data = env::var("XDG_DATA_HOME")
        .unwrap_or_else(|_| format!("{}/.local/share", env::var("HOME").unwrap_or_default()));
    PathBuf::from(data).join("hbridge")
}
fn root_for(label: &Path, identity: &Path) -> PathBuf {
    let hash = sha256_hex(identity.to_string_lossy().as_bytes());
    data_directory().join("worktrees").join(format!(
        "{}-{}",
        sanitize(&label.file_name().unwrap_or_default().to_string_lossy()),
        &hash[..8]
    ))
}
fn sanitize(text: &str) -> String {
    let pattern = regex::Regex::new("[^a-z0-9._-]+").unwrap();
    let name = pattern
        .replace_all(&text.to_lowercase(), "-")
        .trim_matches('-')
        .to_owned();
    if name.is_empty() { "x".into() } else { name }
}
fn canonical(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_owned())
}

pub async fn worktree_list(repo: &Path) -> Result<Value, String> {
    let (top, common, root) = identity(repo).await?;
    let output = git(&top, &["worktree", "list", "--porcelain", "-z"]).await?;
    let mut trees = vec![];
    let mut tree = json!({"managed":false});
    for record in output.split('\0') {
        if record.is_empty() {
            if tree["path"].is_string() {
                trees.push(tree.clone());
            }
            tree = json!({"managed":false});
            continue;
        }
        if let Some((field, value)) = record.split_once(' ') {
            match field {
                "worktree" => tree["path"] = json!(value),
                "HEAD" => tree["head"] = json!(value),
                "branch" => {
                    tree["branch"] = json!(value.strip_prefix("refs/heads/").unwrap_or(value))
                }
                _ => {}
            }
        }
    }
    let mut roots = vec![root];
    for tree in &trees {
        let path = Path::new(tree["path"].as_str().unwrap());
        roots.push(root_for(path, path));
        let path = canonical(path);
        roots.push(root_for(&path, &path));
    }
    roots.sort();
    roots.dedup();
    // Refuse root symlinks and roots containing another repository's checkouts.
    for root in &roots {
        if let Ok(meta) = fs::symlink_metadata(root) {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "{} is a symlink; refusing managed operations",
                    root.display()
                ));
            }
        }
        if let Ok(entries) = fs::read_dir(root) {
            for entry in entries {
                let path = entry.map_err(|e| e.to_string())?.path();
                if path.join(".git").exists() {
                    let owner = canonical(&git_path(
                        git(
                            &path,
                            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
                        )
                        .await?,
                    ));
                    if owner != common {
                        return Err(format!("ambiguous worktree ownership: {}", path.display()));
                    }
                }
            }
        }
    }
    for tree in &mut trees {
        let path = canonical(Path::new(tree["path"].as_str().unwrap()));
        tree["managed"] = json!(
            roots
                .iter()
                .any(|root| path != canonical(root) && path.starts_with(canonical(root)))
        );
    }
    Ok(Value::Array(trees))
}

pub async fn worktree_add(repo: &Path, opts: &Value) -> Result<Value, String> {
    let (top, _, root) = identity(repo).await?;
    let branch = opts["branch"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| {
            format!(
                "hbridge/{}/{}",
                sanitize(opts["name"].as_str().unwrap_or("task")),
                uuid::Uuid::new_v4().simple()
            )
        });
    // Ask Git to validate rather than allowing option-shaped branch names into a subprocess.
    git(&top, &["check-ref-format", "--branch", &branch]).await?;
    for tree in worktree_list(&top).await?.as_array().unwrap() {
        if tree["branch"] == branch {
            if tree["managed"] == true {
                return Ok(tree.clone());
            }
            return Err(format!(
                "branch {branch} is already checked out at {}",
                tree["path"]
            ));
        }
    }
    fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    let hash = sha256_hex(&branch);
    let path = root.join(format!("{}-{}", sanitize(&branch), &hash[..6]));
    let path = path.to_string_lossy();
    let (code, _, err) = command(
        "git",
        &[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ]
        .map(str::to_owned),
        Some(&top),
        None,
    )
    .await?;
    if code != 0 && code != 1 {
        return Err(format!("cannot check branch: {err}"));
    }
    let mut args = vec![
        "-c",
        "branch.autoSetupMerge=false",
        "-c",
        "push.autoSetupRemote=false",
        "worktree",
        "add",
    ];
    if code == 0 {
        args.extend([path.as_ref(), branch.as_str()]);
    } else {
        args.extend([
            "-b",
            branch.as_str(),
            path.as_ref(),
            opts["base"].as_str().unwrap_or("HEAD"),
        ]);
    }
    git(&top, &args).await?;
    worktree_list(&top)
        .await?
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["branch"] == branch)
        .cloned()
        .ok_or("Git did not list created worktree".into())
}

pub async fn worktree_remove(repo: &Path, path: &Path, opts: &Value) -> Result<Value, String> {
    let (top, common, _) = identity(repo).await?;
    let target = canonical(path);
    let trees = worktree_list(&top).await?;
    let tree = trees
        .as_array()
        .unwrap()
        .iter()
        .find(|t| canonical(Path::new(t["path"].as_str().unwrap())) == target)
        .ok_or("not a worktree of this repository")?;
    if tree["managed"] != true {
        return Err("worktree was not created by hbridge; refusing to remove it".into());
    }
    let force = opts["force"] == true;
    let branch = tree["branch"].as_str();
    // Git itself refuses these without force, but only after `status` has run inside each one, where
    // configuration written by an agent could execute commands.
    if !force && !git_protection::submodule_paths(&target).await?.is_empty() {
        return Err(
            "worktree contains submodules or nested repositories; pass force to discard them"
                .into(),
        );
    }
    if !force
        && !git(&target, &["status", "--porcelain"])
            .await?
            .trim()
            .is_empty()
    {
        return Err("worktree has uncommitted changes; pass force to discard them".into());
    }
    if !force && opts["deleteBranch"] == true {
        if let Some(branch) = branch {
            if git(&top, &["branch", "--merged", "HEAD", "--list", branch])
                .await?
                .trim()
                .is_empty()
            {
                return Err("branch has unmerged commits; pass force to delete it".into());
            }
        }
    }
    let path = target.to_string_lossy();
    let mut args = vec!["worktree", "remove"];
    if force {
        args.push("--force");
    }
    args.push(&path);
    git(&top, &args).await?;
    if opts["deleteBranch"] == true {
        if let Some(branch) = branch {
            git(&common, &["branch", "-D", branch]).await?;
        }
    }
    Ok(Value::Null)
}

pub async fn worktree_prune(repo: &Path) -> Result<Value, String> {
    let (top, _, root) = identity(repo).await?;
    git(&top, &["worktree", "prune"]).await?;
    let trees = worktree_list(&top).await?;
    let registered = trees
        .as_array()
        .unwrap()
        .iter()
        .map(|t| canonical(Path::new(t["path"].as_str().unwrap())))
        .collect::<Vec<_>>();
    let mut removed = vec![];
    if let Ok(entries) = fs::read_dir(&root) {
        for entry in entries {
            let path = entry.map_err(|e| e.to_string())?.path();
            let meta = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
            if registered.contains(&path)
                || (!meta.file_type().is_symlink() && registered.contains(&canonical(&path)))
            {
                continue;
            }
            if meta.is_dir() {
                fs::remove_dir_all(&path)
            } else {
                fs::remove_file(&path)
            }
            .map_err(|e| e.to_string())?;
            removed.push(path.to_string_lossy().to_string());
        }
    }
    Ok(json!(removed))
}

pub async fn docker_gc() -> Result<Value, String> {
    let output = sandbox::docker_output(
        &[
            "ps",
            "-a",
            "--filter",
            "label=hbridge=1",
            "--format",
            "{{.Names}}\t{{.Label \"hbridge.pid\"}}",
        ]
        .map(str::to_owned),
        None,
        Duration::from_secs(30),
    )
    .await?;
    let mut removed = vec![];
    let mut failures = vec![];
    for line in output.lines() {
        if let Some((name, pid)) = line.split_once('\t') {
            let pid = pid.parse::<i32>().unwrap_or(0);
            // SAFETY: `kill` accesses no memory, and signal 0 only asks whether the one process with this ID exists.
            let alive = pid > 0
                && (unsafe { libc::kill(pid, 0) } == 0
                    || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM));
            if !alive {
                if let Some(issue) = sandbox::remove_container(name).await {
                    failures.push(issue);
                } else {
                    removed.push(name);
                }
            }
        }
    }
    if !failures.is_empty() {
        return Err(format!(
            "Docker cleanup failed: {}",
            json!({"removed":removed,"failures":failures})
        ));
    }
    Ok(json!(removed))
}

pub async fn doctor(params: &Value) -> Result<Value, String> {
    let harnesses = params["harnesses"]
        .as_array()
        .cloned()
        .unwrap_or_else(|| Harness::NAMES.iter().map(|name| json!(name)).collect());
    let sandbox = params
        .get("sandbox")
        .cloned()
        .unwrap_or_else(|| json!({"kind":"docker"}));
    let mut reports = vec![];
    for harness in harnesses {
        let harness = harness.as_str().and_then(Harness::parse);
        let provider = harness.ok_or("invalid harness")?.provider();
        let mut spec = json!({"harness":provider.name,"prompt":"diagnostic","sandbox":sandbox});
        if let Some(cwd) = params.get("cwd") {
            spec["cwd"] = cwd.clone();
        }
        let RunSpec { task, sandbox, .. } = RunSpec::decode(&spec)?;
        let placement = homes::place(sandbox, task.workspaces.cwd.as_deref()).await?;
        let bin = env::var(provider.bin_variable).unwrap_or_else(|_| provider.executable.into());
        let child_env = build_child_env(env::vars().collect(), &BTreeMap::new(), ApiKeys::Removed);
        let location = match &placement {
            Placement::Host => bin.clone(),
            Placement::Docker(container) => format!("docker:{}", container.options.image),
        };
        let mut report = json!({"harness":provider.name,"bin":location,"installed":false,"missingFlags":[],"problems":[]});
        if let Some(home) = placement.home() {
            report["home"] = json!(home.name());
        }
        let probe = |args: Vec<String>| probe(provider, &placement, &bin, args, &child_env);
        let mut problems = vec![];
        let mut installed = false;
        match probe(vec!["--version".into()]).await {
            Ok((0, out, _)) => {
                installed = true;
                report["installed"] = json!(true);
                report["version"] = json!(out.trim().lines().next().unwrap_or(""));
            }
            Ok((_, _, err)) => problems.push(format!("version probe failed: {}", err.trim())),
            Err(e) => problems.push(e),
        }
        if installed {
            match missing_network_tools(provider, &placement).await {
                Ok(false) => {}
                Ok(true) => problems.push(
                    "the image lacks nft, so runs with the default network fail; rebuild it with `hbridge docker build`".into(),
                ),
                Err(e) => problems.push(e),
            }
            let login = LoginProbe {
                provider,
                placement: &placement,
                bin: &bin,
                host_env: &child_env,
                container_env: ContainerEnv::new(&task, &env::vars().collect()),
            };
            match login.verdict().await {
                Ok(Verdict { status, problem }) => {
                    report["loggedIn"] = json!(
                        status.code == 0
                            && (problem.is_none()
                                || problem
                                    .as_ref()
                                    .is_some_and(|p| p.kind == ErrorKind::Billing))
                    );
                    report["authDetail"] = json!(status.stdout.trim());
                    if let Some(problem) = problem {
                        problems.push(problem.message);
                    }
                }
                Err(e) => problems.push(e),
            }
            let mut missing = vec![];
            let mut unverified = vec![];
            for RequiredOptions { help_args, options } in provider.required_options {
                match probe(owned(help_args)).await {
                    Ok((0, out, err)) => {
                        let text = out + &err;
                        for flag in *options {
                            if !regex::Regex::new(&format!(r"{}(?:[^\w-]|$)", regex::escape(flag)))
                                .unwrap()
                                .is_match(&text)
                            {
                                missing.push(format!("{}: {flag}", help_args.join(" ")));
                            }
                        }
                    }
                    other => {
                        unverified.push(help_args.join(" "));
                        problems.push(format!("capabilities unverified: {other:?}"));
                    }
                }
            }
            if !missing.is_empty() {
                problems.push("installed version lacks flags the adapter uses".into());
            }
            report["missingFlags"] = json!(missing);
            if !unverified.is_empty() {
                report["unverifiedCapabilities"] = json!(unverified);
            }
        }
        report["problems"] = json!(problems);
        reports.push(report);
    }
    Ok(json!(reports))
}

fn owned(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| (*arg).to_owned()).collect()
}

async fn probe(
    provider: &Provider,
    placement: &Placement,
    bin: &str,
    args: Vec<String>,
    env: &HashMap<String, String>,
) -> Result<(i32, String, String), String> {
    match placement {
        Placement::Host => command(bin, &args, None, Some(env)).await,
        Placement::Docker(container) => {
            let env = ContainerEnv::default();
            probe_container(provider, container, provider.executable, &args, &env).await
        }
    }
}

/// Asks for the login in the environment of a run without `env`. No other probe gets the setup token.
struct LoginProbe<'a> {
    provider: &'static Provider,
    placement: &'a Placement,
    bin: &'a str,
    host_env: &'a HashMap<String, String>,
    container_env: ContainerEnv,
}

impl LoginProbe<'_> {
    async fn verdict(&self) -> Result<Verdict, String> {
        SubscriptionLogin::required(self.provider, self.host_env)
            .map_err(|problem| problem.message)?
            .verify(self.placement, self)
            .await
    }
}

impl StatusQuery for LoginProbe<'_> {
    type Error = String;

    async fn ask(&self, unset: &[&str]) -> Result<LoginStatus, String> {
        let status_args = owned(self.provider.login.status_args);
        let (code, stdout, stderr) = match self.placement {
            Placement::Host => {
                let mut env = self.host_env.clone();
                env.retain(|name, _| !unset.contains(&name.as_str()));
                command(self.bin, &status_args, None, Some(&env)).await?
            }
            Placement::Docker(container) => {
                let unset = unset.iter().flat_map(|name| ["-u", name]);
                let mut args: Vec<String> = unset.map(str::to_owned).collect();
                args.push(self.provider.executable.into());
                args.extend(status_args);
                let env = &self.container_env;
                probe_container(self.provider, container, "env", &args, env).await?
            }
        };
        Ok(LoginStatus {
            code,
            stdout,
            stderr,
        })
    }
}

/// Runs need `nft` in the image for the default network restrictions; images built before it was added lack it.
async fn missing_network_tools(provider: &Provider, placement: &Placement) -> Result<bool, String> {
    let Placement::Docker(container) = placement else {
        return Ok(false);
    };
    if !container.options.network.is_restricted() {
        return Ok(false);
    }
    let script = "PATH=/usr/sbin:/sbin:$PATH; command -v nft";
    let args = ["-c", script].map(str::to_owned);
    let (code, _, _) =
        probe_container(provider, container, "sh", &args, &ContainerEnv::default()).await?;
    Ok(code != 0)
}

async fn probe_container(
    provider: &Provider,
    container: &Container,
    program: &str,
    args: &[String],
    env: &ContainerEnv,
) -> Result<(i32, String, String), String> {
    let probe = ContainerCommand::Probe { program, args };
    let plan = sandbox::plan_launch(provider, container, probe, env).await?;
    let result = match plan.create().await {
        Ok(()) => command("docker", &plan.start_args, None, None).await,
        Err(problem) => Err(problem),
    };
    if let Some(issue) = sandbox::remove_container(&plan.name).await {
        return Err(format!("diagnostic container cleanup failed: {issue}"));
    }
    result
}

pub async fn dispatch(method: &str, params: &Value) -> Result<Value, String> {
    let repo = config::absolute(Path::new("."), params["repo"].as_str().unwrap_or("."));
    match method {
        "doctor" => doctor(params).await,
        "worktree.add" => worktree_add(&repo, params.get("options").unwrap_or(params)).await,
        "worktree.list" => worktree_list(&repo).await,
        "worktree.remove" => {
            worktree_remove(
                &repo,
                &config::absolute(
                    Path::new("."),
                    params["path"].as_str().ok_or("path required")?,
                ),
                params.get("options").unwrap_or(params),
            )
            .await
        }
        "worktree.prune" => worktree_prune(&repo).await,
        "docker.gc" => docker_gc().await,
        "config.load" => {
            let paths = if let Some(paths) = params["paths"].as_array() {
                paths
                    .iter()
                    .map(|p| p.as_str().map(PathBuf::from).ok_or("path must be string"))
                    .collect::<Result<Vec<_>, _>>()?
            } else {
                config::paths(params["explicit"].as_str())
            };
            let required: Vec<PathBuf> = params["required"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(PathBuf::from)
                        .collect()
                })
                .unwrap_or_default();
            config::load(&paths, &required)
        }
        "config.resolve" => config::resolve(
            &params["config"],
            params["profile"].as_str(),
            &params["overrides"],
        ),
        "config.schema" => config::schema(params["source"].as_str().ok_or("source required")?),
        "protocol.info" => Ok(
            json!({"version":1,"coreVersion":env!("CARGO_PKG_VERSION"),"methods":["run","cancel","doctor","worktree.add","worktree.list","worktree.remove","worktree.prune","docker.gc","config.load","config.resolve","config.schema","protocol.info"]}),
        ),
        _ => Err(format!("unknown method {method}")),
    }
}

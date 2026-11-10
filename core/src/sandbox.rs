//! Docker ownership and filesystem protection shared by every language client.
use crate::execution::API_KEY_VARS;
use regex::Regex;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::time::{Instant, timeout};

pub const DEFAULT_IMAGE: &str = "llmb-agent";
pub const CONTAINER_HOME: &str = "/home/node";

pub struct DockerPlan {
    pub name: String,
    pub create_args: Vec<String>,
    pub start_args: Vec<String>,
}

pub(crate) fn strings(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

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

#[derive(Default)]
struct MountSet {
    mounts: BTreeMap<PathBuf, bool>,
    protective: HashSet<PathBuf>,
}

impl MountSet {
    fn add(&mut self, path: impl AsRef<Path>, writable: bool) -> Result<(), String> {
        let path = absolute(path);
        if writable {
            for protected in &self.protective {
                if path.starts_with(protected) {
                    return Err(mount_conflict(&path, protected));
                }
            }
        }
        self.mounts
            .entry(path)
            .and_modify(|w| *w |= writable)
            .or_insert(writable);
        Ok(())
    }

    fn protect(&mut self, path: impl AsRef<Path>) -> Result<(), String> {
        let path = absolute(path);
        for (other, writable) in &self.mounts {
            if *writable && other.starts_with(&path) {
                return Err(mount_conflict(other, &path));
            }
        }
        self.protective.insert(path.clone());
        self.mounts.insert(path, false);
        Ok(())
    }

    fn flags(&self) -> Vec<String> {
        let mut effective: Vec<(&Path, bool)> = Vec::new();
        let mut flags = Vec::new();
        for (path, writable) in &self.mounts {
            let ancestor = effective
                .iter()
                .rev()
                .find(|(parent, _)| path.starts_with(parent));
            if ancestor.is_some_and(|(_, access)| access == writable) {
                continue;
            }
            effective.push((path, *writable));
            let source = csv_field(&format!("source={}", path.display()));
            let target = csv_field(&format!("target={}", path.display()));
            flags.extend([
                "--mount".to_owned(),
                format!(
                    "type=bind,{source},{target}{}",
                    if *writable { "" } else { ",readonly" }
                ),
            ]);
        }
        flags
    }
}

fn mount_conflict(writable: &Path, protective: &Path) -> String {
    format!(
        "writable mount \"{}\" conflicts with mandatory read-only mount \"{}\"",
        writable.display(),
        protective.display()
    )
}

fn csv_field(text: &str) -> String {
    if text.contains([',', '"']) {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text.to_owned()
    }
}

pub async fn plan_launch(
    spec: &Value,
    tmp: &Path,
    harness_args: &[String],
    forward_env: &[String],
    strip_keys: bool,
    status_only: bool,
) -> Result<DockerPlan, String> {
    let harness = spec["harness"].as_str().unwrap_or("claude");
    let options = &spec["sandbox"];
    let home = options["home"].as_str().unwrap_or("default");
    if !Regex::new(r"^[a-zA-Z0-9][a-zA-Z0-9_.-]*$")
        .unwrap()
        .is_match(home)
    {
        return Err(format!("invalid docker home name \"{home}\""));
    }
    let name = format!(
        "llmb-{harness}-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    );
    let mut args: Vec<String> = ["create", "--rm", "-i", "--init", "--pull=never", "--name"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    args.extend([
        name.clone(),
        "--label".into(),
        "llmb=1".into(),
        "--label".into(),
        format!("llmb.pid={}", std::process::id()),
        "--label".into(),
        format!("llmb.harness={harness}"),
        "--mount".into(),
        format!("type=volume,source=llmb-home-{home},target={CONTAINER_HOME}"),
    ]);
    for name in forward_env {
        args.extend(["-e".into(), name.clone()]);
    }
    if let Some(network) = options["network"].as_str() {
        args.extend(["--network".into(), network.into()]);
    }
    if !status_only {
        let mut mounts = MountSet::default();
        mounts.add(tmp, true)?;
        let mut workspaces = strings(spec.get("addDirs"));
        if let Some(cwd) = spec["cwd"].as_str() {
            workspaces.insert(0, cwd.into());
        }
        let writable = spec["permission"] != "read-only";
        for dir in &workspaces {
            mounts.add(dir, writable)?;
        }
        // Providers read attached images at their host path, so each file appears there read-only.
        for image in strings(spec.get("images")) {
            mounts.add(image, false)?;
        }
        let extra_mounts = strings(options.get("mounts"));
        for dir in &extra_mounts {
            mounts.add(dir, true)?;
        }
        let (metadata, protected) = protect_git(&workspaces, &extra_mounts, tmp, writable).await?;
        for path in metadata {
            mounts.add(path, writable)?;
        }
        for path in &protected {
            mounts.protect(path)?;
        }
        let forbidden = Regex::new(
            r"^(--(mount|volume|volumes-from|privileged|cap-add|device|security-opt)(=|$)|-v)",
        )
        .unwrap();
        if !protected.is_empty()
            && strings(options.get("dockerArgs"))
                .iter()
                .any(|arg| forbidden.is_match(arg))
        {
            return Err(
                "dockerArgs mount or privilege overrides are unsupported with Git protection"
                    .into(),
            );
        }
        args.extend(mounts.flags());
        args.extend([
            "-w".into(),
            spec["cwd"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| tmp.to_string_lossy().into_owned()),
        ]);
        if let Some(cpus) = options.get("cpus") {
            args.extend(["--cpus".into(), cpus.to_string()]);
        }
        if let Some(memory) = options["memory"].as_str() {
            args.extend(["--memory".into(), memory.into()]);
        }
    }
    args.extend(strings(options.get("dockerArgs")));
    args.push(options["image"].as_str().unwrap_or(DEFAULT_IMAGE).into());
    if strip_keys {
        args.push("env".into());
        for key in API_KEY_VARS {
            args.extend(["-u".into(), key.to_string()]);
        }
    }
    args.push(harness.into());
    args.extend_from_slice(harness_args);
    Ok(DockerPlan {
        name: name.clone(),
        create_args: args,
        start_args: vec![
            "start".into(),
            if status_only {
                "-a".into()
            } else {
                "-ai".into()
            },
            name,
        ],
    })
}

async fn git(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(cwd)
        .args(args)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    // Git redirect variables exported by hooks must not change which repository is protected.
    for key in [
        "GIT_DIR",
        "GIT_INDEX_FILE",
        "GIT_WORK_TREE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_PREFIX",
    ] {
        command.env_remove(key);
    }
    let result = timeout(Duration::from_secs(10), command.output())
        .await
        .map_err(|_| "Git discovery timed out".to_owned())?
        .map_err(|e| e.to_string())?;
    if !result.status.success() {
        return Err(String::from_utf8_lossy(&result.stderr).trim().into());
    }
    Ok(String::from_utf8_lossy(&result.stdout)
        .trim_end_matches('\n')
        .into())
}

fn reject_symlink(path: &Path) -> Result<(), String> {
    let path = absolute(path);
    let mut existing = path.as_path();
    loop {
        match std::fs::symlink_metadata(existing) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(format!(
                        "unsupported Git protection symlink: {}",
                        path.display()
                    ));
                }
                let canonical = std::fs::canonicalize(existing).map_err(|e| e.to_string())?;
                if canonical != existing {
                    return Err(format!(
                        "unsupported Git protection symlink: {}",
                        path.display()
                    ));
                }
                return Ok(());
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                existing = existing.parent().ok_or_else(|| error.to_string())?;
            }
            Err(error) => return Err(error.to_string()),
        }
    }
}

fn reject_hook_symlinks(path: &Path) -> Result<(), String> {
    for entry in std::fs::read_dir(path).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let ty = entry.file_type().map_err(|e| e.to_string())?;
        if ty.is_symlink() {
            return Err(format!(
                "unsupported Git hooks symlink: {}",
                entry.path().display()
            ));
        }
        if ty.is_dir() {
            reject_hook_symlinks(&entry.path())?;
        }
    }
    Ok(())
}

async fn protect_git(
    workspaces: &[String],
    extras: &[String],
    tmp: &Path,
    writable: bool,
) -> Result<(HashSet<PathBuf>, HashSet<PathBuf>), String> {
    let mut metadata = HashSet::new();
    let mut protective = HashSet::new();
    let mut writable_paths: Vec<PathBuf> = extras.iter().map(absolute).collect();
    writable_paths.push(absolute(tmp));
    if writable {
        writable_paths.extend(workspaces.iter().map(absolute));
    }
    let include_pattern = Regex::new(r"(?m)^include(?:if\..*)?\.path=").unwrap();
    for workspace in workspaces {
        let workspace = absolute(workspace);
        let root = match git(&workspace, &["rev-parse", "--show-toplevel"]).await {
            Ok(root) => absolute(root),
            Err(problem)
                if !workspace.join(".git").exists() && problem.contains("not a git repository") =>
            {
                continue;
            }
            Err(problem) => {
                return Err(format!(
                    "cannot discover Git protection for {}: {problem}",
                    workspace.display()
                ));
            }
        };
        let common =
            absolute(workspace.join(git(&workspace, &["rev-parse", "--git-common-dir"]).await?));
        let private =
            absolute(workspace.join(git(&workspace, &["rev-parse", "--absolute-git-dir"]).await?));
        let marker = root.join(".git");
        for path in [&workspace, &root, &common, &private, &marker] {
            reject_symlink(path)?;
        }
        if !common.starts_with(&workspace) {
            metadata.insert(common.clone());
        }
        if writable {
            writable_paths.push(common.clone());
        }
        let exposed = |path: &Path| writable_paths.iter().any(|parent| path.starts_with(parent));
        let config = git(&workspace, &["config", "--list"]).await?;
        if include_pattern.is_match(&config) {
            return Err(format!(
                "unsupported Git config includes in {}",
                root.display()
            ));
        }
        let mut configs: HashSet<PathBuf> = [
            common.join("config"),
            common.join("config.worktree"),
            private.join("config.worktree"),
        ]
        .into_iter()
        .collect();
        let mut redirects = Vec::new();
        let worktrees = common.join("worktrees");
        if worktrees.exists() {
            reject_symlink(&worktrees)?;
            for entry in std::fs::read_dir(&worktrees).map_err(|e| e.to_string())? {
                let entry = entry.map_err(|e| e.to_string())?;
                reject_symlink(&entry.path())?;
                if !entry.file_type().map_err(|e| e.to_string())?.is_dir() {
                    return Err(format!(
                        "unsupported worktree metadata: {}",
                        entry.path().display()
                    ));
                }
                configs.insert(entry.path().join("config.worktree"));
                redirects.extend([entry.path().join("commondir"), entry.path().join("gitdir")]);
            }
        }
        for line in git(&workspace, &["config", "--show-origin", "--list"])
            .await?
            .lines()
        {
            if let Some(origin) = line
                .strip_prefix("file:")
                .and_then(|s| s.split_once('\t').map(|(path, _)| path))
            {
                let path = absolute(workspace.join(origin));
                if exposed(&path) && !configs.contains(&path) {
                    return Err(format!("unsupported exposed Git configuration: {origin}"));
                }
            }
        }
        let hooks =
            absolute(workspace.join(git(&workspace, &["rev-parse", "--git-path", "hooks"]).await?));
        let configured = git(&workspace, &["config", "-z", "--list"]).await?;
        let hooks = configured
            .split('\0')
            .filter_map(|item| item.strip_prefix("core.hookspath\n"))
            .next_back()
            .map(|s| absolute(root.join(s)))
            .unwrap_or(hooks);
        let mut targets: Vec<PathBuf> = configs.into_iter().chain(redirects).collect();
        targets.push(hooks.clone());
        if std::fs::symlink_metadata(&marker)
            .map_err(|e| e.to_string())?
            .is_file()
        {
            targets.push(marker);
        }
        for path in targets {
            if !exposed(&path) {
                continue;
            }
            reject_symlink(&path)?;
            if path == hooks {
                std::fs::create_dir_all(&path).map_err(|e| e.to_string())?;
                reject_hook_symlinks(&path)?;
            } else if !path.exists() {
                std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&path)
                    .map_err(|e| e.to_string())?;
            }
            protective.insert(path);
        }
    }
    if !protective.is_empty() {
        for path in extras {
            reject_symlink(&absolute(path))?;
        }
    }
    Ok((metadata, protective))
}

/// Capture helper command output with finite buffers and a drain deadline.
pub async fn docker_output(
    args: &[String],
    env: Option<&HashMap<String, String>>,
    budget: Duration,
) -> Result<String, String> {
    let mut command = Command::new("docker");
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(env) = env {
        command.env_clear().envs(env);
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
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
        }
        let _ = timeout(Duration::from_secs(1), child.kill()).await;
    }
    #[cfg(unix)]
    if let Some(pid) = pid {
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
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
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
        }
        for task in &self.tasks {
            task.abort();
        }
    }
}

async fn read_bounded<R: tokio::io::AsyncRead + Unpin>(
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

/// Removal and authoritative absence probes share one total twenty-second budget.
pub async fn remove_container(name: &str) -> Option<Value> {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut message = "cleanup budget exhausted".to_owned();
    for _ in 0..3 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match docker_output(&["rm".into(), "-f".into(), name.into()], None, remaining).await {
            Ok(output) if output.lines().any(|line| line.trim() == name) => return None,
            Ok(_) => message = "Docker did not confirm removal".into(),
            Err(error) => message = error,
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
    }
    Some(json!({"resource":"container", "name":name, "message":message}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protective_mounts_reject_writable_descendants_in_any_order() {
        let mut mounts = MountSet::default();
        mounts.add("/repo", true).unwrap();
        mounts.protect("/repo/.git/config").unwrap();
        assert!(mounts.add("/repo/.git/config/child", true).is_err());
        let mut inverse = MountSet::default();
        inverse.add("/repo/.git/hooks/custom", true).unwrap();
        assert!(inverse.protect("/repo/.git/hooks").is_err());
    }

    #[test]
    fn mount_access_uses_nearest_ancestor_and_csv_encoding() {
        let mut mounts = MountSet::default();
        mounts.add("/repo", true).unwrap();
        mounts.protect("/repo/.git").unwrap();
        mounts.add("/repo/.git/objects", false).unwrap();
        assert_eq!(mounts.flags().len(), 4);
        assert_eq!(csv_field("source=/tmp/a,\"b"), "\"source=/tmp/a,\"\"b\"");
    }

    #[tokio::test]
    async fn docker_mounts_images_readonly() {
        // Edit permission makes workspaces writable; attached images stay read-only regardless.
        let spec = json!({
            "harness":"codex", "permission":"edit", "sandbox":{"kind":"docker"},
            "images":["/photos/a.png", "/other/b.jpg"]
        });
        let plan = plan_launch(&spec, Path::new("/tmp/test"), &[], &[], true, false)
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
    async fn docker_status_never_places_secret_values_in_arguments() {
        let spec =
            json!({"harness":"claude", "permission":"read-only", "sandbox":{"kind":"docker"}});
        let plan = plan_launch(
            &spec,
            Path::new("/tmp/test"),
            &["auth".into(), "status".into()],
            &["CLAUDE_CODE_OAUTH_TOKEN".into()],
            true,
            true,
        )
        .await
        .unwrap();
        assert!(plan.create_args.contains(&"--pull=never".into()));
        assert!(plan.create_args.contains(&"CLAUDE_CODE_OAUTH_TOKEN".into()));
        assert!(
            plan.create_args
                .windows(2)
                .any(|a| a == ["-u", "OPENAI_API_KEY"])
        );
        assert_eq!(plan.start_args[1], "-a");
    }
}

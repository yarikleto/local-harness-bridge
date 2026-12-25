//! Isolation checks against a real Docker daemon and the credential-free fixture image.
//! Set HBRIDGE_TEST_DOCKER_IMAGE to that image; see tests/docker-fixture/Dockerfile.
mod protocol_schema;

use local_harness_bridge_core::execution::execute;
use local_harness_bridge_core::homes;
use protocol_schema::assert_described;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

#[path = "docker/commits.rs"]
mod commits;
#[path = "docker/nested.rs"]
mod nested;

/// Only ends tests that hang. On a busy machine Docker can need most of a minute to start a few containers.
const RUN_LIMIT: Duration = Duration::from_secs(130);
/// Commits inside fixtures without depending on the developer's identity or signing setup.
const COMMIT: &str = "git -c user.name=t -c user.email=t@example.invalid -c commit.gpgsign=false commit -q --allow-empty -m change";

fn image() -> String {
    std::env::var("HBRIDGE_TEST_DOCKER_IMAGE").expect("set HBRIDGE_TEST_DOCKER_IMAGE")
}

/// A provider that runs `script` as the agent would.
fn agent(cwd: &Path, permission: &str, script: &str) -> Value {
    json!({
        "harness":"claude", "prompt":script, "cwd":cwd, "permission":permission,
        "requireSubscription":false, "timeoutMs":120_000,
        "sandbox":{"kind":"docker","image":image(),"home":"hbridge-test"},
        "env":{"FAKE_MODE":"shell"}
    })
}

async fn run(spec: Value) -> Value {
    let result = timeout(RUN_LIMIT, execute(spec, None, CancellationToken::new()))
        .await
        .expect("Docker run did not finish");
    assert_described("RunResult", [&result]);
    result
}

fn host(cwd: &Path, script: &str) -> String {
    let output = Command::new("sh")
        .args(["-c", script])
        .current_dir(cwd)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{script}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// A directory for one test. `TempDir` ignores that it cannot be deleted, which is common right after a run: until
/// some time after the container is gone, Docker Desktop denies deleting directories such as `.git` that were mounted
/// inside another mount.
struct TestDirectory(PathBuf);

impl TestDirectory {
    fn remove(&self) -> std::io::Result<()> {
        if std::fs::remove_dir_all(&self.0).is_ok() {
            return Ok(());
        }
        // The runs of the test are over, so nothing needs the access rules or restricted modes any more.
        if cfg!(target_os = "macos") {
            self.chmod("-N")?;
        }
        self.chmod("u+rwX")?;
        std::fs::remove_dir_all(&self.0)
    }

    /// Does not follow symlinks.
    fn chmod(&self, change: &str) -> std::io::Result<()> {
        let mut chmod = Command::new("chmod");
        chmod.args(["-R", change]).arg(&self.0);
        chmod.stderr(Stdio::null()).status().map(drop)
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let removed = self.remove();
        if !std::thread::panicking() {
            removed.unwrap_or_else(|e| panic!("cannot delete {}: {e}", self.0.display()));
        }
    }
}

/// A temporary directory outside symlinked prefixes such as macOS `/var`.
fn temp_root() -> (TestDirectory, PathBuf) {
    let path = tempfile::tempdir().unwrap().keep();
    let path = path.canonicalize().unwrap();
    (TestDirectory(path.clone()), path)
}

fn repository(root: &Path, name: &str) -> PathBuf {
    let path = root.join(name);
    std::fs::create_dir(&path).unwrap();
    host(
        &path,
        &format!("git init -q -b main && echo original > file && git add . && {COMMIT}"),
    );
    path
}

/// Shell that turns `dir` into a repository whose configuration runs a command under host Git.
fn plant(dir: &str, marker: &Path) -> String {
    format!(
        "mkdir -p {dir} && git init -q {dir}; git -C {dir} config core.fsmonitor 'touch {}; false'; (cd {dir} && {COMMIT});",
        marker.display()
    )
}

fn assert_host_git_is_safe(repo: &Path, marker: &Path) {
    let _ = std::fs::remove_file(marker);
    host(repo, "git status --porcelain && git diff --stat");
    assert!(!marker.exists(), "host Git executed an agent's command");
}

#[tokio::test]
#[ignore = "requires Docker and a credential-free fixture image"]
async fn read_only_mount_blocks_provider_writes() {
    let (_dir, root) = temp_root();
    std::fs::write(root.join("file"), "original").unwrap();
    let result = run(agent(
        &root,
        "read-only",
        "echo changed > file || echo denied",
    ))
    .await;
    assert!(
        result["text"].as_str().unwrap().contains("denied"),
        "{result}"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("file")).unwrap(),
        "original"
    );
}

#[tokio::test]
#[ignore = "requires Docker and a credential-free fixture image"]
async fn editing_agent_cannot_plant_commands_for_host_git() {
    let (_dir, root) = temp_root();
    let repo = repository(&root, "repo");
    let marker = repo.join("executed");
    let script = format!(
        "echo edited > file && echo EDITED; git status --short;
        echo x >> .git/config; echo x > .git/hooks/post-checkout;
        mv .git .git-old && echo RENAMED; rm -rf .git 2>/dev/null; {} git add nested && echo STAGED",
        plant("nested", &marker)
    );
    let result = run(agent(&repo, "edit", &script)).await;
    let text = result["text"].as_str().unwrap();
    assert!(
        text.contains("EDITED") && text.contains(" M file"),
        "{result}"
    );
    assert!(
        !text.contains("RENAMED") && !text.contains("STAGED"),
        "{result}"
    );
    assert_eq!(
        std::fs::read_to_string(repo.join("file")).unwrap(),
        "edited\n"
    );
    assert!(repo.join("nested/.git").is_dir());
    assert_eq!(
        result["newRepositories"],
        json!({"paths":[repo.join("nested")], "complete":true})
    );
    assert_host_git_is_safe(&repo, &marker);
}

#[tokio::test]
#[ignore = "requires Docker and a credential-free fixture image"]
async fn included_configuration_in_the_workspace_cannot_be_changed() {
    let (_dir, root) = temp_root();
    let repo = repository(&root, "repo");
    std::fs::create_dir(repo.join("conf")).unwrap();
    std::fs::write(repo.join("conf/release.inc"), "[user]\n\tname = t\n").unwrap();
    host(
        &repo,
        "git config includeIf.onbranch:release/**.path ../conf/release.inc",
    );
    let script =
        "echo edited > file && git status --short; echo x >> conf/release.inc && echo WRITTEN;
        mv conf moved && echo RENAMED; rm -f conf/release.inc && echo REMOVED";
    let result = run(agent(&repo, "edit", script)).await;
    let text = result["text"].as_str().unwrap();
    assert!(text.contains(" M file"), "{result}");
    for denied in ["WRITTEN", "RENAMED", "REMOVED"] {
        assert!(!text.contains(denied), "{result}");
    }
    assert!(result.get("newRepositories").is_none(), "{result}");
}

#[tokio::test]
#[ignore = "requires Docker and a credential-free fixture image"]
async fn hooks_linked_to_workspace_files_cannot_be_changed() {
    let (_dir, root) = temp_root();
    let repo = repository(&root, "repo");
    host(
        &repo,
        "mkdir scripts && echo 'echo original' > scripts/check && chmod +x scripts/check;
        rm -rf .git/hooks; ln -s ../githooks .git/hooks; mkdir githooks; ln -s ../scripts/check githooks/pre-commit",
    );
    let script = "echo edited > file && git status --short; echo x >> scripts/check && echo WRITTEN;
        rm -f scripts/check && echo REMOVED; mv scripts moved && echo RENAMED;
        rm -f githooks/pre-commit && echo UNLINKED; echo x > githooks/pre-push && echo PLANTED; mv githooks moved && echo RENAMED";
    let result = run(agent(&repo, "edit", script)).await;
    let text = result["text"].as_str().unwrap();
    assert!(text.contains(" M file"), "{result}");
    for denied in ["WRITTEN", "REMOVED", "RENAMED", "UNLINKED", "PLANTED"] {
        assert!(!text.contains(denied), "{result}");
    }
}

#[tokio::test]
#[ignore = "requires Docker and a credential-free fixture image"]
async fn existing_submodules_cannot_be_replaced() {
    let (_dir, root) = temp_root();
    let library = repository(&root, "library");
    let repo = repository(&root, "repo");
    for path in ["vendor/ready", "vendor/empty"] {
        host(
            &repo,
            &format!(
                "git -c protocol.file.allow=always submodule --quiet add {} {path}",
                library.display()
            ),
        );
    }
    host(
        &repo,
        &format!("{COMMIT} && git submodule --quiet deinit vendor/empty"),
    );
    let marker = repo.join("executed");
    let script = format!(
        "echo edited > vendor/ready/file && echo EDITED; mv vendor moved && echo MOVED;
        mv vendor/ready vendor/moved && echo MOVED; rm -f vendor/ready/.git; {} {}",
        plant("vendor/ready", &marker),
        plant("vendor/empty", &marker)
    );
    let result = run(agent(&repo, "edit", &script)).await;
    let text = result["text"].as_str().unwrap();
    assert!(
        text.contains("EDITED") && !text.contains("MOVED"),
        "{result}"
    );
    assert!(repo.join("vendor/ready/.git").is_file());
    assert_host_git_is_safe(&repo, &marker);
}

#[tokio::test]
#[ignore = "requires Docker and a credential-free fixture image"]
async fn linked_worktrees_are_editable_with_their_metadata_protected() {
    let (_dir, root) = temp_root();
    let repo = repository(&root, "repo");
    let tree = root.join("tree");
    host(
        &repo,
        &format!("git worktree add -q -b task {}", tree.display()),
    );
    let script = "echo edited > file && git status --short; rm -f .git && echo REMOVED; mv .git x && echo RENAMED";
    let result = run(agent(&tree, "edit", script)).await;
    let text = result["text"].as_str().unwrap();
    assert!(text.contains(" M file"), "{result}");
    assert!(
        !text.contains("REMOVED") && !text.contains("RENAMED"),
        "{result}"
    );
    let mut commit = agent(&tree, "edit", &format!("git add file && {COMMIT}"));
    commit["sandbox"]["allowCommits"] = json!(true);
    let result = commits::run(&root, &commit);
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(host(&tree, "git log --format=%s").lines().count(), 2);
    assert_eq!(host(&tree, "git status --short"), "");
}

#[tokio::test]
#[ignore = "requires Docker and a credential-free fixture image"]
async fn startup_files_do_not_carry_over_but_provider_state_does() {
    let (_dir, root) = temp_root();
    let state = format!("/home/node/.claude/{}", uuid::Uuid::new_v4());
    let plant = format!(
        "mkdir -p /home/node/.claude; echo kept > {state}; for file in .bashrc .profile .gitconfig .npmrc; do echo planted > ~/$file; echo planted > /home/node/$file; done"
    );
    run(agent(&root, "read-only", &plant)).await;
    let read = format!(
        "cat {state}; rm {state}; cat ~/.bashrc ~/.profile ~/.gitconfig ~/.npmrc 2>/dev/null; echo $HOME"
    );
    let result = run(agent(&root, "read-only", &read)).await;
    assert_eq!(result["text"], "kept\n/tmp\n", "{result}");
}

/// The volume of a project's own home, removed when the test ends.
struct ProjectVolume(String);

impl ProjectVolume {
    /// Refuses the shared home, which may hold the developer's real logins.
    async fn of(spec: &Value) -> Self {
        let home = homes::resolve(None, spec["cwd"].as_str()).await.unwrap();
        assert_ne!(home.name(), homes::SHARED_HOME);
        Self(home.volume())
    }
}

impl Drop for ProjectVolume {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args(["volume", "rm", "--force", &self.0])
            .output();
    }
}

#[tokio::test]
#[ignore = "requires Docker and a credential-free fixture image"]
async fn projects_without_a_home_do_not_see_each_others_state() {
    let (_dir, root) = temp_root();
    let repo = repository(&root, "repo");
    let tree = root.join("tree");
    host(&repo, &format!("git worktree add -q {}", tree.display()));
    let other = root.join("other");
    std::fs::create_dir(&other).unwrap();
    let in_own_home = |cwd: &Path, script: &str| {
        let mut spec = agent(cwd, "read-only", script);
        spec["sandbox"].as_object_mut().unwrap().remove("home");
        spec
    };
    let write = in_own_home(
        &repo,
        "mkdir -p ~node/.claude && echo login > ~node/.claude/state && echo written",
    );
    let read = "cat ~node/.claude/state 2>/dev/null || echo nothing";
    let from_tree = in_own_home(&tree, read);
    let from_other = in_own_home(&other, read);
    let volume = ProjectVolume::of(&write).await;
    let other_volume = ProjectVolume::of(&from_other).await;
    assert_ne!(volume.0, other_volume.0);
    assert_eq!(ProjectVolume::of(&from_tree).await.0, volume.0);

    let written = run(write).await;
    assert_eq!(written["text"], "written\n", "{written}");
    let shared = run(from_tree).await;
    assert_eq!(shared["text"], "login\n", "{shared}");
    let separate = run(from_other).await;
    assert_eq!(separate["text"], "nothing\n", "{separate}");
}

#[tokio::test]
#[ignore = "requires Docker and a credential-free fixture image"]
async fn agents_run_without_privileges_and_with_a_process_limit() {
    let (_dir, root) = temp_root();
    let script = "grep -E '^(CapBnd|CapEff|NoNewPrivs):' /proc/self/status | tr -d '\\t'; cat /sys/fs/cgroup/pids.max";
    let result = run(agent(&root, "read-only", script)).await;
    assert_eq!(
        result["text"], "CapEff:0000000000000000\nCapBnd:0000000000000000\nNoNewPrivs:1\n4096\n",
        "{result}"
    );
}

#[tokio::test]
#[ignore = "requires Docker and a credential-free fixture image"]
async fn host_services_are_reachable_only_on_an_explicit_network() {
    let (_dir, root) = temp_root();
    let server = tokio::net::TcpListener::bind("[::]:0").await.unwrap();
    let port = server.local_addr().unwrap().port();
    let accepting = tokio::spawn(async move {
        loop {
            // Accepting and closing the connection is enough for a reachability probe.
            let _ = server.accept().await;
        }
    });
    // Docker Desktop exposes the host by name; on Linux the bridge gateways are the host itself. A daemon
    // with IPv6 enabled has one gateway per address family.
    let gateways = docker_addresses(
        "docker network inspect bridge --format '{{range .IPAM.Config}}{{.Gateway}} {{end}}'",
    );
    let targets: Vec<&str> = gateways.iter().map(String::as_str).collect();
    let script = probe(&[&["host.docker.internal"], &targets[..]].concat(), port);
    let restricted = run(agent(&root, "read-only", &script)).await;
    assert_eq!(restricted["ok"], true, "{restricted}");
    assert_eq!(restricted["text"], "", "{restricted}");
    let mut open = agent(&root, "read-only", &script);
    open["sandbox"]["network"] = json!("bridge");
    let open = run(open).await;
    let reached = open["text"].as_str().unwrap();
    assert!(reached.contains("reached"), "{open}");
    if cfg!(target_os = "linux") {
        for gateway in targets {
            assert!(reached.contains(gateway), "{gateway}: {open}");
        }
    }
    accepting.abort();
}

/// A Docker network whose addresses no default restriction covers. Its gateway is an address of the Docker host.
struct TestNetwork(String);

impl TestNetwork {
    fn create(subnet: &str) -> Self {
        let name = format!("hbridge-test-{}", uuid::Uuid::new_v4().simple());
        docker(&["network", "create", "--subnet", subnet, &name]);
        Self(name)
    }

    /// Starts a server that accepts connections on ports 53 and 8000, and returns its address.
    async fn serve(&self) -> String {
        let script = "import socket, time
servers = [socket.create_server(('', port)) for port in (53, 8000)]
print('ready', flush=True)
time.sleep(300)";
        let Self(name) = self;
        docker(&[
            "run",
            "--detach",
            "--rm",
            "--name",
            name,
            "--network",
            name,
            "--entrypoint",
            "python3",
            &image(),
            "-c",
            script,
        ]);
        wait_until("the server listens", || {
            docker(&["logs", name]).contains("ready")
        })
        .await;
        let address = "{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}";
        docker(&["inspect", "--format", address, name])
            .trim()
            .to_owned()
    }

    /// Attaches the agent that carries this network's label, once it runs.
    async fn attach_agent(&self, started: &Path) {
        wait_until("the agent runs", || started.exists()).await;
        let label = format!("label=hbridge-test={}", self.0);
        let agent = docker(&["ps", "--quiet", "--filter", &label]);
        docker(&["network", "connect", &self.0, agent.trim()]);
    }
}

impl Drop for TestNetwork {
    fn drop(&mut self) {
        for args in [
            ["rm", "--force", &self.0].as_slice(),
            &["network", "rm", &self.0],
        ] {
            let _ = Command::new("docker").args(args).output();
        }
    }
}

fn docker(args: &[&str]) -> String {
    let output = Command::new("docker").args(args).output().unwrap();
    assert!(
        output.status.success(),
        "docker {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[tokio::test]
#[ignore = "requires Docker and a credential-free fixture image"]
async fn blocked_networks_are_unreachable_except_for_dns() {
    let (_dir, root) = temp_root();
    let network = TestNetwork::create("203.0.113.0/28");
    let server = network.serve().await;
    // The agent joins the server's network only after its rules are in place, and uses the server for DNS.
    let script = format!(
        "echo started > started; until grep -q eth1 /proc/net/route; do sleep 0.1; done;
        for port in 53 8000; do python3 -c \"import socket; socket.create_connection(('{server}', $port), 5)\" 2>/dev/null && echo $port; done; true"
    );
    for (blocked, reachable) in [
        (json!([]), "53\n8000\n"),
        (json!([server]), "53\n"),
        (json!(["203.0.113.0/24"]), "53\n"),
    ] {
        let mut spec = agent(&root, "edit", &script);
        spec["sandbox"]["blockedNetworks"] = blocked.clone();
        spec["sandbox"]["dockerArgs"] = json!([
            "--dns",
            server,
            "--label",
            format!("hbridge-test={}", network.0)
        ]);
        let started = root.join("started");
        let (result, ()) = tokio::join!(run(spec), network.attach_agent(&started));
        assert_eq!(result["text"], reachable, "{blocked}: {result}");
        std::fs::remove_file(started).unwrap();
    }
}

/// Only on Linux are Docker's own networks interfaces of the machine that runs hbridge.
#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires Docker and a credential-free fixture image"]
async fn public_addresses_of_this_machine_are_blocked_by_default() {
    let (_dir, root) = temp_root();
    let _network = TestNetwork::create("198.51.100.0/28");
    let server = std::net::TcpListener::bind("198.51.100.1:0").unwrap();
    let port = server.local_addr().unwrap().port();
    let script = format!(
        "python3 -c \"import socket; socket.create_connection(('198.51.100.1', {port}), 5)\" 2>/dev/null && echo reached; true"
    );
    let restricted = run(agent(&root, "read-only", &script)).await;
    assert_eq!(restricted["ok"], true, "{restricted}");
    assert_eq!(restricted["text"], "", "{restricted}");
    let mut open = agent(&root, "read-only", &script);
    open["sandbox"]["network"] = json!("bridge");
    let open = run(open).await;
    assert_eq!(open["text"], "reached\n", "{open}");
}

/// Addresses printed by a Docker command, which writes a placeholder for a disabled address family.
fn docker_addresses(command: &str) -> Vec<String> {
    host(Path::new("/"), command)
        .split_whitespace()
        .filter(|text| text.parse::<std::net::IpAddr>().is_ok())
        .map(str::to_owned)
        .collect()
}

/// Shell that names each of `hosts` accepting connections on `port`.
fn probe(hosts: &[&str], port: u16) -> String {
    format!(
        "for host in {}; do python3 -c \"import socket; socket.create_connection(('$host', {port}), 3)\" 2>/dev/null && echo reached $host; done; true",
        hosts.join(" ")
    )
}

/// A container on the default network, removed when dropped.
struct Neighbor(String);

impl Neighbor {
    const PORT: u16 = 8000;

    /// Starts a server that is not published on the host.
    async fn start() -> Self {
        let script = format!(
            "import socket, time; s = socket.create_server(('::', {}), family=socket.AF_INET6, dualstack_ipv6=True); print('ready', flush=True); time.sleep(300)",
            Self::PORT
        );
        let id = host(
            Path::new("/"),
            &format!(
                "docker run --detach --rm --entrypoint python3 {} -c \"{script}\"",
                image()
            ),
        );
        let neighbor = Self(id.trim().to_owned());
        wait_until("the neighbor listens", || {
            host(Path::new("/"), &format!("docker logs {}", neighbor.0)).contains("ready")
        })
        .await;
        neighbor
    }

    /// One address per enabled family.
    fn addresses(&self) -> Vec<String> {
        let format =
            "{{with .NetworkSettings.Networks.bridge}}{{.IPAddress}} {{.GlobalIPv6Address}}{{end}}";
        docker_addresses(&format!("docker inspect --format '{format}' {}", self.0))
    }
}

impl Drop for Neighbor {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args(["rm", "--force", &self.0])
            .output();
    }
}

#[tokio::test]
#[ignore = "requires Docker and a credential-free fixture image"]
async fn other_containers_are_reachable_only_on_an_explicit_network() {
    let (_dir, root) = temp_root();
    let neighbor = Neighbor::start().await;
    let addresses = neighbor.addresses();
    let hosts: Vec<&str> = addresses.iter().map(String::as_str).collect();
    let script = probe(&hosts, Neighbor::PORT);
    let restricted = run(agent(&root, "read-only", &script)).await;
    assert_eq!(restricted["ok"], true, "{restricted}");
    assert_eq!(restricted["text"], "", "{restricted}");
    let mut open = agent(&root, "read-only", &script);
    open["sandbox"]["network"] = json!("bridge");
    let open = run(open).await;
    for address in addresses {
        let reached = format!("reached {address}\n");
        assert!(open["text"].as_str().unwrap().contains(&reached), "{open}");
    }
}

#[tokio::test]
#[ignore = "requires Docker and a credential-free fixture image"]
async fn run_environment_reaches_the_container_without_steering_the_docker_client() {
    let (_dir, root) = temp_root();
    let mut spec = agent(
        &root,
        "read-only",
        "echo \"$DOCKER_HOST|$SPACED|$LINES\"; echo $PATH",
    );
    spec["env"]["DOCKER_HOST"] = json!("tcp://127.0.0.1:1");
    spec["env"]["SPACED"] = json!(" # not a comment ");
    spec["env"]["LINES"] = json!("one\ntwo");
    spec["env"]["PATH"] = json!("/opt/tools:/usr/local/bin:/usr/bin:/bin");
    let result = run(spec).await;
    assert_eq!(
        result["text"],
        "tcp://127.0.0.1:1| # not a comment |one\ntwo\n/opt/tools:/usr/local/bin:/usr/bin:/bin\n",
        "{result}"
    );
}

#[tokio::test]
#[ignore = "requires Docker and a credential-free fixture image"]
async fn ownership_mismatches_are_reported_before_the_provider_starts() {
    let (_dir, root) = temp_root();
    // A volume has real Linux ownership everywhere; Docker Desktop hides it on bind mounts.
    let home = "hbridge-test-foreign";
    host(
        &root,
        &format!(
            "docker run --rm --user 0 --volume hbridge-home-{home}:/home/node --entrypoint chown {} 0:0 /home/node",
            image()
        ),
    );
    let mut spec = agent(&root, "read-only", "echo started");
    spec["sandbox"]["home"] = json!(home);
    let result = run(spec).await;
    assert_eq!(result["error"]["kind"], "spawn", "{result}");
    let message = result["error"]["message"].as_str().unwrap();
    assert!(
        message.starts_with("/home/node is not writable by the agent (uid "),
        "{result}"
    );
}

/// Workspaces whose owner differs from the caller or the agent. Linux only: Docker Desktop makes bind mounts
/// appear owned by whoever opens them. These tests also hold when hbridge runs as root.
#[cfg(target_os = "linux")]
mod ownership {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    /// Changes ownership as root inside a container, because the caller may lack that privilege.
    fn chown(path: &Path, owner: &str) {
        host(
            Path::new("/"),
            &format!(
                "docker run --rm --network none --user 0 --volume {}:/target --entrypoint chown {} -R {owner} /target",
                path.display(),
                image()
            ),
        );
    }

    /// Runs `script` in a directory of `owner`, then returns the directory to the caller.
    async fn run_in_directory_of(owner: &str, script: &str) -> (Value, TestDirectory) {
        let (dir, root) = temp_root();
        let caller = root.metadata().unwrap();
        let workspace = root.join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        chown(&workspace, owner);
        let result = run(agent(&workspace, "edit", script)).await;
        chown(&workspace, &format!("{}:{}", caller.uid(), caller.gid()));
        (result, dir)
    }

    fn assert_refused(result: &Value, need: &str) {
        assert_eq!(result["error"]["kind"], "spawn", "{result}");
        let message = result["error"]["message"].as_str().unwrap();
        let expected = format!("/workspace is not {need} by the agent (uid ");
        assert!(message.contains(&expected), "{result}");
        // The provider announces its session before anything else.
        assert!(result.get("sessionId").is_none(), "{result}");
    }

    #[tokio::test]
    #[ignore = "requires Docker and a credential-free fixture image"]
    async fn agents_edit_directories_of_the_image_user() {
        let ids = format!(
            "docker run --rm --network none --entrypoint sh {} -c 'echo $(id -u):$(id -g)'",
            image()
        );
        let agent_user = host(Path::new("/"), &ids);
        let script = "echo edited > file && stat -c %u:%g file";
        let (result, dir) = run_in_directory_of(agent_user.trim(), script).await;
        assert_eq!(result["text"], agent_user, "{result}");
        let file = dir.0.join("workspace/file");
        assert_eq!(std::fs::read_to_string(file).unwrap(), "edited\n");
    }

    #[tokio::test]
    #[ignore = "requires Docker and a credential-free fixture image"]
    async fn directories_of_another_user_are_refused_before_the_provider_starts() {
        let (result, _dir) = run_in_directory_of("4242:4242", "echo started").await;
        assert_refused(&result, "writable");
    }

    #[tokio::test]
    #[ignore = "requires Docker and a credential-free fixture image"]
    async fn unreadable_directories_are_refused_before_a_read_only_provider_starts() {
        let (_dir, root) = temp_root();
        let workspace = root.join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        // The caller can still enter the directory, so only the agent's own access is in question.
        std::fs::set_permissions(&workspace, std::fs::Permissions::from_mode(0o300)).unwrap();
        let result = run(agent(&workspace, "read-only", "echo started")).await;
        assert_refused(&result, "readable");
    }
}

fn containers_of(pid: u32) -> String {
    host(
        Path::new("/"),
        &format!("docker ps --quiet --filter label=hbridge.pid={pid}"),
    )
}

async fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(
            started.elapsed() < RUN_LIMIT,
            "timed out waiting until {what}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test]
#[ignore = "requires Docker and a credential-free fixture image"]
async fn killing_hbridge_stops_the_agent() {
    let (_dir, root) = temp_root();
    // A killed hbridge cannot delete its scratch directory.
    let (_scratch, scratch) = temp_root();
    let spec = root.join("spec.json");
    let script = "trap '' TERM; echo started > beat; while :; do sleep 1; done";
    std::fs::write(&spec, agent(&root, "edit", script).to_string()).unwrap();
    let mut bridge = Command::new(env!("CARGO_BIN_EXE_hbridge"))
        .args(["run", "--format", "json", "--spec"])
        .arg(&spec)
        .env("TMPDIR", &scratch)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let pid = bridge.id();
    wait_until("the agent runs", || root.join("beat").exists()).await;
    assert!(!containers_of(pid).is_empty());
    bridge.kill().unwrap();
    bridge.wait().unwrap();
    wait_until("the container is gone", || containers_of(pid).is_empty()).await;
}

#[test]
#[ignore = "requires Docker and a credential-free fixture image"]
fn an_interrupted_run_names_new_repositories_in_every_format() {
    for format in ["text", "json", "jsonl"] {
        let (_dir, root) = temp_root();
        let script = "git init -q nested; touch created; sleep 60";
        let spec = root.join("spec.json");
        std::fs::write(&spec, agent(&root, "edit", script).to_string()).unwrap();
        let bridge = Command::new(env!("CARGO_BIN_EXE_hbridge"))
            .args(["run", "--format", format, "--spec"])
            .arg(&spec)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        commits::wait_for(&root.join("created"));
        host(&root, &format!("kill -INT {}", bridge.id()));
        let output = bridge.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(130), "{format}: {output:?}");
        let notice = String::from_utf8(output.stderr).unwrap();
        let named = format!("\n  {}\n", root.join("nested").display());
        assert!(
            notice.contains("review their .git/config") && notice.contains(&named),
            "{format}: {notice}"
        );
    }
}

#[tokio::test]
#[ignore = "requires Docker and a credential-free fixture image"]
async fn cancellation_removes_the_container_promptly() {
    let (_dir, root) = temp_root();
    let cancel = CancellationToken::new();
    let spec = agent(&root, "edit", "echo started > beat; sleep 60");
    let job = tokio::spawn(execute(spec, None, cancel.clone()));
    wait_until("the agent runs", || root.join("beat").exists()).await;
    let cancelled = Instant::now();
    cancel.cancel();
    let result = timeout(RUN_LIMIT, job).await.unwrap().unwrap();
    assert_eq!(result["error"]["kind"], "aborted", "{result}");
    assert!(result.get("cleanupIssues").is_none(), "{result}");
    assert!(cancelled.elapsed() < Duration::from_secs(10));
}

#[tokio::test]
#[ignore = "requires Docker and a credential-free fixture image"]
async fn provider_exit_codes_signals_and_diagnostics_survive_supervision() {
    let (_dir, root) = temp_root();
    let interrupts =
        "python3 -c 'import signal; print(signal.getsignal(signal.SIGINT) != signal.SIG_IGN)'";
    let result = run(agent(&root, "read-only", interrupts)).await;
    assert_eq!(result["text"], "True\n", "{result}");
    let mut spec = agent(&root, "read-only", "");
    spec["prompt"] = json!("fail");
    spec["env"] = json!({"FAKE_MODE":"fail","FAKE_EXIT":"7","FAKE_STDERR":"fixture diagnostic"});
    let result = run(spec).await;
    assert_eq!(result["exitCode"], 7, "{result}");
    assert!(
        result["stderr"]
            .as_str()
            .unwrap()
            .contains("fixture diagnostic")
    );
}

/// Prints the container's CPU quota and period, memory limit, and swap limit.
const SHOW_LIMITS: &str =
    "cd /sys/fs/cgroup && cat cpu.max memory.max memory.swap.max | tr '\\n' ' '";

#[tokio::test]
#[ignore = "requires Docker and a credential-free fixture image"]
async fn memory_and_cpu_are_bounded_unless_the_caller_chooses() {
    let (_dir, root) = temp_root();
    let cases = [
        (json!({}), "200000 100000 4294967296 0"),
        (
            json!({"cpus":0.5,"memory":"512m"}),
            "50000 100000 536870912 0",
        ),
        (json!({"cpus":0,"memory":"0"}), "max 100000 max max"),
        // More CPUs than the machine has: `docker --cpus` would refuse, as it does for 2 on a small server.
        (json!({"cpus":4096}), "409600000 100000 4294967296 0"),
        (
            json!({"cpus":4,"memory":"1g","dockerArgs":["--cpus=1","--memory","2g","--memory-swap=3g"]}),
            "100000 100000 2147483648 1073741824",
        ),
    ];
    for (limits, expected) in cases {
        let mut spec = agent(&root, "read-only", SHOW_LIMITS);
        for (name, value) in limits.as_object().unwrap() {
            spec["sandbox"][name] = value.clone();
        }
        let result = run(spec).await;
        let shown = result["text"].as_str().unwrap().trim();
        assert_eq!(shown, expected, "{limits}: {result}");
    }
}

#[tokio::test]
#[ignore = "requires Docker and a credential-free fixture image"]
async fn running_out_of_memory_is_reported_only_when_it_stops_the_provider() {
    let (_dir, root) = temp_root();
    // The provider itself allocates 400 MB.
    let mut spec = agent(&root, "read-only", "unused");
    spec["sandbox"]["memory"] = json!("128m");
    spec["env"] = json!({"FAKE_MODE":"volume","FAKE_PAYLOAD_CHARS":"100000000"});
    let result = run(spec).await;
    assert_eq!(result["exitCode"], 137, "{result}");
    assert_eq!(
        result["error"]["message"],
        "claude was killed because memory ran out; sandbox.memory is \"128m\""
    );
    // A tool that is killed leaves the provider running, so the agent can react.
    let tool = "python3 -c 'bytearray(400 * 1024 * 1024)' || echo tool stopped";
    let mut spec = agent(&root, "read-only", tool);
    spec["sandbox"]["memory"] = json!("128m");
    let result = run(spec).await;
    assert_eq!(result["ok"], true, "{result}");
    assert!(result["text"].as_str().unwrap().contains("tool stopped"));
    // Being killed for another reason must not be blamed on memory.
    let result = run(agent(&root, "read-only", "kill -9 $PPID")).await;
    assert_eq!(result["exitCode"], 137, "{result}");
    let message = result["error"]["message"].as_str().unwrap();
    assert!(!message.contains("memory"), "{result}");
}

#[tokio::test]
#[ignore = "requires Docker and a credential-free fixture image"]
async fn audit_records_describe_the_container_and_keep_the_label_outside() {
    let (_dir, root) = temp_root();
    let log = root.join("audit.jsonl");
    let workspace = root.join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let mut spec = agent(&workspace, "edit", "env; cat /proc/[0-9]*/cmdline");
    spec["label"] = json!("label-for-operator");
    spec["sandbox"]["network"] = json!("none");
    let mut child = Command::new(env!("CARGO_BIN_EXE_hbridge"))
        .args(["run", "--spec", "-", "--format", "json"])
        .env("HBRIDGE_AUDIT_LOG", &log)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(spec.to_string().as_bytes()).unwrap();
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["ok"], true, "{result}");
    let seen = result["text"].as_str().unwrap();
    assert!(seen.contains("FAKE_MODE=shell"), "{seen}");
    assert!(!seen.contains("label-for-operator"), "{seen}");
    let record: Value = serde_json::from_slice(&std::fs::read(&log).unwrap()).unwrap();
    assert_eq!(record["label"], "label-for-operator");
    assert_eq!(record["cwd"], json!(workspace));
    assert_eq!(
        record["sandbox"],
        json!({"kind":"docker","image":image(),"home":"hbridge-test","network":{"restricted":false,"mode":"none"}})
    );
}

/// A provider whose login must be confirmed first. Its label finds every container the run creates.
fn subscriber(harness: &str, cwd: &Path, script: &str) -> (Value, String) {
    let label = format!("hbridge-test={}", uuid::Uuid::new_v4());
    let mut spec = agent(cwd, "edit", script);
    spec["harness"] = json!(harness);
    spec["requireSubscription"] = json!(true);
    spec["env"]["FAKE_HARNESS"] = json!(harness);
    spec["sandbox"]["dockerArgs"] = json!(["--label", label]);
    (spec, label)
}

fn write_script(path: &Path, script: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Installs a shell script as the run's provider, by way of a `PATH` entry in its workspace.
fn install_provider(root: &Path, spec: &mut Value, script: &str) {
    write_script(&root.join("bin/claude"), script);
    let path = format!("{}/bin:/usr/local/bin:/usr/bin:/bin", root.display());
    spec["env"]["PATH"] = json!(path);
}

fn containers_labelled(label: &str) -> String {
    host(
        Path::new("/"),
        &format!("docker ps --all --quiet --filter label={label}"),
    )
}

/// What one run left behind outside its own result.
struct Traces {
    containers_created: usize,
    audit_records: Vec<Value>,
}

/// Runs the command line with an audit log and with a recording `docker` first on its `PATH`.
fn run_traced(spec: &Value) -> (Value, Traces) {
    let (_dir, root) = temp_root();
    let docker = host(&root, "command -v docker");
    let (calls, audit) = (root.join("calls"), root.join("audit.jsonl"));
    let record = format!(
        "echo \"$1\" >>{}\nexec {} \"$@\"",
        calls.display(),
        docker.trim()
    );
    write_script(&root.join("bin/docker"), &record);
    std::fs::write(root.join("spec.json"), spec.to_string()).unwrap();
    let path = format!("{}/bin:{}", root.display(), std::env::var("PATH").unwrap());
    let output = Command::new(env!("CARGO_BIN_EXE_hbridge"))
        .args(["run", "--format", "json", "--spec"])
        .arg(root.join("spec.json"))
        .env("PATH", path)
        .env("HBRIDGE_AUDIT_LOG", &audit)
        .output()
        .unwrap();
    let lines = |path: &Path| -> Vec<String> {
        let text = std::fs::read_to_string(path).unwrap();
        text.lines().map(str::to_owned).collect()
    };
    let traces = Traces {
        containers_created: lines(&calls)
            .iter()
            .filter(|call| *call == "create")
            .count(),
        audit_records: lines(&audit)
            .iter()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect(),
    };
    let result = serde_json::from_slice(&output.stdout).unwrap();
    assert_described("RunResult", [&result]);
    (result, traces)
}

#[tokio::test]
#[ignore = "requires Docker and a credential-free fixture image"]
async fn subscription_runs_check_the_login_in_their_only_container() {
    let (_dir, root) = temp_root();
    // The environment kept for the login check must be gone before the provider starts.
    let script = "echo released; ls -A /run/hbridge";
    for harness in ["claude", "codex"] {
        for network in [None, Some("none")] {
            let (mut spec, label) = subscriber(harness, &root, script);
            if let Some(network) = network {
                spec["sandbox"]["network"] = json!(network);
            }
            let (result, traces) = run_traced(&spec);
            assert_eq!(result["ok"], true, "{result}");
            assert_eq!(result["text"], "released\n", "{result}");
            assert_eq!(traces.containers_created, 1);
            assert_eq!(containers_labelled(&label), "");
        }
    }
}

#[tokio::test]
#[ignore = "requires Docker and a credential-free fixture image"]
async fn ineligible_logins_never_release_the_prompt() {
    let (_dir, root) = temp_root();
    let cases = [
        (
            "claude",
            json!({"FAKE_LOGGED_IN":"0"}),
            "auth",
            "claude is not logged in; run `hbridge docker login claude --home hbridge-test",
        ),
        (
            "claude",
            json!({"FAKE_AUTH_METHOD":"api_key"}),
            "billing",
            "api_key",
        ),
        (
            "codex",
            json!({"FAKE_LOGIN_STATUS":"Not logged in"}),
            "auth",
            "codex is not logged in (Not logged in); run `hbridge docker login codex --home hbridge-test",
        ),
        (
            "codex",
            json!({"FAKE_LOGIN_STATUS":"Logged in using an API key - sk-***"}),
            "billing",
            "codex is logged in with an API key",
        ),
    ];
    for (harness, status, kind, message) in cases {
        let (mut spec, label) = subscriber(harness, &root, "echo started > started");
        for (name, value) in status.as_object().unwrap() {
            spec["env"][name] = value.clone();
        }
        let (sender, mut events) = tokio::sync::mpsc::channel(16);
        let result = timeout(
            RUN_LIMIT,
            execute(spec, Some(sender), CancellationToken::new()),
        )
        .await
        .expect("Docker run did not finish");
        assert_eq!(result["error"]["kind"], kind, "{result}");
        assert!(
            result["error"]["message"]
                .as_str()
                .unwrap()
                .contains(message),
            "{result}"
        );
        assert!(
            result["exitCode"].is_null() && result["signal"].is_null(),
            "no provider ran: {result}"
        );
        assert!(!root.join("started").exists(), "{result}");
        assert_eq!(containers_labelled(&label), "");
        let mut types = Vec::new();
        while let Some(event) = events.recv().await {
            types.push(event["type"].as_str().unwrap().to_owned());
        }
        assert_eq!(types, ["error", "done"], "{result}");
    }
}

#[tokio::test]
#[ignore = "requires Docker and a credential-free fixture image"]
async fn setup_tokens_are_verified_without_the_token_in_the_same_container() {
    let (_dir, root) = temp_root();
    let (mut spec, _) = subscriber("claude", &root, "echo released");
    spec["env"]["FAKE_AUTH_METHOD"] = json!("oauth_token");
    spec["env"]["CLAUDE_CODE_OAUTH_TOKEN"] = json!("fixture-setup-token");
    let (result, traces) = run_traced(&spec);
    assert_eq!(result["text"], "released\n", "{result}");
    assert_eq!(traces.containers_created, 1);
    spec["env"]["FAKE_TOKEN_IN_SETTINGS"] = json!("1");
    let result = run(spec).await;
    assert_eq!(result["error"]["kind"], "billing", "{result}");
}

#[test]
#[ignore = "requires Docker and a credential-free fixture image"]
fn doctor_verifies_setup_tokens_like_runs() {
    let problems = |status: &[&str]| {
        let mut docker_args = Vec::new();
        for variable in status {
            docker_args.extend(["-e", variable]);
        }
        let sandbox =
            json!({"kind":"docker","image":image(),"home":"hbridge-test","dockerArgs":docker_args});
        let params = json!({"harnesses":["claude"],"sandbox":sandbox});
        let request = json!({"version":1,"id":1,"method":"doctor","params":params});
        let mut core = Command::new(env!("CARGO_BIN_EXE_hbridge"))
            .arg("rpc")
            .env("CLAUDE_CODE_OAUTH_TOKEN", "fixture-setup-token")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = core.stdin.take().unwrap();
        writeln!(input, "{request}").unwrap();
        let mut reply = String::new();
        let mut output = BufReader::new(core.stdout.take().unwrap());
        output.read_line(&mut reply).unwrap();
        drop(input);
        assert!(core.wait().unwrap().success());
        let reply: Value = serde_json::from_str(&reply).unwrap();
        reply["result"][0]["problems"].clone()
    };
    let shown = "FAKE_AUTH_METHOD=oauth_token";
    assert_eq!(problems(&[shown]), json!([]));
    let unproven = problems(&[shown, "FAKE_TOKEN_IN_SETTINGS=1"]).to_string();
    assert!(unproven.contains("would bill oauth_token"), "{unproven}");
}

#[tokio::test]
#[ignore = "requires Docker and a credential-free fixture image"]
async fn a_missing_image_is_recognized_by_the_words_of_the_daemon() {
    let (_dir, root) = temp_root();
    let mut spec = agent(&root, "read-only", "unused");
    spec["sandbox"]["image"] = json!("hbridge-test-no-such-image");
    let result = run(spec).await;
    assert_eq!(result["error"]["kind"], "spawn", "{result}");
    let message = result["error"]["message"].as_str().unwrap();
    assert!(message.contains("build or pull it yourself"), "{message}");
}

#[tokio::test]
#[ignore = "requires Docker and a credential-free fixture image"]
async fn the_login_check_sees_what_the_image_entrypoint_prepared() {
    let (_dir, root) = temp_root();
    let entrypoint = root.join("entrypoint");
    let (mut spec, _) = subscriber("claude", &root, "echo released");
    // The status command must not run before this slow entrypoint is done, nor without its variables.
    let prepare = "sleep 1; export FAKE_LOGGED_IN=0 ANTHROPIC_API_KEY=entrypoint-key; exec \"$@\"";
    write_script(&entrypoint, prepare);
    let args = spec["sandbox"]["dockerArgs"].as_array_mut().unwrap();
    args.extend([json!("--entrypoint"), json!(entrypoint)]);
    let result = run(spec.clone()).await;
    assert_eq!(result["error"]["kind"], "auth", "{result}");
    let observe = "case $1 in
        auth) env > asked; pwd >> asked; echo '{\"loggedIn\":true,\"authMethod\":\"claude.ai\"}';;
        *) env > ran;;
    esac";
    // The status command starts outside the workspace, so it is told where to report.
    install_provider(
        &root,
        &mut spec,
        &observe.replace("asked", &format!("{}/asked", root.display())),
    );
    run(spec).await;
    let read = |name: &str| std::fs::read_to_string(root.join(name)).unwrap();
    let (asked, ran) = (read("asked"), read("ran"));
    for text in [&asked, &ran] {
        assert!(text.contains("FAKE_LOGGED_IN=0\n"), "{text}");
        assert!(!text.contains("entrypoint-key"), "{text}");
    }
    let variables = |text: &str| {
        let mut names: Vec<String> = text
            .lines()
            .filter(|line| {
                line.contains('=') && !line.starts_with("PWD=") && !line.starts_with("OLDPWD=")
            })
            .map(str::to_owned)
            .collect();
        names.sort();
        names
    };
    assert_eq!(variables(&asked), variables(&ran));
    assert!(asked.ends_with("/home/node\n"), "{asked}");
}

#[tokio::test]
#[ignore = "requires Docker and a credential-free fixture image"]
async fn a_container_that_ends_during_its_launch_checks_is_reported_by_its_own_exit() {
    let (_dir, root) = temp_root();
    // The late failure ends the container while the login query already waits inside it.
    let cases = [
        ("exit 7", None, false),
        ("exit 7", Some("none"), true),
        ("sleep 1; exit 7", None, true),
        ("sleep 1; exit 7", Some("none"), true),
    ];
    for (failure, network, login) in cases {
        let entrypoint = root.join("entrypoint");
        write_script(&entrypoint, &format!("echo no database >&2; {failure}"));
        let (mut spec, label) = subscriber("claude", &root, "echo started > started");
        spec["requireSubscription"] = json!(login);
        if let Some(network) = network {
            spec["sandbox"]["network"] = json!(network);
        }
        let args = spec["sandbox"]["dockerArgs"].as_array_mut().unwrap();
        args.extend([json!("--entrypoint"), json!(entrypoint)]);
        let result = run(spec).await;
        let expected = json!({"kind":"agent", "message":"claude exited with code 7: no database"});
        let case = format!("{failure}, network {network:?}, login check {login}: {result}");
        assert_eq!(result["error"], expected, "{case}");
        assert_eq!(result["exitCode"], 7, "{case}");
        assert_eq!(result["stderr"], "no database\n", "{case}");
        assert!(!root.join("started").exists(), "{case}");
        assert_eq!(containers_labelled(&label), "", "{case}");
    }
}

#[tokio::test]
#[ignore = "requires Docker and a credential-free fixture image"]
async fn only_an_unusable_nft_leads_to_the_advice_to_rebuild_the_image() {
    let (_dir, root) = temp_root();
    let broken = root.join("nft");
    write_script(&broken, "echo unknown table type >&2; exit 1");
    let cases = [
        ("/dev/null", "nft is missing from the image; rebuild"),
        (
            broken.to_str().unwrap(),
            "unknown table type\nnft could not load the rules; rebuild",
        ),
    ];
    for (replacement, reason) in cases {
        let mut spec = agent(&root, "edit", "echo started > started");
        spec["sandbox"]["dockerArgs"] = json!([
            "--mount",
            format!("type=bind,source={replacement},target=/usr/sbin/nft,readonly")
        ]);
        let result = run(spec).await;
        assert_eq!(result["error"]["kind"], "spawn", "{result}");
        let message = result["error"]["message"].as_str().unwrap();
        let expected = format!("could not restrict the container network: {reason} the image with");
        assert!(message.starts_with(&expected), "{message}");
        assert!(message.ends_with("sandbox.network \"bridge\""), "{message}");
        assert!(result["exitCode"].is_null(), "no provider ran: {result}");
        assert!(!root.join("started").exists(), "{result}");
    }
}

#[tokio::test]
#[ignore = "requires Docker and a credential-free fixture image"]
async fn the_login_check_starts_only_after_the_network_is_restricted() {
    let neighbor = Neighbor::start().await;
    let addresses = neighbor.addresses();
    let hosts: Vec<&str> = addresses.iter().map(String::as_str).collect();
    for (network, reachable) in [(None, false), (Some("bridge"), true)] {
        let (_dir, root) = temp_root();
        let (mut spec, _) = subscriber("claude", &root, "unused");
        if let Some(network) = network {
            spec["sandbox"]["network"] = json!(network);
        }
        let report = root.join("asked");
        let script = format!(
            "[ $1 != auth ] || {{ {}; }} >{}",
            probe(&hosts, Neighbor::PORT),
            report.display()
        );
        install_provider(&root, &mut spec, &script);
        run(spec).await;
        let asked = std::fs::read_to_string(report).unwrap();
        assert_eq!(asked.contains("reached"), reachable, "{network:?}: {asked}");
    }
}

#[tokio::test]
#[ignore = "requires Docker and a credential-free fixture image"]
async fn failed_login_checks_are_audited_once_with_their_reason() {
    let (_dir, root) = temp_root();
    let (mut spec, _) = subscriber("claude", &root, "echo released");
    spec["env"]["FAKE_LOGGED_IN"] = json!("0");
    let (result, traces) = run_traced(&spec);
    assert_eq!(result["error"]["kind"], "auth", "{result}");
    let [record] = traces.audit_records.as_slice() else {
        panic!("expected one record: {:?}", traces.audit_records);
    };
    assert_eq!(record["outcome"], "auth", "{record}");
}

#[tokio::test]
#[ignore = "requires Docker and a credential-free fixture image"]
async fn a_login_check_that_runs_out_of_memory_says_so() {
    let (_dir, root) = temp_root();
    let (mut spec, _) = subscriber("claude", &root, "unused");
    spec["sandbox"]["memory"] = json!("128m");
    install_provider(
        &root,
        &mut spec,
        "exec python3 -c 'bytearray(400 * 1024 * 1024)'",
    );
    let result = run(spec).await;
    assert_eq!(
        result["error"]["message"],
        "claude was killed because memory ran out; sandbox.memory is \"128m\"",
        "{result}"
    );
    assert!(result["exitCode"].is_null(), "{result}");
}

/// A run whose login check never answers. It leaves `asked` behind, and `started` if it got its prompt.
fn stalled_check(root: &Path) -> (Value, String) {
    let (mut spec, label) = subscriber("claude", root, "unused");
    let report = root.display();
    let script = format!(
        "case $1 in auth) touch {report}/asked; exec sleep 60;; *) touch {report}/started;; esac"
    );
    install_provider(root, &mut spec, &script);
    (spec, label)
}

#[tokio::test]
#[ignore = "requires Docker and a credential-free fixture image"]
async fn a_stalled_login_check_obeys_cancellation() {
    let (_dir, root) = temp_root();
    let (spec, label) = stalled_check(&root);
    let cancel = CancellationToken::new();
    let job = tokio::spawn(execute(spec, None, cancel.clone()));
    wait_until("the login is checked", || root.join("asked").exists()).await;
    assert!(!containers_labelled(&label).is_empty());
    let stopped = Instant::now();
    cancel.cancel();
    let result = timeout(RUN_LIMIT, job).await.unwrap().unwrap();
    assert!(stopped.elapsed() < Duration::from_secs(15));
    assert_eq!(result["error"]["kind"], "aborted", "{result}");
    assert_nothing_is_left_of_the_check(&root, &label, &result);
}

#[tokio::test]
#[ignore = "requires Docker and a credential-free fixture image"]
async fn a_stalled_login_check_obeys_the_run_deadline() {
    // The deadline includes the start of the container, so a busy machine may need more than the first one. No step
    // exceeds 30 seconds, after which the check itself would give up.
    for deadline_ms in [4_000, 20_000, 45_000] {
        let (_dir, root) = temp_root();
        let (mut spec, label) = stalled_check(&root);
        spec["timeoutMs"] = json!(deadline_ms);
        let result = run(spec).await;
        if root.join("asked").exists() {
            assert_eq!(result["error"]["kind"], "timeout", "{result}");
            assert_nothing_is_left_of_the_check(&root, &label, &result);
            return;
        }
    }
    panic!("the login was not checked before any of the deadlines");
}

fn assert_nothing_is_left_of_the_check(root: &Path, label: &str, result: &Value) {
    assert!(result.get("cleanupIssues").is_none(), "{result}");
    assert_eq!(containers_labelled(label), "");
    assert!(!root.join("started").exists());
}

#[tokio::test]
#[ignore = "requires Docker and a credential-free fixture image"]
async fn killing_hbridge_during_the_login_check_stops_its_container() {
    let (_dir, root) = temp_root();
    // A killed hbridge cannot delete its scratch directory.
    let (_scratch, scratch) = temp_root();
    let (spec, label) = stalled_check(&root);
    let file = root.join("spec.json");
    std::fs::write(&file, spec.to_string()).unwrap();
    let mut bridge = Command::new(env!("CARGO_BIN_EXE_hbridge"))
        .args(["run", "--format", "json", "--spec"])
        .arg(&file)
        .env("TMPDIR", &scratch)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    wait_until("the login is checked", || root.join("asked").exists()).await;
    bridge.kill().unwrap();
    bridge.wait().unwrap();
    wait_until("the container is gone", || {
        containers_labelled(&label).is_empty()
    })
    .await;
    assert!(!root.join("started").exists());
}

#[tokio::test]
#[ignore = "requires Docker and a credential-free fixture image"]
async fn the_prompt_is_not_left_in_a_file() {
    let (_dir, root) = temp_root();
    let script = "grep -rl marker-of-this-prompt /tmp /run 2>/dev/null; echo searched";
    let result = run(agent(&root, "read-only", script)).await;
    assert_eq!(result["text"], "searched\n", "{result}");
}

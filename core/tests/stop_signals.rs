//! Signals that end the native binary, and the end of the terminal that it runs in.
#![cfg(unix)]
use serde_json::{Value, json};
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const HBRIDGE: &str = env!("CARGO_BIN_EXE_hbridge");
const LIMIT: Duration = Duration::from_secs(30);

/// The files of one host run: a script that reports its processes in `started`, and the audit log.
struct Fixture {
    dir: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        Self { dir }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// The provider runs `script` in the directory of the fixture.
    fn spec(&self, script: &str) -> Value {
        let provider =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-provider.py");
        let script = format!("echo $PPID $$ >pids; mv pids started; {script}");
        json!({
            "harness":"claude", "prompt":script, "cwd":self.dir.path(), "sandbox":false,
            "requireSubscription":false, "bin":provider, "timeoutMs":60_000, "env":{"FAKE_MODE":"shell"}
        })
    }

    fn command(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        command
            .env("PATH", "/usr/bin:/bin")
            .env("HBRIDGE_AUDIT_LOG", self.path("audit.jsonl"))
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env_remove("HBRIDGE_CONFIG")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    /// Arguments of a run whose spec needs no standard input.
    fn run_args(&self, spec: &Value, format: &str) -> [String; 5] {
        let file = self.path("spec.json");
        std::fs::write(&file, spec.to_string()).unwrap();
        let file = file.to_str().unwrap();
        ["run", "--format", format, "--spec", file].map(str::to_owned)
    }

    fn wait_for_start(&self) {
        let started = self.path("started");
        wait_until("the provider started", || started.exists());
    }

    /// The provider and its script are gone, and the run was recorded once.
    fn assert_ended(&self, outcome: &str) {
        let pids = std::fs::read_to_string(self.path("started")).unwrap();
        for pid in pids.split_whitespace() {
            wait_until("the provider ended", || is_gone(pid));
        }
        let log = std::fs::read_to_string(self.path("audit.jsonl")).unwrap_or_default();
        let outcomes: Vec<Value> = log
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap()["outcome"].clone())
            .collect();
        assert_eq!(outcomes, [outcome], "{log}");
    }
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + LIMIT;
    while !done() {
        assert!(Instant::now() < deadline, "never happened: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn is_gone(pid: &str) -> bool {
    let ps = Command::new("/bin/ps")
        .args(["-p", pid, "-o", "stat="])
        .output()
        .unwrap();
    let state = String::from_utf8_lossy(&ps.stdout);
    state.trim().is_empty() || state.trim().starts_with('Z')
}

fn hang_up(child: &Child) {
    // SAFETY: `child` was not waited for, so its ID still belongs to it.
    let sent = unsafe { libc::kill(child.id() as i32, libc::SIGHUP) };
    assert_eq!(sent, 0);
}

fn exit_code(child: &mut Child) -> Option<i32> {
    let mut status = None;
    wait_until("hbridge exited", || {
        status = child.try_wait().unwrap();
        status.is_some()
    });
    status.unwrap().code()
}

#[test]
fn a_hangup_cancels_and_records_a_command_line_run() {
    for format in ["text", "json", "jsonl"] {
        let fixture = Fixture::new();
        let args = fixture.run_args(&fixture.spec("sleep 60"), format);
        let mut child = fixture.command(HBRIDGE).args(args).spawn().unwrap();
        fixture.wait_for_start();
        hang_up(&child);
        assert_eq!(exit_code(&mut child), Some(130), "{format}");
        fixture.assert_ended("aborted");
    }
}

#[test]
fn a_hangup_cancels_and_records_the_runs_of_an_rpc_session() {
    let fixture = Fixture::new();
    let mut child = fixture.command(HBRIDGE).arg("rpc").spawn().unwrap();
    let request = json!({
        "version":1, "id":1, "method":"run", "params":{"spec":fixture.spec("sleep 60")}
    });
    // Kept open, because its end would cancel the run too.
    let mut input = child.stdin.take().unwrap();
    writeln!(input, "{request}").unwrap();
    fixture.wait_for_start();
    hang_up(&child);
    assert_eq!(exit_code(&mut child), Some(0));
    fixture.assert_ended("aborted");
}

#[test]
fn a_run_started_with_nohup_survives_a_hangup() {
    let fixture = Fixture::new();
    let script = "until [ -e hung-up ]; do sleep 0.05; done; echo finished";
    let args = fixture.run_args(&fixture.spec(script), "text");
    let mut child = fixture
        .command("nohup")
        .arg(HBRIDGE)
        .args(args)
        .spawn()
        .unwrap();
    fixture.wait_for_start();
    hang_up(&child);
    std::fs::write(fixture.path("hung-up"), "").unwrap();
    assert_eq!(exit_code(&mut child), Some(0));
    let mut answer = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut answer)
        .unwrap();
    assert_eq!(answer, "finished\n");
    fixture.assert_ended("ok");
}

/// A new terminal: the side of its window, and the side of the programs in it.
fn open_terminal() -> (File, File) {
    let (mut window, mut inside) = (-1, -1);
    // SAFETY: both descriptors are written to live integers, and null selects the default name, modes, and size.
    let opened = unsafe {
        libc::openpty(
            &mut window,
            &mut inside,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(opened, 0, "{}", std::io::Error::last_os_error());
    // SAFETY: the call succeeded, so both descriptors are open and have no other owner.
    let (window, inside) = unsafe { (OwnedFd::from_raw_fd(window), OwnedFd::from_raw_fd(inside)) };
    (window.into(), inside.into())
}

/// Starts `command` as the program of a new terminal, whose window is returned.
fn spawn_in_terminal(command: &mut Command) -> (Child, File) {
    let (window, inside) = open_terminal();
    // Otherwise the program would keep its own window open.
    // SAFETY: the descriptor is open, and the call only sets its flag.
    let marked = unsafe {
        use std::os::fd::AsRawFd;
        libc::fcntl(window.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC)
    };
    assert_eq!(marked, 0);
    command
        .stdin(inside.try_clone().unwrap())
        .stdout(inside.try_clone().unwrap())
        .stderr(inside);
    // SAFETY: between fork and exec, the closure makes only system calls that are async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    (command.spawn().unwrap(), window)
}

#[test]
fn closing_the_terminal_cancels_and_records_the_run() {
    for format in ["text", "json", "jsonl"] {
        let fixture = Fixture::new();
        let args = fixture.run_args(&fixture.spec("sleep 60"), format);
        let (mut child, window) = spawn_in_terminal(fixture.command(HBRIDGE).args(args));
        fixture.wait_for_start();
        drop(window);
        assert_eq!(exit_code(&mut child), Some(130), "{format}");
        fixture.assert_ended("aborted");
    }
}

#[test]
fn a_failure_that_no_terminal_can_show_keeps_its_exit_code() {
    let fixture = Fixture::new();
    let mut spec = fixture.spec("until [ -e closed ]; do sleep 0.05; done");
    // The answer does not match, and the message about it has nowhere to go.
    spec["schema"] = json!({"type":"object"});
    let args = fixture.run_args(&spec, "text");
    let ignoring_hangups = "trap '' HUP; exec \"$0\" \"$@\"";
    let (mut child, window) = spawn_in_terminal(
        fixture
            .command("sh")
            .args(["-c", ignoring_hangups, HBRIDGE])
            .args(args),
    );
    fixture.wait_for_start();
    drop(window);
    std::fs::write(fixture.path("closed"), "").unwrap();
    assert_eq!(exit_code(&mut child), Some(1));
    fixture.assert_ended("schema");
}

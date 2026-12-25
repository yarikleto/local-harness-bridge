//! Gets the agent's changed refs and new objects out of its private Git directory, as data.
use super::CommitSession;
use super::policy::{AgentRef, stash_entry};
use super::private_dir::REFS;
use crate::agent_image;
use crate::limits;
use crate::mounts::MountSet;
use crate::sandbox;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};
use tokio::process::Command;

pub(super) const SCRIPT: &str = include_str!("../../docker/export-commits.sh");
const CONTAINER_PRIVATE: &str = "/hbridge/git";
const CONTAINER_REFS: &str = "/hbridge/refs";
/// How the script names a dropped commit in the list.
const DROPPED: &str = "dropped";
const CREATE_LIMIT: Duration = Duration::from_secs(60);
const STDERR_LIMIT: usize = 64 * 1024;
/// More than any person reviews after one run.
const REF_LIMIT: usize = 1000;
const REF_LIST_BYTES: u64 = 4 * 1024 * 1024;

/// What the pack of an export is for.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Part {
    Refs,
    Dropped,
}

impl Part {
    /// The script's argument.
    pub fn name(self) -> &'static str {
        match self {
            Self::Refs => "refs",
            Self::Dropped => DROPPED,
        }
    }
}

/// What the export printed. Only the format has been checked.
pub(super) struct Exported {
    pub refs: Vec<AgentRef>,
    /// Commits that no ref of the agent has any more, newest first.
    pub dropped: Vec<AgentRef>,
    /// Absent when there is nothing in the requested part.
    pub pack: Option<PathBuf>,
}

/// The caller removes the container, also when this fails or is dropped.
pub(super) async fn export(
    session: &CommitSession,
    container: &str,
    part: Part,
    pack_limit: u64,
) -> Result<Exported, String> {
    let mut mounts = MountSet::default();
    mounts.substitute(CONTAINER_PRIVATE, session.private(), false);
    mounts.substitute(CONTAINER_REFS, session.directory.path().join(REFS), false);
    session
        .baseline
        .mount_objects(&session.id, &mut mounts, &session.empty());
    let mut create = sandbox::offline_container(container, &session.options, &mounts);
    let script = ["-c", SCRIPT, "hbridge"];
    let script_args = [CONTAINER_PRIVATE, CONTAINER_REFS, part.name()];
    create.extend(script.into_iter().chain(script_args).map(str::to_owned));
    sandbox::docker_output(&create, None, CREATE_LIMIT)
        .await
        .map_err(|problem| {
            let problem = agent_image::explain_missing(problem, &session.options.image);
            format!("could not create the export container: {problem}")
        })?;
    let mut docker = Command::new("docker");
    docker.args(["start", "--attach", container]);
    let received = receive(docker, session, part, pack_limit).await;
    let Err(problem) = received else {
        return received;
    };
    let limits = &session.options.limits;
    let memory = limits::memory_ran_out(container, "reading the agent's Git directory", limits);
    Err(memory.await.unwrap_or(problem))
}

/// Runs the export and stores the pack next to the agent's directory.
pub(super) async fn receive(
    mut command: Command,
    session: &CommitSession,
    part: Part,
    pack_limit: u64,
) -> Result<Exported, String> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Ctrl-C in a terminal reaches its whole process group, but an import has to finish.
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("could not start the export: {e}"))?;
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        return Err("the export has no output".into());
    };
    let pack = session.directory.path().join("incoming.pack");
    let output = async {
        let mut stdout = BufReader::new(stdout);
        let refs = read_refs(&mut stdout, object_name_length(&session.baseline.format)).await?;
        store_pack(stdout, &pack, pack_limit).await?;
        Ok::<_, String>(refs)
    };
    let (refs, diagnostics) =
        tokio::join!(output, sandbox::read_bounded(stderr, STDERR_LIMIT, true));
    if refs.is_err() {
        // It may still be writing output that nobody reads any more.
        let _ = child.start_kill();
    }
    let status = child.wait().await.map_err(|e| e.to_string())?;
    let refs = refs?;
    if !status.success() {
        let diagnostics = diagnostics.unwrap_or_default();
        let diagnostics = String::from_utf8_lossy(&diagnostics);
        return Err(format!(
            "reading the agent's Git directory failed: {}",
            diagnostics.trim()
        ));
    }
    let (dropped, refs): (Vec<_>, Vec<_>) =
        refs.into_iter().partition(|entry| entry.name == DROPPED);
    let wanted = match part {
        Part::Refs => &refs,
        Part::Dropped => &dropped,
    };
    Ok(Exported {
        pack: (!wanted.is_empty()).then_some(pack),
        refs,
        dropped,
    })
}

fn object_name_length(format: &str) -> usize {
    if format == "sha1" { 40 } else { 64 }
}

/// Reads `<object> <name>` lines up to the first empty one.
async fn read_refs(
    output: &mut (impl AsyncBufRead + Unpin),
    name_length: usize,
) -> Result<Vec<AgentRef>, String> {
    let mut refs = Vec::new();
    let mut output = output.take(REF_LIST_BYTES);
    loop {
        let mut line = Vec::new();
        output
            .read_until(b'\n', &mut line)
            .await
            .map_err(|e| e.to_string())?;
        if line == b"\n" {
            return Ok(refs);
        }
        if line.last() != Some(&b'\n') {
            return Err("the export ended early or listed too many refs".into());
        }
        let parsed = parse_ref(&line[..line.len() - 1], name_length);
        let parsed = parsed.ok_or("the export listed an invalid ref")?;
        // The script limits the dropped commits by itself.
        if refs.len() == REF_LIMIT && parsed.name != DROPPED {
            return Err(format!("the agent changed more than {REF_LIMIT} refs"));
        }
        refs.push(parsed);
    }
}

/// Git itself checks the rest of a name's syntax when it creates the ref.
fn parse_ref(line: &[u8], name_length: usize) -> Option<AgentRef> {
    let (target, name) = std::str::from_utf8(line).ok()?.split_once(' ')?;
    let known = ["refs/heads/", "refs/tags/"]
        .iter()
        .any(|prefix| name.starts_with(prefix));
    let known = known || name == "HEAD" || name == DROPPED || stash_entry(name).is_some();
    let valid = target.len() == name_length
        && target.bytes().all(|b| b.is_ascii_hexdigit())
        && known
        && !name.contains(|c: char| c.is_control() || c == ' ');
    valid.then(|| AgentRef {
        name: name.to_owned(),
        target: target.to_owned(),
    })
}

async fn store_pack(output: impl AsyncRead + Unpin, path: &Path, limit: u64) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("could not store the new objects: {e}");
    let mut file = tokio::fs::File::create(path).await.map_err(failed)?;
    let size = tokio::io::copy(&mut output.take(limit + 1), &mut file)
        .await
        .map_err(failed)?;
    file.sync_all().await.map_err(failed)?;
    if size > limit {
        return Err(format!(
            "the new objects are larger than {} MiB, the limit for one transfer",
            limit >> 20
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const OBJECT: &str = "1111111111111111111111111111111111111111";

    #[tokio::test]
    async fn ref_lists_are_read_strictly_and_leave_the_pack() {
        let text = format!("{OBJECT} refs/heads/main\n{OBJECT} HEAD\n\nPACK");
        let mut output = text.as_bytes();
        let refs = read_refs(&mut output, 40).await.unwrap();
        assert_eq!(refs.len(), 2);
        assert_eq!(refs[0].name, "refs/heads/main");
        assert_eq!(output, b"PACK");
        for invalid in [
            format!("{OBJECT} refs/remotes/origin/main\n\n"),
            format!("{OBJECT} refs/stash\n\n"),
            format!("{OBJECT} stash@{{x}}\n\n"),
            format!("{OBJECT} refs/heads/a b\n\n"),
            format!("{OBJECT} refs/heads/a\u{1b}\n\n"),
            "123 refs/heads/main\n\n".to_owned(),
            format!("{} refs/heads/main\n\n", "z".repeat(40)),
            format!("{OBJECT} refs/heads/main\n"),
            format!("{OBJECT} refs/heads/main"),
            format!("{OBJECT} refs/heads/a\n").repeat(REF_LIMIT + 1),
        ] {
            assert!(read_refs(&mut invalid.as_bytes(), 40).await.is_err());
        }
    }

    #[tokio::test]
    async fn oversized_packs_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pack");
        assert!(store_pack(&b"1234"[..], &path, 4).await.is_ok());
        let problem = store_pack(&b"12345"[..], &path, 4).await.unwrap_err();
        assert!(problem.contains("limit"), "{problem}");
    }
}

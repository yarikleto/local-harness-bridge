//! Reads the process table from `/proc`.
use super::Process;
use std::{fs, io};

/// Field numbers from proc_pid_stat(5).
const FIRST_FIELD_AFTER_COMMAND: usize = 3;
const PARENT_FIELD: usize = 4;
const START_TIME_FIELD: usize = 22;

pub fn processes() -> io::Result<Vec<Process>> {
    let mut found = Vec::new();
    for entry in fs::read_dir("/proc")? {
        let entry = entry?;
        if !names_a_process(&entry) {
            continue;
        }
        match fs::read(entry.path().join("stat")) {
            Ok(stat) => found.extend(parse_stat(&stat)),
            Err(error) if exited_or_hidden(&error) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(found)
}

fn names_a_process(entry: &fs::DirEntry) -> bool {
    entry
        .file_name()
        .as_encoded_bytes()
        .iter()
        .all(u8::is_ascii_digit)
}

/// The process ended during the scan, or the `hidepid` mount option protects another user's process.
fn exited_or_hidden(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
    ) || error.raw_os_error() == Some(libc::ESRCH)
}

/// Parses `id (command) state parent ...`. The command may contain any bytes, including spaces and
/// parentheses, but no later field contains a parenthesis.
fn parse_stat(stat: &[u8]) -> Option<Process> {
    let command_start = stat.iter().position(|byte| *byte == b'(')?;
    let command_end = stat.iter().rposition(|byte| *byte == b')')?;
    let id = std::str::from_utf8(&stat[..command_start]).ok()?;
    let fields: Vec<&str> = std::str::from_utf8(&stat[command_end + 1..])
        .ok()?
        .split_ascii_whitespace()
        .collect();
    let field = |number: usize| fields.get(number - FIRST_FIELD_AFTER_COMMAND).copied();
    Some(Process {
        id: id.trim().parse().ok()?,
        parent: field(PARENT_FIELD)?.parse().ok()?,
        started: field(START_TIME_FIELD)?.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const AFTER_COMMAND: &str = "S 41 42 42 0 -1 4194560 100 0 0 0 1 2 3 4 20 0 1 0 987654 1000 10";

    #[test]
    fn stat_fields_are_counted_after_an_arbitrary_command_name() {
        let commands: [&[u8]; 5] = [
            b"sleep",
            b"tmux: server",
            b"a) S 1 (b",
            b"((sd-pam))",
            b"\xff\n) R 7",
        ];
        for command in commands {
            let stat = [b"42 (", command, b") ", AFTER_COMMAND.as_bytes(), b"\n"].concat();
            assert_eq!(
                parse_stat(&stat),
                Some(Process {
                    id: 42,
                    parent: 41,
                    started: "987654".into()
                }),
                "{}",
                String::from_utf8_lossy(command)
            );
        }
    }

    #[test]
    fn incomplete_stat_lines_are_not_processes() {
        for stat in ["", "42", "42 (sleep", "42 (sleep)", "42 (sleep) S 41 42"] {
            assert_eq!(parse_stat(stat.as_bytes()), None, "{stat}");
        }
    }
}

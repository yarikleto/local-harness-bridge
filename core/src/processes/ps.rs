//! Reads the process table with `ps`, for Unix systems without a native reader. It starts a subprocess for
//! every scan. Tests on the other systems use it as an independent reference.
use super::{INSPECTION_LIMIT, Process};
use std::io;
use tokio::{process::Command, runtime::Handle, time::timeout};

/// Must be called from a blocking task of a Tokio runtime.
pub fn processes() -> io::Result<Vec<Process>> {
    let mut command = Command::new("ps");
    command
        .args(["-A", "-o", "pid=,ppid=,lstart="])
        .env("LC_ALL", "C")
        .kill_on_drop(true);
    let listing = Handle::current()
        .block_on(async { timeout(INSPECTION_LIMIT, command.output()).await })??;
    if !listing.status.success() {
        let message = String::from_utf8_lossy(&listing.stderr);
        return Err(io::Error::other(message.trim()));
    }
    Ok(String::from_utf8_lossy(&listing.stdout)
        .lines()
        .filter_map(parse_line)
        .collect())
}

fn parse_line(line: &str) -> Option<Process> {
    let mut fields = line.split_whitespace();
    Some(Process {
        id: fields.next()?.parse().ok()?,
        parent: fields.next()?.parse().ok()?,
        started: fields.collect::<Vec<_>>().join(" "),
    })
}

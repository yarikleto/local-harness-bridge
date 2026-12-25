//! What the daemon remembers of a container that has ended. `--rm` removes the container together with its state, but
//! the daemon keeps recent events. It keeps only 256 of them, so a missing event proves nothing.
use crate::sandbox;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Seconds of difference tolerated between this machine's clock and the Docker daemon's.
const CLOCK_MARGIN_SECS: u64 = 2;
/// Reading past events normally takes `CLOCK_MARGIN_SECS`.
const EVENT_LIMIT: Duration = Duration::from_secs(10);
/// Returned by a Docker client that failed itself. A provider may exit with the same code.
const CLIENT_FAILED: i32 = 125;

/// The exit code of the container's main process, for which the attached `docker start` returned `client_code`.
///
/// After the container has ended and all of its output has arrived, the client still waits for its removal. If the
/// daemon cannot remove it, the client prints "Error waiting for container" and hides the exit code behind its own.
pub(crate) async fn exit_code(container: &str, client_code: Option<i32>) -> Option<i32> {
    if client_code != Some(CLIENT_FAILED) {
        return client_code;
    }
    let exits = past_events(container, "die", "{{.Actor.Attributes.exitCode}}").await;
    let reported = exits.and_then(|codes| codes.lines().last()?.trim().parse().ok());
    reported.or(client_code)
}

/// Whether the kernel killed a process of the container because memory ran out.
pub(crate) async fn ran_out_of_memory(container: &str) -> bool {
    let events = past_events(container, "oom", "{{.Action}}").await;
    events.is_some_and(|events| events.lines().any(|event| event == "oom"))
}

/// One line in `format` for each `event` of the container.
async fn past_events(container: &str, event: &str, format: &str) -> Option<String> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
    let query = [
        "events".to_owned(),
        "--since=0".into(),
        format!("--until={}", now.as_secs() + CLOCK_MARGIN_SECS),
        format!("--filter=container={container}"),
        format!("--filter=event={event}"),
        format!("--format={format}"),
    ];
    sandbox::docker_output(&query, None, EVENT_LIMIT).await.ok()
}

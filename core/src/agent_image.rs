//! What to do when Docker does not have the image with the provider CLIs. hbridge never pulls images.
use crate::sandbox::{self, DEFAULT_IMAGE};
use std::time::Duration;

/// Part of the daemon's answer to a request for an image that it does not have.
const MISSING: &str = "No such image";
/// Inspecting an image reads only its metadata, but the daemon may be busy.
const INSPECT_LIMIT: Duration = Duration::from_secs(30);

/// Adds advice to a problem that Docker reported for `image`, if the image is missing.
pub(crate) fn explain_missing(problem: String, image: &str) -> String {
    if !problem.contains(MISSING) {
        return problem;
    }
    let advice = if image == DEFAULT_IMAGE {
        "build it with `hbridge docker build`"
    } else {
        "build or pull it yourself, because hbridge never pulls images"
    };
    format!("{problem}; {advice}")
}

/// Fails like a run if Docker cannot use `image`, for a command whose own errors go directly to the terminal.
pub async fn require(image: &str) -> Result<(), String> {
    let inspect = ["image", "inspect", "--format", "{{.Id}}", image].map(str::to_owned);
    let found = sandbox::docker_output(&inspect, None, INSPECT_LIMIT).await;
    found
        .map(drop)
        .map_err(|problem| explain_missing(problem, image))
}

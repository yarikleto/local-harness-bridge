//! The operator's record of finished runs. It is off unless the hbridge process was started with
//! `HBRIDGE_AUDIT_LOG`; no RunSpec, RPC request, or configuration file can change that.
mod log;
mod record;
pub mod stats;

use crate::homes;
use crate::run_spec::Sandbox;
use log::AuditLog;
use serde_json::{Map, Value, json};
use std::time::{Duration, SystemTime};
use tokio::io::AsyncWriteExt;
use tokio::time::timeout;

/// Bounds log access, so an unresponsive filesystem delays a run instead of stalling it.
const LOG_LIMIT: Duration = Duration::from_secs(5);
const MAX_LABEL_CHARS: usize = 64;

/// Accepts names that are safe in logs, tables, and shell commands, so a label needs no escaping anywhere.
pub(crate) fn decode_label(label: &Value) -> Result<String, String> {
    let name = label.as_str().filter(|text| is_label(text));
    name.map(str::to_owned).ok_or_else(|| {
        format!(
            "label must be 1 to {MAX_LABEL_CHARS} characters: letters, digits, \".\", \"_\", and \"-\", \
             starting with a letter or digit"
        )
    })
}

fn is_label(text: &str) -> bool {
    text.len() <= MAX_LABEL_CHARS
        && text.starts_with(|first: char| first.is_ascii_alphanumeric())
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// The record of one run, from its request to its final result.
pub(crate) struct AuditEntry {
    log: AuditLog,
    request: Map<String, Value>,
}

impl AuditEntry {
    /// Describes a run that is about to start. `None` means that auditing is off. An error means that the
    /// run could not be recorded, so it must not start.
    pub async fn open(spec: &Value) -> Result<Option<Self>, String> {
        let started = SystemTime::now();
        let Some(log) = AuditLog::configured()? else {
            return Ok(None);
        };
        let target = log.clone();
        bounded(move || target.check_writable()).await?;
        let options = record::effective_options(spec);
        // A project that cannot be determined fails the run itself, with its own message.
        let home = match &options.sandbox {
            Some(Sandbox::Docker { home, .. }) => {
                homes::resolve(home.clone(), options.cwd.as_deref())
                    .await
                    .ok()
            }
            Some(Sandbox::Host) | None => None,
        };
        Ok(Some(Self {
            log,
            request: record::requested(&options, home.as_ref(), started),
        }))
    }

    /// Records the final result. The run has already happened, so a record that cannot be written is
    /// reported like failed cleanup: on stderr and in `cleanupIssues`, which makes the result unsuccessful.
    pub async fn close(self, result: &mut Value) {
        let Self { log, request } = self;
        let record = record::finished(request, result);
        let path = log.path().to_string_lossy().into_owned();
        if let Err(message) = bounded(move || log.append(&record)).await {
            report(&message).await;
            add_cleanup_issue(
                result,
                json!({"resource":"audit","name":path,"message":message}),
            );
        }
    }
}

/// Runs blocking log access away from Tokio's workers. After the limit the operation may still finish in
/// the background, so a record reported as missing can exist.
async fn bounded(
    access: impl FnOnce() -> Result<(), String> + Send + 'static,
) -> Result<(), String> {
    match timeout(LOG_LIMIT, tokio::task::spawn_blocking(access)).await {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(e)) => Err(format!("audit log access failed: {e}")),
        Err(_) => Err(format!(
            "audit log did not respond within {} ms",
            LOG_LIMIT.as_millis()
        )),
    }
}

async fn report(message: &str) {
    let line = format!("hbridge: this run was not recorded: {message}\n");
    let mut stderr = tokio::io::stderr();
    let write = async {
        stderr.write_all(line.as_bytes()).await?;
        stderr.flush().await
    };
    // The result carries the same message, so a closed or blocked stderr loses nothing.
    let _ = timeout(LOG_LIMIT, write).await;
}

fn add_cleanup_issue(result: &mut Value, issue: Value) {
    match result["cleanupIssues"].as_array_mut() {
        Some(issues) => issues.push(issue),
        None => result["cleanupIssues"] = json!([issue]),
    }
    result["ok"] = false.into();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_are_short_plain_names() {
        for label in ["a", "client-7", "Team_A.prod", &"x".repeat(64)] {
            assert!(decode_label(&json!(label)).is_ok(), "{label}");
        }
        for label in [
            json!(""),
            json!("-dash"),
            json!("two words"),
            json!("line\nbreak"),
            json!("клиент"),
            json!("a/b"),
            json!("x".repeat(65)),
            json!(7),
            Value::Null,
        ] {
            assert!(decode_label(&label).is_err(), "{label}");
        }
    }
}

//! `RunResult.commits` and its description for people.
use super::policy::AgentRef;
use crate::terminal::printable;
use serde_json::{Value, json};
use std::path::Path;

#[derive(Default)]
pub(super) struct Report {
    imported: Vec<Value>,
    held: Vec<Value>,
}

impl Report {
    /// `previous` is absent for a branch that did not exist.
    pub fn imported(
        &mut self,
        repository: &Path,
        change: &AgentRef,
        previous: Option<&str>,
        commits: usize,
    ) {
        let mut entry = json!({
            "repository":repository, "ref":change.name, "commit":change.target, "newCommits":commits
        });
        if let Some(previous) = previous {
            entry["previous"] = previous.into();
        }
        self.imported.push(entry);
    }

    pub fn held(&mut self, repository: &Path, change: &AgentRef, kept_as: &str, reason: &str) {
        self.held.push(json!({
            "repository":repository, "ref":change.name, "commit":change.target, "keptAs":kept_as, "reason":reason
        }));
    }

    pub fn into_json(self) -> Option<Value> {
        if self.imported.is_empty() && self.held.is_empty() {
            return None;
        }
        Some(json!({"imported":self.imported, "held":self.held}))
    }
}

/// Lines for a terminal about a result's commits; empty when there is nothing to say. The agent chose the names, so
/// control characters are escaped.
pub fn notice(result: &Value) -> String {
    let mut lines = Vec::new();
    let text = |entry: &Value, name: &str| printable(entry[name].as_str().unwrap_or_default());
    for entry in result["commits"]["imported"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let change = if entry["previous"].is_string() {
            "updated"
        } else {
            "created"
        };
        lines.push(format!(
            "{change} {} in {}, new commits: {}",
            text(entry, "ref"),
            text(entry, "repository"),
            entry["newCommits"]
        ));
    }
    for entry in result["commits"]["held"].as_array().into_iter().flatten() {
        lines.push(format!(
            "held back {} in {}: {}; kept as {}",
            text(entry, "ref"),
            text(entry, "repository"),
            text(entry, "reason"),
            text(entry, "keptAs")
        ));
    }
    let issues = result["cleanupIssues"].as_array().into_iter().flatten();
    for issue in issues.filter(|issue| issue["resource"] == "commits") {
        lines.push(text(issue, "message"));
    }
    lines
        .into_iter()
        .map(|line| format!("hbridge: {line}\n"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notices_describe_every_outcome_without_control_characters() {
        let mut report = Report::default();
        assert_eq!(notice(&json!({})), "");
        let change = |name: &str| AgentRef {
            name: name.into(),
            target: "1".into(),
        };
        let repo = Path::new("/repo");
        report.imported(repo, &change("refs/heads/main"), Some("0"), 2);
        report.imported(repo, &change("refs/heads/new"), None, 1);
        report.held(
            repo,
            &change("refs/tags/v1"),
            "refs/hbridge/a/tags/v1",
            "odd\u{1b}name",
        );
        let result = json!({
            "commits":report.into_json(),
            "cleanupIssues":[{"resource":"commits","name":"/kept","message":"run `import '/a \"b\"'`"}]
        });
        assert_eq!(
            notice(&result),
            "hbridge: updated refs/heads/main in /repo, new commits: 2\n\
             hbridge: created refs/heads/new in /repo, new commits: 1\n\
             hbridge: held back refs/tags/v1 in /repo: odd\\u{1b}name; kept as refs/hbridge/a/tags/v1\n\
             hbridge: run `import '/a \"b\"'`\n"
        );
    }
}

//! What the core knows about each coding agent. One module per agent describes it in a `Provider`, and everything
//! else works with that description. Adding an agent means adding its module and registering it below.
//!
//! A description holds facts and formats. Rules for every agent, such as when a subscription is required and what a
//! failure means for the run, stay in the core.
mod claude;
mod codex;
mod login;
mod records;
#[cfg(test)]
mod testing;
#[cfg(test)]
pub(crate) mod unlisted;

use crate::problem::Problem;
use crate::run_spec::{Effort, Harness, Placement, Task};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path;

pub use login::{Login, LoginStatus, SetupToken, SignIn};

/// How a request lets a run bill something other than the subscription. `allowApiKeys` alone is not enough while the
/// request also says `requireSubscription`.
const ALLOW_API_BILLING: &str = "set allowApiKeys without requireSubscription";

/// The registry: the protocol accepts exactly these agents.
impl Harness {
    pub fn provider(self) -> &'static Provider {
        match self {
            Self::Claude => &claude::PROVIDER,
            Self::Codex => &codex::PROVIDER,
        }
    }
}

/// One coding agent.
#[derive(Debug)]
pub struct Provider {
    /// The agent's name in requests, results, and `hbridge` commands.
    pub name: &'static str,
    /// Found through `PATH`, on the host and in the image.
    pub executable: &'static str,
    /// Names the user's variable that replaces the executable on the host.
    pub bin_variable: &'static str,
    /// Where logins and sessions are kept in a container.
    pub state: StateDirectory,
    /// Keys and endpoints that would switch a run from the subscription to API billing.
    pub key_variables: &'static [&'static str],
    pub session_variables: SessionVariables,
    pub login: Login,
    /// What the installed version must support.
    pub required_options: &'static [RequiredOptions],
    /// Options in `extraArgs` that could make the provider bill something other than the subscription.
    pub billing_options: &'static [&'static str],
    /// Prepares a task that passed the checks for all providers. The last argument is the run's scratch directory,
    /// which has the same path in a container.
    pub prepare: fn(&Task, &Placement, &Path) -> Result<Invocation, String>,
    pub reader: fn(&Task) -> Box<dyn RecordReader>,
    /// Part of the error for a session that is not in the state directory.
    pub missing_session: &'static str,
    /// Recognizes errors that the provider prints to stderr instead of reporting them in its records.
    pub stderr_problem: fn(&str) -> Option<Problem>,
}

/// A directory in the container's home, and the variable that tells the provider to use it.
#[derive(Debug)]
pub struct StateDirectory {
    pub variable: &'static str,
    pub name: &'static str,
}

/// Variables that a provider sets for its child processes. When hbridge itself was started by an agent, they would
/// confuse the new one.
#[derive(Debug)]
pub struct SessionVariables {
    pub names: &'static [&'static str],
    pub prefixes: &'static [&'static str],
}

/// Options that `prepare` uses with one command of the provider.
#[derive(Debug)]
pub struct RequiredOptions {
    /// Arguments that print the help in which the options must appear.
    pub help_args: &'static [&'static str],
    pub options: &'static [&'static str],
}

/// How a provider is started for one task.
pub struct Invocation {
    pub args: Vec<String>,
    /// Additional variables for a run on the host.
    pub env: HashMap<String, String>,
    /// Written to the provider's stdin, because arguments are visible to other processes and limited in size.
    pub prompt: String,
}

/// Translates the records of one run into normalized events and keeps what its result needs.
pub trait RecordReader: Send {
    /// Every event carries the provider's own record as `raw`. Unknown records become events of type `unknown`.
    /// If the provider tells which login it uses, its `start` event has `auth`: the core stops a run that reports
    /// `api-key` while a subscription is required.
    fn read(&mut self, record: &Value) -> Vec<Value>;

    /// What the provider has reported so far. An error that it recovered from is not a problem.
    fn outcome(&self) -> Outcome;
}

/// What a provider reported by the time it exited.
pub struct Outcome {
    pub text: String,
    /// False when the provider stopped before it reported a result.
    pub saw_terminal_event: bool,
    pub session_id: Option<String>,
    pub usage: Option<Value>,
    pub structured: Option<Value>,
    pub problem: Option<Problem>,
}

impl Provider {
    /// Every provider in the registry, for rules that must hold whichever of them runs.
    pub fn all() -> impl Iterator<Item = &'static Self> {
        Harness::ALL.iter().map(|harness| harness.provider())
    }

    /// Refuses `extraArgs` that could change who pays while a subscription is required.
    pub fn invocation(
        &self,
        task: &Task,
        placement: &Placement,
        scratch: &Path,
    ) -> Result<Invocation, String> {
        let changes_billing = |argument: &&String| {
            let option = argument.split('=').next();
            option.is_some_and(|option| self.billing_options.contains(&option))
        };
        if task.billing.requires_subscription {
            if let Some(argument) = task.extra_args.iter().find(changes_billing) {
                return Err(format!(
                    "extraArgs \"{argument}\" can change subscription billing; {ALLOW_API_BILLING} to pass it"
                ));
            }
        }
        (self.prepare)(task, placement, scratch)
    }

    /// Explains a failed exit by what the provider printed to stderr.
    pub fn exit_problem(&self, stderr: &str) -> Option<Problem> {
        (self.stderr_problem)(stderr).or_else(|| Problem::recognize(stderr))
    }
}

impl SessionVariables {
    pub fn contain(&self, name: &str) -> bool {
        self.names.contains(&name) || self.prefixes.iter().any(|prefix| name.starts_with(prefix))
    }
}

/// Reads a provider's output line by line.
pub struct Parser(Box<dyn RecordReader>);

impl Parser {
    pub fn new(task: &Task) -> Self {
        Self((task.provider.reader)(task))
    }

    pub fn parse_line(&mut self, line: &str) -> Vec<Value> {
        match serde_json::from_str::<Value>(line) {
            Ok(record) if record.is_object() => self.0.read(&record),
            _ => vec![json!({"type":"unknown", "raw":line})],
        }
    }

    pub fn finish(&self) -> Outcome {
        self.0.outcome()
    }
}

/// An optional text of a task. Empty means that the caller left the choice to the provider.
pub(crate) fn chosen(text: &Option<String>) -> Option<&str> {
    text.as_deref().filter(|text| !text.is_empty())
}

/// The effort as every provider accepts it, for which `minimal` means `low`.
fn effort_level(effort: Effort) -> &'static str {
    match effort {
        Effort::Minimal => Effort::Low.as_str(),
        other => other.as_str(),
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{fixtures, parser_for};
    use super::*;
    use crate::sandbox::CONTAINER_HOME;

    #[test]
    fn the_image_prepares_every_state_directory() {
        let dockerfile = include_str!("../docker/Dockerfile");
        for provider in Provider::all() {
            let StateDirectory { variable, name } = provider.state;
            let directory = format!("{CONTAINER_HOME}/{name}");
            let setting = format!("{variable}={directory}");
            assert!(dockerfile.contains(&setting), "missing: {setting}");
            // A new volume copies the owner of the directory that the image has in its place.
            let created = dockerfile.lines().find(|line| line.contains("mkdir"));
            assert!(
                created.unwrap().contains(&directory),
                "not created: {directory}"
            );
        }
    }

    #[test]
    fn every_record_keeps_raw_provider_data() {
        for harness in Harness::NAMES {
            for (_, records) in fixtures(harness, "jsonl") {
                let mut parser = parser_for(harness, json!({}));
                for line in records.lines().filter(|line| !line.trim().is_empty()) {
                    let expected: Value = serde_json::from_str(line).unwrap();
                    for event in parser.parse_line(line) {
                        assert_eq!(event["raw"], expected);
                    }
                }
            }
        }
    }
}

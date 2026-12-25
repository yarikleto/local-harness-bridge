//! A run as the rest of the core sees it. `RunSpec::decode` checks a client's JSON once; everything behind it
//! relies on these types instead of checking again.
mod decode;

use crate::homes::Home;
use crate::limits::{ContainerLimits, TimeLimit};
use crate::names::named_enum;
use crate::network_policy::NetworkChoice;
use crate::providers::Provider;
use crate::sandbox::{DEFAULT_IMAGE, absolute};
use serde_json::Value;
use std::collections::BTreeMap;

pub use decode::{Field, SandboxField, event_buffer_bytes};

named_enum! {
    /// The agents that a request can name. Each one has a `Provider`, with which the rest of the core works.
    pub enum Harness {
        Claude = "claude",
        Codex = "codex",
    }
}

named_enum! {
    /// What the agent may do in its workspaces.
    pub enum Permission {
        ReadOnly = "read-only",
        Edit = "edit",
        Full = "full",
    }
}

named_enum! {
    pub enum Effort {
        Minimal = "minimal",
        Low = "low",
        Medium = "medium",
        High = "high",
        Xhigh = "xhigh",
        Max = "max",
    }
}

/// A valid request with defaults applied.
#[derive(Clone, Debug)]
pub struct RunSpec {
    pub task: Task,
    pub sandbox: Sandbox,
    /// The provider's executable for runs on the host. Containers bring their own.
    pub bin: Option<String>,
    pub time_limit: TimeLimit,
    pub max_record_bytes: Option<usize>,
    /// Names the client in the audit log and has no other effect.
    pub label: Option<String>,
}

/// What a provider is asked to do, wherever it runs.
#[derive(Clone, Debug)]
pub struct Task {
    pub provider: &'static Provider,
    pub prompt: String,
    pub model: Option<String>,
    pub effort: Option<Effort>,
    pub system_prompt: Option<String>,
    /// A JSON Schema for the answer, passed on without interpretation.
    pub schema: Option<Value>,
    pub session: Session,
    pub permission: Permission,
    pub workspaces: Workspaces,
    pub images: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub billing: Billing,
    pub extra_args: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Session {
    /// Kept by the provider, so that a later run can resume it.
    New,
    Ephemeral,
    Resumed(String),
}

/// Directories the agent works in.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Workspaces {
    pub cwd: Option<String>,
    pub add_dirs: Vec<String>,
}

/// The two choices are independent: a run may pass keys and still require a subscription.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Billing {
    pub api_keys: ApiKeys,
    pub requires_subscription: bool,
}

/// Whether provider keys and endpoints reach a child process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApiKeys {
    Removed,
    Allowed,
}

/// Where a request wants to run.
#[derive(Clone, Debug)]
pub enum Sandbox {
    Host,
    Docker {
        /// `None` asks for the home of the project.
        home: Option<Home>,
        options: DockerOptions,
    },
}

#[derive(Clone, Debug)]
pub struct DockerOptions {
    pub image: String,
    pub network: NetworkChoice,
    pub limits: ContainerLimits,
    pub allow_commits: bool,
    /// Host paths that the agent can write regardless of the permission.
    pub mounts: Vec<String>,
    /// Trusted arguments for `docker create`.
    pub docker_args: Vec<String>,
}

/// Where a run executes once its home is known.
#[derive(Clone, Debug)]
pub enum Placement {
    Host,
    Docker(Container),
}

#[derive(Clone, Debug)]
pub struct Container {
    pub home: Home,
    pub options: DockerOptions,
}

impl RunSpec {
    /// Makes relative paths absolute, starting at hbridge's own working directory.
    pub fn with_absolute_paths(mut self) -> Self {
        let directories = &mut self.task.workspaces;
        directories.cwd.iter_mut().for_each(make_absolute);
        directories.add_dirs.iter_mut().for_each(make_absolute);
        self.task.images.iter_mut().for_each(make_absolute);
        if let Sandbox::Docker { options, .. } = &mut self.sandbox {
            options.mounts.iter_mut().for_each(make_absolute);
        }
        // A plain name is looked up in PATH instead.
        let paths = self.bin.iter_mut().filter(|bin| bin.contains('/'));
        paths.for_each(make_absolute);
        self
    }
}

fn make_absolute(path: &mut String) {
    *path = absolute(&*path).to_string_lossy().into_owned();
}

impl Workspaces {
    pub fn iter(&self) -> impl Iterator<Item = &String> {
        self.cwd.iter().chain(&self.add_dirs)
    }
}

impl Session {
    pub fn resumed(&self) -> Option<&str> {
        match self {
            Self::Resumed(id) => Some(id),
            Self::New | Self::Ephemeral => None,
        }
    }
}

impl Default for DockerOptions {
    fn default() -> Self {
        Self {
            image: DEFAULT_IMAGE.into(),
            network: NetworkChoice::default(),
            limits: ContainerLimits::default(),
            allow_commits: false,
            mounts: Vec::new(),
            docker_args: Vec::new(),
        }
    }
}

impl Placement {
    pub fn home(&self) -> Option<&Home> {
        match self {
            Self::Host => None,
            Self::Docker(container) => Some(&container.home),
        }
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use crate::homes::SHARED_HOME;
    use serde_json::json;

    /// A request in which the test may leave out required fields.
    pub fn try_spec(mut fields: Value) -> Result<RunSpec, String> {
        for (field, default) in [(Field::Harness, "claude"), (Field::Prompt, "test")] {
            if fields.get(field.as_str()).is_none() {
                fields[field.as_str()] = json!(default);
            }
        }
        RunSpec::decode(&fields)
    }

    pub fn spec(fields: Value) -> RunSpec {
        try_spec(fields).unwrap()
    }

    /// Where a run with this `sandbox` and no workspace executes.
    pub fn placement(sandbox: Value) -> Placement {
        match spec(json!({"sandbox":sandbox})).sandbox {
            Sandbox::Host => Placement::Host,
            Sandbox::Docker { home, options } => Placement::Docker(Container {
                home: home.or_else(|| Home::named(SHARED_HOME)).unwrap(),
                options,
            }),
        }
    }

    pub fn container(sandbox: Value) -> Container {
        match placement(sandbox) {
            Placement::Host => panic!("not a container"),
            Placement::Docker(container) => container,
        }
    }
}

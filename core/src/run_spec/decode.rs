//! The one place that interprets the JSON of a request. Every accepted name is a variant of `Field` or
//! `SandboxField`, so the compiler demands a rule for each name, and no other list has to agree with these.
use super::{
    ApiKeys, Billing, DockerOptions, Effort, Harness, Permission, RunSpec, Sandbox, Session, Task,
    Workspaces,
};
use crate::homes::Home;
use crate::limits::{self, ContainerLimits, TimeLimit};
use crate::names::named_enum;
use crate::network_policy::{self, NetworkChoice};
use crate::{audit, images};
use regex::Regex;
use serde_json::Value;
use std::collections::BTreeMap;

/// Bytes of undelivered events when the request sets no limit.
const DEFAULT_EVENT_BUFFER: usize = 8 * 1024 * 1024;
/// The largest integer that every JSON implementation represents exactly.
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
/// Linux accepts at most 128 KiB in one process argument.
const ARGUMENT_LIMIT: usize = 100 * 1024;

named_enum! {
    /// The fields of a RunSpec. Others are errors: a misspelled `timeoutMs` must not be ignored.
    pub enum Field {
        Harness = "harness",
        Prompt = "prompt",
        Model = "model",
        Effort = "effort",
        Cwd = "cwd",
        AddDirs = "addDirs",
        Images = "images",
        Permission = "permission",
        SystemPrompt = "systemPrompt",
        Resume = "resume",
        Schema = "schema",
        Ephemeral = "ephemeral",
        TimeoutMs = "timeoutMs",
        EventBufferBytes = "eventBufferBytes",
        MaxRecordBytes = "maxRecordBytes",
        Env = "env",
        AllowApiKeys = "allowApiKeys",
        RequireSubscription = "requireSubscription",
        ExtraArgs = "extraArgs",
        Bin = "bin",
        Sandbox = "sandbox",
        Label = "label",
    }
}

named_enum! {
    /// The Docker options in `sandbox`.
    pub enum SandboxField {
        Kind = "kind",
        Image = "image",
        Home = "home",
        Network = "network",
        BlockedNetworks = "blockedNetworks",
        Cpus = "cpus",
        Memory = "memory",
        AllowCommits = "allowCommits",
        Mounts = "mounts",
        DockerArgs = "dockerArgs",
    }
}

impl RunSpec {
    /// Reports the first problem in the order of the request, then problems between its fields.
    pub fn decode(spec: &Value) -> Result<Self, String> {
        let fields = spec.as_object().ok_or("spec must be an object")?;
        let harness = choice(
            Field::Harness,
            &spec[Field::Harness.as_str()],
            Harness::parse,
            Harness::NAMES,
        )?;
        let prompt = spec[Field::Prompt.as_str()]
            .as_str()
            .filter(|prompt| !prompt.trim().is_empty())
            .ok_or("prompt is empty")?;
        let mut task = Task::new(harness, prompt);
        let mut sandbox = Sandbox::default();
        let mut bin = None;
        let mut time_limit = TimeLimit::default();
        let mut max_record_bytes = None;
        let mut label = None;
        let mut resumed = None;
        let mut ephemeral = false;
        let mut requires_subscription = None;
        for (name, value) in fields {
            let field = Field::parse(name).ok_or_else(|| unknown_field(name))?;
            match field {
                Field::Harness | Field::Prompt => {}
                Field::Model => task.model = Some(string(field, value)?),
                Field::Effort => {
                    task.effort = Some(choice(field, value, Effort::parse, Effort::NAMES)?);
                }
                Field::Cwd => task.workspaces.cwd = Some(string(field, value)?),
                Field::AddDirs => task.workspaces.add_dirs = strings(field, value)?,
                Field::Images => task.images = images::decode(value)?,
                Field::Permission => {
                    task.permission = choice(field, value, Permission::parse, Permission::NAMES)?;
                }
                Field::SystemPrompt => task.system_prompt = Some(string(field, value)?),
                Field::Resume => resumed = Some(session_id(value)?),
                Field::Schema => task.schema = Some(schema(value)?),
                Field::Ephemeral => ephemeral = boolean(field, value)?,
                Field::TimeoutMs => time_limit = TimeLimit::decode(value)?,
                Field::EventBufferBytes => {
                    // `event_buffer_bytes` reads the value.
                    byte_limit(field, value)?;
                }
                Field::MaxRecordBytes => max_record_bytes = Some(byte_limit(field, value)?),
                Field::Env => task.env = environment(value)?,
                Field::AllowApiKeys => {
                    task.billing.api_keys = if boolean(field, value)? {
                        ApiKeys::Allowed
                    } else {
                        ApiKeys::Removed
                    };
                }
                Field::RequireSubscription => {
                    requires_subscription = Some(boolean(field, value)?);
                }
                Field::ExtraArgs => task.extra_args = strings(field, value)?,
                Field::Bin => bin = Some(executable(value)?),
                Field::Sandbox => sandbox = Sandbox::decode(value)?,
                Field::Label => label = Some(audit::decode_label(value)?),
            }
        }
        task.session = match (resumed, ephemeral) {
            (Some(_), true) => return Err("resume and ephemeral are mutually exclusive".into()),
            (Some(id), false) => Session::Resumed(id),
            (None, true) => Session::Ephemeral,
            (None, false) => Session::New,
        };
        task.billing.requires_subscription =
            requires_subscription.unwrap_or(task.billing.api_keys == ApiKeys::Removed);
        check_process_values(&task, bin.as_ref())?;
        Ok(Self {
            task,
            sandbox,
            bin,
            time_limit,
            max_record_bytes,
            label,
        })
    }
}

/// The limit on undelivered events. A rejected request reports its problem as an event too, so this looks at the
/// request before it is decoded.
pub fn event_buffer_bytes(spec: &Value) -> usize {
    let limit = spec[Field::EventBufferBytes.as_str()].as_u64();
    limit.map_or(DEFAULT_EVENT_BUFFER, |bytes| bytes as usize)
}

impl Task {
    fn new(harness: Harness, prompt: &str) -> Self {
        Self {
            provider: harness.provider(),
            prompt: prompt.into(),
            model: None,
            effort: None,
            system_prompt: None,
            schema: None,
            session: Session::New,
            permission: Permission::ReadOnly,
            workspaces: Workspaces::default(),
            images: Vec::new(),
            env: BTreeMap::new(),
            billing: Billing {
                api_keys: ApiKeys::Removed,
                requires_subscription: true,
            },
            extra_args: Vec::new(),
        }
    }
}

impl Default for Sandbox {
    fn default() -> Self {
        Self::Docker {
            home: None,
            options: DockerOptions::default(),
        }
    }
}

impl Sandbox {
    pub(crate) fn decode(value: &Value) -> Result<Self, String> {
        if value == false {
            return Ok(Self::Host);
        }
        let fields = value
            .as_object()
            .filter(|_| value[SandboxField::Kind.as_str()] == "docker")
            .ok_or("sandbox must be { kind: \"docker\", ... } or false for local execution")?;
        let mut options = DockerOptions::default();
        let mut home = None;
        let mut network = None;
        let mut blocked = Vec::new();
        let mut cpus = None;
        let mut memory = None;
        for (name, value) in fields {
            let field = SandboxField::parse(name)
                .ok_or_else(|| format!("unknown sandbox key \"{name}\""))?;
            let invalid = || format!("invalid sandbox.{name}");
            match field {
                SandboxField::Kind => {}
                SandboxField::Image => options.image = option_text(value).ok_or_else(invalid)?,
                SandboxField::Home => {
                    home = Some(value.as_str().and_then(Home::named).ok_or_else(invalid)?);
                }
                SandboxField::Network => network = Some(option_text(value).ok_or_else(invalid)?),
                SandboxField::BlockedNetworks => blocked = network_policy::decode_ranges(value)?,
                SandboxField::Cpus => cpus = Some(limits::decode_cpus(value)?),
                SandboxField::Memory => {
                    memory = Some(option_text(value).ok_or(
                        "sandbox.memory must be a size such as \"4g\", or \"0\" for no limit",
                    )?);
                }
                SandboxField::AllowCommits => {
                    options.allow_commits = value.as_bool().ok_or_else(invalid)?;
                }
                SandboxField::Mounts => {
                    options.mounts = option_list(value).ok_or_else(invalid)?;
                }
                SandboxField::DockerArgs => {
                    options.docker_args = option_list(value).ok_or_else(invalid)?;
                }
            }
        }
        options.network = NetworkChoice::decide(network, blocked, &options.docker_args)?;
        options.limits = ContainerLimits::decide(cpus, memory, &options.docker_args);
        Ok(Self::Docker { home, options })
    }
}

fn unknown_field(name: &str) -> String {
    if name == "signal" {
        // SDKs accept a cancellation signal under this name.
        "signal cannot cross the native protocol; use the cancel request".into()
    } else {
        format!("unknown RunSpec key \"{name}\"")
    }
}

/// Values that become arguments or variables of a process, which the operating system limits.
fn check_process_values(task: &Task, bin: Option<&String>) -> Result<(), String> {
    let single = [&task.model, &task.system_prompt].into_iter().flatten();
    let listed = task.workspaces.iter().chain(&task.extra_args);
    if single.chain(listed).chain(bin).any(|text| has_nul(text)) {
        return Err("arguments and env values cannot contain NUL bytes".into());
    }
    let invalid = |(name, value): (&String, &String)| {
        name.is_empty() || name.contains(['\0', '=']) || has_nul(value)
    };
    if task.env.iter().any(invalid) {
        return Err("invalid environment variable name or NUL in value".into());
    }
    let system_prompt = task.system_prompt.as_ref().map_or(0, String::len);
    let schema = task.schema.as_ref().map_or(0, |v| v.to_string().len());
    for (field, size) in [
        (Field::SystemPrompt, system_prompt),
        (Field::Schema, schema),
    ] {
        if size > ARGUMENT_LIMIT {
            return Err(format!(
                "{} is {size} bytes; at most {ARGUMENT_LIMIT} fit in a single command-line argument",
                field.as_str()
            ));
        }
    }
    Ok(())
}

fn has_nul(text: &str) -> bool {
    text.contains('\0')
}

fn choice<T>(
    field: Field,
    value: &Value,
    parse: fn(&str) -> Option<T>,
    names: &[&str],
) -> Result<T, String> {
    value.as_str().and_then(parse).ok_or_else(|| {
        let field = field.as_str();
        format!("unknown {field}; expected {}", names.join(", "))
    })
}

fn string(field: Field, value: &Value) -> Result<String, String> {
    let text = value.as_str().map(str::to_owned);
    text.ok_or_else(|| format!("{} must be a string", field.as_str()))
}

fn boolean(field: Field, value: &Value) -> Result<bool, String> {
    let choice = value.as_bool();
    choice.ok_or_else(|| format!("{} must be a boolean", field.as_str()))
}

fn strings(field: Field, value: &Value) -> Result<Vec<String>, String> {
    list(value).ok_or_else(|| format!("{} must be an array of strings", field.as_str()))
}

fn list(value: &Value) -> Option<Vec<String>> {
    let texts = value.as_array()?.iter();
    texts
        .map(|text| text.as_str().map(str::to_owned))
        .collect::<Option<_>>()
}

fn byte_limit(field: Field, value: &Value) -> Result<usize, String> {
    value
        .as_u64()
        .filter(|bytes| (1..=MAX_SAFE_INTEGER).contains(bytes))
        .map(|bytes| bytes as usize)
        .ok_or_else(|| format!("{} must be a positive safe integer", field.as_str()))
}

fn executable(value: &Value) -> Result<String, String> {
    let bin = value.as_str().filter(|bin| !bin.is_empty());
    Ok(bin.ok_or("bin must be a non-empty string")?.to_owned())
}

fn schema(value: &Value) -> Result<Value, String> {
    if value.is_object() {
        Ok(value.clone())
    } else {
        Err("schema must be a JSON object".into())
    }
}

fn environment(value: &Value) -> Result<BTreeMap<String, String>, String> {
    let variables = value.as_object().and_then(|variables| {
        variables
            .iter()
            .map(|(name, value)| Some((name.clone(), value.as_str()?.to_owned())))
            .collect::<Option<_>>()
    });
    variables.ok_or_else(|| "env must be an object of string values".into())
}

fn session_id(value: &Value) -> Result<String, String> {
    let pattern =
        Regex::new(r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$").unwrap();
    let id = value.as_str().filter(|id| pattern.is_match(id));
    Ok(id
        .ok_or("resume must be a session id from an earlier run's result (a UUID)")?
        .to_owned())
}

/// A Docker option that is one argument, so it can be neither empty nor contain NUL.
fn option_text(value: &Value) -> Option<String> {
    let text = value.as_str()?;
    (!text.is_empty() && !has_nul(text)).then(|| text.to_owned())
}

fn option_list(value: &Value) -> Option<Vec<String>> {
    list(value).filter(|texts| !texts.iter().any(|text| has_nul(text)))
}

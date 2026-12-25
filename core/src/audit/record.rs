//! What one record contains. Records are copied field by field from an explicit list, because the prompt,
//! answer, environment, schema, provider and Docker arguments, stderr, and error messages must never appear.
use super::is_label;
use crate::homes::Home;
use crate::network_policy::NetworkChoice;
use crate::providers;
use crate::run_spec::{DockerOptions, Field, Permission, RunSpec, Sandbox};
use serde_json::{Map, Value, json};
use std::time::{SystemTime, UNIX_EPOCH};

/// Increases when existing fields change their meaning. New fields alone do not change it.
pub const FORMAT_VERSION: u64 = 1;
/// No record exceeds this, even if every text is as long as allowed and consists of escaped characters.
pub const MAX_RECORD_BYTES: usize = 64 * 1024;
/// Longer values are cut and end with "…".
const MAX_TEXT_BYTES: usize = 512;
const MAX_PATH_BYTES: usize = 4096;

/// RunSpec options that a record describes.
const RECORDED_OPTIONS: [Field; 8] = [
    Field::Label,
    Field::Harness,
    Field::Model,
    Field::Permission,
    Field::AllowApiKeys,
    Field::RequireSubscription,
    Field::Sandbox,
    Field::Cwd,
];
/// Token counts copied from `RunResult.usage`.
pub const TOKEN_COUNTS: [&str; 4] = [
    "inputTokens",
    "outputTokens",
    "cachedInputTokens",
    "reasoningTokens",
];

/// What a record says about a request. `None` means that nothing is recorded.
#[derive(Default)]
pub struct EffectiveOptions {
    label: Option<String>,
    harness: Option<&'static str>,
    model: Option<String>,
    permission: Option<Permission>,
    api_billing_allowed: Option<bool>,
    pub sandbox: Option<Sandbox>,
    pub cwd: Option<String>,
}

/// The part of a record that is known when a run is submitted. `home` is the Docker home that the run will use.
pub fn requested(
    options: &EffectiveOptions,
    home: Option<&Home>,
    started: SystemTime,
) -> Map<String, Value> {
    let mut record = Map::new();
    record.insert("version".into(), FORMAT_VERSION.into());
    record.insert("startedAt".into(), timestamp(started).into());
    for (name, value) in [
        ("label", options.label.as_deref()),
        ("harness", options.harness),
        ("model", options.model.as_deref()),
        ("permission", options.permission.map(Permission::as_str)),
    ] {
        if let Some(value) = value {
            record.insert(name.into(), shorten(value, MAX_TEXT_BYTES).into());
        }
    }
    if let Some(allowed) = options.api_billing_allowed {
        record.insert("apiBillingAllowed".into(), allowed.into());
    }
    if let Some(sandbox) = &options.sandbox {
        record.insert("sandbox".into(), describe_sandbox(sandbox, home));
    }
    if let Some(cwd) = working_directory(options) {
        record.insert("cwd".into(), shorten(&cwd, MAX_PATH_BYTES).into());
    }
    record
}

/// Completes a record with the final result.
pub fn finished(mut record: Map<String, Value>, result: &Value) -> Value {
    let outcome = result["error"]["kind"].as_str().unwrap_or("ok");
    record.insert("outcome".into(), outcome.into());
    for name in ["durationMs", "exitCode"] {
        if result[name].is_number() {
            record.insert(name.into(), result[name].clone());
        }
    }
    // The provider chooses this text, so only a well-formed session ID is copied.
    if let Some(session) = result["sessionId"].as_str().filter(|id| is_uuid(id)) {
        record.insert("sessionId".into(), session.into());
    }
    let usage = recorded_usage(&result["usage"]);
    if !usage.is_empty() {
        record.insert("usage".into(), usage.into());
    }
    let cleanup_issues = result["cleanupIssues"].as_array().map_or(0, Vec::len);
    record.insert("cleanupIssues".into(), cleanup_issues.into());
    record.into()
}

fn recorded_usage(reported: &Value) -> Map<String, Value> {
    let mut usage: Map<String, Value> = TOKEN_COUNTS
        .into_iter()
        .filter_map(|name| Some((name.into(), whole_number(&reported[name])?.into())))
        .collect();
    if reported["costUsd"].is_number() {
        usage.insert("costUsd".into(), reported["costUsd"].clone());
    }
    usage
}

/// Counts arrive as integers or, after arithmetic on provider data, as floating-point numbers.
fn whole_number(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_f64().map(|count| count as u64))
}

/// The recorded options with hbridge's defaults applied. A rejected run keeps the options that are valid on
/// their own. An invalid option is left out, not replaced by its default.
pub fn effective_options(spec: &Value) -> EffectiveOptions {
    let mut accepted = json!({"harness":"codex","prompt":"audit"});
    let mut unusable = Vec::new();
    if spec.get(Field::Harness.as_str()).is_none() {
        unusable.push(Field::Harness);
    }
    for field in RECORDED_OPTIONS {
        let Some(value) = spec.get(field.as_str()) else {
            continue;
        };
        let mut candidate = accepted.clone();
        candidate[field.as_str()] = value.clone();
        if RunSpec::decode(&candidate).is_ok() {
            accepted = candidate;
        } else {
            unusable.push(field);
        }
    }
    let Ok(run) = RunSpec::decode(&accepted).map(RunSpec::with_absolute_paths) else {
        return EffectiveOptions::default();
    };
    let usable = |fields: &[Field]| !fields.iter().any(|field| unusable.contains(field));
    let billing = usable(&[Field::AllowApiKeys, Field::RequireSubscription]);
    EffectiveOptions {
        label: run.label,
        harness: usable(&[Field::Harness]).then_some(run.task.provider.name),
        model: providers::chosen(&run.task.model).map(str::to_owned),
        permission: usable(&[Field::Permission]).then_some(run.task.permission),
        api_billing_allowed: billing.then_some(!run.task.billing.requires_subscription),
        sandbox: usable(&[Field::Sandbox]).then_some(run.sandbox),
        cwd: run.task.workspaces.cwd,
    }
}

fn describe_sandbox(sandbox: &Sandbox, home: Option<&Home>) -> Value {
    let Sandbox::Docker { options, .. } = sandbox else {
        return json!({"kind":"host"});
    };
    let DockerOptions { image, network, .. } = options;
    let mut description = json!({
        "kind":"docker",
        "image":shorten(image, MAX_TEXT_BYTES),
        "network":describe_network(network),
    });
    // Missing only if the project could not be determined, which also fails the run.
    if let Some(home) = home {
        description["home"] = shorten(home.name(), MAX_TEXT_BYTES).into();
    }
    description
}

/// A network can also be chosen through `dockerArgs`. Its name is then left out, like those arguments.
fn describe_network(network: &NetworkChoice) -> Value {
    let mut description = json!({"restricted":network.is_restricted()});
    if let NetworkChoice::Named(mode) = network {
        description["mode"] = shorten(mode, MAX_TEXT_BYTES).into();
    }
    description
}

/// Where the provider works on the host. Without `cwd`, a host run uses hbridge's own directory and a
/// container uses none.
fn working_directory(options: &EffectiveOptions) -> Option<String> {
    match (&options.cwd, &options.sandbox) {
        (Some(cwd), _) => Some(cwd.clone()),
        (None, Some(Sandbox::Host)) => std::env::current_dir()
            .ok()
            .map(|dir| dir.to_string_lossy().into_owned()),
        (None, Some(Sandbox::Docker { .. }) | None) => None,
    }
}

fn is_uuid(text: &str) -> bool {
    text.len() == 36 && uuid::Uuid::try_parse(text).is_ok()
}

fn shorten(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

/// RFC 3339 in UTC with milliseconds. The fixed width makes timestamps sort as text.
pub fn timestamp(time: SystemTime) -> String {
    let since_epoch = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    let seconds = since_epoch.as_secs();
    let (year, month, day) = civil_date(seconds / 86_400);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        seconds / 3600 % 24,
        seconds / 60 % 60,
        seconds % 60,
        since_epoch.subsec_millis()
    )
}

/// The Gregorian date for a number of days since 1970-01-01. Counting years from March puts the leap day last,
/// and 400-year eras repeat exactly.
fn civil_date(days_since_epoch: u64) -> (u64, u64, u64) {
    const DAYS_FROM_YEAR_ZERO: u64 = 719_468;
    const DAYS_PER_ERA: u64 = 146_097;
    let days = days_since_epoch + DAYS_FROM_YEAR_ZERO;
    let day_of_era = days % DAYS_PER_ERA;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_from_march = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_from_march + 2) / 5 + 1;
    let month = if month_from_march < 10 {
        month_from_march + 3
    } else {
        month_from_march - 9
    };
    let year = days / DAYS_PER_ERA * 400 + year_of_era + u64::from(month <= 2);
    (year, month, day)
}

/// A finished run read back from the log.
pub struct RecordedRun {
    pub started_at: String,
    pub harness: Option<String>,
    pub label: Option<String>,
    pub outcome: String,
    pub duration_ms: u64,
    pub cleanup_issues: u64,
    usage: Value,
}

pub enum ParsedLine {
    Run(RecordedRun),
    UnknownVersion,
    Malformed,
}

impl RecordedRun {
    pub fn parse(line: &[u8]) -> ParsedLine {
        let Ok(record) = serde_json::from_slice::<Value>(line) else {
            return ParsedLine::Malformed;
        };
        match record["version"].as_u64() {
            Some(FORMAT_VERSION) => {
                Self::from_record(&record).map_or(ParsedLine::Malformed, ParsedLine::Run)
            }
            Some(_) => ParsedLine::UnknownVersion,
            None => ParsedLine::Malformed,
        }
    }

    /// Names must be plain, so printing a damaged or forged log cannot send control characters to a terminal.
    fn from_record(record: &Value) -> Option<Self> {
        let name = |field: &str| match record.get(field) {
            None => Some(None),
            Some(value) => value
                .as_str()
                .filter(|text| is_label(text))
                .map(|text| Some(text.to_owned())),
        };
        Some(Self {
            started_at: record["startedAt"].as_str()?.to_owned(),
            harness: name("harness")?,
            label: name("label")?,
            outcome: name("outcome")??,
            duration_ms: record["durationMs"].as_u64()?,
            cleanup_issues: record["cleanupIssues"].as_u64()?,
            usage: record["usage"].clone(),
        })
    }

    /// Mirrors `RunResult.ok`: a run whose cleanup failed is unsuccessful even if its execution was not.
    pub fn failed(&self) -> bool {
        self.outcome != "ok" || self.cleanup_issues > 0
    }

    /// Zero when the provider did not report this count.
    pub fn tokens(&self, name: &str) -> u64 {
        whole_number(&self.usage[name]).unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// The record of a run whose home was requested, if it has one.
    fn requested(options: &EffectiveOptions, started: SystemTime) -> Map<String, Value> {
        let home = match &options.sandbox {
            Some(Sandbox::Docker { home, .. }) => home.as_ref(),
            Some(Sandbox::Host) | None => None,
        };
        super::requested(options, home, started)
    }

    #[test]
    fn timestamps_are_utc_calendar_dates() {
        for (seconds, expected) in [
            (0, "1970-01-01T00:00:00.007Z"),
            (951_782_399, "2000-02-28T23:59:59.007Z"),
            (951_782_400, "2000-02-29T00:00:00.007Z"),
            (1_709_251_199, "2024-02-29T23:59:59.007Z"),
            (1_767_225_600, "2026-01-01T00:00:00.007Z"),
            (4_107_542_400, "2100-03-01T00:00:00.007Z"),
        ] {
            let time = UNIX_EPOCH + Duration::from_secs(seconds) + Duration::from_millis(7);
            assert_eq!(timestamp(time), expected);
        }
    }

    #[test]
    fn records_the_effective_options() {
        let record = |spec: Value| Value::from(requested(&effective_options(&spec), UNIX_EPOCH));
        assert_eq!(
            record(json!({"harness":"claude","prompt":"hi","cwd":"/work/../repo","label":"a"})),
            json!({
                "version":1, "startedAt":"1970-01-01T00:00:00.000Z", "label":"a", "harness":"claude",
                "permission":"read-only", "apiBillingAllowed":false, "cwd":"/repo",
                "sandbox":{"kind":"docker","image":"hbridge-agent","network":{"restricted":true}}
            })
        );
        let billing = |spec: Value| record(spec)["apiBillingAllowed"].clone();
        assert_eq!(billing(json!({"allowApiKeys":true})), true);
        assert_eq!(billing(json!({"requireSubscription":false})), true);
        assert_eq!(
            billing(json!({"allowApiKeys":true,"requireSubscription":true})),
            false
        );
        let network =
            |options: Value| record(json!({"sandbox":options}))["sandbox"]["network"].clone();
        assert_eq!(
            network(json!({"kind":"docker","network":"bridge"})),
            json!({"restricted":false,"mode":"bridge"})
        );
        assert_eq!(
            network(json!({"kind":"docker","dockerArgs":["--network","private-name"]})),
            json!({"restricted":false})
        );
        assert_eq!(record(json!({"model":"opus"}))["model"], "opus");
        // The caller left the choice to the provider.
        assert!(record(json!({"model":""})).get("model").is_none());
        let host = record(json!({"sandbox":false}));
        assert_eq!(host["sandbox"], json!({"kind":"host"}));
        assert_eq!(
            host["cwd"],
            std::env::current_dir().unwrap().to_string_lossy().as_ref()
        );
    }

    #[test]
    fn invalid_options_are_left_out() {
        let rejected = json!({
            "harness":"MARKER", "prompt":"MARKER", "label":"MARKER MARKER", "model":["MARKER"], "cwd":7,
            "permission":"MARKER", "allowApiKeys":"MARKER", "sandbox":{"kind":"docker","home":"/MARKER"},
            "MARKER":"MARKER"
        });
        let record = Value::from(requested(&effective_options(&rejected), UNIX_EPOCH));
        assert_eq!(
            record,
            json!({"version":1,"startedAt":"1970-01-01T00:00:00.000Z"})
        );
        let record = requested(&effective_options(&Value::Null), UNIX_EPOCH);
        assert!(!record.contains_key("harness"), "{record:?}");
    }

    #[test]
    fn records_stay_below_the_line_limit() {
        let long = "\u{1}".repeat(20_000);
        let spec = json!({
            "harness":"claude", "model":long, "cwd":format!("/{long}"), "label":"x".repeat(64),
            "sandbox":{"kind":"docker","image":long,"home":"h".repeat(20_000),"network":long}
        });
        let result = json!({"sessionId":long,"durationMs":1,"exitCode":null,"text":long});
        let record = finished(requested(&effective_options(&spec), UNIX_EPOCH), &result);
        assert!(record["model"].as_str().unwrap().ends_with('…'));
        assert!(record.to_string().len() < MAX_RECORD_BYTES);
        assert!(record.get("sessionId").is_none());
        assert!(record.get("exitCode").is_none());
    }
}

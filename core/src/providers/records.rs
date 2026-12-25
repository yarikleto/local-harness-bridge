//! Reading provider records and building normalized events, as far as providers have it in common.
use super::Outcome;
use crate::problem::{ErrorKind, Problem};
use serde_json::{Value, json};

pub(super) fn text(value: &Value) -> Option<&str> {
    value.as_str()
}

pub(super) fn number(value: &Value) -> Option<f64> {
    value.as_f64().filter(|value| value.is_finite())
}

pub(super) fn copy_field(target: &mut Value, name: &str, value: Option<&Value>) {
    if let Some(value) = value {
        target[name] = value.clone();
    }
}

pub(super) fn copy_string(target: &mut Value, name: &str, value: &Value) {
    if value.is_string() {
        target[name] = value.clone();
    }
}

pub(super) fn copy_number(target: &mut Value, name: &str, value: &Value) {
    if number(value).is_some() {
        target[name] = value.clone();
    }
}

/// The output of a tool as text. Blocks without text keep their JSON.
pub(super) fn content(value: Option<&Value>) -> String {
    match value {
        None => String::new(),
        Some(Value::String(value)) => value.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .map(|block| {
                text(&block["text"])
                    .map(str::to_owned)
                    .unwrap_or_else(|| block.to_string())
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Some(value) => value.to_string(),
    }
}

pub(super) fn unknown_event(raw: &Value) -> Value {
    json!({"type":"unknown", "raw":raw})
}

pub(super) fn error_event(problem: Problem, raw: &Value) -> Value {
    json!({"type":"error", "error":Value::from(problem), "raw":raw})
}

/// How far the provider has come.
#[derive(Clone, Default)]
pub(super) enum State {
    #[default]
    Incomplete,
    Success,
    Failure(Problem),
}

/// What every reader collects for the result.
#[derive(Default)]
pub(super) struct Progress {
    pub state: State,
    pub session_id: Option<String>,
    pub usage: Option<Value>,
    /// The latest error, which counts only if the provider reports no result.
    pub last_error: Option<Problem>,
}

impl Progress {
    /// Fails the run because of a final record without its required `field`.
    pub fn malformed_result(&mut self, provider: &str, field: &str, raw: &Value) -> Vec<Value> {
        let failure = Problem::new(
            ErrorKind::Agent,
            format!("{provider} reported a malformed terminal {field}"),
        );
        self.state = State::Failure(failure.clone());
        vec![error_event(failure, raw)]
    }

    pub fn outcome(&self, text: &str, structured: Option<Value>) -> Outcome {
        Outcome {
            text: text.to_owned(),
            saw_terminal_event: !matches!(self.state, State::Incomplete),
            session_id: self.session_id.clone(),
            usage: self.usage.clone(),
            structured,
            problem: match &self.state {
                State::Failure(failure) => Some(failure.clone()),
                State::Incomplete => self.last_error.clone(),
                State::Success => None,
            },
        }
    }
}

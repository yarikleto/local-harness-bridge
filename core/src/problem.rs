//! Why a run failed, in the form that every client receives.
use crate::names::named_enum;
use regex::Regex;
use serde_json::{Value, json};
use std::sync::OnceLock;

named_enum! {
    /// Callers match on these names, and SDKs list them in their types.
    pub enum ErrorKind {
        Auth = "auth",
        /// The provider was about to bill an API key while a subscription was required.
        Billing = "billing",
        RateLimit = "rate_limit",
        Timeout = "timeout",
        Aborted = "aborted",
        Spawn = "spawn",
        InvalidSpec = "invalid_spec",
        Schema = "schema",
        /// Undelivered events exceeded their limit.
        EventOverflow = "event_overflow",
        Agent = "agent",
    }
}

/// The `error` of a result or of an event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    pub kind: ErrorKind,
    pub message: String,
}

impl Problem {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    /// Recognizes a missing login or an exhausted limit by the wording that providers share.
    pub fn recognize(message: &str) -> Option<Self> {
        static AUTH: OnceLock<Regex> = OnceLock::new();
        static RATE: OnceLock<Regex> = OnceLock::new();
        let message = message.trim();
        if message.is_empty() {
            return None;
        }
        if AUTH.get_or_init(|| Regex::new(r"(?i)not logged in|log ?in again|unauthori[sz]ed|\b401\b|authenticat|oauth|invalid api key|token (?:has )?expired").unwrap()).is_match(message) {
            return Some(Self::new(ErrorKind::Auth, message));
        }
        if RATE
            .get_or_init(|| {
                Regex::new(r"(?i)rate.?limit|\b429\b|usage limit|quota|too many requests").unwrap()
            })
            .is_match(message)
        {
            return Some(Self::new(ErrorKind::RateLimit, message));
        }
        None
    }

    /// A failure that the provider described only in words.
    pub fn reported(message: &str) -> Self {
        Self::recognize(message).unwrap_or_else(|| Self::new(ErrorKind::Agent, message))
    }

    /// Reads the `error` of a result or event that this core produced.
    pub fn from_json(error: &Value) -> Option<Self> {
        let kind = ErrorKind::parse(error["kind"].as_str()?)?;
        Some(Self::new(kind, error["message"].as_str()?))
    }
}

impl From<Problem> for Value {
    fn from(problem: Problem) -> Self {
        json!({"kind":problem.kind.as_str(), "message":problem.message})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn problems_survive_the_conversion_to_json() {
        for (kind, name) in ErrorKind::ALL.iter().zip(ErrorKind::NAMES) {
            let problem = Problem::new(*kind, "why");
            let error = Value::from(problem.clone());
            assert_eq!(error, json!({"kind":name, "message":"why"}));
            assert_eq!(Problem::from_json(&error), Some(problem));
        }
        assert_eq!(Problem::from_json(&Value::Null), None);
    }
}

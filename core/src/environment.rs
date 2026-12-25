//! Which environment variables reach a provider, on the host or inside its container.
use crate::git_protection::REDIRECT_VARS;
use crate::providers::Provider;
use crate::run_spec::{ApiKeys, Task};
use regex::Regex;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::OnceLock;

/// Tells a program that an agent, whichever it is, started it.
const AGENT_VARIABLE: &str = "AI_AGENT";

/// Credentials and endpoints of all providers. A run loses every one of them, because its agent could start another.
pub(crate) fn api_key_variables() -> impl Iterator<Item = &'static str> {
    Provider::all().flat_map(|provider| provider.key_variables.iter().copied())
}

fn is_api_key(name: &str) -> bool {
    api_key_variables().any(|key| key == name)
}

/// Long-lived subscription tokens, which are credentials that runs need.
fn is_setup_token(name: &str) -> bool {
    Provider::all()
        .filter_map(|provider| provider.login.setup_token.as_ref())
        .any(|token| token.variable == name)
}

/// Whether the variable comes from a parent Git hook or agent session, and would redirect or confuse the child.
fn belongs_to_parent_session(name: &str) -> bool {
    REDIRECT_VARS.contains(&name)
        || name == AGENT_VARIABLE
        || Provider::all().any(|provider| provider.session_variables.contain(name))
}

/// Environment for a child process: the caller's variables without provider keys, unrelated credentials,
/// or parent-session state, plus the run's `explicit` variables.
pub fn build_child_env(
    parent: HashMap<String, String>,
    explicit: &BTreeMap<String, String>,
    api_keys: ApiKeys,
) -> HashMap<String, String> {
    let mut env: HashMap<String, String> = parent
        .into_iter()
        .filter(|(name, value)| inherits(name, value, api_keys))
        .collect();
    env.extend(permitted(explicit, api_keys));
    env
}

fn inherits(name: &str, value: &str, api_keys: ApiKeys) -> bool {
    if is_setup_token(name) {
        return true;
    }
    if is_api_key(name) {
        return api_keys == ApiKeys::Allowed;
    }
    !belongs_to_parent_session(name) && !holds_credential(name, value)
}

/// Recognizes credentials by conventional names and by passwords embedded in URLs. Proxy settings are
/// kept because the provider may be unreachable without them.
fn holds_credential(name: &str, value: &str) -> bool {
    static NAME: OnceLock<Regex> = OnceLock::new();
    static URL_PASSWORD: OnceLock<Regex> = OnceLock::new();
    let name = name.to_ascii_uppercase();
    if name.ends_with("_PROXY") {
        return false;
    }
    NAME.get_or_init(|| {
        Regex::new(
            r"(^|_)(TOKEN|SECRET|SECRETS|PASSWORD|PASSWD|PASSPHRASE|CREDENTIAL|CREDENTIALS|APIKEY|PAT)(_|$)|(^|_)(API|ACCESS|PRIVATE|SECRET|ENCRYPTION|SIGNING)_KEY(_|$)|_(KEY|AUTH|PASS|PWD|DSN)$|PASSWORD$",
        )
        .unwrap()
    })
    .is_match(&name)
        || URL_PASSWORD
            .get_or_init(|| Regex::new(r"^[A-Za-z][A-Za-z0-9+.-]*://[^/\s:@]*:[^/\s@]+@").unwrap())
            .is_match(value)
}

/// The run's own variables, without provider keys unless API billing is allowed.
fn permitted(explicit: &BTreeMap<String, String>, api_keys: ApiKeys) -> BTreeMap<String, String> {
    let mut permitted = explicit.clone();
    if api_keys == ApiKeys::Removed {
        permitted.retain(|name, _| !is_api_key(name));
    }
    permitted
}

/// Variables passed into a container. Only names appear in process arguments, never values.
#[derive(Default)]
pub struct ContainerEnv {
    pub(crate) explicit: BTreeMap<String, String>,
    /// Names whose values the Docker client copies from hbridge's own environment.
    pub(crate) inherited: BTreeSet<String>,
}

impl ContainerEnv {
    pub fn new(task: &Task, parent: &HashMap<String, String>) -> Self {
        let api_keys = task.billing.api_keys;
        let explicit = permitted(&task.env, api_keys);
        let mut candidates = Vec::new();
        if let Some(token) = &task.provider.login.setup_token {
            candidates.push(token.variable);
        }
        if api_keys == ApiKeys::Allowed {
            candidates.extend(api_key_variables());
        }
        let inherited = candidates
            .into_iter()
            .filter(|name| parent.contains_key(*name) && !explicit.contains_key(*name))
            .map(str::to_owned)
            .collect();
        Self {
            explicit,
            inherited,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run_spec::testing;
    use serde_json::{Value, json};

    fn child_env(parent: HashMap<String, String>, spec: Value) -> HashMap<String, String> {
        let task = testing::spec(spec).task;
        build_child_env(parent, &task.env, task.billing.api_keys)
    }

    fn parent(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn sanitizing_keeps_the_subscription_token_and_explicit_extras() {
        let env = child_env(
            parent(&[
                ("OPENAI_API_KEY", "secret"),
                ("GIT_DIR", "other"),
                ("CLAUDE_CODE_PARENT", "nested"),
                ("CLAUDE_CODE_OAUTH_TOKEN", "subscription"),
            ]),
            json!({"env":{"OPENAI_API_KEY":"also-secret","CUSTOM":"explicit"}}),
        );
        assert_eq!(
            env,
            parent(&[
                ("CLAUDE_CODE_OAUTH_TOKEN", "subscription"),
                ("CUSTOM", "explicit")
            ])
        );
    }

    #[test]
    fn a_parent_git_hook_or_agent_does_not_steer_the_child() {
        let steering = REDIRECT_VARS.into_iter().chain([AGENT_VARIABLE]);
        let caller: Vec<_> = steering.map(|name| (name, "parent")).collect();
        assert_eq!(child_env(parent(&caller), json!({})), HashMap::new());
    }

    #[test]
    fn unrelated_credentials_are_dropped_unless_passed_explicitly() {
        let secrets = [
            ("AWS_SECRET_ACCESS_KEY", "x"),
            ("AWS_ACCESS_KEY_ID", "x"),
            ("AWS_SESSION_TOKEN", "x"),
            ("GITHUB_TOKEN", "x"),
            ("GH_PAT", "x"),
            ("npm_config__auth", "x"),
            ("STRIPE_KEY", "x"),
            ("PGPASSWORD", "x"),
            ("DB_PASSWORD", "x"),
            ("SENTRY_DSN", "x"),
            ("DATABASE_URL", "postgres://user:pass@db/app"),
        ];
        let kept = [
            ("PATH", "/bin"),
            ("SSH_AUTH_SOCK", "/tmp/agent"),
            ("XDG_SESSION_ID", "1"),
            ("HTTPS_PROXY", "http://user:pass@proxy:8080"),
            ("PWD", "/work"),
            ("HOMEPAGE", "https://example.com/a:b@c"),
            ("PGPASSWORD_FILE", "ok"),
        ];
        let everything: Vec<_> = secrets.iter().chain(&kept).copied().collect();
        assert_eq!(
            child_env(parent(&everything), json!({"allowApiKeys":true})),
            parent(&kept)
        );
        let env = child_env(
            parent(&[("GITHUB_TOKEN", "inherited")]),
            json!({"env":{"GITHUB_TOKEN":"chosen"}}),
        );
        assert_eq!(env["GITHUB_TOKEN"], "chosen");
    }

    #[test]
    fn containers_receive_only_explicit_and_provider_variables() {
        let caller = parent(&[
            ("PATH", "/bin"),
            ("CLAUDE_CODE_OAUTH_TOKEN", "token"),
            ("ANTHROPIC_API_KEY", "key"),
        ]);
        let spec = json!({"harness":"claude","env":{"PATH":"/opt","ANTHROPIC_API_KEY":"mine"}});
        let env = ContainerEnv::new(&testing::spec(spec.clone()).task, &caller);
        assert_eq!(
            env.explicit,
            BTreeMap::from([("PATH".into(), "/opt".into())])
        );
        assert_eq!(
            env.inherited,
            BTreeSet::from(["CLAUDE_CODE_OAUTH_TOKEN".into()])
        );
        let mut paid = spec.clone();
        paid["allowApiKeys"] = json!(true);
        assert_eq!(
            ContainerEnv::new(&testing::spec(paid).task, &caller).explicit["ANTHROPIC_API_KEY"],
            "mine"
        );
    }
}

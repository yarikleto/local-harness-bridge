//! Login status queries inside a run's own container, while its supervisor waits for the prompt.
use crate::providers::Provider;
use crate::sandbox;

const LOGIN_STATUS: &str = include_str!("../docker/login-status.sh");

/// Where the supervisor leaves the provider's environment for the query, until the prompt arrives.
pub(crate) const ENVIRONMENT_FILE: &str = "/run/hbridge/environment";
/// Keeps that file in the container's own memory. It can hold credentials, and a killed container would leave
/// it behind in a directory that the caller mounts, such as `/tmp`. The size exceeds any environment that
/// Linux lets a process start with.
pub(crate) const ENVIRONMENT_MOUNT: &str = "--tmpfs=/run/hbridge:size=16m,mode=1777";

/// Docker arguments that query `provider` as the one in `container` would see its login, except for
/// the variables in `unset`. The query runs outside the workspace, whose files must not influence it.
pub(crate) fn query_args(container: &str, provider: &Provider, unset: &[&str]) -> Vec<String> {
    let mut args = [
        "exec",
        container,
        "env",
        "-i",
        "sh",
        "-c",
        LOGIN_STATUS,
        "hbridge",
    ]
    .map(str::to_owned)
    .to_vec();
    args.push(ENVIRONMENT_FILE.into());
    args.push(sandbox::CONTAINER_HOME.into());
    args.extend(sandbox::without_api_keys());
    for name in unset {
        args.extend(["-u".into(), (*name).to_owned()]);
    }
    args.push(provider.executable.into());
    args.extend(provider.login.status_args.iter().map(|arg| (*arg).into()));
    args
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run_spec::Harness;

    #[test]
    fn queries_drop_provider_keys_and_requested_variables() {
        let args = query_args(
            "hbridge-claude-1",
            Harness::Claude.provider(),
            &["CLAUDE_CODE_OAUTH_TOKEN"],
        );
        assert_eq!(args[..2], ["exec", "hbridge-claude-1"]);
        for name in ["ANTHROPIC_API_KEY", "CLAUDE_CODE_OAUTH_TOKEN"] {
            assert!(args.windows(2).any(|pair| pair == ["-u", name]), "{args:?}");
        }
        assert!(args.ends_with(&["claude", "auth", "status", "--json"].map(str::to_owned)));
    }
}

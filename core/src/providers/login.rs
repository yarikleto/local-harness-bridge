//! How a provider signs in, and what its answer to a status query means.
use super::Provider;
use crate::homes::SHARED_HOME;
use crate::problem::Problem;
use crate::run_spec::Placement;
use crate::sandbox::DEFAULT_IMAGE;
use std::collections::HashMap;

#[derive(Debug)]
pub struct Login {
    /// Arguments that sign in on the host.
    pub host_args: &'static [&'static str],
    /// Arguments that sign in from a container, where the provider can neither open a browser nor be reached by one.
    pub container_args: &'static [&'static str],
    /// Arguments that ask which login a run would use.
    pub status_args: &'static [&'static str],
    /// Explains a status that does not show a login to the subscription.
    pub status_problem: fn(&LoginStatus, &SignIn) -> Option<Problem>,
    /// Finds variables that would bill something else although the status shows the subscription.
    pub environment_problem: fn(&HashMap<String, String>) -> Option<Problem>,
    pub setup_token: Option<SetupToken>,
}

/// A long-lived subscription token in a variable. The status shows a token without telling whether it belongs to the
/// subscription, so the login is accepted only if the token came from this variable: a second query without the
/// variable must then not show one.
#[derive(Debug)]
pub struct SetupToken {
    pub variable: &'static str,
    /// Whether the status shows a token.
    pub is_shown: fn(&LoginStatus) -> bool,
    /// Whether the status is a valid answer that shows no token.
    pub is_absent: fn(&LoginStatus) -> bool,
}

/// The output of the provider's status command.
pub struct LoginStatus {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl LoginStatus {
    /// Everything the provider printed, for its messages.
    pub(super) fn text(&self) -> String {
        let text = format!("{}\n{}", self.stdout, self.stderr);
        text.trim().to_owned()
    }
}

/// How the user signs in where a run looks for its login.
pub struct SignIn {
    pub command: String,
    /// What to do about a missing login. Projects have separate homes, so a login made earlier may be elsewhere.
    pub advice: String,
}

impl Provider {
    pub fn sign_in(&self, placement: &Placement) -> SignIn {
        let command = self.login_command(placement);
        let advice = match placement.home() {
            Some(home) if home.name() != SHARED_HOME => format!(
                "run `{command}`, or reuse the shared login with `--home {SHARED_HOME}` (sandbox.home \"{SHARED_HOME}\")"
            ),
            _ => format!("run `{command}`"),
        };
        SignIn { command, advice }
    }

    fn login_command(&self, placement: &Placement) -> String {
        let container = match placement {
            Placement::Host => {
                return format!("{} {}", self.executable, self.login.host_args.join(" "));
            }
            Placement::Docker(container) => container,
        };
        let home = container.home.name();
        let mut command = format!("hbridge docker login {} --home {home}", self.name);
        let image = &container.options.image;
        if image != DEFAULT_IMAGE {
            command.push_str(&format!(" --image {image}"));
        }
        command
    }

    /// Explains why runs with this placement would not use the subscription.
    pub fn login_problem(&self, placement: &Placement, status: &LoginStatus) -> Option<Problem> {
        (self.login.status_problem)(status, &self.sign_in(placement))
    }
}

#[cfg(test)]
mod tests {
    use crate::providers::testing::login_problem;
    use serde_json::{Value, json};

    #[test]
    fn login_problems_name_the_command_for_the_home_in_use() {
        let logged_out = |harness: &str, sandbox: Value| -> String {
            let spec = json!({"harness":harness,"sandbox":sandbox});
            let problem = login_problem(&spec, 1, r#"{"loggedIn":false}"#, "Not logged in");
            problem.unwrap().message
        };
        for harness in ["claude", "codex"] {
            let project = logged_out(harness, json!({"kind":"docker","home":"app-1"}));
            let command = format!("run `hbridge docker login {harness} --home app-1`");
            assert!(
                project.contains(&command) && project.contains("`--home default`"),
                "{project}"
            );
            let shared = logged_out(harness, json!({"kind":"docker","home":"default"}));
            assert!(
                shared.contains(&format!("login {harness} --home default`"))
                    && !shared.contains("reuse"),
                "{shared}"
            );
        }
        let custom = logged_out(
            "claude",
            json!({"kind":"docker","home":"app-1","image":"mine:2"}),
        );
        assert!(
            custom.contains("claude --home app-1 --image mine:2`"),
            "{custom}"
        );
        assert!(logged_out("claude", json!(false)).ends_with("run `claude auth login`"));
        assert!(logged_out("codex", json!(false)).ends_with("run `codex login`"));
    }
}

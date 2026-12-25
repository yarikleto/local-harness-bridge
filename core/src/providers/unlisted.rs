//! An agent that exists only in tests and that no request can name. The core runs it like the others, which shows
//! that a module like this one and its entry in the registry are all that a new agent needs.
use super::records::{Progress, State, copy_string, text, unknown_event};
use super::{
    Invocation, Login, LoginStatus, Outcome, Provider, RecordReader, RequiredOptions,
    SessionVariables, SetupToken, SignIn, StateDirectory, chosen,
};
use crate::problem::{ErrorKind, Problem};
use crate::run_spec::{Placement, Task};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path;

/// Behaves as described below. `ACME_LOGIN` is the login it has without a token.
pub static PROGRAM: &str = r#"#!/bin/sh
if [ "$1" = whoami ]; then
  if [ -n "$ACME_TOKEN" ]; then echo token; else echo "${ACME_LOGIN:-nobody}"; fi
  exit
fi
prompt=$(cat)
case $prompt in
reject) echo "acme: bad option" >&2; exit 2 ;;
esac
echo '{"kind":"hello","session":"s-1"}'
echo '{"kind":"weather"}'
printf '{"kind":"answer","text":"%s for %s"}\n' "$*" "$prompt"
"#;

pub static PROVIDER: Provider = Provider {
    name: "acme",
    executable: "acme-agent",
    bin_variable: "HBRIDGE_ACME_BIN",
    state: StateDirectory {
        variable: "ACME_HOME",
        name: ".acme",
    },
    key_variables: &["ACME_API_KEY"],
    session_variables: SessionVariables {
        names: &["ACME_SESSION"],
        prefixes: &[],
    },
    login: Login {
        host_args: &["sign-in"],
        container_args: &["sign-in", "--code"],
        status_args: &["whoami"],
        status_problem,
        environment_problem: |_| None,
        setup_token: Some(SetupToken {
            variable: "ACME_TOKEN",
            is_shown: |status| status.text() == "token",
            is_absent: |status| status.text() == "nobody",
        }),
    },
    required_options: &[RequiredOptions {
        help_args: &["--help"],
        options: &["--model"],
    }],
    billing_options: &["--key-file"],
    prepare,
    reader: |_| Box::new(Reader::default()),
    missing_session: "unknown session",
    stderr_problem: |stderr| {
        let rejected = stderr.contains("bad option");
        rejected.then(|| Problem::new(ErrorKind::InvalidSpec, stderr.trim()))
    },
};

fn prepare(task: &Task, _placement: &Placement, _scratch: &Path) -> Result<Invocation, String> {
    let mut args = task.extra_args.clone();
    if let Some(model) = chosen(&task.model) {
        args.push(format!("--model={model}"));
    }
    Ok(Invocation {
        args,
        env: HashMap::new(),
        prompt: task.prompt.clone(),
    })
}

fn status_problem(status: &LoginStatus, sign_in: &SignIn) -> Option<Problem> {
    match status.text().as_str() {
        "subscription" => None,
        "key" => Some(Problem::new(ErrorKind::Billing, "acme would bill a key")),
        login => Some(Problem::new(
            ErrorKind::Auth,
            format!("acme knows {login}; {}", sign_in.advice),
        )),
    }
}

#[derive(Default)]
struct Reader {
    progress: Progress,
    answer: String,
}

impl RecordReader for Reader {
    fn read(&mut self, raw: &Value) -> Vec<Value> {
        match text(&raw["kind"]).unwrap_or("") {
            "hello" => {
                self.progress.session_id = text(&raw["session"]).map(str::to_owned);
                let mut event = json!({"type":"start", "harness":PROVIDER.name, "raw":raw});
                copy_string(&mut event, "sessionId", &raw["session"]);
                vec![event]
            }
            "answer" => {
                let Some(answer) = text(&raw["text"]) else {
                    return self.progress.malformed_result(PROVIDER.name, "text", raw);
                };
                self.answer = answer.to_owned();
                self.progress.state = State::Success;
                vec![json!({"type":"text", "text":answer, "raw":raw})]
            }
            _ => vec![unknown_event(raw)],
        }
    }

    fn outcome(&self) -> Outcome {
        self.progress.outcome(&self.answer, None)
    }
}

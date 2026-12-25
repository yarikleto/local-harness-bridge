//! Runs an agent that the protocol does not know, so nothing here can depend on the name of a real one.
#![cfg(unix)]
use super::*;
use crate::providers::unlisted::{PROGRAM, PROVIDER};
use crate::run_spec::{Permission, testing};
use std::os::unix::fs::PermissionsExt;

/// A run on the host whose environment selects the agent's program.
struct Fixture {
    _directory: tempfile::TempDir,
    program: String,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let program = directory.path().join("agent");
        std::fs::write(&program, PROGRAM).unwrap();
        std::fs::set_permissions(&program, PermissionsExt::from_mode(0o755)).unwrap();
        Self {
            program: program.to_string_lossy().into_owned(),
            _directory: directory,
        }
    }

    async fn run(&self, mut spec: Value) -> (Value, Vec<Value>) {
        spec["sandbox"] = false.into();
        spec["env"][PROVIDER.bin_variable] = json!(self.program);
        let mut spec = testing::spec(spec);
        spec.task.provider = &PROVIDER;
        let scratch = tempfile::tempdir().unwrap();
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let events = Some(EventSender {
            sender,
            pending_bytes: Arc::default(),
            limit: usize::MAX,
        });
        let control = Control {
            cancel: &CancellationToken::new(),
            deadline: None,
        };
        let mut leftovers = Leftovers::default();
        let result = execute_inner(spec, scratch.path(), &events, &control, &mut leftovers).await;
        drop(events);
        let mut received = Vec::new();
        while let Some((event, _)) = receiver.recv().await {
            received.push(event);
        }
        (result, received)
    }

    async fn error(&self, spec: Value) -> Problem {
        let (result, _) = self.run(spec).await;
        Problem::from_json(&result["error"]).unwrap_or_else(|| panic!("no error in {result}"))
    }
}

#[tokio::test]
async fn an_unlisted_provider_runs_with_its_own_login_arguments_and_records() {
    let agent = Fixture::new();
    // The token is accepted only after a second query without it.
    for env in [
        json!({"ACME_LOGIN":"subscription"}),
        json!({"ACME_TOKEN":"t"}),
    ] {
        let (result, events) = agent
            .run(json!({"prompt":"tea","model":"small","extraArgs":["--key-files"],"env":env}))
            .await;
        assert_eq!(result["ok"], true, "{result}");
        assert_eq!(result["harness"], "acme");
        assert_eq!(result["sessionId"], "s-1");
        assert_eq!(result["text"], "--key-files --model=small for tea");
        let types: Vec<_> = events.iter().map(|event| event["type"].clone()).collect();
        assert_eq!(types, ["start", "unknown", "text"]);
    }
}

#[tokio::test]
async fn an_unlisted_provider_fails_under_the_rules_for_all_providers() {
    let agent = Fixture::new();
    let logged_out = agent.error(json!({"prompt":"tea"})).await;
    assert_eq!(logged_out.kind, ErrorKind::Auth);
    assert_eq!(
        logged_out.message,
        "acme knows nobody; run `acme-agent sign-in`"
    );
    let billed = json!({"prompt":"tea","env":{"ACME_LOGIN":"key"}});
    assert_eq!(agent.error(billed).await.kind, ErrorKind::Billing);
    // Without the token another one is still in use, whose subscription is unknown.
    let unproven = json!({"prompt":"tea","env":{"ACME_LOGIN":"token","ACME_TOKEN":"t"}});
    assert_eq!(agent.error(unproven).await.kind, ErrorKind::Auth);
    let changed = json!({"prompt":"tea","extraArgs":["--key-file=x"]});
    let changed = agent.error(changed).await;
    assert_eq!(changed.kind, ErrorKind::InvalidSpec);
    assert!(changed.message.contains("\"--key-file=x\""), "{changed:?}");
    let rejected = json!({"prompt":"reject","requireSubscription":false});
    let rejected = agent.error(rejected).await;
    assert_eq!(
        rejected,
        Problem::new(ErrorKind::InvalidSpec, "acme: bad option")
    );
}

#[tokio::test]
async fn an_unlisted_provider_gets_containers_of_its_own() {
    let sandbox = json!({"kind":"docker","home":"app-1"});
    let mut task = testing::spec(json!({"prompt":"tea","sandbox":sandbox})).task;
    task.provider = &PROVIDER;
    assert_eq!(task.permission, Permission::ReadOnly);
    let caller = HashMap::from([("ACME_TOKEN".to_owned(), "t".to_owned())]);
    let scratch = tempfile::tempdir().unwrap();
    let args = ["--model=small".to_owned()];
    let plan = sandbox::plan_launch(
        task.provider,
        &testing::container(sandbox.clone()),
        sandbox::ContainerCommand::Provider {
            task: &task,
            args: &args,
            prompt_bytes: 3,
            scratch: scratch.path(),
            existing_repositories: &[],
        },
        &ContainerEnv::new(&task, &caller),
    )
    .await
    .unwrap();
    assert!(plan.name.starts_with("hbridge-acme-"), "{}", plan.name);
    let created = &plan.create_args;
    assert!(created.contains(&"hbridge.harness=acme".to_owned()));
    assert!(created.windows(2).any(|pair| pair == ["-e", "ACME_TOKEN"]));
    assert!(created.ends_with(&["acme-agent".to_owned(), args[0].clone()]));
    let query = container_login::query_args(&plan.name, task.provider, &["ACME_TOKEN"]);
    assert!(query.ends_with(&["-u", "ACME_TOKEN", "acme-agent", "whoami"].map(str::to_owned)));
    let sign_in = task.provider.sign_in(&testing::placement(sandbox));
    assert_eq!(sign_in.command, "hbridge docker login acme --home app-1");
}

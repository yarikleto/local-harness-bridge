//! `sandbox.blockedNetworks` as callers see it: spec validation, configuration profiles, and the CLI flag.
use local_harness_bridge_core::run_spec::RunSpec;
use serde_json::{Value, json};
use std::process::{Command, Output, Stdio};

fn validate_spec(spec: &Value) -> Result<(), String> {
    RunSpec::decode(spec).map(drop)
}

fn docker_spec(options: Value) -> Value {
    let mut spec = json!({"harness":"claude","prompt":"hi","sandbox":{"kind":"docker"}});
    for (name, value) in options.as_object().unwrap() {
        spec["sandbox"][name] = value.clone();
    }
    spec
}

#[test]
fn ranges_are_rejected_when_an_explicit_network_would_ignore_them() {
    let blocked = json!(["203.0.113.0/24", "2001:db8::7"]);
    assert_eq!(
        validate_spec(&docker_spec(json!({"blockedNetworks":blocked}))),
        Ok(())
    );
    for chosen in [
        json!({"network":"bridge"}),
        json!({"network":"none"}),
        json!({"dockerArgs":["--network", "none"]}),
        json!({"dockerArgs":["--net=none"]}),
    ] {
        let mut options = chosen.clone();
        options["blockedNetworks"] = blocked.clone();
        let problem = validate_spec(&docker_spec(options)).unwrap_err();
        assert!(problem.contains("no effect"), "{chosen}: {problem}");
        let mut options = chosen.clone();
        options["blockedNetworks"] = json!([]);
        assert_eq!(validate_spec(&docker_spec(options)), Ok(()), "{chosen}");
    }
}

/// Runs the CLI with `sandbox` as the user's configured default. Every case here fails before Docker is needed.
fn hbridge(sandbox: Value, args: &[&str]) -> Output {
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join("hbridge");
    std::fs::create_dir(&config).unwrap();
    let defaults = json!({"defaults":{"harness":"claude","sandbox":sandbox}});
    std::fs::write(config.join("config.json"), defaults.to_string()).unwrap();
    Command::new(env!("CARGO_BIN_EXE_hbridge"))
        .args(["run", "--format", "json"])
        .args(args)
        .env("XDG_CONFIG_HOME", root.path())
        .env_remove("HBRIDGE_CONFIG")
        // Without a Docker client on PATH, a missed validation cannot start a container.
        .env("PATH", root.path())
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn assert_refused(output: &Output, reason: &str) {
    let text = [output.stdout.as_slice(), &output.stderr].concat();
    let text = String::from_utf8_lossy(&text);
    assert_eq!(output.status.code(), Some(2), "{text}");
    assert!(text.contains(reason), "expected {reason:?} in {text}");
}

#[test]
fn the_flag_adds_to_the_configured_ranges() {
    let full = vec!["203.0.113.7"; 1024];
    let configured = json!({"kind":"docker","blockedNetworks":full});
    let flags = [
        "--block-network",
        "198.51.100.7",
        "--block-network",
        "2001:db8::/32",
        "hi",
    ];
    assert_refused(&hbridge(configured, &flags), "1026 entries");
}

#[test]
fn unusable_ranges_are_refused_wherever_they_come_from() {
    let docker = json!({"kind":"docker"});
    let flag = ["--block-network", "example.com", "hi"];
    assert_refused(&hbridge(docker, &flag), "\\\"example.com\\\" is not an IP");
    let configured = json!({"kind":"docker","blockedNetworks":["203.0.113.7/24"]});
    assert_refused(&hbridge(configured, &["hi"]), "use 203.0.113.0/24");
    let flag = ["--block-network", "203.0.113.7", "hi"];
    let open = json!({"kind":"docker","network":"bridge"});
    assert_refused(&hbridge(open, &flag), "no effect");
    assert_refused(&hbridge(json!(false), &flag), "Docker runs only");
    let local = ["--local", "--block-network", "203.0.113.7", "hi"];
    assert_refused(&hbridge(json!(false), &local), "cannot be used with");
    let spec = ["--spec", "-", "--block-network", "203.0.113.7"];
    assert_refused(&hbridge(json!(false), &spec), "cannot be combined");
}

//! Default bounds on a run's time, memory, and CPU, and how a caller changes or removes them.
//! `0` always means no limit: `timeoutMs: 0`, `sandbox.cpus: 0`, and `sandbox.memory: "0"`.
use crate::container_events;
use crate::problem::{ErrorKind, Problem};
use serde_json::{Number, Value};
use std::time::Duration;
use tokio::time::Instant;

/// Long enough for real coding tasks, short enough that a stuck agent does not hold a server slot
/// or spend subscription quota indefinitely.
pub const DEFAULT_RUN_TIME: Duration = Duration::from_secs(60 * 60);
/// The largest accepted `timeoutMs`, in milliseconds: the range of a signed 32-bit timer.
const MAX_TIMEOUT_MS: f64 = 2_147_483_647.0;
/// Docker size. Leaves room for a provider plus an ordinary build or test suite.
const DEFAULT_MEMORY: &str = "4g";
/// CPUs' worth of time. A provider mostly waits for its model; this covers the tools it starts.
const DEFAULT_CPUS: f64 = 2.0;
/// The smallest CPU share that Docker accepts. A smaller one could round to 0, which means no limit.
const MIN_CPUS: f64 = 0.01;
/// Microseconds in one scheduler period, the same value that `docker --cpus` uses.
const CPU_PERIOD_US: f64 = 100_000.0;
/// 128 + SIGKILL, reported by the container when the kernel or Docker kills its main process.
const KILLED: i32 = 137;

/// How long a run may take.
#[derive(Clone, Debug, Default)]
pub enum TimeLimit {
    #[default]
    Default,
    Unlimited,
    After {
        time: Duration,
        /// Milliseconds as the caller wrote them, for messages.
        requested: Number,
    },
}

/// When something must end, and the problem to report then.
#[derive(Clone, Debug)]
pub(crate) struct Deadline {
    pub at: Instant,
    pub problem: Problem,
}

impl TimeLimit {
    pub(crate) fn decode(value: &Value) -> Result<Self, String> {
        let time = value
            .as_f64()
            .filter(|ms| (0.0..=MAX_TIMEOUT_MS).contains(ms));
        match (value, time) {
            (Value::Number(_), Some(0.0)) => Ok(Self::Unlimited),
            (Value::Number(requested), Some(ms)) => Ok(Self::After {
                time: Duration::from_secs_f64(ms / 1000.0),
                requested: requested.clone(),
            }),
            _ => {
                Err("timeoutMs must be between 0 and 2147483647, where 0 means no deadline".into())
            }
        }
    }

    /// The deadline of a run that began at `started`, unless the caller turned it off.
    pub(crate) fn deadline(&self, started: Instant) -> Option<Deadline> {
        let (time, message) = match self {
            Self::Unlimited => return None,
            Self::After { time, requested } => (*time, format!("timed out after {requested} ms")),
            Self::Default => (
                DEFAULT_RUN_TIME,
                format!(
                    "timed out after {} minutes, the default limit; set timeoutMs (--timeout) to change it, or to 0 \
                     for no deadline",
                    DEFAULT_RUN_TIME.as_secs() / 60
                ),
            ),
        };
        Some(Deadline {
            at: started + time,
            problem: Problem::new(ErrorKind::Timeout, message),
        })
    }
}

/// Memory and CPU bounds of one container.
#[derive(Clone, Debug, Default)]
pub struct ContainerLimits {
    cpus: Limit<f64>,
    memory: Limit<String>,
}

#[derive(Clone, Debug, Default)]
enum Limit<T> {
    #[default]
    Default,
    Requested(T),
    /// Set in `dockerArgs`, which replaces the flags here: Docker rejects some combinations instead of letting
    /// the last flag win.
    DockerArgs,
}

impl ContainerLimits {
    pub(crate) fn decide(
        cpus: Option<f64>,
        memory: Option<String>,
        docker_args: &[String],
    ) -> Self {
        let sets = |flags: &[&str]| {
            let mut names = docker_args.iter().map(|arg| arg.split('=').next());
            names.any(|name| name.is_some_and(|name| flags.contains(&name)))
        };
        let shorthand = docker_args.iter().any(|arg| arg.starts_with("-m"));
        Self {
            cpus: if sets(&["--cpus", "--cpu-quota", "--cpu-period"]) {
                Limit::DockerArgs
            } else {
                cpus.map_or(Limit::Default, Limit::Requested)
            },
            memory: if shorthand || sets(&["--memory"]) {
                Limit::DockerArgs
            } else {
                memory.map_or(Limit::Default, Limit::Requested)
            },
        }
    }

    /// The CPUs and memory that the caller asked for, if they are more than the defaults. What `dockerArgs` sets is
    /// left out.
    pub(crate) fn above_defaults(&self) -> (Option<f64>, Option<&str>) {
        let exceeds = |requested: f64, default: f64| requested == 0.0 || requested > default;
        let cpus = match self.cpus {
            Limit::Requested(cpus) if exceeds(cpus, DEFAULT_CPUS) => Some(cpus),
            _ => None,
        };
        let memory = match &self.memory {
            Limit::Requested(memory) => Some(memory.as_str()),
            Limit::Default | Limit::DockerArgs => None,
        };
        let default = bytes(DEFAULT_MEMORY).unwrap_or_default();
        let memory = memory.filter(|size| bytes(size).is_some_and(|size| exceeds(size, default)));
        (cpus, memory)
    }

    /// `docker create` flags for the limits that `dockerArgs` leaves to hbridge.
    pub fn flags(&self) -> Vec<String> {
        let mut flags = Vec::new();
        let cpus = match self.cpus {
            Limit::Default => Some(DEFAULT_CPUS),
            Limit::Requested(cpus) => Some(cpus),
            Limit::DockerArgs => None,
        };
        if let Some(cpus) = cpus {
            // `--cpus` fails when it exceeds the machine's CPU count; an equivalent quota does not.
            let quota = (cpus * CPU_PERIOD_US).round() as i64;
            flags.push(format!("--cpu-period={CPU_PERIOD_US}"));
            flags.push(format!("--cpu-quota={quota}"));
        }
        let memory = match &self.memory {
            Limit::Default => Some(DEFAULT_MEMORY),
            Limit::Requested(memory) => Some(memory.as_str()),
            Limit::DockerArgs => None,
        };
        if let Some(memory) = memory {
            // Docker otherwise adds the same amount again as swap.
            flags.push(format!("--memory={memory}"));
            flags.push(format!("--memory-swap={memory}"));
        }
        flags
    }
}

/// Reads a size as Docker does: a number and possibly a unit, such as `512m`, `4g`, or `1.5GiB`.
fn bytes(size: &str) -> Option<f64> {
    let digits = size.trim_end_matches(|c: char| c.is_ascii_alphabetic() || c == ' ');
    let unit = size[digits.len()..].trim_start().to_ascii_lowercase();
    let unit = unit.strip_suffix('b').unwrap_or(&unit);
    let exponent = match unit.strip_suffix('i').unwrap_or(unit) {
        "" => 0,
        "k" => 1,
        "m" => 2,
        "g" => 3,
        "t" => 4,
        "p" => 5,
        _ => return None,
    };
    Some(digits.parse::<f64>().ok()? * 1024_f64.powi(exponent))
}

pub(crate) fn decode_cpus(value: &Value) -> Result<f64, String> {
    value
        .as_f64()
        .filter(|cpus| *cpus == 0.0 || *cpus >= MIN_CPUS)
        .ok_or_else(|| "sandbox.cpus must be at least 0.01, or 0 for no limit".into())
}

/// Explains a container whose main process the kernel killed because memory ran out.
pub(crate) async fn out_of_memory(
    container: &str,
    exit_code: Option<i32>,
    harness: &str,
    limits: &ContainerLimits,
) -> Option<String> {
    if exit_code != Some(KILLED) {
        return None;
    }
    memory_ran_out(container, harness, limits).await
}

/// The same for a process that need not be the main one. `what` is the beginning of the explanation.
pub(crate) async fn memory_ran_out(
    container: &str,
    what: &str,
    limits: &ContainerLimits,
) -> Option<String> {
    let killed = container_events::ran_out_of_memory(container).await;
    killed.then(|| out_of_memory_message(what, limits))
}

fn out_of_memory_message(what: &str, limits: &ContainerLimits) -> String {
    let limit = match &limits.memory {
        Limit::DockerArgs => {
            "dockerArgs sets the container's limit in place of sandbox.memory".to_owned()
        }
        Limit::Requested(memory) => format!("sandbox.memory is \"{memory}\""),
        Limit::Default => format!(
            "the container's default limit is {DEFAULT_MEMORY}; set sandbox.memory to change it"
        ),
    };
    format!("{what} was killed because memory ran out; {limit}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run_spec::testing;
    use serde_json::json;

    fn deadline(spec: Value, started: Instant) -> Option<Deadline> {
        testing::spec(spec).time_limit.deadline(started)
    }

    fn minutes(spec: Value) -> Option<u64> {
        let started = Instant::now();
        deadline(spec, started).map(|deadline| (deadline.at - started).as_secs() / 60)
    }

    fn timeout_message(spec: Value) -> String {
        deadline(spec, Instant::now()).unwrap().problem.message
    }

    fn limits(mut sandbox: Value) -> ContainerLimits {
        sandbox["kind"] = json!("docker");
        testing::container(sandbox).options.limits
    }

    #[test]
    fn runs_stop_after_an_hour_unless_the_caller_chooses() {
        assert_eq!(minutes(json!({})), Some(60));
        assert_eq!(minutes(json!({"timeoutMs":7_200_000})), Some(120));
        assert_eq!(minutes(json!({"timeoutMs":0})), None);
        let message = timeout_message(json!({}));
        for part in ["60 minutes", "default", "timeoutMs", "--timeout", "0"] {
            assert!(message.contains(part), "{message}");
        }
        let chosen = timeout_message(json!({"timeoutMs":1200}));
        assert_eq!(chosen, "timed out after 1200 ms");
    }

    #[test]
    fn only_zero_turns_a_numeric_limit_off() {
        for accepted in [json!(0), json!(0.5), json!(2_147_483_647)] {
            assert!(TimeLimit::decode(&accepted).is_ok(), "{accepted}");
        }
        for rejected in [json!(-1), json!(2_147_483_648_u64), json!("0"), json!(null)] {
            assert!(TimeLimit::decode(&rejected).is_err(), "{rejected}");
        }
        for accepted in [json!(0), json!(0.01), json!(64)] {
            assert!(decode_cpus(&accepted).is_ok(), "{accepted}");
        }
        // 0.000001 CPUs would round to a quota of 0, which is unlimited.
        for rejected in [json!(-1), json!(0.000001), json!("2"), json!(null)] {
            assert!(decode_cpus(&rejected).is_err(), "{rejected}");
        }
    }

    #[test]
    fn containers_are_bounded_unless_the_caller_chooses() {
        let flags = |options: Value| limits(options).flags().join(" ");
        let cpu = "--cpu-period=100000 --cpu-quota=200000";
        let memory = "--memory=4g --memory-swap=4g";
        let defaults = format!("{cpu} {memory}");
        assert_eq!(ContainerLimits::default().flags().join(" "), defaults);
        assert_eq!(flags(json!({})), defaults);
        assert_eq!(flags(json!({"dockerArgs":["--cpuset-cpus=0"]})), defaults);
        assert_eq!(
            flags(json!({"cpus":1.5,"memory":"512m"})),
            "--cpu-period=100000 --cpu-quota=150000 --memory=512m --memory-swap=512m"
        );
        assert_eq!(
            flags(json!({"cpus":0,"memory":"0"})),
            "--cpu-period=100000 --cpu-quota=0 --memory=0 --memory-swap=0"
        );
        for args in [json!(["--memory", "8g"]), json!(["-m=8g"]), json!(["-m8g"])] {
            assert_eq!(flags(json!({"memory":"1g","dockerArgs":args})), cpu);
        }
        for args in [json!(["--cpus", "1"]), json!(["--cpu-quota=50000"])] {
            assert_eq!(flags(json!({"cpus":4,"dockerArgs":args})), memory);
        }
        // Allowing swap or reserving memory keeps the limit itself.
        for arg in ["--memory-swap=6g", "--memory-reservation=1g"] {
            assert_eq!(flags(json!({"dockerArgs":[arg]})), defaults);
        }
    }

    #[test]
    fn only_limits_above_the_defaults_are_carried_over() {
        for (memory, kept) in [
            ("64m", false),
            ("4g", false),
            ("4096MB", false),
            ("4294967297", true),
            ("4.5GiB", true),
            ("0", true),
            ("many", false),
        ] {
            let limits = limits(json!({"memory":memory}));
            let expected = kept.then_some(memory);
            assert_eq!(limits.above_defaults(), (None, expected), "{memory}");
        }
        assert_eq!(limits(json!({"cpus":0.5})).above_defaults(), (None, None));
        for cpus in [0.0, 8.0] {
            let limits = limits(json!({"cpus":cpus,"dockerArgs":["-m8g"]}));
            assert_eq!(limits.above_defaults(), (Some(cpus), None));
        }
    }

    #[test]
    fn memory_failures_name_the_limit_that_applied() {
        let message = |sandbox: Value| out_of_memory_message("claude", &limits(sandbox));
        assert_eq!(
            message(json!({})),
            "claude was killed because memory ran out; the container's default limit is 4g; \
             set sandbox.memory to change it"
        );
        assert!(message(json!({"memory":"1g"})).ends_with("sandbox.memory is \"1g\""));
        assert!(message(json!({"memory":"1g","dockerArgs":["-m","2g"]})).contains("dockerArgs"));
    }
}

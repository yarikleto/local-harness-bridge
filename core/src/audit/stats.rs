//! Totals over the audit log. The log is read as a stream: only durations, which exact percentiles need, are
//! kept for each run.
use super::log::AuditLog;
use super::record::{MAX_RECORD_BYTES, ParsedLine, RecordedRun, TOKEN_COUNTS, timestamp};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::fmt;
use std::io::{self, BufRead, BufReader, Read};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Runs without the grouping field, such as a missing label, share the `None` group.
type Groups = BTreeMap<Option<String>, Totals>;

#[derive(Default)]
pub struct Report {
    totals: Totals,
    by_harness: Groups,
    by_label: Groups,
    by_outcome: Groups,
    unknown_version: u64,
    malformed: u64,
}

#[derive(Default)]
struct Totals {
    runs: u64,
    failures: u64,
    durations_ms: Vec<u64>,
    tokens: [u64; TOKEN_COUNTS.len()],
}

/// Summarizes the configured log, limited to runs that started within `since` when it is given.
pub async fn report(since: Option<Duration>) -> Result<Report, String> {
    let earliest =
        since.map(|age| timestamp(SystemTime::now().checked_sub(age).unwrap_or(UNIX_EPOCH)));
    tokio::task::spawn_blocking(move || {
        let log = AuditLog::required()?;
        let input = BufReader::new(log.open_for_reading()?);
        Report::read(input, earliest.as_deref())
            .map_err(|e| format!("audit log {}: {e}", log.path().display()))
    })
    .await
    .map_err(|e| e.to_string())?
}

impl Report {
    fn read(mut input: impl BufRead, earliest: Option<&str>) -> io::Result<Self> {
        let mut report = Self::default();
        let mut line = Vec::new();
        while let Some(complete) = next_line(&mut input, &mut line)? {
            let parsed = if complete {
                RecordedRun::parse(&line)
            } else {
                ParsedLine::Malformed
            };
            match parsed {
                ParsedLine::Run(run) => {
                    if earliest.is_none_or(|earliest| run.started_at.as_str() >= earliest) {
                        report.add(run);
                    }
                }
                ParsedLine::UnknownVersion => report.unknown_version += 1,
                ParsedLine::Malformed => report.malformed += 1,
            }
        }
        for totals in report.all_totals_mut() {
            totals.durations_ms.sort_unstable();
        }
        Ok(report)
    }

    fn add(&mut self, run: RecordedRun) {
        self.totals.add(&run);
        for (groups, name) in [
            (&mut self.by_harness, run.harness.clone()),
            (&mut self.by_label, run.label.clone()),
            (&mut self.by_outcome, Some(run.outcome.clone())),
        ] {
            groups.entry(name).or_default().add(&run);
        }
    }

    fn all_totals_mut(&mut self) -> impl Iterator<Item = &mut Totals> {
        std::iter::once(&mut self.totals)
            .chain(self.by_harness.values_mut())
            .chain(self.by_label.values_mut())
            .chain(self.by_outcome.values_mut())
    }

    pub fn to_json(&self) -> Value {
        let list = |field: &str, groups: &Groups| -> Vec<Value> {
            groups
                .iter()
                .map(|(name, totals)| {
                    let mut entry = Map::from_iter([(field.to_owned(), json!(name))]);
                    entry.extend(totals.to_json());
                    entry.into()
                })
                .collect()
        };
        json!({
            "totals":self.totals.to_json(),
            "byHarness":list("harness", &self.by_harness),
            "byLabel":list("label", &self.by_label),
            "byOutcome":list("outcome", &self.by_outcome),
            "skipped":{"unknownVersion":self.unknown_version,"malformed":self.malformed},
        })
    }
}

/// Reads the next line, except its content when it is longer than any record. `Some(false)` marks such a line.
fn next_line(input: &mut impl BufRead, line: &mut Vec<u8>) -> io::Result<Option<bool>> {
    line.clear();
    let limit = MAX_RECORD_BYTES as u64;
    if input.by_ref().take(limit).read_until(b'\n', line)? == 0 {
        return Ok(None);
    }
    if line.len() < MAX_RECORD_BYTES || line.ends_with(b"\n") {
        return Ok(Some(true));
    }
    input.skip_until(b'\n')?;
    Ok(Some(false))
}

impl Totals {
    fn add(&mut self, run: &RecordedRun) {
        self.runs += 1;
        self.failures += u64::from(run.failed());
        self.durations_ms.push(run.duration_ms);
        for (total, name) in self.tokens.iter_mut().zip(TOKEN_COUNTS) {
            *total = total.saturating_add(run.tokens(name));
        }
    }

    /// Nearest rank: the smallest duration that at least `percent` of the runs did not exceed.
    fn percentile(&self, percent: usize) -> Option<u64> {
        let rank = (self.durations_ms.len() * percent).div_ceil(100);
        self.durations_ms.get(rank.checked_sub(1)?).copied()
    }

    fn to_json(&self) -> Map<String, Value> {
        let usage: Map<String, Value> = TOKEN_COUNTS
            .into_iter()
            .zip(self.tokens)
            .map(|(name, total)| (name.into(), total.into()))
            .collect();
        Map::from_iter([
            ("runs".into(), self.runs.into()),
            ("failures".into(), self.failures.into()),
            (
                "durationMs".into(),
                json!({"median":self.percentile(50),"p95":self.percentile(95)}),
            ),
            ("usage".into(), usage.into()),
        ])
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_header(f)?;
        write_row(f, "all runs", &self.totals)?;
        for (title, groups) in [
            ("harness", &self.by_harness),
            ("label", &self.by_label),
            ("outcome", &self.by_outcome),
        ] {
            for (name, totals) in groups {
                let name = name.as_deref().unwrap_or("(none)");
                write_row(f, &format!("{title} {name}"), totals)?;
            }
        }
        if self.unknown_version + self.malformed > 0 {
            writeln!(
                f,
                "skipped lines: {} of an unknown version, {} malformed",
                self.unknown_version, self.malformed
            )?;
        }
        Ok(())
    }
}

fn write_header(f: &mut fmt::Formatter<'_>) -> fmt::Result {
    writeln!(
        f,
        "{:<28} {:>7} {:>8} {:>10} {:>10} {:>12} {:>12} {:>12} {:>12}",
        "", "runs", "failures", "median ms", "p95 ms", "input", "output", "cached", "reasoning"
    )
}

fn write_row(f: &mut fmt::Formatter<'_>, name: &str, totals: &Totals) -> fmt::Result {
    let duration = |percent| {
        totals
            .percentile(percent)
            .map_or_else(|| "-".to_owned(), |ms| ms.to_string())
    };
    write!(
        f,
        "{name:<28} {:>7} {:>8} {:>10} {:>10}",
        totals.runs,
        totals.failures,
        duration(50),
        duration(95)
    )?;
    for total in totals.tokens {
        write!(f, " {total:>12}")?;
    }
    writeln!(f)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(
        started: &str,
        label: Option<&str>,
        outcome: &str,
        duration: u64,
        issues: u64,
    ) -> String {
        let mut record = json!({
            "version":1, "startedAt":started, "harness":"claude", "outcome":outcome, "durationMs":duration,
            "cleanupIssues":issues, "usage":{"inputTokens":10,"outputTokens":2.0}
        });
        if let Some(label) = label {
            record["label"] = label.into();
        }
        format!("{record}\n")
    }

    fn read(log: &str, earliest: Option<&str>) -> Value {
        Report::read(log.as_bytes(), earliest).unwrap().to_json()
    }

    #[test]
    fn totals_cover_every_grouping() {
        let mut log = String::new();
        for duration in (1..=20).rev() {
            log += &line("2026-01-02T00:00:00.000Z", Some("a"), "ok", duration, 0);
        }
        log += &line("2026-01-02T00:00:00.000Z", None, "timeout", 1000, 0);
        log += &line("2026-01-02T00:00:00.000Z", Some("b"), "ok", 2000, 1);
        let report = read(&log, None);
        assert_eq!(report["totals"]["runs"], 22);
        assert_eq!(report["totals"]["failures"], 2);
        assert_eq!(
            report["totals"]["usage"],
            json!({"inputTokens":220,"outputTokens":44,"cachedInputTokens":0,"reasoningTokens":0})
        );
        assert_eq!(
            report["totals"]["durationMs"],
            json!({"median":11,"p95":1000})
        );
        let labels: Vec<_> = report["byLabel"].as_array().unwrap().iter().collect();
        assert_eq!(labels[0]["label"], Value::Null);
        assert_eq!(labels[1]["label"], "a");
        assert_eq!(labels[1]["durationMs"], json!({"median":10,"p95":19}));
        assert_eq!(labels[2]["failures"], 1);
        assert_eq!(report["byOutcome"][0]["outcome"], "ok");
        assert_eq!(report["byOutcome"][0]["runs"], 21);
        assert_eq!(report["byHarness"][0]["harness"], "claude");
    }

    #[test]
    fn unreadable_lines_are_counted_and_skipped() {
        let started = "2026-01-02T00:00:00.000Z";
        let mut log = line(started, None, "ok", 5, 0);
        log += "{\"version\":2,\"startedAt\":7}\n";
        log += &format!("{{\"padding\":\"{}\"}}\n", "x".repeat(3 * MAX_RECORD_BYTES));
        log += &line(started, Some("\u{1b}[2J"), "ok", 5, 0);
        log += &line(started, None, "ok", 7, 0);
        let complete = line(started, None, "ok", 9, 0);
        log += &complete[..complete.len() - 9];
        let report = read(&log, None);
        assert_eq!(report["totals"]["runs"], 2);
        assert_eq!(report["totals"]["durationMs"]["p95"], 7);
        assert_eq!(report["skipped"], json!({"unknownVersion":1,"malformed":3}));
    }

    #[test]
    fn since_limits_runs_by_their_start() {
        let log = line("2026-01-01T23:59:59.999Z", None, "ok", 1, 0)
            + &line("2026-01-02T00:00:00.000Z", None, "ok", 2, 0);
        let report = read(&log, Some("2026-01-02T00:00:00.000Z"));
        assert_eq!(report["totals"]["runs"], 1);
        assert_eq!(report["totals"]["durationMs"]["median"], 2);
        let empty = read("", None);
        assert_eq!(empty["totals"]["runs"], 0);
        assert_eq!(empty["totals"]["durationMs"]["median"], Value::Null);
    }
}

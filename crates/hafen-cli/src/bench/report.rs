//! The result document (schema `hafen-bench` v1) and its human-readable rendering.
//!
//! The schema is documented in `bench/methodology.md`. Rules: additive changes keep
//! [`SCHEMA_VERSION`]; renaming, removing or re-typing a field bumps it.

use std::fmt::Write as _;
use std::time::{SystemTime, UNIX_EPOCH};

use hafen_core::host::Host;
use serde::{Deserialize, Serialize};

use super::docker::EngineVersion;
use super::engine::Source;
use super::scenario::{Order, Scenario};
use super::stats::Summary;

/// Value of the `format` field: identifies a Hafen benchmark document.
pub(crate) const FORMAT: &str = "hafen-bench";
/// Current schema version.
pub(crate) const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Report {
    pub(crate) format: String,
    pub(crate) schema_version: u32,
    /// Version of the `hafen` binary that measured.
    pub(crate) hafen_version: String,
    pub(crate) revision: Option<Revision>,
    /// RFC 3339, UTC.
    pub(crate) started_at: String,
    pub(crate) finished_at: String,
    pub(crate) host: Host,
    pub(crate) environment: Environment,
    pub(crate) config: Config,
    pub(crate) engines: Vec<EngineReport>,
    pub(crate) results: Vec<ScenarioResult>,
}

/// Source revision the benchmark ran from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Revision {
    pub(crate) commit: String,
    /// Uncommitted changes to tracked files; `None` if unknown (revision set via environment).
    pub(crate) dirty: Option<bool>,
}

/// Host state that affects measurements.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Environment {
    /// As reported by `pmset -g batt`, e.g. `AC Power` or `Battery Power`.
    pub(crate) power_source: Option<String>,
    pub(crate) low_power_mode: Option<bool>,
    /// 1, 5 and 15 minute load averages at the start.
    pub(crate) load_average: Option<[f64; 3]>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Config {
    pub(crate) iterations: u32,
    pub(crate) warmup: u32,
    pub(crate) order: Order,
    pub(crate) image: String,
    /// Per-iteration timeout.
    pub(crate) timeout_secs: u64,
    pub(crate) scenarios: Vec<Scenario>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EngineStatus {
    Available,
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct EngineReport {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) status: EngineStatus,
    /// Why the engine was skipped.
    pub(crate) reason: Option<String>,
    pub(crate) endpoint: Option<String>,
    pub(crate) source: Option<Source>,
    pub(crate) version: Option<EngineVersion>,
    /// ID of the benchmark image on this engine.
    pub(crate) image_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ResultStatus {
    Ok,
    Skipped,
    Failed,
}

/// Measurements of one scenario on one engine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct ScenarioResult {
    pub(crate) engine: String,
    pub(crate) scenario: Scenario,
    pub(crate) status: ResultStatus,
    /// Why the scenario was skipped or failed.
    pub(crate) reason: Option<String>,
    /// Unit of all values below; always `ns` in schema v1.
    pub(crate) unit: String,
    /// Warm-up runs, not part of the summary.
    pub(crate) warmup: Vec<u64>,
    /// Every measured iteration in the order it ran (the input of the regression gate).
    pub(crate) samples: Vec<u64>,
    /// Statistics over `samples`; `None` unless `status` is `ok`.
    pub(crate) summary: Option<Summary>,
}

/// Formats a time as RFC 3339 in UTC with second precision, e.g. `2026-12-14T21:05:09Z`.
pub(crate) fn rfc3339(time: SystemTime) -> String {
    let (y, mo, d, h, mi, s) = civil(time);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

/// Compact UTC timestamp for file names, e.g. `20261214T210509Z`.
pub(crate) fn file_stamp(time: SystemTime) -> String {
    let (y, mo, d, h, mi, s) = civil(time);
    format!("{y:04}{mo:02}{d:02}T{h:02}{mi:02}{s:02}Z")
}

/// Splits a time into UTC calendar fields (Howard Hinnant's `civil_from_days`).
fn civil(time: SystemTime) -> (i64, u32, u32, u64, u64, u64) {
    let secs = time.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let days = i64::try_from(secs / 86_400).unwrap_or(0);
    let rem = secs % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let narrow = |v: i64| u32::try_from(v).unwrap_or(0);
    (
        year,
        narrow(month),
        narrow(day),
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
    )
}

/// Renders the report as a table for the terminal.
pub(crate) fn render_table(report: &Report) -> String {
    let mut out = String::new();
    let host = &report.host;
    let _ = writeln!(
        out,
        "Host:     {} {}, macOS {}",
        host.model.as_deref().unwrap_or("unknown model"),
        host.chip.as_deref().unwrap_or("unknown chip"),
        host.macos_version
            .map_or_else(|| "unknown".to_owned(), |v| v.to_string()),
    );
    let _ = writeln!(
        out,
        "Config:   {} iterations after {} warm-up, {} order, image {}",
        report.config.iterations,
        report.config.warmup,
        report.config.order.id(),
        report.config.image
    );
    for engine in &report.engines {
        let detail = match (engine.status, &engine.version, &engine.reason) {
            (EngineStatus::Available, Some(v), _) => format!(
                "{} (Docker API {})",
                v.version.as_deref().unwrap_or("?"),
                v.api_version.as_deref().unwrap_or("?")
            ),
            (EngineStatus::Skipped, _, Some(reason)) => format!("skipped: {reason}"),
            _ => String::new(),
        };
        let _ = writeln!(out, "Engine:   {:<16} {detail}", engine.id);
    }
    out.push('\n');

    let header = [
        "ENGINE", "SCENARIO", "N", "P50", "P99", "MIN", "MAX", "MEAN", "STDDEV",
    ];
    let mut rows: Vec<Vec<String>> = vec![header.iter().map(|h| (*h).to_owned()).collect()];
    let mut notes = Vec::new();
    for r in &report.results {
        let mut row = vec![r.engine.clone(), r.scenario.id().to_owned()];
        match (&r.summary, r.status) {
            (Some(s), ResultStatus::Ok) => {
                row.push(s.n.to_string());
                row.extend([s.p50, s.p99, s.min, s.max, s.mean, s.stddev].map(ms));
            }
            (_, status) => {
                let label = if status == ResultStatus::Skipped {
                    "skipped"
                } else {
                    "FAILED"
                };
                row.push(label.to_owned());
                notes.push(format!(
                    "{} {}: {label}: {}",
                    r.engine,
                    r.scenario.id(),
                    r.reason.as_deref().unwrap_or("no reason given")
                ));
            }
        }
        rows.push(row);
    }
    let columns = header.len();
    let widths: Vec<usize> = (0..columns)
        .map(|c| {
            rows.iter()
                .filter_map(|r| r.get(c))
                .map(|v| v.chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();
    for row in &rows {
        let cells: Vec<String> = row
            .iter()
            .enumerate()
            .map(|(c, v)| {
                // Text columns align left, numbers right.
                if c < 2 || row.len() != columns {
                    format!("{v:<w$}", w = widths[c])
                } else {
                    format!("{v:>w$}", w = widths[c])
                }
            })
            .collect();
        let _ = writeln!(out, "{}", cells.join("  ").trim_end());
    }
    if !notes.is_empty() {
        out.push('\n');
    }
    for note in notes {
        let _ = writeln!(out, "{note}");
    }
    out
}

/// Nanoseconds as milliseconds with two decimals.
fn ms(ns: f64) -> String {
    format!("{:.2} ms", ns / 1e6)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use hafen_core::host::MacosVersion;

    use super::*;

    fn sample_report() -> Report {
        let samples: Vec<u64> = (1..=30).map(|i| i * 1_000_000).collect();
        Report {
            format: FORMAT.into(),
            schema_version: SCHEMA_VERSION,
            hafen_version: "0.0.0".into(),
            revision: Some(Revision {
                commit: "3e363b1".into(),
                dirty: Some(false),
            }),
            started_at: "2026-12-14T21:05:09Z".into(),
            finished_at: "2026-12-14T21:05:40Z".into(),
            host: Host {
                os: "macos".into(),
                arch: "aarch64".into(),
                macos_version: Some(MacosVersion {
                    major: 26,
                    minor: 2,
                }),
                model: Some("Mac14,3".into()),
                chip: Some("Apple M2".into()),
                cpus: Some(8),
                memory_bytes: Some(16 << 30),
            },
            environment: Environment {
                power_source: Some("AC Power".into()),
                low_power_mode: Some(false),
                load_average: Some([1.5, 1.25, 1.0]),
            },
            config: Config {
                iterations: 30,
                warmup: 5,
                order: Order::Interleaved,
                image: "alpine:latest".into(),
                timeout_secs: 60,
                scenarios: vec![Scenario::RunApi],
            },
            engines: vec![
                EngineReport {
                    id: "engine-a".into(),
                    name: "Engine A".into(),
                    status: EngineStatus::Available,
                    reason: None,
                    endpoint: Some("unix:///tmp/a.sock".into()),
                    source: Some(Source::Context("a".into())),
                    version: Some(EngineVersion {
                        version: Some("29.0.0".into()),
                        api_version: Some("1.52".into()),
                        ..EngineVersion::default()
                    }),
                    image_id: Some("sha256:abc".into()),
                },
                EngineReport {
                    id: "engine-b".into(),
                    name: "Engine B".into(),
                    status: EngineStatus::Skipped,
                    reason: Some("not installed".into()),
                    endpoint: None,
                    source: None,
                    version: None,
                    image_id: None,
                },
            ],
            results: vec![
                ScenarioResult {
                    engine: "engine-a".into(),
                    scenario: Scenario::RunApi,
                    status: ResultStatus::Ok,
                    reason: None,
                    unit: "ns".into(),
                    warmup: vec![9_000_000; 5],
                    summary: Summary::of(&samples),
                    samples,
                },
                ScenarioResult {
                    engine: "engine-a".into(),
                    scenario: Scenario::RunCli,
                    status: ResultStatus::Skipped,
                    reason: Some("the Docker CLI (`docker`) was not found".into()),
                    unit: "ns".into(),
                    warmup: vec![],
                    samples: vec![],
                    summary: None,
                },
            ],
        }
    }

    #[test]
    fn report_round_trips_through_json() {
        let report = sample_report();
        let json = serde_json::to_string_pretty(&report).expect("serializes");
        assert_eq!(
            serde_json::from_str::<Report>(&json).expect("parses"),
            report
        );
    }

    /// Pins the v1 field names: changing one breaks stored results and the regression gate.
    #[test]
    fn schema_v1_field_names() {
        let v = serde_json::to_value(sample_report()).expect("serializes");
        let keys = |v: &serde_json::Value| -> Vec<String> {
            let mut k: Vec<String> = v.as_object().expect("object").keys().cloned().collect();
            k.sort();
            k
        };
        assert_eq!(
            keys(&v),
            [
                "config",
                "engines",
                "environment",
                "finished_at",
                "format",
                "hafen_version",
                "host",
                "results",
                "revision",
                "schema_version",
                "started_at"
            ]
        );
        assert_eq!(v["format"], "hafen-bench");
        assert_eq!(v["schema_version"], 1);
        assert_eq!(
            keys(&v["results"][0]),
            [
                "engine", "reason", "samples", "scenario", "status", "summary", "unit", "warmup"
            ]
        );
        assert_eq!(
            keys(&v["results"][0]["summary"]),
            ["max", "mean", "min", "n", "p50", "p99", "stddev"]
        );
        assert_eq!(v["results"][0]["scenario"], "run-api");
        assert_eq!(v["results"][1]["status"], "skipped");
        assert_eq!(v["engines"][1]["status"], "skipped");
        assert_eq!(v["engines"][0]["source"]["kind"], "context");
        assert_eq!(v["config"]["order"], "interleaved");
        assert_eq!(
            v["results"][0]["samples"].as_array().map(Vec::len),
            Some(30)
        );
    }

    #[test]
    fn formats_timestamps() {
        assert_eq!(rfc3339(UNIX_EPOCH), "1970-01-01T00:00:00Z");
        // 2024-02-29T12:34:56Z, a leap day.
        let t = UNIX_EPOCH + Duration::from_secs(1_709_210_096);
        assert_eq!(rfc3339(t), "2024-02-29T12:34:56Z");
        assert_eq!(file_stamp(t), "20240229T123456Z");
        // 2026-12-31T23:59:59Z
        let t = UNIX_EPOCH + Duration::from_secs(1_798_761_599);
        assert_eq!(rfc3339(t), "2026-12-31T23:59:59Z");
    }

    #[test]
    fn renders_a_table() {
        let table = render_table(&sample_report());
        assert!(table.contains("Mac14,3 Apple M2, macOS 26.2"), "{table}");
        assert!(
            table.contains("engine-b         skipped: not installed"),
            "{table}"
        );
        let row = table
            .lines()
            .find(|l| l.starts_with("engine-a  run-api"))
            .expect("result row");
        // p50 of 1..=30 ms is 15.5 ms, p99 is 29.71 ms.
        assert!(
            row.contains("15.50 ms") && row.contains("29.71 ms"),
            "{row}"
        );
        assert!(
            table.contains("engine-a run-cli: skipped: the Docker CLI (`docker`) was not found"),
            "{table}"
        );
    }
}

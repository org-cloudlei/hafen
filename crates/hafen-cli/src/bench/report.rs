//! The result document (schema `hafen-bench` v1) and its human-readable rendering.
//!
//! The schema is documented in `bench/methodology.md`. Rules: additive changes keep
//! [`SCHEMA_VERSION`]; renaming, removing or re-typing a field bumps it.

use std::fmt::Write as _;

pub(crate) use hafen_core::bench::env::{Environment, Revision};
pub(crate) use hafen_core::bench::stats::Summary;
pub(crate) use hafen_core::bench::{FORMAT, SCHEMA_VERSION};
use hafen_core::host::Host;
use serde::{Deserialize, Serialize};

use super::docker::EngineVersion;
use super::engine::Source;
use super::fixture::{NpmProject, ReadFile};
use super::images::{ImageCheck, Wanted};
use super::scenario::{Kind, Order, Scenario};
use super::versus::Versus;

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
    /// The baseline engine against every other engine (`hafen bench versus`), if the baseline
    /// was measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) comparison: Option<Versus>,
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
    /// Everything the scenarios beyond `run-*` depend on, and the pinned images.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) workload: Option<Workload>,
}

/// The inputs of a run, recorded so it can be reproduced and checked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Workload {
    /// Value of the `dev.hafen.bench.run` label on everything the run created.
    pub(crate) run_id: String,
    /// Platform every image was pulled for.
    pub(crate) platform: String,
    /// The image per role, with the layers it must have.
    pub(crate) images: Vec<Wanted>,
    /// The Docker CLI `run-cli` used for every engine.
    pub(crate) docker_cli: Option<DockerCli>,
    /// The run's private directory (removed at the end unless kept).
    pub(crate) work_dir: Option<String>,
    pub(crate) read: Option<ReadFile>,
    /// Bytes per TCP sample.
    pub(crate) tcp_bytes: Option<u64>,
    pub(crate) npm: Option<NpmProject>,
    /// Seconds between removing `node_modules` and a timed install.
    pub(crate) npm_settle_secs: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DockerCli {
    pub(crate) path: String,
    /// `docker --version`.
    pub(crate) version: Option<String>,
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
    /// Every image the run used on this engine, with its layers and whether it passed the check.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) images: Vec<ImageCheck>,
    /// Why removing what the run created failed, if it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cleanup: Option<String>,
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
    /// Bytes moved per sample (throughput scenarios): throughput = bytes / sample.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) bytes: Option<u64>,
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
        "ENGINE", "SCENARIO", "N", "P50", "P99", "MIN", "MAX", "MEAN", "STDDEV", "P50 RATE",
    ];
    let mut rows: Vec<Vec<String>> = vec![header.iter().map(|h| (*h).to_owned()).collect()];
    let mut notes = Vec::new();
    for r in &report.results {
        let mut row = vec![r.engine.clone(), r.scenario.id().to_owned()];
        match (&r.summary, r.status) {
            (Some(s), ResultStatus::Ok) => {
                row.push(s.n.to_string());
                row.extend([s.p50, s.p99, s.min, s.max, s.mean, s.stddev].map(ms));
                row.push(rate(r.scenario, r.bytes, s.p50));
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

/// Throughput at the median duration, for scenarios that move bytes.
#[expect(
    clippy::cast_precision_loss,
    reason = "byte counts stay far below 2^53"
)]
fn rate(scenario: Scenario, bytes: Option<u64>, ns: f64) -> String {
    match (scenario.kind(), bytes) {
        (Kind::ReadThroughput, Some(b)) => format!("{:.2} GB/s", b as f64 / ns),
        (Kind::NetThroughput, Some(b)) => format!("{:.2} Gbit/s", b as f64 * 8.0 / ns),
        _ => "–".to_owned(),
    }
}

#[cfg(test)]
mod tests {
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
                workload: None,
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
                    images: vec![],
                    cleanup: None,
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
                    images: vec![],
                    cleanup: None,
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
                    bytes: None,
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
                    bytes: None,
                },
            ],
            comparison: None,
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
    fn new_fields_are_additive() {
        // A v1 document written before the read/TCP/install scenarios still parses.
        let mut v = serde_json::to_value(sample_report()).expect("serializes");
        assert!(v.get("comparison").is_none());
        assert!(v["config"].get("workload").is_none());
        assert!(v["engines"][0].get("images").is_none());
        v["results"][0]
            .as_object_mut()
            .expect("object")
            .remove("bytes");
        let parsed: Report = serde_json::from_value(v).expect("parses");
        assert_eq!(parsed, sample_report());
    }

    #[test]
    fn throughput_rows_show_a_rate() {
        let mut report = sample_report();
        report.results[0].scenario = Scenario::TcpUpload;
        report.results[0].bytes = Some(1 << 30);
        let table = render_table(&report);
        // 1 GiB at the p50 of 15.5 ms.
        assert!(table.contains("554.19 Gbit/s"), "{table}");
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

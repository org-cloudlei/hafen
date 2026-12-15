//! The regression gate over whole result documents (ADR-010): pairs the results of base and
//! head runs by engine and scenario and applies [`compare`](super::compare) to each pair.
//!
//! Each side may consist of several documents, e.g. the rounds of a run that alternated
//! between base and head on the same machine; their samples are pooled per scenario. Only the
//! fields every `hafen-bench` v1 document has are read, so results of `hafen bench` and of
//! `cargo xtask bench-vm` can both be compared.

use serde::{Deserialize, Serialize};

use super::compare::{self, Comparison, Thresholds, Verdict};
use super::env::Revision;
use super::{FORMAT, SCHEMA_VERSION};
use crate::host::Host;

/// The part of a `hafen-bench` result document the gate reads.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Document {
    pub format: String,
    pub schema_version: u32,
    #[serde(default)]
    pub revision: Option<Revision>,
    #[serde(default)]
    pub host: Option<Host>,
    pub results: Vec<ResultEntry>,
}

/// One engine/scenario result of a document.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ResultEntry {
    pub engine: String,
    pub scenario: String,
    /// `ok`, `skipped` or `failed`.
    pub status: String,
    #[serde(default)]
    pub reason: Option<String>,
    pub unit: String,
    #[serde(default)]
    pub samples: Vec<u64>,
}

/// A document the gate cannot read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DocumentError {
    #[error("not a hafen-bench result document (format `{0}`)")]
    Format(String),
    #[error("unsupported schema version {0} (expected {SCHEMA_VERSION})")]
    Schema(u32),
}

impl Document {
    /// Checks format and schema version.
    ///
    /// # Errors
    ///
    /// If the document is not a `hafen-bench` document of the current schema.
    pub fn validate(&self) -> Result<(), DocumentError> {
        if self.format != FORMAT {
            return Err(DocumentError::Format(self.format.clone()));
        }
        if self.schema_version != SCHEMA_VERSION {
            return Err(DocumentError::Schema(self.schema_version));
        }
        Ok(())
    }
}

/// Overall result of the gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// At least one scenario regressed: blocks the merge.
    Fail,
    /// No regression, but at least one warning or incomplete scenario: a maintainer decides.
    Warn,
    Pass,
}

impl Outcome {
    #[must_use]
    pub fn id(self) -> &'static str {
        match self {
            Self::Fail => "fail",
            Self::Warn => "warn",
            Self::Pass => "pass",
        }
    }
}

/// Gate result for one engine/scenario pair.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScenarioReport {
    pub engine: String,
    pub scenario: String,
    /// `None` if the pair could not be compared (see `reason`); counts as a warning.
    pub verdict: Option<Verdict>,
    /// Why the pair could not be compared.
    pub reason: Option<String>,
    pub comparison: Option<Comparison>,
}

/// Revisions and hosts of one side.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Side {
    pub documents: usize,
    /// Distinct commits, with `-dirty` appended if the checkout had changes.
    pub revisions: Vec<String>,
}

/// Result of the gate over all scenarios.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GateReport {
    pub outcome: Outcome,
    pub thresholds: Thresholds,
    pub base: Side,
    pub head: Side,
    /// Problems with the inputs as a whole, e.g. runs from different machines.
    pub notes: Vec<String>,
    pub scenarios: Vec<ScenarioReport>,
}

/// Pools the samples per engine/scenario on each side and compares them.
#[must_use]
pub fn evaluate(base: &[Document], head: &[Document], t: &Thresholds) -> GateReport {
    let mut keys: Vec<(&str, &str)> = Vec::new();
    for entry in base.iter().chain(head).flat_map(|d| &d.results) {
        let key = (entry.engine.as_str(), entry.scenario.as_str());
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    let scenarios: Vec<ScenarioReport> = keys
        .into_iter()
        .map(|(engine, scenario)| {
            let report = |verdict, reason: Option<String>, comparison| ScenarioReport {
                engine: engine.to_owned(),
                scenario: scenario.to_owned(),
                verdict,
                reason,
                comparison,
            };
            let pooled = pool(base, engine, scenario).and_then(|b| {
                let h = pool(head, engine, scenario)?;
                Ok((b, h))
            });
            match pooled {
                Err(Incomplete::Skipped) => report(None, None, None),
                Err(Incomplete::Reason(reason)) => report(None, Some(reason), None),
                Ok((b, h)) => match compare::compare(&b, &h, t) {
                    Some(c) => report(Some(c.verdict), None, Some(c)),
                    None => report(None, Some("no samples".to_owned()), None),
                },
            }
        })
        // Pairs skipped on both sides (e.g. no Docker CLI) are not part of the gate.
        .filter(|r| r.verdict.is_some() || r.reason.is_some())
        .collect();

    let mut notes = Vec::new();
    if scenarios.is_empty() {
        notes.push("no scenario could be compared".to_owned());
    }
    let hosts: Vec<String> = base
        .iter()
        .chain(head)
        .map(|d| host_id(d.host.as_ref()))
        .fold(Vec::new(), dedup);
    if hosts.len() > 1 {
        notes.push(format!(
            "results come from different machines ({}); the gate needs both sides measured on \
             the same runner",
            hosts.join("; ")
        ));
    }
    let (base_side, head_side) = (side(base), side(head));
    for (name, s) in [("base", &base_side), ("head", &head_side)] {
        if s.revisions.len() > 1 {
            notes.push(format!(
                "the {name} results come from several revisions: {}",
                s.revisions.join(", ")
            ));
        }
        if s.revisions.iter().any(|r| r.ends_with("-dirty")) {
            notes.push(format!(
                "the {name} results were measured with uncommitted changes"
            ));
        }
    }

    let outcome = if scenarios
        .iter()
        .any(|s| s.verdict == Some(Verdict::Regression))
    {
        Outcome::Fail
    } else if !notes.is_empty()
        || scenarios
            .iter()
            .any(|s| matches!(s.verdict, None | Some(Verdict::Warning)))
    {
        Outcome::Warn
    } else {
        Outcome::Pass
    };
    GateReport {
        outcome,
        thresholds: *t,
        base: base_side,
        head: head_side,
        notes,
        scenarios,
    }
}

enum Incomplete {
    /// Skipped on this side (e.g. no Docker CLI); fine if skipped on the other side too.
    Skipped,
    Reason(String),
}

/// All samples of one engine/scenario pair on one side, in document order.
fn pool(docs: &[Document], engine: &str, scenario: &str) -> Result<Vec<u64>, Incomplete> {
    let entries: Vec<&ResultEntry> = docs
        .iter()
        .flat_map(|d| &d.results)
        .filter(|e| e.engine == engine && e.scenario == scenario)
        .collect();
    if entries.is_empty() {
        return Err(Incomplete::Reason(
            "missing on one side; compare runs of the same suite".to_owned(),
        ));
    }
    let mut samples = Vec::new();
    let mut skipped = 0;
    for e in &entries {
        if e.unit != "ns" {
            return Err(Incomplete::Reason(format!("unsupported unit `{}`", e.unit)));
        }
        match e.status.as_str() {
            "ok" => samples.extend_from_slice(&e.samples),
            "skipped" => skipped += 1,
            other => {
                return Err(Incomplete::Reason(format!(
                    "{other}: {}",
                    e.reason.as_deref().unwrap_or("no reason given")
                )));
            }
        }
    }
    if skipped == entries.len() {
        return Err(Incomplete::Skipped);
    }
    if skipped > 0 {
        return Err(Incomplete::Reason("skipped in some of the runs".to_owned()));
    }
    Ok(samples)
}

fn side(docs: &[Document]) -> Side {
    let revisions = docs
        .iter()
        .map(|d| match &d.revision {
            Some(Revision {
                commit,
                dirty: Some(true),
            }) => format!("{commit}-dirty"),
            Some(Revision { commit, .. }) => commit.clone(),
            None => "unknown".to_owned(),
        })
        .fold(Vec::new(), dedup);
    Side {
        documents: docs.len(),
        revisions,
    }
}

fn host_id(host: Option<&Host>) -> String {
    let Some(h) = host else {
        return "unknown host".to_owned();
    };
    let version = h
        .macos_version
        .map_or_else(|| "?".to_owned(), |v| v.to_string());
    format!(
        "{} {}, {} CPUs, {} {version}",
        h.model.as_deref().unwrap_or("?"),
        h.chip.as_deref().unwrap_or("?"),
        h.cpus.map_or_else(|| "?".to_owned(), |c| c.to_string()),
        h.os,
    )
}

fn dedup(mut acc: Vec<String>, item: String) -> Vec<String> {
    if !acc.contains(&item) {
        acc.push(item);
    }
    acc
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(engine: &str, scenario: &str, status: &str, samples: Vec<u64>) -> ResultEntry {
        ResultEntry {
            engine: engine.to_owned(),
            scenario: scenario.to_owned(),
            status: status.to_owned(),
            reason: (status != "ok").then(|| "because".to_owned()),
            unit: "ns".to_owned(),
            samples,
        }
    }

    fn doc(commit: &str, results: Vec<ResultEntry>) -> Document {
        Document {
            format: FORMAT.to_owned(),
            schema_version: SCHEMA_VERSION,
            revision: Some(Revision {
                commit: commit.to_owned(),
                dirty: Some(false),
            }),
            host: None,
            results,
        }
    }

    /// 15 values around `center` with a fixed spread, so two runs overlap realistically.
    fn run(center: u64) -> Vec<u64> {
        (0..15)
            .map(|i| center + (i * 7 % 15) * center / 200)
            .collect()
    }

    #[test]
    fn pools_alternating_rounds_and_blocks_a_regression() {
        let base = [
            doc("aaa", vec![entry("vmm", "cold", "ok", run(1000))]),
            doc("aaa", vec![entry("vmm", "cold", "ok", run(1000))]),
        ];
        let head = [
            doc("bbb", vec![entry("vmm", "cold", "ok", run(1200))]),
            doc("bbb", vec![entry("vmm", "cold", "ok", run(1200))]),
        ];
        let report = evaluate(&base, &head, &Thresholds::default());
        assert_eq!(report.outcome, Outcome::Fail);
        assert_eq!(report.notes, Vec::<String>::new());
        assert_eq!(report.base.revisions, ["aaa"]);
        assert_eq!(report.head.documents, 2);
        let s = &report.scenarios[0];
        assert_eq!(s.verdict, Some(Verdict::Regression));
        let c = s.comparison.as_ref().expect("compared");
        assert_eq!((c.n_base, c.n_head), (30, 30));
    }

    #[test]
    fn unchanged_runs_pass() {
        let base = [doc(
            "aaa",
            vec![entry("vmm", "cold", "ok", [run(1000), run(1000)].concat())],
        )];
        let head = [doc(
            "bbb",
            vec![entry("vmm", "cold", "ok", [run(1000), run(1000)].concat())],
        )];
        let report = evaluate(&base, &head, &Thresholds::default());
        assert_eq!(report.outcome, Outcome::Pass);
        assert_eq!(report.scenarios[0].verdict, Some(Verdict::Pass));
    }

    #[test]
    fn incomplete_pairs_warn() {
        let thirty = [run(1000), run(1000)].concat();
        let base = [doc(
            "aaa",
            vec![
                entry("vmm", "cold", "ok", thirty.clone()),
                entry("vmm", "resume", "ok", thirty.clone()),
                entry("vmm", "restore", "ok", thirty.clone()),
                entry("docker", "run-cli", "skipped", vec![]),
            ],
        )];
        let head = [doc(
            "bbb",
            vec![
                entry("vmm", "cold", "ok", thirty.clone()),
                entry("vmm", "resume", "failed", vec![]),
                entry("docker", "run-cli", "skipped", vec![]),
                entry("vmm", "new", "ok", thirty),
            ],
        )];
        let report = evaluate(&base, &head, &Thresholds::default());
        assert_eq!(report.outcome, Outcome::Warn);
        let by_name = |name: &str| {
            report
                .scenarios
                .iter()
                .find(|s| s.scenario == name)
                .expect("scenario reported")
        };
        assert_eq!(by_name("cold").verdict, Some(Verdict::Pass));
        assert_eq!(by_name("resume").verdict, None);
        assert_eq!(by_name("resume").reason.as_deref(), Some("failed: because"));
        assert!(
            by_name("restore")
                .reason
                .as_deref()
                .is_some_and(|r| r.contains("missing"))
        );
        assert!(by_name("new").reason.is_some());
        // Skipped on both sides: not part of the gate.
        assert!(report.scenarios.iter().all(|s| s.scenario != "run-cli"));
    }

    #[test]
    fn notes_mixed_inputs() {
        let thirty = [run(1000), run(1000)].concat();
        let mut dirty = doc("bbb", vec![entry("vmm", "cold", "ok", thirty.clone())]);
        dirty.revision = Some(Revision {
            commit: "bbb".to_owned(),
            dirty: Some(true),
        });
        let base = [
            doc("aaa", vec![entry("vmm", "cold", "ok", thirty.clone())]),
            doc("ccc", vec![entry("vmm", "cold", "ok", thirty)]),
        ];
        let report = evaluate(&base, &[dirty], &Thresholds::default());
        assert_eq!(report.outcome, Outcome::Warn);
        assert_eq!(report.base.revisions, ["aaa", "ccc"]);
        assert_eq!(report.head.revisions, ["bbb-dirty"]);
        assert_eq!(report.notes.len(), 2, "{:?}", report.notes);
        assert_eq!(
            evaluate(&[], &[], &Thresholds::default()).outcome,
            Outcome::Warn
        );
    }

    #[test]
    fn rejects_foreign_documents() {
        let mut d = doc("aaa", vec![]);
        assert_eq!(d.validate(), Ok(()));
        d.schema_version = 2;
        assert_eq!(d.validate(), Err(DocumentError::Schema(2)));
        d.format = "other".to_owned();
        assert!(matches!(d.validate(), Err(DocumentError::Format(_))));
    }

    #[test]
    fn reads_documents_of_both_harnesses() {
        // Abridged `cargo xtask bench-vm` output: extra fields are ignored.
        let json = r#"{
            "format": "hafen-bench", "schema_version": 1, "hafen_version": "0.1.0",
            "revision": { "commit": "abc", "dirty": null },
            "host": { "os": "macos", "arch": "aarch64", "macos_version": { "major": 26, "minor": 2 },
                      "model": "Mac16,10", "chip": "Apple M4", "cpus": 10, "memory_bytes": 1 },
            "config": { "suite": "vm" },
            "results": [ { "engine": "hafen-vmm", "scenario": "vm-cold-start", "status": "ok",
                           "reason": null, "unit": "ns", "warmup": [1], "samples": [2, 3],
                           "summary": null, "phases": { "create": [1, 1] } } ]
        }"#;
        let d: Document = serde_json::from_str(json).expect("parses");
        assert_eq!(d.validate(), Ok(()));
        assert_eq!(d.results[0].samples, [2, 3]);
        assert_eq!(d.host.and_then(|h| h.chip).as_deref(), Some("Apple M4"));
    }
}

//! `hafen bench versus`: Hafen against every other engine, per metric.
//!
//! For each metric (scenario and statistic) and each other engine one row: Hafen's value, the
//! other engine's value, which direction is better, the gap, the v1.0 target, the sample sizes,
//! and a two-sided Mann-Whitney U test with Cliff's delta. A verdict ("Hafen faster/slower") is
//! only given when the samples are comparable: equal and sufficient sample sizes, the same
//! machine, and image layers verified equal on both engines. Differing VM resources are stated
//! next to the verdict. There is deliberately no overall winner: every row stands for itself.
//! Method: `bench/methodology.md`, "Engine comparison".

use std::fmt::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Context as _;
use hafen_core::bench::compare::{Magnitude, cliffs_delta, hodges_lehmann, mann_whitney_u};
use hafen_core::bench::stats::percentile_sorted;
use serde::{Deserialize, Serialize};

use super::images::Role;
use super::report::{EngineReport, Report, ResultStatus, ScenarioResult};
use super::scenario::{Kind, Scenario};

/// Default significance level of the two-sided test.
pub(crate) const DEFAULT_ALPHA: f64 = 0.01;
/// Default minimum samples per engine for a verdict (ADR-010's 30).
pub(crate) const DEFAULT_MIN_SAMPLES: usize = 30;
/// Default engine id of the baseline.
pub(crate) const DEFAULT_BASELINE: &str = "hafen";

/// Input file not readable or not a `hafen bench` result document.
const EXIT_INVALID_INPUT: u8 = 3;

#[derive(Debug, clap::Args)]
pub(crate) struct VersusArgs {
    /// Result files of `hafen bench` (one interleaved run, or several runs on the same machine,
    /// whose samples are pooled per engine and scenario).
    #[arg(required = true, num_args = 1.., value_name = "FILE")]
    files: Vec<PathBuf>,

    /// Engine id that is compared against every other engine.
    #[arg(long, default_value = DEFAULT_BASELINE, value_name = "ENGINE")]
    baseline: String,

    /// Significance level of the two-sided Mann-Whitney U test.
    #[arg(long, default_value_t = DEFAULT_ALPHA)]
    alpha: f64,

    /// Samples per engine below which no verdict is given.
    #[arg(long, default_value_t = DEFAULT_MIN_SAMPLES, value_name = "N")]
    min_samples: usize,
}

/// Runs `hafen bench versus`.
pub(crate) fn run(args: &VersusArgs, json: bool) -> anyhow::Result<ExitCode> {
    if !(args.alpha > 0.0 && args.alpha < 1.0) {
        eprintln!("hafen bench versus: --alpha must be between 0 and 1 (exclusive)");
        return Ok(ExitCode::from(2));
    }
    let mut docs = Vec::new();
    for path in &args.files {
        match read(path) {
            Ok(d) => docs.push(d),
            Err(e) => {
                eprintln!("hafen bench versus: {e:#}");
                return Ok(ExitCode::from(EXIT_INVALID_INPUT));
            }
        }
    }
    let options = Options {
        baseline: args.baseline.clone(),
        alpha: args.alpha,
        min_samples: args.min_samples,
    };
    let versus = evaluate(&docs, &options);
    if json {
        println!("{}", serde_json::to_string_pretty(&versus)?);
    } else {
        print!("{}", render(&versus));
    }
    Ok(ExitCode::SUCCESS)
}

fn read(path: &std::path::Path) -> anyhow::Result<Report> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("could not read {}", path.display()))?;
    let doc: Report = serde_json::from_str(&text)
        .with_context(|| format!("{} is not a `hafen bench` result document", path.display()))?;
    if doc.format != super::report::FORMAT || doc.schema_version != super::report::SCHEMA_VERSION {
        anyhow::bail!(
            "{} is not a hafen-bench v{} document",
            path.display(),
            super::report::SCHEMA_VERSION
        );
    }
    Ok(doc)
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Options {
    pub(crate) baseline: String,
    pub(crate) alpha: f64,
    pub(crate) min_samples: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            baseline: DEFAULT_BASELINE.to_owned(),
            alpha: DEFAULT_ALPHA,
            min_samples: DEFAULT_MIN_SAMPLES,
        }
    }
}

/// Which statistic of the samples a metric reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Statistic {
    P50,
    P99,
}

impl Statistic {
    fn quantile(self) -> f64 {
        match self {
            Self::P50 => 0.5,
            Self::P99 => 0.99,
        }
    }

    fn id(self) -> &'static str {
        match self {
            Self::P50 => "p50",
            Self::P99 => "p99",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Direction {
    LowerIsBetter,
    HigherIsBetter,
}

/// A v1.0 target (PLAN.md, chapter 4) that the baseline's value is checked against.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Target {
    /// `true`: value ≤ limit; `false`: value ≥ limit.
    at_most: bool,
    limit: f64,
}

struct MetricDef {
    scenario: Scenario,
    statistic: Statistic,
    target: Option<Target>,
    target_text: &'static str,
    /// Whether a location test fits the statistic (not for a tail percentile).
    testable: bool,
}

/// The metrics, in output order.
const METRICS: [MetricDef; 8] = [
    MetricDef {
        scenario: Scenario::RunApi,
        statistic: Statistic::P50,
        target: Some(Target {
            at_most: true,
            limit: 5.0,
        }),
        target_text: "≤ 5 ms",
        testable: true,
    },
    MetricDef {
        scenario: Scenario::RunApi,
        statistic: Statistic::P99,
        target: Some(Target {
            at_most: true,
            limit: 10.0,
        }),
        target_text: "≤ 10 ms",
        testable: false,
    },
    MetricDef {
        scenario: Scenario::RunCli,
        statistic: Statistic::P50,
        target: Some(Target {
            at_most: true,
            limit: 20.0,
        }),
        target_text: "≤ 20 ms",
        testable: true,
    },
    MetricDef {
        scenario: Scenario::ReadCold,
        statistic: Statistic::P50,
        target: Some(Target {
            at_most: false,
            limit: 2.0,
        }),
        target_text: "≥ 2 GB/s",
        testable: true,
    },
    MetricDef {
        scenario: Scenario::ReadWarm,
        statistic: Statistic::P50,
        target: None,
        target_text: "–",
        testable: true,
    },
    MetricDef {
        scenario: Scenario::TcpUpload,
        statistic: Statistic::P50,
        target: Some(Target {
            at_most: false,
            limit: 40.0,
        }),
        target_text: "≥ 40 Gbit/s",
        testable: true,
    },
    MetricDef {
        scenario: Scenario::TcpDownload,
        statistic: Statistic::P50,
        target: Some(Target {
            at_most: false,
            limit: 40.0,
        }),
        target_text: "≥ 40 Gbit/s",
        testable: true,
    },
    MetricDef {
        scenario: Scenario::NpmCi,
        statistic: Statistic::P50,
        target: None,
        target_text: "≤ 1.5× native (npm-install.sh)",
        testable: true,
    },
];

/// Unit of a scenario's reported values.
fn unit(scenario: Scenario) -> &'static str {
    match (scenario.kind(), scenario) {
        (_, Scenario::NpmCi) => "s",
        (Kind::Latency, _) => "ms",
        (Kind::ReadThroughput, _) => "GB/s",
        (Kind::NetThroughput, _) => "Gbit/s",
    }
}

fn direction(scenario: Scenario) -> Direction {
    match scenario.kind() {
        Kind::Latency => Direction::LowerIsBetter,
        Kind::ReadThroughput | Kind::NetThroughput => Direction::HigherIsBetter,
    }
}

/// One sample (nanoseconds) in the metric's unit.
#[expect(
    clippy::cast_precision_loss,
    reason = "nanoseconds and byte counts stay far below 2^53"
)]
fn value(scenario: Scenario, ns: u64, bytes: Option<u64>) -> Option<f64> {
    let ns = ns as f64;
    match (scenario.kind(), scenario) {
        (_, Scenario::NpmCi) => Some(ns / 1e9),
        (Kind::Latency, _) => Some(ns / 1e6),
        (Kind::ReadThroughput, _) => bytes.map(|b| b as f64 / ns),
        (Kind::NetThroughput, _) => bytes.map(|b| b as f64 * 8.0 / ns),
    }
}

/// The whole comparison.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Versus {
    pub(crate) baseline: String,
    pub(crate) alpha: f64,
    pub(crate) min_samples: usize,
    /// Number of result documents pooled.
    pub(crate) documents: usize,
    pub(crate) engines: Vec<EngineSummary>,
    /// Problems with the inputs as a whole.
    pub(crate) notes: Vec<String>,
    pub(crate) rows: Vec<Row>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct EngineSummary {
    pub(crate) id: String,
    pub(crate) name: String,
    /// `available`, or why it was skipped.
    pub(crate) status: String,
    pub(crate) version: Option<String>,
    pub(crate) cpus: Option<u64>,
    pub(crate) memory_bytes: Option<u64>,
}

/// One engine's side of a row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Side {
    pub(crate) engine: String,
    /// The statistic in the row's unit; `None` if there are no samples.
    pub(crate) value: Option<f64>,
    pub(crate) n: usize,
    /// `ok`, `skipped`, `failed` or `missing`, with the reason.
    pub(crate) status: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub(crate) struct Gap {
    /// How many times better the baseline is (> 1: better, < 1: worse), in the metric's
    /// direction: other/baseline for latencies, baseline/other for throughput.
    pub(crate) factor: f64,
    /// (baseline − other) / other.
    pub(crate) relative: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub(crate) struct Test {
    pub(crate) p_two_sided: f64,
    /// Cliff's delta on the durations, P(baseline slower) − P(baseline faster): negative means
    /// the baseline tends to be faster.
    pub(crate) cliffs_delta: f64,
    pub(crate) magnitude: Magnitude,
    /// Hodges–Lehmann shift of the durations, baseline − other, in nanoseconds.
    pub(crate) shift_ns: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Verdict {
    /// Significantly better, comparable samples.
    BaselineBetter,
    /// Significantly worse, comparable samples.
    BaselineWorse,
    /// Comparable samples, no significant difference.
    NoSignificantDifference,
    /// The samples do not support a verdict (see `reasons`).
    Withheld,
}

impl Verdict {
    fn text(self) -> &'static str {
        match self {
            Self::BaselineBetter => "better",
            Self::BaselineWorse => "worse",
            Self::NoSignificantDifference => "no significant difference",
            Self::Withheld => "no verdict",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Row {
    /// `run-api p50`.
    pub(crate) metric: String,
    pub(crate) scenario: Scenario,
    pub(crate) statistic: Statistic,
    pub(crate) unit: String,
    pub(crate) direction: Direction,
    /// The v1.0 target, as text.
    pub(crate) target: String,
    /// Whether the baseline meets the target; `None` if there is no target or no value.
    pub(crate) target_met: Option<bool>,
    pub(crate) baseline: Side,
    /// `None` if no other engine was measured.
    pub(crate) other: Option<Side>,
    pub(crate) gap: Option<Gap>,
    pub(crate) test: Option<Test>,
    pub(crate) verdict: Verdict,
    /// Why there is no verdict.
    pub(crate) reasons: Vec<String>,
    /// Conditions of the verdict, e.g. different VM resources.
    pub(crate) notes: Vec<String>,
}

/// Samples of one engine and scenario, pooled over documents.
#[derive(Debug, Default)]
struct Pool {
    ns: Vec<u64>,
    values: Vec<f64>,
    /// Status of the first document without usable samples, if any.
    problem: Option<String>,
}

fn result<'a>(doc: &'a Report, engine: &str, scenario: Scenario) -> Option<&'a ScenarioResult> {
    doc.results
        .iter()
        .find(|r| r.engine == engine && r.scenario == scenario)
}

fn status_text(r: Option<&ScenarioResult>, engine: Option<&EngineReport>) -> String {
    match (r, engine) {
        (Some(r), _) => {
            let status = match r.status {
                ResultStatus::Ok => "ok",
                ResultStatus::Skipped => "skipped",
                ResultStatus::Failed => "failed",
            };
            match &r.reason {
                Some(reason) => format!("{status}: {reason}"),
                None => status.to_owned(),
            }
        }
        (None, Some(e)) => match &e.reason {
            Some(reason) => format!("missing: {reason}"),
            None => "missing: not measured".to_owned(),
        },
        (None, None) => "missing: not in the results".to_owned(),
    }
}

/// Pools the samples of `engine` in the documents where both `engine` and `partner` have usable
/// samples (so both sides come from the same, interleaved runs).
fn pool(docs: &[Report], scenario: Scenario, engine: &str, partner: Option<&str>) -> Pool {
    let mut p = Pool::default();
    for doc in docs {
        let mine = result(doc, engine, scenario);
        let usable = |r: Option<&ScenarioResult>| {
            r.is_some_and(|r| r.status == ResultStatus::Ok && !r.samples.is_empty())
        };
        if !usable(mine) {
            p.problem.get_or_insert_with(|| {
                status_text(mine, doc.engines.iter().find(|e| e.id == engine))
            });
            continue;
        }
        if let Some(partner) = partner
            && !usable(result(doc, partner, scenario))
        {
            continue;
        }
        let r = mine.expect("usable");
        for &ns in &r.samples {
            if let Some(v) = value(scenario, ns, r.bytes) {
                p.ns.push(ns);
                p.values.push(v);
            }
        }
    }
    p
}

fn statistic(values: &[f64], s: Statistic) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    Some(percentile_sorted(&sorted, s.quantile()))
}

#[expect(
    clippy::cast_precision_loss,
    reason = "nanosecond latencies stay far below 2^53"
)]
fn as_f64(v: &[u64]) -> Vec<f64> {
    v.iter().map(|&x| x as f64).collect()
}

/// The image layers an engine ran a role with, if verified.
fn layers<'a>(doc: &'a Report, engine: &str, role: Role) -> Result<&'a [String], String> {
    let e = doc
        .engines
        .iter()
        .find(|e| e.id == engine)
        .ok_or_else(|| format!("{engine} is not in the document"))?;
    let check = e.images.iter().find(|i| i.role == role).ok_or_else(|| {
        format!(
            "{engine}: image layers of the {} image not recorded",
            role.id()
        )
    })?;
    if let Some(err) = &check.error {
        return Err(format!("{engine}: {err}"));
    }
    check
        .info
        .as_ref()
        .map(|i| i.layers.as_slice())
        .filter(|l| !l.is_empty())
        .ok_or_else(|| format!("{engine}: no image layers recorded"))
}

fn engine_summary(e: &EngineReport) -> EngineSummary {
    let v = e.version.as_ref();
    EngineSummary {
        id: e.id.clone(),
        name: e.name.clone(),
        status: match (&e.reason, e.status) {
            (Some(r), _) => format!("skipped: {r}"),
            (None, _) => "available".to_owned(),
        },
        version: v.and_then(|v| v.version.clone()),
        cpus: v.and_then(|v| v.cpus),
        memory_bytes: v.and_then(|v| v.memory_bytes),
    }
}

/// Compares the baseline with every other engine in `docs`.
pub(crate) fn evaluate(docs: &[Report], o: &Options) -> Versus {
    let mut notes = Vec::new();
    let mut engines: Vec<EngineSummary> = Vec::new();
    for doc in docs {
        for e in &doc.engines {
            if !engines.iter().any(|x| x.id == e.id) {
                engines.push(engine_summary(e));
            }
        }
    }
    let hosts: Vec<_> = docs
        .iter()
        .map(|d| {
            (
                &d.host.model,
                &d.host.chip,
                &d.host.macos_version,
                &d.host.arch,
            )
        })
        .collect();
    let same_host = hosts.windows(2).all(|w| w[0] == w[1]);
    if !same_host {
        notes.push("the documents come from different machines: no verdicts".to_owned());
    }
    if docs.len() > 1 {
        notes.push(format!(
            "samples of {} runs are pooled per engine and scenario",
            docs.len()
        ));
    }
    if !engines.iter().any(|e| e.id == o.baseline) {
        notes.push(format!(
            "the baseline `{}` is not in the results",
            o.baseline
        ));
    }
    let others: Vec<&EngineSummary> = engines.iter().filter(|e| e.id != o.baseline).collect();
    let baseline_summary = engines.iter().find(|e| e.id == o.baseline);
    let measured = |s: Scenario| {
        docs.iter()
            .any(|d| d.results.iter().any(|r| r.scenario == s))
    };

    let mut rows = Vec::new();
    for m in &METRICS {
        if !measured(m.scenario) {
            continue;
        }
        let row = |other: Option<&EngineSummary>| {
            metric_row(docs, o, m, baseline_summary, other, same_host)
        };
        if others.is_empty() {
            rows.push(row(None));
        }
        for other in &others {
            rows.push(row(Some(other)));
        }
    }
    Versus {
        baseline: o.baseline.clone(),
        alpha: o.alpha,
        min_samples: o.min_samples,
        documents: docs.len(),
        engines,
        notes,
        rows,
    }
}

fn metric_row(
    docs: &[Report],
    o: &Options,
    m: &MetricDef,
    baseline_engine: Option<&EngineSummary>,
    other_engine: Option<&EngineSummary>,
    same_host: bool,
) -> Row {
    let other_id = other_engine.map(|e| e.id.as_str());
    let base = pool(docs, m.scenario, &o.baseline, other_id);
    let base_alone = pool(docs, m.scenario, &o.baseline, None);
    let side = |engine: &str, p: &Pool| side(engine, p, m.statistic);
    // The target is judged on all of the baseline's samples, not only those paired with this
    // engine.
    let target_met = match (m.target, statistic(&base_alone.values, m.statistic)) {
        (Some(t), Some(v)) => Some(if t.at_most {
            v <= t.limit
        } else {
            v >= t.limit
        }),
        _ => None,
    };
    let mut row = Row {
        metric: format!("{} {}", m.scenario.id(), m.statistic.id()),
        scenario: m.scenario,
        statistic: m.statistic,
        unit: unit(m.scenario).to_owned(),
        direction: direction(m.scenario),
        target: m.target_text.to_owned(),
        target_met,
        baseline: side(
            &o.baseline,
            if other_id.is_some() {
                &base
            } else {
                &base_alone
            },
        ),
        other: None,
        gap: None,
        test: None,
        verdict: Verdict::Withheld,
        reasons: Vec::new(),
        notes: Vec::new(),
    };
    if base_alone.values.len() < o.min_samples && !base_alone.values.is_empty() {
        row.notes.push(format!(
            "target check on {} samples (fewer than {})",
            base_alone.values.len(),
            o.min_samples
        ));
    }
    let Some(other_id) = other_id else {
        row.reasons.push("no other engine measured".to_owned());
        return row;
    };
    let other = pool(docs, m.scenario, other_id, Some(&o.baseline));
    row.other = Some(side(other_id, &other));

    let (Some(bv), Some(ov)) = (
        statistic(&base.values, m.statistic),
        statistic(&other.values, m.statistic),
    ) else {
        // Show what the baseline has even if the other engine has nothing to pair it with.
        row.baseline = side(&o.baseline, &base_alone);
        if base_alone.values.is_empty() {
            row.reasons
                .push(format!("{}: {}", o.baseline, row.baseline.status));
        }
        if other.values.is_empty() {
            let status = row.other.as_ref().map_or_default(|s| s.status.clone());
            row.reasons.push(format!("{other_id}: {status}"));
        }
        return row;
    };
    let factor = match direction(m.scenario) {
        Direction::LowerIsBetter => ov / bv,
        Direction::HigherIsBetter => bv / ov,
    };
    row.gap = Some(Gap {
        factor,
        relative: (bv - ov) / ov,
    });

    row.test = test(&base.ns, &other.ns);

    let comparable = Comparable {
        docs,
        baseline: &o.baseline,
        other: other_id,
        role: m.scenario.role(),
        min_samples: o.min_samples,
        same_host,
    };
    row.reasons
        .extend(comparable.reasons(m.testable, base.values.len(), other.values.len()));
    row.reasons.dedup();
    if let (Some(b), Some(x)) = (baseline_engine, other_engine)
        && (b.cpus != x.cpus || b.memory_bytes != x.memory_bytes)
    {
        row.notes.push(format!(
            "VM resources differ: {} {}, {} {}",
            b.id,
            resources(b),
            x.id,
            resources(x)
        ));
    }
    if row.reasons.is_empty() {
        row.verdict = decide(row.test, o.alpha);
    }
    row
}

/// The verdict for comparable samples.
fn decide(test: Option<Test>, alpha: f64) -> Verdict {
    match test {
        Some(t) if t.p_two_sided < alpha && t.shift_ns < 0.0 => Verdict::BaselineBetter,
        Some(t) if t.p_two_sided < alpha => Verdict::BaselineWorse,
        Some(_) => Verdict::NoSignificantDifference,
        None => Verdict::Withheld,
    }
}

fn side(engine: &str, p: &Pool, s: Statistic) -> Side {
    Side {
        engine: engine.to_owned(),
        value: statistic(&p.values, s),
        n: p.values.len(),
        status: if p.values.is_empty() {
            p.problem
                .clone()
                .unwrap_or_else(|| "missing: no samples".to_owned())
        } else {
            "ok".to_owned()
        },
    }
}

/// Two-sided Mann-Whitney U test and effect sizes on the durations.
fn test(base_ns: &[u64], other_ns: &[u64]) -> Option<Test> {
    let (bt, ot) = (as_f64(base_ns), as_f64(other_ns));
    let t = mann_whitney_u(&bt, &ot)?;
    let delta = cliffs_delta(&t, bt.len(), ot.len());
    Some(Test {
        p_two_sided: t.p_two_sided,
        cliffs_delta: delta,
        magnitude: Magnitude::of(delta),
        shift_ns: hodges_lehmann(&bt, &ot)?,
    })
}

/// What has to hold for a verdict between two engines.
struct Comparable<'a> {
    docs: &'a [Report],
    baseline: &'a str,
    other: &'a str,
    role: Role,
    min_samples: usize,
    same_host: bool,
}

impl Comparable<'_> {
    /// Why the samples do not support a verdict; empty if they do.
    fn reasons(&self, testable: bool, n_base: usize, n_other: usize) -> Vec<String> {
        let mut reasons = Vec::new();
        if !testable {
            reasons
                .push("tail percentile: descriptive only, the test compares locations".to_owned());
        }
        if !self.same_host {
            reasons.push("measured on different machines".to_owned());
        }
        if n_base != n_other {
            reasons.push(format!("unequal sample sizes ({n_base} vs {n_other})"));
        }
        if n_base.min(n_other) < self.min_samples {
            reasons.push(format!(
                "fewer than {} samples per engine ({n_base} / {n_other})",
                self.min_samples
            ));
        }
        for doc in self.docs {
            match (
                layers(doc, self.baseline, self.role),
                layers(doc, self.other, self.role),
            ) {
                (Ok(a), Ok(b)) if a == b => {}
                (Ok(_), Ok(_)) => {
                    reasons.push(format!("different {} image layers", self.role.id()));
                }
                (Err(e), _) | (_, Err(e)) => reasons.push(e),
            }
        }
        reasons
    }
}

fn resources(e: &EngineSummary) -> String {
    #[expect(
        clippy::cast_precision_loss,
        reason = "memory sizes stay far below 2^53"
    )]
    let mem = e.memory_bytes.map_or_else(
        || "? GiB".to_owned(),
        |b| format!("{:.1} GiB", b as f64 / f64::from(1u32 << 30)),
    );
    format!(
        "{} vCPU / {mem}",
        e.cpus.map_or_else(|| "?".to_owned(), |c| c.to_string())
    )
}

fn format_value(v: Option<f64>, unit: &str) -> String {
    match v {
        None => "–".to_owned(),
        Some(v) if unit == "ms" => format!("{v:.2} ms"),
        Some(v) if unit == "s" => format!("{v:.2} s"),
        Some(v) => format!("{v:.2} {unit}"),
    }
}

fn gap_text(g: Option<Gap>, kind: Kind) -> String {
    let Some(g) = g else {
        return "–".to_owned();
    };
    let (better, worse) = match kind {
        Kind::Latency => ("faster", "slower"),
        Kind::ReadThroughput | Kind::NetThroughput => ("higher", "lower"),
    };
    if g.factor >= 1.0 {
        format!("{:.2}× {better}", g.factor)
    } else {
        format!("{:.2}× {worse}", 1.0 / g.factor)
    }
}

/// Renders the comparison as a table for the terminal (Markdown-compatible).
pub(crate) fn render(v: &Versus) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "## {} versus other engines\n\nPer metric and engine; a verdict needs ≥ {} samples on \
         both, equal sample sizes, one machine and verified equal image layers (two-sided \
         Mann-Whitney U, p < {}). No overall winner is derived.\n",
        v.baseline, v.min_samples, v.alpha
    );
    out.push_str("| Engine | Version | VM resources | Status |\n|---|---|---|---|\n");
    for e in &v.engines {
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} |",
            e.id,
            e.version.as_deref().unwrap_or("–"),
            resources(e),
            e.status.replace('|', "\\|")
        );
    }
    out.push('\n');
    let _ = write!(
        out,
        "| Metric | Better | Target | {b} | {b} meets | vs | Other | n {b} / other | Gap ({b}) | p | Cliff's δ | Verdict ({b}) |\n\
         |---|---|---|---|---|---|---|---|---|---|---|---|\n",
        b = v.baseline
    );
    let mut notes = Vec::new();
    for r in &v.rows {
        let better = match r.direction {
            Direction::LowerIsBetter => "lower",
            Direction::HigherIsBetter => "higher",
        };
        let meets = match r.target_met {
            Some(true) => "yes",
            Some(false) => "no",
            None => "–",
        };
        let (other_name, other_value, other_n) = match &r.other {
            Some(o) => (
                o.engine.as_str(),
                format_value(o.value, &r.unit),
                o.n.to_string(),
            ),
            None => ("–", "–".to_owned(), "–".to_owned()),
        };
        let (p, delta) = match r.test {
            Some(t) => (
                if t.p_two_sided < 1e-4 {
                    "< 0.0001".to_owned()
                } else {
                    format!("{:.4}", t.p_two_sided)
                },
                format!("{:+.2}", t.cliffs_delta),
            ),
            None => ("–".to_owned(), "–".to_owned()),
        };
        let _ = writeln!(
            out,
            "| {} | {better} | {} | {} | {meets} | {other_name} | {other_value} | {} / {other_n} | {} | {p} | {delta} | {} |",
            r.metric,
            r.target,
            format_value(r.baseline.value, &r.unit),
            r.baseline.n,
            gap_text(r.gap, r.scenario.kind()),
            r.verdict.text(),
        );
        let label = match &r.other {
            Some(o) => format!("{} vs {}", r.metric, o.engine),
            None => r.metric.clone(),
        };
        for text in r.reasons.iter().chain(&r.notes) {
            notes.push(format!("{label}: {text}"));
        }
    }
    notes.extend(v.notes.iter().cloned());
    notes.dedup();
    if !notes.is_empty() {
        out.push_str("\n**Notes**\n\n");
        for n in notes {
            let _ = writeln!(out, "- {}", n.replace('|', "\\|"));
        }
    }
    out.push_str(
        "\nGap: how many times faster (latency) or higher (throughput) the baseline's value is; \
         below 1× it is behind. Cliff's δ is computed on the durations: negative means the \
         baseline tends to be faster. Method: `bench/methodology.md`, \"Engine comparison\".\n",
    );
    out
}

#[cfg(test)]
mod tests {
    use hafen_core::host::Host;

    use super::super::docker::{EngineVersion, ImageInfo};
    use super::super::images::ImageCheck;
    use super::super::report::{Config, EngineStatus, Environment};
    use super::super::scenario::Order;
    use super::*;

    fn engine(id: &str, cpus: u64, layers: &[&str]) -> EngineReport {
        EngineReport {
            id: id.into(),
            name: id.into(),
            status: EngineStatus::Available,
            reason: None,
            endpoint: Some(format!("unix:///tmp/{id}.sock")),
            source: None,
            version: Some(EngineVersion {
                version: Some("1.0".into()),
                cpus: Some(cpus),
                memory_bytes: Some(1 << 30),
                ..EngineVersion::default()
            }),
            image_id: None,
            images: [Role::Run, Role::Io, Role::Install]
                .into_iter()
                .map(|role| ImageCheck {
                    role,
                    reference: "x@sha256:1".into(),
                    pulled: false,
                    info: Some(ImageInfo {
                        id: "sha256:c".into(),
                        os: Some("linux".into()),
                        architecture: Some("arm64".into()),
                        variant: None,
                        layers: layers.iter().map(|l| (*l).to_owned()).collect(),
                    }),
                    error: None,
                })
                .collect(),
            cleanup: None,
        }
    }

    fn samples(center_ms: u64, n: u64) -> Vec<u64> {
        (0..n)
            .map(|i| center_ms * 1_000_000 + (i * 7 % n) * 10_000)
            .collect()
    }

    fn result(
        engine: &str,
        scenario: Scenario,
        samples: Vec<u64>,
        bytes: Option<u64>,
    ) -> ScenarioResult {
        ScenarioResult {
            engine: engine.into(),
            scenario,
            status: ResultStatus::Ok,
            reason: None,
            unit: "ns".into(),
            warmup: vec![],
            summary: hafen_core::bench::stats::Summary::of(&samples),
            samples,
            bytes,
        }
    }

    fn doc(engines: Vec<EngineReport>, results: Vec<ScenarioResult>) -> Report {
        Report {
            format: super::super::report::FORMAT.into(),
            schema_version: super::super::report::SCHEMA_VERSION,
            hafen_version: "0.0.0".into(),
            revision: None,
            started_at: String::new(),
            finished_at: String::new(),
            host: Host {
                os: "macos".into(),
                arch: "aarch64".into(),
                macos_version: None,
                model: Some("Mac17,1".into()),
                chip: Some("Apple M5 Pro".into()),
                cpus: Some(18),
                memory_bytes: Some(64 << 30),
            },
            environment: Environment {
                power_source: None,
                low_power_mode: None,
                load_average: None,
            },
            config: Config {
                iterations: 30,
                warmup: 5,
                order: Order::Interleaved,
                image: "alpine".into(),
                timeout_secs: 60,
                scenarios: vec![],
                workload: None,
            },
            engines,
            results,
            comparison: None,
        }
    }

    #[test]
    fn faster_baseline_with_comparable_samples_gets_a_verdict() {
        let d = doc(
            vec![
                engine("hafen", 2, &["sha256:a"]),
                engine("orb", 2, &["sha256:a"]),
            ],
            vec![
                result("hafen", Scenario::RunApi, samples(3, 30), None),
                result("orb", Scenario::RunApi, samples(6, 30), None),
            ],
        );
        let v = evaluate(&[d], &Options::default());
        let p50 = &v.rows[0];
        assert_eq!(p50.metric, "run-api p50");
        assert_eq!(p50.direction, Direction::LowerIsBetter);
        assert_eq!(p50.target_met, Some(true));
        assert_eq!(p50.verdict, Verdict::BaselineBetter, "{p50:?}");
        let gap = p50.gap.expect("gap");
        assert!((gap.factor - 6.145 / 3.145).abs() < 0.01, "{gap:?}");
        assert!(p50.test.expect("test").cliffs_delta < -0.99);
        assert!(p50.notes.is_empty(), "{:?}", p50.notes);
        // The p99 row is descriptive only.
        let p99 = &v.rows[1];
        assert_eq!(p99.metric, "run-api p99");
        assert_eq!(p99.verdict, Verdict::Withheld);
        assert!(p99.reasons[0].contains("descriptive only"));
        // No row for scenarios that were not measured.
        assert_eq!(v.rows.len(), 2);
    }

    #[test]
    fn slower_and_equal_baselines() {
        let d = doc(
            vec![
                engine("hafen", 2, &["sha256:a"]),
                engine("orb", 2, &["sha256:a"]),
            ],
            vec![
                result("hafen", Scenario::RunCli, samples(30, 30), None),
                result("orb", Scenario::RunCli, samples(20, 30), None),
                result("hafen", Scenario::NpmCi, samples(9000, 30), None),
                result("orb", Scenario::NpmCi, samples(9000, 30), None),
            ],
        );
        let v = evaluate(&[d], &Options::default());
        let cli = v
            .rows
            .iter()
            .find(|r| r.metric == "run-cli p50")
            .expect("row");
        assert_eq!(cli.verdict, Verdict::BaselineWorse);
        assert_eq!(cli.target_met, Some(false));
        assert!(cli.gap.expect("gap").factor < 1.0);
        let npm = v
            .rows
            .iter()
            .find(|r| r.metric == "npm-ci p50")
            .expect("row");
        assert_eq!(npm.unit, "s");
        assert_eq!(npm.verdict, Verdict::NoSignificantDifference);
        assert_eq!(npm.target_met, None);
    }

    #[test]
    fn throughput_is_higher_is_better() {
        // 1 GiB in 0.5 s ≈ 2.15 GB/s ≈ 17.2 Gbit/s.
        let gib = 1u64 << 30;
        let d = doc(
            vec![
                engine("hafen", 2, &["sha256:a"]),
                engine("orb", 2, &["sha256:a"]),
            ],
            vec![
                result("hafen", Scenario::ReadCold, samples(500, 30), Some(gib)),
                result("orb", Scenario::ReadCold, samples(1000, 30), Some(gib)),
                result("hafen", Scenario::TcpUpload, samples(500, 30), Some(gib)),
                result("orb", Scenario::TcpUpload, samples(250, 30), Some(gib)),
            ],
        );
        let v = evaluate(&[d], &Options::default());
        let read = &v.rows[0];
        assert_eq!(
            (read.metric.as_str(), read.unit.as_str()),
            ("read-cold p50", "GB/s")
        );
        assert_eq!(read.direction, Direction::HigherIsBetter);
        assert!((read.baseline.value.expect("value") - 2.146).abs() < 0.01);
        assert_eq!(read.target_met, Some(true));
        assert_eq!(read.verdict, Verdict::BaselineBetter);
        assert!((read.gap.expect("gap").factor - 2.0).abs() < 0.01);
        let up = &v.rows[1];
        assert_eq!(up.unit, "Gbit/s");
        assert!((up.baseline.value.expect("value") - 17.17).abs() < 0.05);
        assert_eq!(up.target_met, Some(false));
        assert_eq!(up.verdict, Verdict::BaselineWorse);
        assert!(render(&v).contains("2.00× higher"));
    }

    #[test]
    fn unequal_samples_get_no_verdict() {
        let d = doc(
            vec![
                engine("hafen", 2, &["sha256:a"]),
                engine("orb", 18, &["sha256:b"]),
            ],
            vec![
                result("hafen", Scenario::RunApi, samples(3, 30), None),
                result("orb", Scenario::RunApi, samples(6, 10), None),
            ],
        );
        let v = evaluate(&[d], &Options::default());
        let row = &v.rows[0];
        assert_eq!(row.verdict, Verdict::Withheld);
        let reasons = row.reasons.join("; ");
        assert!(
            reasons.contains("unequal sample sizes (30 vs 10)"),
            "{reasons}"
        );
        assert!(reasons.contains("fewer than 30 samples"), "{reasons}");
        assert!(reasons.contains("different run image layers"), "{reasons}");
        assert!(
            row.notes[0].contains("VM resources differ: hafen 2 vCPU / 1.0 GiB, orb 18 vCPU"),
            "{:?}",
            row.notes
        );
        // The gap is still shown, descriptively.
        assert!(row.gap.is_some());
    }

    #[test]
    fn failed_and_missing_engines_are_reported_honestly() {
        let mut failed = result("orb", Scenario::RunApi, vec![], None);
        failed.status = ResultStatus::Failed;
        failed.reason = Some("container create failed".into());
        let mut skipped = engine("kiri", 2, &[]);
        skipped.status = EngineStatus::Skipped;
        skipped.reason = Some("not installed".into());
        let d = doc(
            vec![
                engine("hafen", 2, &["sha256:a"]),
                engine("orb", 2, &["sha256:a"]),
                skipped,
            ],
            vec![
                result("hafen", Scenario::RunApi, samples(3, 30), None),
                failed,
            ],
        );
        let v = evaluate(&[d], &Options::default());
        let orb = v
            .rows
            .iter()
            .find(|r| r.other.as_ref().is_some_and(|o| o.engine == "orb"))
            .expect("row");
        assert_eq!(orb.verdict, Verdict::Withheld);
        assert_eq!(orb.reasons, ["orb: failed: container create failed"]);
        let kiri = v
            .rows
            .iter()
            .find(|r| r.other.as_ref().is_some_and(|o| o.engine == "kiri"))
            .expect("row");
        assert_eq!(kiri.reasons, ["kiri: missing: not installed"]);
        // The baseline's own value and target check do not depend on the partner.
        assert_eq!(orb.target_met, Some(true));
        assert!(
            v.engines
                .iter()
                .any(|e| e.status == "skipped: not installed")
        );
        let table = render(&v);
        assert!(
            table.contains("| run-api p50 | lower | ≤ 5 ms |"),
            "{table}"
        );
        assert!(table.contains("no verdict"), "{table}");
        assert!(!table.contains("winner:"));
    }

    #[test]
    fn baseline_alone_still_checks_targets() {
        let d = doc(
            vec![engine("hafen", 2, &["sha256:a"])],
            vec![result("hafen", Scenario::RunApi, samples(3, 5), None)],
        );
        let v = evaluate(&[d], &Options::default());
        assert_eq!(v.rows[0].target_met, Some(true));
        assert_eq!(v.rows[0].reasons, ["no other engine measured"]);
        assert!(v.rows[0].notes[0].contains("target check on 5 samples"));
    }

    #[test]
    fn documents_from_different_machines_get_no_verdict() {
        let make = || {
            doc(
                vec![
                    engine("hafen", 2, &["sha256:a"]),
                    engine("orb", 2, &["sha256:a"]),
                ],
                vec![
                    result("hafen", Scenario::RunApi, samples(3, 30), None),
                    result("orb", Scenario::RunApi, samples(6, 30), None),
                ],
            )
        };
        let mut other = make();
        other.host.chip = Some("Apple M2".into());
        let v = evaluate(&[make(), other], &Options::default());
        assert_eq!(v.rows[0].baseline.n, 60);
        assert_eq!(v.rows[0].verdict, Verdict::Withheld);
        assert!(v.notes.iter().any(|n| n.contains("different machines")));
    }
}

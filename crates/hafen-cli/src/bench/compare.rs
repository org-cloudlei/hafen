//! `hafen bench compare`: the statistical regression gate (ADR-010) over result files.
//!
//! The statistics and the gate rule live in `hafen_core::bench::{compare, gate}`; this module
//! reads the files, renders the result as Markdown (for terminals, CI step summaries and pull
//! request comments) or JSON, and maps the outcome to the exit code.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::Context as _;
use hafen_core::bench::compare::{
    DEFAULT_ALPHA, DEFAULT_MAX_REGRESSION, DEFAULT_MIN_SAMPLES, Thresholds, Verdict,
};
use hafen_core::bench::gate::{self, Document, GateReport, Outcome};

/// A scenario regressed: significant and above the threshold.
const EXIT_REGRESSION: u8 = 1;
/// A result file could not be read or is not a `hafen-bench` v1 document.
const EXIT_INVALID_INPUT: u8 = 3;

#[derive(Debug, clap::Args)]
pub(crate) struct CompareArgs {
    /// Result files of the base revision (e.g. `main`). Several files, e.g. the rounds of an
    /// alternating run, are pooled per scenario.
    #[arg(long, required = true, num_args = 1.., value_name = "FILE")]
    base: Vec<PathBuf>,

    /// Result files of the revision under test (e.g. the pull request), pooled like `--base`.
    #[arg(long, required = true, num_args = 1.., value_name = "FILE")]
    head: Vec<PathBuf>,

    /// Significance level of the one-sided Mann-Whitney U test "head is slower".
    #[arg(long, default_value_t = DEFAULT_ALPHA, value_parser = fraction)]
    alpha: f64,

    /// Slowdown in percent (Hodges–Lehmann shift relative to the base median) above which a
    /// significant change blocks.
    #[arg(long, default_value_t = DEFAULT_MAX_REGRESSION * 100.0, value_name = "PERCENT",
          value_parser = percent)]
    max_regression: f64,

    /// Samples per side below which a regression only warns.
    #[arg(long, default_value_t = DEFAULT_MIN_SAMPLES, value_name = "N")]
    min_samples: usize,
}

fn fraction(s: &str) -> Result<f64, String> {
    let v: f64 = s.parse().map_err(|e| format!("{e}"))?;
    if v > 0.0 && v < 1.0 {
        Ok(v)
    } else {
        Err("must be between 0 and 1 (exclusive)".to_owned())
    }
}

fn percent(s: &str) -> Result<f64, String> {
    let v: f64 = s.parse().map_err(|e| format!("{e}"))?;
    if v.is_finite() && v >= 0.0 {
        Ok(v)
    } else {
        Err("must be a non-negative number".to_owned())
    }
}

/// Runs `hafen bench compare`.
pub(crate) fn run(args: &CompareArgs, json: bool) -> anyhow::Result<ExitCode> {
    let (base, head) = match (read_all(&args.base), read_all(&args.head)) {
        (Ok(b), Ok(h)) => (b, h),
        (Err(e), _) | (_, Err(e)) => {
            eprintln!("hafen bench compare: {e:#}");
            return Ok(ExitCode::from(EXIT_INVALID_INPUT));
        }
    };
    let thresholds = Thresholds {
        alpha: args.alpha,
        max_regression: args.max_regression / 100.0,
        min_samples: args.min_samples,
    };
    let report = gate::evaluate(&base, &head, &thresholds);
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", render_markdown(&report));
    }
    Ok(match report.outcome {
        Outcome::Fail => ExitCode::from(EXIT_REGRESSION),
        Outcome::Warn | Outcome::Pass => ExitCode::SUCCESS,
    })
}

fn read_all(paths: &[PathBuf]) -> anyhow::Result<Vec<Document>> {
    paths.iter().map(|p| read(p)).collect()
}

fn read(path: &Path) -> anyhow::Result<Document> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("could not read {}", path.display()))?;
    let doc: Document = serde_json::from_str(&text)
        .with_context(|| format!("{} is not a hafen-bench result document", path.display()))?;
    doc.validate()
        .with_context(|| format!("{} cannot be compared", path.display()))?;
    Ok(doc)
}

/// Renders the gate result as GitHub-flavored Markdown.
pub(crate) fn render_markdown(report: &GateReport) -> String {
    let mut out = String::new();
    let headline = match report.outcome {
        Outcome::Fail => "❌ regression, blocks the merge",
        Outcome::Warn => "⚠️ warning, a maintainer decides",
        Outcome::Pass => "✅ no regression",
    };
    let _ = writeln!(out, "## Benchmark regression gate: {headline}\n");
    let side = |s: &gate::Side| {
        let revisions: Vec<String> = s
            .revisions
            .iter()
            .map(|r| format!("`{}`", short(r)))
            .collect();
        format!(
            "{} ({} run{})",
            revisions.join(", "),
            s.documents,
            if s.documents == 1 { "" } else { "s" }
        )
    };
    let t = &report.thresholds;
    let _ = writeln!(
        out,
        "Base {} · head {}. Blocks if head is slower with p < {} **and** by more than {} \
         (ADR-010); warns if only one holds.\n",
        side(&report.base),
        side(&report.head),
        t.alpha,
        format_percent(t.max_regression, false),
    );
    if !report.scenarios.is_empty() {
        out.push_str(
            "| Engine | Scenario | n base / head | Base p50 | Head p50 | Change | p (slower) | \
             Cliff's δ | Verdict |\n|---|---|---|---|---|---|---|---|---|\n",
        );
    }
    for s in &report.scenarios {
        let verdict = match s.verdict {
            Some(Verdict::Regression) => "❌ regression",
            Some(Verdict::Warning) => "⚠️ warning",
            Some(Verdict::Pass) => "✅ pass",
            Some(Verdict::Improvement) => "🚀 faster",
            None => "⚠️ not compared",
        };
        match &s.comparison {
            Some(c) => {
                let _ = writeln!(
                    out,
                    "| {} | {} | {} / {} | {} | {} | {} | {} | {:+.2} ({}) | {verdict} |",
                    s.engine,
                    s.scenario,
                    c.n_base,
                    c.n_head,
                    format_ns(c.median_base),
                    format_ns(c.median_head),
                    format_percent(c.relative_change, true),
                    format_p(c.test.p_greater),
                    c.cliffs_delta,
                    c.magnitude.id(),
                );
            }
            None => {
                let _ = writeln!(
                    out,
                    "| {} | {} | – | – | – | – | – | – | {verdict}: {} |",
                    s.engine,
                    s.scenario,
                    s.reason.as_deref().unwrap_or("no data").replace('|', "\\|"),
                );
            }
        }
    }
    let notes: Vec<String> = report
        .notes
        .iter()
        .cloned()
        .chain(report.scenarios.iter().filter_map(|s| {
            let note = s.comparison.as_ref()?.note.as_ref()?;
            Some(format!("{} / {}: {note}", s.engine, s.scenario))
        }))
        .collect();
    if !notes.is_empty() {
        out.push_str("\n**Notes**\n\n");
        for n in notes {
            let _ = writeln!(out, "- {n}");
        }
    }
    out.push_str(
        "\n<details><summary>Method</summary>\n\n\
         Change is the Hodges–Lehmann shift (median of all pairwise differences head − base) \
         relative to the base median. p is the one-sided Mann-Whitney U test for \"head is \
         slower\" (exact for small samples without ties, otherwise normal approximation with tie \
         and continuity correction). Cliff's δ = P(head > base) − P(head < base). Samples of \
         all runs of a side are pooled. See `bench/methodology.md`, section \"Regression \
         gate\".\n\n</details>\n",
    );
    out
}

/// First 10 characters of a commit, keeping a `-dirty` suffix.
fn short(revision: &str) -> String {
    match revision.strip_suffix("-dirty") {
        Some(commit) => format!("{}-dirty", commit.chars().take(10).collect::<String>()),
        None => revision.chars().take(10).collect(),
    }
}

/// Nanoseconds in a readable unit.
fn format_ns(ns: f64) -> String {
    match ns.abs() {
        v if v >= 1e9 => format!("{:.3} s", ns / 1e9),
        v if v >= 1e6 => format!("{:.2} ms", ns / 1e6),
        v if v >= 1e3 => format!("{:.2} µs", ns / 1e3),
        _ => format!("{ns:.0} ns"),
    }
}

fn format_percent(fraction: f64, signed: bool) -> String {
    if signed {
        format!("{:+.1} %", fraction * 100.0)
    } else {
        format!("{} %", fraction * 100.0)
    }
}

fn format_p(p: f64) -> String {
    if p < 1e-4 {
        "< 0.0001".to_owned()
    } else {
        format!("{p:.4}")
    }
}

#[cfg(test)]
mod tests {
    use hafen_core::bench::compare::{Comparison, Magnitude, MannWhitney, Method};
    use hafen_core::bench::gate::{ScenarioReport, Side};

    use super::*;

    fn comparison(verdict: Verdict) -> Comparison {
        Comparison {
            n_base: 30,
            n_head: 30,
            median_base: 150_000_000.0,
            median_head: 160_500_000.0,
            shift: 10_500_000.0,
            relative_change: 0.07,
            cliffs_delta: 0.9,
            magnitude: Magnitude::Large,
            test: MannWhitney {
                u: 855.0,
                method: Method::Asymptotic,
                p_greater: 0.000_01,
                p_less: 0.999_99,
                p_two_sided: 0.000_02,
            },
            significant: true,
            above_threshold: true,
            verdict,
            note: None,
        }
    }

    #[test]
    fn renders_a_failing_gate() {
        let report = GateReport {
            outcome: Outcome::Fail,
            thresholds: Thresholds::default(),
            base: Side {
                documents: 3,
                revisions: vec!["0123456789abcdef".to_owned()],
            },
            head: Side {
                documents: 1,
                revisions: vec!["fedcba9876543210-dirty".to_owned()],
            },
            notes: vec!["different machines".to_owned()],
            scenarios: vec![
                ScenarioReport {
                    engine: "hafen-vmm".to_owned(),
                    scenario: "vm-cold-start".to_owned(),
                    verdict: Some(Verdict::Regression),
                    reason: None,
                    comparison: Some(comparison(Verdict::Regression)),
                },
                ScenarioReport {
                    engine: "hafen-vmm".to_owned(),
                    scenario: "vm-restore".to_owned(),
                    verdict: None,
                    reason: Some("failed: a|b".to_owned()),
                    comparison: None,
                },
            ],
        };
        let md = render_markdown(&report);
        assert!(
            md.starts_with("## Benchmark regression gate: ❌ regression"),
            "{md}"
        );
        assert!(md.contains("Base `0123456789` (3 runs) · head `fedcba9876-dirty` (1 run)"));
        assert!(md.contains("p < 0.01 **and** by more than 5 %"), "{md}");
        assert!(md.contains(
            "| hafen-vmm | vm-cold-start | 30 / 30 | 150.00 ms | 160.50 ms | +7.0 % | < 0.0001 \
             | +0.90 (large) | ❌ regression |"
        ));
        assert!(md.contains("| ⚠️ not compared: failed: a\\|b |"), "{md}");
        assert!(md.contains("- different machines"));
    }

    #[test]
    fn formats_values() {
        assert_eq!(format_ns(512.0), "512 ns");
        assert_eq!(format_ns(740_000.0), "740.00 µs");
        assert_eq!(format_ns(154_800_000.0), "154.80 ms");
        assert_eq!(format_ns(2_500_000_000.0), "2.500 s");
        assert_eq!(format_percent(-0.0234, true), "-2.3 %");
        assert_eq!(format_p(0.012_34), "0.0123");
        assert_eq!(short("abc"), "abc");
    }

    #[test]
    fn validates_thresholds() {
        assert_eq!(fraction("0.05"), Ok(0.05));
        assert!(fraction("1").is_err());
        assert!(fraction("x").is_err());
        assert_eq!(percent("5"), Ok(5.0));
        assert!(percent("-1").is_err());
    }
}

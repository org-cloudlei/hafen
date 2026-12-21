//! Results of a Compose E2E run: `results.json` and a Markdown summary.
//!
//! Schema (version 2) of `results.json`:
//!
//! ```text
//! { schema: 2, date, duration_s, hafen_commit, partial, selection: {areas, filters},
//!   compose: {tag, commit, mode}, go, docker_cli, buildx, parallel,
//!   engine: {name, version, api_version, os, arch},
//!   suite_total,
//!   verdict: {green, reasons: [..]},
//!   totals: {pass, fail, skip, blocked, total},
//!   areas: [{area, pass, fail, skip, blocked, total}],
//!   dependencies: [{dependency, what, pass, fail, skip, blocked, total}],
//!   without_dependency: {pass, fail, skip, blocked, total},
//!   tests: [{name, file, area, needs: [..], upstream_skip, status, duration_s, message?}] }
//! ```
//!
//! `suite_total` is the number of tests the pinned package has on this platform. `verdict` is
//! the acceptance result for #51: `green` only for a complete run (every test of the package,
//! no `--area`/`--filter`) against Hafen in which no test failed or was blocked and every skip
//! is one of upstream's unconditional ones (`upstream_skip`: the test's first statement is
//! `t.Skip`, read from the pinned source). `reasons` says why a run is not green.
//! `cargo xtask compose verdict` recomputes it from the other fields.
//! Schema 2 added `suite_total`, `verdict` and `upstream_skip`.
//!
//! `partial` is true when `--area` or `--filter` narrowed the selection: such counts are not the
//! suite's result. A test with several dependencies counts once under each of them in
//! `dependencies`; `without_dependency` counts tests without a dependency label. These labels
//! describe coverage. A failure needs the test log to establish its cause.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use super::catalog::{Classified, DEPENDENCIES};
use crate::moby::gotest::{Status, TestResult};
use crate::moby::json::{Value, object};
use crate::moby::report::Engine;

pub(crate) const SCHEMA: usize = 2;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Record {
    pub(crate) test: Classified,
    pub(crate) result: TestResult,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Meta {
    pub(crate) date: String,
    pub(crate) duration: f64,
    pub(crate) hafen_commit: Option<String>,
    pub(crate) partial: bool,
    pub(crate) areas: Vec<String>,
    pub(crate) filters: Vec<String>,
    pub(crate) compose_tag: String,
    pub(crate) compose_commit: String,
    pub(crate) go: String,
    pub(crate) docker_cli: String,
    pub(crate) buildx: String,
    pub(crate) parallel: usize,
    pub(crate) engine: Engine,
    /// Tests of the pinned package on this platform, selected or not.
    pub(crate) suite_total: usize,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Counts {
    pub(crate) pass: usize,
    pub(crate) fail: usize,
    pub(crate) skip: usize,
    pub(crate) blocked: usize,
}

impl Counts {
    fn of<'a>(records: impl IntoIterator<Item = &'a Record>) -> Self {
        let mut counts = Counts::default();
        for record in records {
            match record.result.status {
                Status::Pass => counts.pass += 1,
                Status::Fail => counts.fail += 1,
                Status::Skip => counts.skip += 1,
                Status::Blocked => counts.blocked += 1,
            }
        }
        counts
    }

    pub(crate) fn total(self) -> usize {
        self.pass + self.fail + self.skip + self.blocked
    }

    fn members(self) -> Vec<(String, Value)> {
        [
            ("pass", self.pass),
            ("fail", self.fail),
            ("skip", self.skip),
            ("blocked", self.blocked),
            ("total", self.total()),
        ]
        .into_iter()
        .map(|(key, n)| (key.to_owned(), n.into()))
        .collect()
    }

    fn to_value(self) -> Value {
        Value::Object(self.members())
    }
}

pub(crate) fn totals(records: &[Record]) -> Counts {
    Counts::of(records)
}

/// Counts per area, sorted by area name.
pub(crate) fn by_area(records: &[Record]) -> Vec<(String, Counts)> {
    let mut areas: BTreeMap<&str, Vec<&Record>> = BTreeMap::new();
    for record in records {
        areas.entry(&record.test.area).or_default().push(record);
    }
    areas
        .into_iter()
        .map(|(area, list)| (area.to_owned(), Counts::of(list)))
        .collect()
}

/// Counts of the tests that need each dependency, in `DEPENDENCIES` order; unused ones are left
/// out.
pub(crate) fn by_dependency(records: &[Record]) -> Vec<(&'static str, &'static str, Counts)> {
    DEPENDENCIES
        .iter()
        .map(|&(dependency, what)| {
            let counts = Counts::of(
                records
                    .iter()
                    .filter(|r| r.test.needs.iter().any(|n| n == dependency)),
            );
            (dependency, what, counts)
        })
        .filter(|(_, _, counts)| counts.total() > 0)
        .collect()
}

pub(crate) fn without_dependency(records: &[Record]) -> Counts {
    Counts::of(records.iter().filter(|r| r.test.needs.is_empty()))
}

/// What the acceptance verdict depends on: the same whether it comes from a finished run or
/// from a `results.json` read back.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Outcome {
    pub(crate) partial: bool,
    pub(crate) engine: String,
    pub(crate) suite_total: usize,
    /// `(name, status, upstream_skip)` of every test that has a result.
    pub(crate) tests: Vec<(String, Status, bool)>,
}

impl Outcome {
    pub(crate) fn of(meta: &Meta, records: &[Record]) -> Self {
        Outcome {
            partial: meta.partial,
            engine: meta.engine.name.clone(),
            suite_total: meta.suite_total,
            tests: records
                .iter()
                .map(|r| {
                    (
                        r.result.name.clone(),
                        r.result.status,
                        r.test.test.upstream_skip,
                    )
                })
                .collect(),
        }
    }

    /// From a `results.json` of schema 2.
    pub(crate) fn from_results(doc: &Value) -> Result<Self, String> {
        let count = |key: &str| match doc.get(key) {
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "checked to be a small whole number"
            )]
            Some(Value::Number(n)) if *n >= 0.0 && n.fract() == 0.0 && *n < 1e9 => Ok(*n as usize),
            _ => Err(format!("`{key}` is not a count")),
        };
        let schema = count("schema")?;
        if schema != SCHEMA {
            return Err(format!(
                "schema {schema}, this harness reads {SCHEMA} (rerun the suite)"
            ));
        }
        let Some(Value::Array(list)) = doc.get("tests") else {
            return Err("no `tests` list".into());
        };
        let tests = list
            .iter()
            .map(|test| {
                let name = test.str_or_empty("name");
                let status = parse_status(&test.str_or_empty("status"))
                    .ok_or_else(|| format!("{name}: unknown status"))?;
                let upstream_skip = test.get("upstream_skip") == Some(&Value::Bool(true));
                Ok((name, status, upstream_skip))
            })
            .collect::<Result<Vec<_>, String>>()?;
        Ok(Outcome {
            partial: doc.get("partial") != Some(&Value::Bool(false)),
            engine: doc
                .get("engine")
                .map_or_else(String::new, |e| e.str_or_empty("name")),
            suite_total: count("suite_total")?,
            tests,
        })
    }
}

fn parse_status(text: &str) -> Option<Status> {
    [Status::Pass, Status::Fail, Status::Skip, Status::Blocked]
        .into_iter()
        .find(|s| s.as_str() == text)
}

/// Whether a run accepts Hafen for #51, and if not, why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Verdict {
    pub(crate) green: bool,
    pub(crate) reasons: Vec<String>,
}

impl Verdict {
    fn to_value(&self) -> Value {
        object([
            ("green", Value::Bool(self.green)),
            ("reasons", strings(&self.reasons)),
        ])
    }
}

fn names(tests: &[&(String, Status, bool)]) -> String {
    tests
        .iter()
        .map(|(name, _, _)| name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Green only for every test of the package, run against Hafen, none failed or blocked, and
/// every skip an unconditional upstream one.
pub(crate) fn judge(outcome: &Outcome) -> Verdict {
    let mut reasons = Vec::new();
    if outcome.partial {
        reasons.push("partial run (--area or --filter): not the suite's result".to_owned());
    }
    if !super::target::is_hafen(&outcome.engine) {
        let engine = if outcome.engine.is_empty() {
            "an unnamed engine"
        } else {
            outcome.engine.as_str()
        };
        reasons.push(format!("engine is {engine}, not Hafen (reference run)"));
    }
    let mut seen = std::collections::BTreeSet::new();
    let duplicates: Vec<&str> = outcome
        .tests
        .iter()
        .filter(|(name, _, _)| !seen.insert(name.as_str()))
        .map(|(name, _, _)| name.as_str())
        .collect();
    if !duplicates.is_empty() {
        reasons.push(format!(
            "more than one result for {}",
            duplicates.join(", ")
        ));
    }
    if outcome.suite_total == 0 || seen.len() != outcome.suite_total {
        reasons.push(format!(
            "results for {} of the package's {} tests",
            seen.len(),
            outcome.suite_total
        ));
    }
    let with = |status: Status| -> Vec<&(String, Status, bool)> {
        outcome
            .tests
            .iter()
            .filter(|(_, s, _)| *s == status)
            .collect()
    };
    for (status, label) in [(Status::Fail, "failed"), (Status::Blocked, "blocked")] {
        let tests = with(status);
        if !tests.is_empty() {
            reasons.push(format!("{} {label}: {}", tests.len(), names(&tests)));
        }
    }
    let skipped: Vec<_> = with(Status::Skip)
        .into_iter()
        .filter(|(_, _, upstream)| !upstream)
        .collect();
    if !skipped.is_empty() {
        reasons.push(format!(
            "{} skipped although upstream runs them: {}",
            skipped.len(),
            names(&skipped)
        ));
    }
    Verdict {
        green: reasons.is_empty(),
        reasons,
    }
}

fn round(n: f64, digits: i32) -> f64 {
    let factor = 10f64.powi(digits);
    (n * factor).round() / factor
}

fn strings<S: AsRef<str>>(list: &[S]) -> Value {
    Value::Array(list.iter().map(|s| s.as_ref().into()).collect())
}

pub(crate) fn results(meta: &Meta, records: &[Record]) -> Value {
    let tests = records
        .iter()
        .map(|r| {
            let mut test = object([
                ("name", r.result.name.as_str().into()),
                ("file", r.test.test.file.as_str().into()),
                ("area", r.test.area.as_str().into()),
                ("needs", strings(&r.test.needs)),
                ("upstream_skip", Value::Bool(r.test.test.upstream_skip)),
                ("status", r.result.status.as_str().into()),
                ("duration_s", round(r.result.duration, 2).into()),
            ]);
            if let (Value::Object(members), Some(message)) = (&mut test, &r.result.message) {
                members.push(("message".into(), message.as_str().into()));
            }
            test
        })
        .collect();
    let areas = by_area(records)
        .into_iter()
        .map(|(area, counts)| {
            let mut members = vec![("area".to_owned(), Value::from(area))];
            members.extend(counts.members());
            Value::Object(members)
        })
        .collect();
    let dependencies = by_dependency(records)
        .into_iter()
        .map(|(dependency, what, counts)| {
            let mut members = vec![
                ("dependency".to_owned(), Value::from(dependency)),
                ("what".to_owned(), Value::from(what)),
            ];
            members.extend(counts.members());
            Value::Object(members)
        })
        .collect();
    object([
        ("schema", SCHEMA.into()),
        ("date", meta.date.as_str().into()),
        ("duration_s", round(meta.duration, 1).into()),
        ("hafen_commit", meta.hafen_commit.clone().into()),
        ("partial", Value::Bool(meta.partial)),
        (
            "selection",
            object([
                ("areas", strings(&meta.areas)),
                ("filters", strings(&meta.filters)),
            ]),
        ),
        (
            "compose",
            object([
                ("tag", meta.compose_tag.as_str().into()),
                ("commit", meta.compose_commit.as_str().into()),
                ("mode", "plugin".into()),
            ]),
        ),
        ("go", meta.go.as_str().into()),
        ("docker_cli", meta.docker_cli.as_str().into()),
        ("buildx", meta.buildx.as_str().into()),
        ("parallel", meta.parallel.into()),
        (
            "engine",
            object([
                ("name", meta.engine.name.as_str().into()),
                ("version", meta.engine.version.as_str().into()),
                ("api_version", meta.engine.api_version.as_str().into()),
                ("os", meta.engine.os.as_str().into()),
                ("arch", meta.engine.arch.as_str().into()),
            ]),
        ),
        ("suite_total", meta.suite_total.into()),
        ("verdict", judge(&Outcome::of(meta, records)).to_value()),
        ("totals", totals(records).to_value()),
        ("areas", Value::Array(areas)),
        ("dependencies", Value::Array(dependencies)),
        ("without_dependency", without_dependency(records).to_value()),
        ("tests", Value::Array(tests)),
    ])
}

fn first_line(text: &str) -> String {
    let line = text
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or_default()
        .trim();
    line.replace('|', "\\|")
}

fn counts_row(out: &mut String, label: &str, c: Counts) {
    let _ = writeln!(
        out,
        "| {label} | {} | {} | {} | {} | {} |",
        c.pass,
        c.fail,
        c.blocked,
        c.skip,
        c.total()
    );
}

fn problem_line(out: &mut String, r: &Record) {
    let mut tags = vec![r.test.area.clone()];
    tags.extend(r.test.needs.iter().map(|n| format!("needs {n}")));
    if r.test.test.upstream_skip {
        tags.push("unconditional upstream skip".to_owned());
    }
    tags.push(r.result.status.as_str().to_owned());
    let _ = writeln!(
        out,
        "- `{}` ({}): {}",
        r.result.name,
        tags.join(", "),
        first_line(r.result.message.as_deref().unwrap_or_default())
    );
}

/// The failed and blocked tests, split by whether the catalog lists dependencies, and the
/// skipped ones.
fn causes(out: &mut String, records: &[Record]) {
    let problems = |needs: bool| -> Vec<&Record> {
        records
            .iter()
            .filter(|r| matches!(r.result.status, Status::Fail | Status::Blocked))
            .filter(|r| r.test.needs.is_empty() != needs)
            .collect()
    };
    let unlabeled = problems(false);
    if !unlabeled.is_empty() {
        let _ = writeln!(
            out,
            "\n## Failed or blocked without a listed dependency ({})\n",
            unlabeled.len()
        );
        for r in unlabeled {
            problem_line(out, r);
        }
    }
    let labeled = problems(true);
    if !labeled.is_empty() {
        let _ = writeln!(
            out,
            "\n## Failed or blocked with a listed dependency ({})\n",
            labeled.len()
        );
        for r in labeled {
            problem_line(out, r);
        }
    }
    let skipped: Vec<&Record> = records
        .iter()
        .filter(|r| r.result.status == Status::Skip)
        .collect();
    if !skipped.is_empty() {
        let _ = writeln!(out, "\n## Skipped ({})\n", skipped.len());
        for r in skipped {
            problem_line(out, r);
        }
    }
}

/// The Markdown summary for the terminal and the run directory.
pub(crate) fn markdown(meta: &Meta, records: &[Record]) -> String {
    let mut out = String::new();
    let total = totals(records);
    let _ = writeln!(out, "# Docker Compose E2E tests: {}\n", meta.engine.label());
    let _ = writeln!(
        out,
        "{} · Compose {} pkg/e2e (plugin mode) · docker CLI {} · buildx {} · API {} · {}/{} · \
         parallel {} · {:.0} s\n",
        meta.date,
        meta.compose_tag,
        meta.docker_cli,
        meta.buildx,
        meta.engine.api_version,
        meta.engine.os,
        meta.engine.arch,
        meta.parallel,
        meta.duration
    );
    if meta.partial {
        let mut selection = Vec::new();
        if !meta.areas.is_empty() {
            selection.push(format!("areas {}", meta.areas.join(", ")));
        }
        if !meta.filters.is_empty() {
            selection.push(format!("filters {}", meta.filters.join(", ")));
        }
        let _ = writeln!(
            out,
            "**Partial run ({}): these counts are not the suite's result.**\n",
            selection.join("; ")
        );
    }
    let verdict = judge(&Outcome::of(meta, records));
    if verdict.green {
        out.push_str(
            "**Verdict: green.** Every test of the package ran against Hafen; none failed or \
             was blocked; the only skips are upstream's unconditional ones.\n\n",
        );
    } else {
        out.push_str("**Verdict: not green.**\n\n");
        for reason in &verdict.reasons {
            let _ = writeln!(out, "- {reason}");
        }
        out.push('\n');
    }
    let _ = writeln!(
        out,
        "{} passed, {} failed, {} blocked, {} skipped of {} tests. Skipped and blocked tests are \
         not passes.\n",
        total.pass,
        total.fail,
        total.blocked,
        total.skip,
        total.total()
    );
    out.push_str("| Area | Pass | Fail | Blocked | Skip | Total |\n");
    out.push_str("|---|---:|---:|---:|---:|---:|\n");
    for (area, c) in by_area(records) {
        counts_row(&mut out, &area, c);
    }
    counts_row(&mut out, "**all**", total);

    out.push_str("\n## By engine dependency\n\n");
    out.push_str(
        "Engine features exercised by these tests (`tests/compose/e2e.txt`). \
         A test with several dependencies counts under each.\n\n",
    );
    out.push_str("| Dependency | Pass | Fail | Blocked | Skip | Total |\n");
    out.push_str("|---|---:|---:|---:|---:|---:|\n");
    for (dependency, what, c) in by_dependency(records) {
        counts_row(&mut out, &format!("{dependency}: {what}"), c);
    }
    counts_row(&mut out, "**none listed**", without_dependency(records));

    causes(&mut out, records);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compose::catalog::Test;

    fn record(name: &str, area: &str, needs: &[&str], status: Status, message: &str) -> Record {
        Record {
            test: Classified {
                test: Test {
                    name: name.into(),
                    file: format!("{area}_test.go"),
                    upstream_skip: false,
                },
                area: area.into(),
                needs: needs.iter().map(|&n| n.to_owned()).collect(),
            },
            result: TestResult {
                name: name.into(),
                status,
                duration: 1.234,
                message: (!message.is_empty()).then(|| message.to_owned()),
            },
        }
    }

    fn sample() -> Vec<Record> {
        vec![
            record("TestUp", "lifecycle", &[], Status::Pass, ""),
            record(
                "TestPs",
                "lifecycle",
                &[],
                Status::Fail,
                "ps: wrong | status",
            ),
            record(
                "TestWatch",
                "watch",
                &["build", "archive"],
                Status::Fail,
                "no builder",
            ),
            record("TestCopy", "cp", &["archive"], Status::Pass, ""),
            record(
                "TestModel",
                "model",
                &[],
                Status::Skip,
                "waiting for docker-model",
            ),
            record(
                "TestHang",
                "lifecycle",
                &["top"],
                Status::Blocked,
                "not run",
            ),
        ]
    }

    #[test]
    fn groups_failures_by_dependency_labels() {
        let records = sample();
        let deps = by_dependency(&records);
        let names: Vec<&str> = deps.iter().map(|(d, _, _)| *d).collect();
        assert_eq!(names, ["build", "archive", "top"]);
        assert_eq!(
            deps[1].2,
            Counts {
                pass: 1,
                fail: 1,
                skip: 0,
                blocked: 0
            }
        );
        assert_eq!(
            without_dependency(&records),
            Counts {
                pass: 1,
                fail: 1,
                skip: 1,
                blocked: 0
            }
        );
        assert_eq!(totals(&records).total(), 6);
        let areas: Vec<String> = by_area(&records).into_iter().map(|(a, _)| a).collect();
        assert_eq!(areas, ["cp", "lifecycle", "model", "watch"]);
    }

    #[test]
    fn the_summary_flags_partial_runs_and_lists_causes() {
        let meta = Meta {
            partial: true,
            filters: vec!["TestWatch".into()],
            compose_tag: "v2.40.3".into(),
            engine: Engine {
                name: "Hafen 0.1.0".into(),
                version: "0.1.0".into(),
                ..Engine::default()
            },
            ..Meta::default()
        };
        let text = markdown(&meta, &sample());
        assert!(text.contains("**Partial run (filters TestWatch)"));
        assert!(text.contains("2 passed, 2 failed, 1 blocked, 1 skipped of 6 tests"));
        let unlabeled = text
            .split("## Failed or blocked without a listed dependency (1)")
            .nth(1)
            .unwrap();
        let (unlabeled, labeled) = unlabeled
            .split_once("## Failed or blocked with a listed dependency (2)")
            .unwrap();
        assert!(unlabeled.contains("`TestPs` (lifecycle, fail): ps: wrong \\| status"));
        assert!(labeled.contains("`TestWatch` (watch, needs build, needs archive, fail)"));
        assert!(labeled.contains("`TestHang` (lifecycle, needs top, blocked)"));
        assert!(text.contains("## By engine dependency"));
        assert!(!text.contains("missing dependency"));
        assert!(text.contains("## Skipped (1)"));
    }

    fn hafen() -> Engine {
        Engine {
            name: "Hafen 0.1.0".into(),
            version: "0.1.0".into(),
            ..Engine::default()
        }
    }

    /// A complete run of a three-test package.
    fn complete() -> (Meta, Vec<Record>) {
        let meta = Meta {
            engine: hafen(),
            suite_total: 3,
            ..Meta::default()
        };
        let mut model = record("TestModel", "model", &[], Status::Skip, "waiting");
        model.test.test.upstream_skip = true;
        let records = vec![
            record("TestUp", "lifecycle", &[], Status::Pass, ""),
            record("TestCopy", "cp", &["archive"], Status::Pass, ""),
            model,
        ];
        (meta, records)
    }

    fn verdict_of(meta: &Meta, records: &[Record]) -> Verdict {
        judge(&Outcome::of(meta, records))
    }

    #[test]
    fn only_a_complete_clean_hafen_run_is_green() {
        let (meta, records) = complete();
        let verdict = verdict_of(&meta, &records);
        assert!(verdict.green, "{verdict:?}");
        assert!(markdown(&meta, &records).contains("**Verdict: green.**"));

        // A partial selection, a reference engine, missing tests: never green, even with
        // every selected test passing.
        let partial = Meta {
            partial: true,
            ..meta.clone()
        };
        assert!(verdict_of(&partial, &records).reasons[0].starts_with("partial run"));
        let docker = Meta {
            engine: Engine {
                name: "Docker Engine - Community".into(),
                ..Engine::default()
            },
            ..meta.clone()
        };
        let verdict = verdict_of(&docker, &records);
        assert_eq!(
            verdict.reasons,
            ["engine is Docker Engine - Community, not Hafen (reference run)"]
        );
        let verdict = verdict_of(&meta, &records[..2]);
        assert_eq!(verdict.reasons, ["results for 2 of the package's 3 tests"]);
        let unknown = Meta {
            suite_total: 0,
            ..meta.clone()
        };
        assert!(!verdict_of(&unknown, &records).green);
    }

    #[test]
    fn failures_blocks_and_own_skips_are_not_green() {
        let (meta, mut records) = complete();
        records[0].result.status = Status::Fail;
        records[1].result.status = Status::Blocked;
        let verdict = verdict_of(&meta, &records);
        assert_eq!(verdict.reasons, ["1 failed: TestUp", "1 blocked: TestCopy"]);

        // A skip the test decided at run time (an engine version, an environment variable)
        // is not upstream's unconditional one.
        let (meta, mut records) = complete();
        records[0].result.status = Status::Skip;
        let verdict = verdict_of(&meta, &records);
        assert_eq!(
            verdict.reasons,
            ["1 skipped although upstream runs them: TestUp"]
        );
        let text = markdown(&meta, &records);
        assert!(text.contains("**Verdict: not green.**\n\n- 1 skipped although"));
        assert!(text.contains("`TestModel` (model, unconditional upstream skip, skip)"));

        let (meta, mut records) = complete();
        records[1] = records[0].clone();
        let verdict = verdict_of(&meta, &records);
        assert_eq!(
            verdict.reasons,
            [
                "more than one result for TestUp",
                "results for 2 of the package's 3 tests"
            ]
        );
    }

    #[test]
    fn the_verdict_survives_results_json() {
        for change in [
            |_: &mut Meta, _: &mut Vec<Record>| {},
            |m: &mut Meta, _: &mut Vec<Record>| m.partial = true,
            |_: &mut Meta, r: &mut Vec<Record>| r[2].result.status = Status::Fail,
            |_: &mut Meta, r: &mut Vec<Record>| r[2].test.test.upstream_skip = false,
        ] {
            let (mut meta, mut records) = complete();
            change(&mut meta, &mut records);
            let doc = crate::moby::json::parse(&results(&meta, &records).to_pretty()).unwrap();
            let outcome = Outcome::from_results(&doc).unwrap();
            assert_eq!(outcome, Outcome::of(&meta, &records));
            let stored = doc.get("verdict").unwrap();
            assert_eq!(stored, &judge(&outcome).to_value());
        }
        let old = crate::moby::json::parse(r#"{"schema":1,"tests":[]}"#).unwrap();
        assert!(
            Outcome::from_results(&old)
                .unwrap_err()
                .contains("schema 1")
        );
        // Without `partial` the run cannot prove it was complete.
        let bare = crate::moby::json::parse(r#"{"schema":2,"suite_total":0,"tests":[]}"#).unwrap();
        assert!(Outcome::from_results(&bare).unwrap().partial);
    }

    #[test]
    fn results_carry_classification_and_selection() {
        let meta = Meta {
            partial: false,
            parallel: 4,
            ..Meta::default()
        };
        let doc = results(&meta, &sample());
        assert_eq!(doc.get("partial"), Some(&Value::Bool(false)));
        let Some(Value::Array(tests)) = doc.get("tests") else {
            panic!("no tests");
        };
        assert_eq!(tests[2].get("needs"), Some(&strings(&["build", "archive"])));
        assert_eq!(tests[2].str_or_empty("file"), "watch_test.go");
        let Some(Value::Array(deps)) = doc.get("dependencies") else {
            panic!("no dependencies");
        };
        assert_eq!(deps.len(), 3);
        let free = doc.get("without_dependency").unwrap();
        assert_eq!(free.get("fail"), Some(&Value::from(1usize)));
    }
}

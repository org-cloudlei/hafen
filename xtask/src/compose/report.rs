//! Results of a Compose E2E run: `results.json` and a Markdown summary.
//!
//! Schema (version 1) of `results.json`:
//!
//! ```text
//! { schema: 1, date, duration_s, hafen_commit, partial, selection: {areas, filters},
//!   compose: {tag, commit, mode}, go, docker_cli, buildx, parallel,
//!   engine: {name, version, api_version, os, arch},
//!   totals: {pass, fail, skip, blocked, total},
//!   areas: [{area, pass, fail, skip, blocked, total}],
//!   dependencies: [{dependency, what, pass, fail, skip, blocked, total}],
//!   without_dependency: {pass, fail, skip, blocked, total},
//!   tests: [{name, file, area, needs: [..], status, duration_s, message?}] }
//! ```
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

pub(crate) const SCHEMA: usize = 1;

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

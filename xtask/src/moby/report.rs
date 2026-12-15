//! Results of a run: the JSON file the docs dashboard renders, a Markdown summary and the
//! one-line history entry for the trend.
//!
//! Schema (version 1) of `results.json`:
//!
//! ```text
//! { schema: 1, date, duration_s, hafen_commit, moby: {tag, commit}, go, runner,
//!   engine: {name, version, api_version, os, arch},
//!   setup: {stubbed: ["GET /plugins"], blocked: ["GET /info"]},
//!   totals: {pass, fail, skip, blocked, total},
//!   areas: [{area, pass, fail, skip, blocked, total}],
//!   excluded: [{package, pattern, reason}],
//!   tests: [{name, package, area, status, duration_s, message?}] }
//! ```
//!
//! The pass rate is `pass / (pass + fail + blocked)`: skipped tests do not apply to this engine
//! (Moby's own skips, e.g. tests that need a local daemon).

use std::fmt::Write as _;

use super::gotest::{Status, TestResult};
use super::json::{Value, object};
use super::suite::AREAS;

pub(crate) const SCHEMA: usize = 1;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Record {
    pub(crate) package: String,
    pub(crate) area: String,
    pub(crate) result: TestResult,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Meta {
    pub(crate) date: String,
    pub(crate) duration: f64,
    pub(crate) hafen_commit: Option<String>,
    pub(crate) moby_tag: String,
    pub(crate) moby_commit: String,
    pub(crate) go: String,
    pub(crate) runner: String,
    pub(crate) engine: Engine,
    pub(crate) stubbed: Vec<String>,
    pub(crate) blocked: Vec<String>,
    /// `(package, pattern, reason)` from `skip` lines.
    pub(crate) excluded: Vec<(String, String, String)>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Engine {
    pub(crate) name: String,
    pub(crate) version: String,
    pub(crate) api_version: String,
    pub(crate) os: String,
    pub(crate) arch: String,
}

impl Engine {
    /// From the engine's `/version` response.
    pub(crate) fn from_version(version: &Value) -> Self {
        let platform = version
            .get("Platform")
            .map_or_else(String::new, |p| p.str_or_empty("Name"));
        Engine {
            name: if platform.is_empty() {
                "unknown".into()
            } else {
                platform
            },
            version: version.str_or_empty("Version"),
            api_version: version.str_or_empty("ApiVersion"),
            os: version.str_or_empty("Os"),
            arch: version.str_or_empty("Arch"),
        }
    }

    pub(crate) fn label(&self) -> String {
        if self.name.contains(&self.version) {
            self.name.clone()
        } else {
            format!("{} {}", self.name, self.version)
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Counts {
    pub(crate) pass: usize,
    pub(crate) fail: usize,
    pub(crate) skip: usize,
    pub(crate) blocked: usize,
}

impl Counts {
    fn add(&mut self, status: Status) {
        match status {
            Status::Pass => self.pass += 1,
            Status::Fail => self.fail += 1,
            Status::Skip => self.skip += 1,
            Status::Blocked => self.blocked += 1,
        }
    }

    pub(crate) fn total(self) -> usize {
        self.pass + self.fail + self.skip + self.blocked
    }

    /// Passed share of the tests that apply (not skipped), in percent.
    pub(crate) fn pass_rate(self) -> Option<f64> {
        let applicable = self.pass + self.fail + self.blocked;
        #[allow(clippy::cast_precision_loss, reason = "test counts are small")]
        (applicable > 0).then(|| self.pass as f64 * 100.0 / applicable as f64)
    }

    fn to_value(self, area: Option<&str>) -> Value {
        let mut members = Vec::new();
        if let Some(area) = area {
            members.push(("area".to_owned(), Value::from(area)));
        }
        for (key, n) in [
            ("pass", self.pass),
            ("fail", self.fail),
            ("skip", self.skip),
            ("blocked", self.blocked),
            ("total", self.total()),
        ] {
            members.push((key.to_owned(), n.into()));
        }
        Value::Object(members)
    }
}

pub(crate) fn totals(records: &[Record]) -> Counts {
    let mut counts = Counts::default();
    for r in records {
        counts.add(r.result.status);
    }
    counts
}

/// Counts per area, in dashboard order; areas without tests are left out.
pub(crate) fn by_area(records: &[Record]) -> Vec<(&'static str, Counts)> {
    AREAS
        .iter()
        .map(|&area| {
            let mut counts = Counts::default();
            for r in records.iter().filter(|r| r.area == area) {
                counts.add(r.result.status);
            }
            (area, counts)
        })
        .filter(|(_, c)| c.total() > 0)
        .collect()
}

fn round(n: f64, digits: i32) -> f64 {
    let factor = 10f64.powi(digits);
    (n * factor).round() / factor
}

fn strings(list: &[String]) -> Value {
    Value::Array(list.iter().map(|s| s.as_str().into()).collect())
}

fn engine_value(engine: &Engine) -> Value {
    object([
        ("name", engine.name.as_str().into()),
        ("version", engine.version.as_str().into()),
        ("api_version", engine.api_version.as_str().into()),
        ("os", engine.os.as_str().into()),
        ("arch", engine.arch.as_str().into()),
    ])
}

/// The full results document.
pub(crate) fn results(meta: &Meta, records: &[Record]) -> Value {
    let tests = records
        .iter()
        .map(|r| {
            let mut test = object([
                ("name", r.result.name.as_str().into()),
                ("package", r.package.as_str().into()),
                ("area", r.area.as_str().into()),
                ("status", r.result.status.as_str().into()),
                ("duration_s", round(r.result.duration, 2).into()),
            ]);
            if let (Value::Object(members), Some(message)) = (&mut test, &r.result.message) {
                members.push(("message".into(), message.as_str().into()));
            }
            test
        })
        .collect();
    object([
        ("schema", SCHEMA.into()),
        ("date", meta.date.as_str().into()),
        ("duration_s", round(meta.duration, 1).into()),
        ("hafen_commit", meta.hafen_commit.clone().into()),
        (
            "moby",
            object([
                ("tag", meta.moby_tag.as_str().into()),
                ("commit", meta.moby_commit.as_str().into()),
            ]),
        ),
        ("go", meta.go.as_str().into()),
        ("runner", meta.runner.as_str().into()),
        ("engine", engine_value(&meta.engine)),
        (
            "setup",
            object([
                ("stubbed", strings(&meta.stubbed)),
                ("blocked", strings(&meta.blocked)),
            ]),
        ),
        ("totals", totals(records).to_value(None)),
        (
            "areas",
            Value::Array(
                by_area(records)
                    .into_iter()
                    .map(|(area, counts)| counts.to_value(Some(area)))
                    .collect(),
            ),
        ),
        (
            "excluded",
            Value::Array(
                meta.excluded
                    .iter()
                    .map(|(package, pattern, reason)| {
                        object([
                            ("package", package.as_str().into()),
                            ("pattern", pattern.as_str().into()),
                            ("reason", reason.as_str().into()),
                        ])
                    })
                    .collect(),
            ),
        ),
        ("tests", Value::Array(tests)),
    ])
}

/// One line of `history.jsonl`: the counts of a run, for the trend.
pub(crate) fn history_entry(meta: &Meta, records: &[Record]) -> String {
    let areas = Value::Object(
        by_area(records)
            .into_iter()
            .map(|(area, counts)| (area.to_owned(), counts.to_value(None)))
            .collect(),
    );
    object([
        ("date", meta.date.as_str().into()),
        ("hafen_commit", meta.hafen_commit.clone().into()),
        ("moby", meta.moby_tag.as_str().into()),
        ("engine", engine_value(&meta.engine)),
        ("stubbed", strings(&meta.stubbed)),
        ("totals", totals(records).to_value(None)),
        ("areas", areas),
    ])
    .to_compact()
}

fn percent(rate: Option<f64>) -> String {
    rate.map_or_else(|| "–".to_owned(), |r| format!("{r:.1} %"))
}

fn first_line(text: &str) -> String {
    let line = text
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or_default()
        .trim();
    line.replace('|', "\\|")
}

/// A Markdown summary for the terminal and the run directory.
pub(crate) fn markdown(meta: &Meta, records: &[Record]) -> String {
    let mut out = String::new();
    let total = totals(records);
    let _ = writeln!(out, "# Moby integration tests: {}\n", meta.engine.label());
    let _ = writeln!(
        out,
        "{} · Moby {} · API {} · {}/{} · runner {} · {:.0} s\n",
        meta.date,
        meta.moby_tag,
        meta.engine.api_version,
        meta.engine.os,
        meta.engine.arch,
        meta.runner,
        meta.duration
    );
    if !meta.blocked.is_empty() {
        let _ = writeln!(
            out,
            "**Setup blocked by missing endpoint(s): {}**\n",
            meta.blocked.join(", ")
        );
    }
    if !meta.stubbed.is_empty() {
        let _ = writeln!(
            out,
            "Stubbed for the suite's setup (the engine answered 404): {}\n",
            meta.stubbed.join(", ")
        );
    }
    out.push_str("| Area | Pass rate | Pass | Fail | Blocked | Skip | Total |\n");
    out.push_str("|---|---:|---:|---:|---:|---:|---:|\n");
    let rows = by_area(records).into_iter().map(|(a, c)| (a.to_owned(), c));
    for (area, c) in rows.chain([("**all**".to_owned(), total)]) {
        let _ = writeln!(
            out,
            "| {area} | {} | {} | {} | {} | {} | {} |",
            percent(c.pass_rate()),
            c.pass,
            c.fail,
            c.blocked,
            c.skip,
            c.total()
        );
    }
    let problems: Vec<&Record> = records
        .iter()
        .filter(|r| matches!(r.result.status, Status::Fail | Status::Blocked))
        .collect();
    if !problems.is_empty() {
        out.push_str("\n## Failed and blocked\n\n");
        for r in problems {
            let _ = writeln!(
                out,
                "- `{}` ({}, {}): {}",
                r.result.name,
                r.package,
                r.result.status.as_str(),
                first_line(r.result.message.as_deref().unwrap_or_default())
            );
        }
    }
    out
}

/// The current UTC time as `YYYY-MM-DDTHH:MM:SSZ`.
pub(crate) fn now_utc() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    format_utc(secs)
}

fn format_utc(secs: u64) -> String {
    let days = i64::try_from(secs / 86_400).unwrap_or(0);
    let rem = secs % 86_400;
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

#[cfg(test)]
mod tests {
    use super::super::json;
    use super::*;

    fn record(name: &str, area: &str, status: Status, message: Option<&str>) -> Record {
        Record {
            package: "integration/container".into(),
            area: area.into(),
            result: TestResult {
                name: name.into(),
                status,
                duration: 0.123,
                message: message.map(Into::into),
            },
        }
    }

    fn sample() -> (Meta, Vec<Record>) {
        let meta = Meta {
            date: "2026-12-15T12:00:00Z".into(),
            duration: 12.34,
            hafen_commit: Some("abc".into()),
            moby_tag: "v28.5.2".into(),
            moby_commit: "89c5e8f".into(),
            go: "go1.24.9".into(),
            runner: "native".into(),
            engine: Engine {
                name: "Hafen".into(),
                version: "0.1.0".into(),
                api_version: "1.51".into(),
                os: "linux".into(),
                arch: "arm64".into(),
            },
            stubbed: vec!["GET /plugins".into()],
            blocked: vec![],
            excluded: vec![(
                "integration/container".into(),
                "TestDaemon*".into(),
                "own daemon".into(),
            )],
        };
        let records = vec![
            record("TestA", "containers", Status::Pass, None),
            record("TestB", "containers", Status::Fail, Some("a | b\nmore")),
            record("TestC", "exec", Status::Skip, Some("remote daemon")),
            record("TestD", "exec", Status::Blocked, Some("setup")),
        ];
        (meta, records)
    }

    #[test]
    fn counts_and_rates() {
        let (_, records) = sample();
        let all = totals(&records);
        assert_eq!(
            (all.pass, all.fail, all.skip, all.blocked, all.total()),
            (1, 1, 1, 1, 4)
        );
        let rate = all.pass_rate().unwrap();
        assert!((rate - 100.0 / 3.0).abs() < 1e-9);
        let areas = by_area(&records);
        assert_eq!(
            areas.iter().map(|(a, _)| *a).collect::<Vec<_>>(),
            ["containers", "exec"]
        );
        assert_eq!(Counts::default().pass_rate(), None);
    }

    #[test]
    fn results_document_has_the_schema_fields() {
        let (meta, records) = sample();
        let doc = json::parse(&results(&meta, &records).to_pretty()).unwrap();
        assert_eq!(doc.get("schema"), Some(&Value::Number(1.0)));
        assert_eq!(
            doc.get("engine").unwrap().str_or_empty("api_version"),
            "1.51"
        );
        let Some(Value::Array(tests)) = doc.get("tests") else {
            panic!("tests missing")
        };
        assert_eq!(tests.len(), 4);
        assert_eq!(tests[0].get("duration_s"), Some(&Value::Number(0.12)));
        assert_eq!(tests[0].get("message"), None);
        assert_eq!(tests[1].str_or_empty("message"), "a | b\nmore");
        let Some(Value::Array(areas)) = doc.get("areas") else {
            panic!("areas missing")
        };
        assert_eq!(areas[1].str_or_empty("area"), "exec");
        assert_eq!(areas[1].get("blocked"), Some(&Value::Number(1.0)));
    }

    #[test]
    fn history_entry_is_one_line() {
        let (meta, records) = sample();
        let line = history_entry(&meta, &records);
        assert!(!line.contains('\n'));
        let entry = json::parse(&line).unwrap();
        assert_eq!(
            entry
                .get("areas")
                .unwrap()
                .get("exec")
                .unwrap()
                .get("total"),
            Some(&Value::Number(2.0))
        );
    }

    #[test]
    fn markdown_lists_failures() {
        let (meta, records) = sample();
        let md = markdown(&meta, &records);
        assert!(
            md.contains("| containers | 50.0 % | 1 | 1 | 0 | 0 | 2 |"),
            "{md}"
        );
        assert!(
            md.contains("- `TestB` (integration/container, fail): a \\| b"),
            "{md}"
        );
        assert!(md.contains("Stubbed for the suite's setup"), "{md}");
    }

    #[test]
    fn formats_utc_dates() {
        assert_eq!(format_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_utc(1_781_524_800), "2026-06-15T12:00:00Z");
        assert_eq!(format_utc(951_782_400), "2000-02-29T00:00:00Z");
    }
}

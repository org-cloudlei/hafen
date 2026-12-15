//! Parses the `-test.v` output of a Go test binary into per-test results.
//!
//! Results are recorded at a fixed depth: 1 for ordinary packages (`TestFoo`), 2 for
//! integration-cli, whose top-level tests are suites (`TestDockerAPISuite/TestExecAPIStart`).
//! Deeper subtests count towards their unit. Output lines are attributed to the test named by the
//! last `=== RUN/CONT/NAME` header, which is how `go test -v` interleaves parallel tests.

use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum Status {
    Pass,
    Fail,
    Skip,
    /// Did not run because the suite's setup failed (missing endpoint, `TestMain` error).
    Blocked,
}

impl Status {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Status::Pass => "pass",
            Status::Fail => "fail",
            Status::Skip => "skip",
            Status::Blocked => "blocked",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TestResult {
    pub(crate) name: String,
    pub(crate) status: Status,
    pub(crate) duration: f64,
    /// Skip reason or the end of the failure output.
    pub(crate) message: Option<String>,
}

/// Lines of failure output kept per test.
const FAIL_LINES: usize = 12;
/// Characters of a message kept per test.
const MESSAGE_CHARS: usize = 1200;
/// Lines of output kept per unit while it runs.
const KEEP_LINES: usize = 64;

pub(crate) struct Parser {
    depth: usize,
    current: Option<String>,
    /// Units that started, in order.
    started: Vec<String>,
    output: HashMap<String, Vec<String>>,
    results: Vec<TestResult>,
    /// The last lines of the whole output, for crashes outside a test.
    tail: Vec<String>,
    /// The first lines after the last result line: a panic that ends the binary right after a
    /// test reported its result (Go prints `--- FAIL` before it re-panics).
    after_result: Vec<String>,
}

impl Parser {
    pub(crate) fn new(depth: usize) -> Self {
        Self {
            depth: depth.max(1),
            current: None,
            started: Vec::new(),
            output: HashMap::new(),
            results: Vec::new(),
            tail: Vec::new(),
            after_result: Vec::new(),
        }
    }

    /// The unit (name truncated to `depth` levels) a test belongs to, if it is that deep.
    fn unit(&self, name: &str) -> Option<String> {
        let parts: Vec<&str> = name.splitn(self.depth + 1, '/').collect();
        (parts.len() >= self.depth).then(|| parts[..self.depth].join("/"))
    }

    /// Feeds one output line; returns a result if the line completed a unit.
    pub(crate) fn line(&mut self, line: &str) -> Option<TestResult> {
        push_bounded(&mut self.tail, line, FAIL_LINES * 2);
        if self.after_result.len() < FAIL_LINES {
            self.after_result.push(line.to_owned());
        }
        let trimmed = line.trim_start();
        for header in ["=== RUN", "=== CONT", "=== NAME", "=== PAUSE"] {
            if let Some(name) = trimmed.strip_prefix(header) {
                let name = name.trim();
                if header == "=== RUN"
                    && name.matches('/').count() + 1 == self.depth
                    && !self.started.iter().any(|s| s == name)
                {
                    self.started.push(name.to_owned());
                }
                self.current = Some(name.to_owned());
                return None;
            }
        }
        if let Some((status, name, duration)) = result_line(trimmed) {
            self.after_result.clear();
            if name.matches('/').count() + 1 == self.depth {
                let output = self.output.remove(name).unwrap_or_default();
                let result = TestResult {
                    name: name.to_owned(),
                    status,
                    duration,
                    message: message(status, &output),
                };
                self.results.push(result.clone());
                return Some(result);
            }
            return None;
        }
        if let Some(unit) = self.current.as_deref().and_then(|c| self.unit(c)) {
            let lines = self.output.entry(unit).or_default();
            push_bounded(lines, line, KEEP_LINES);
        }
        None
    }

    /// Finishes the run. Units that started without a result failed (panic, timeout); if the
    /// binary failed before any unit started, `selected` are blocked by the failed setup.
    pub(crate) fn finish(mut self, exit_ok: bool, selected: &[String]) -> Vec<TestResult> {
        let tail = self.tail.join("\n");
        if !exit_ok && self.started.is_empty() && self.results.is_empty() {
            let reason = format!("test setup failed before any test ran:\n{tail}");
            return selected
                .iter()
                .map(|name| TestResult {
                    name: name.clone(),
                    status: Status::Blocked,
                    duration: 0.0,
                    message: Some(truncate(&reason)),
                })
                .collect();
        }
        let unfinished = self
            .started
            .iter()
            .any(|name| !self.results.iter().any(|r| &r.name == name));
        if !exit_ok && !unfinished {
            // The binary died after the last unit reported (a panic in a test prints
            // `--- FAIL` first): keep the crash with that unit's failure.
            let crash = self
                .after_result
                .iter()
                .map(String::as_str)
                .filter(|l| !is_trailer(l))
                .collect::<Vec<_>>()
                .join("\n");
            if let Some(last) = self.results.last_mut()
                && last.status == Status::Fail
                && !crash.trim().is_empty()
            {
                let mut text = format!(
                    "(the test binary exited after this test)\n{}",
                    crash.trim_end()
                );
                if let Some(message) = &last.message {
                    text.push('\n');
                    text.push_str(message);
                }
                last.message = Some(truncate(&text));
            }
        }
        for name in std::mem::take(&mut self.started) {
            if self.results.iter().any(|r| r.name == name) {
                continue;
            }
            let output = self.output.remove(&name).unwrap_or_default();
            let mut text = output[output.len().saturating_sub(FAIL_LINES)..].join("\n");
            text.push_str("\n(no result: the test binary exited during this test)");
            // The end of the whole output, unless it is this test's own (a panic in it).
            let last = self.tail.iter().rev().find(|l| !l.trim().is_empty());
            if last.is_some_and(|l| !output.contains(l)) {
                text.push('\n');
                text.push_str(&tail);
            }
            self.results.push(TestResult {
                name,
                status: Status::Fail,
                duration: 0.0,
                message: Some(truncate(text.trim())),
            });
        }
        self.results
    }
}

/// What one run of a test binary reported, and whether it exited successfully.
pub(crate) type Attempt = (Vec<TestResult>, bool);

/// Runs `selected` units until each has exactly one result, in `selected`'s order.
///
/// `run` runs the binary for the given units (the attempt number second). When the binary dies
/// after some units started (a panic, a timeout, a killed runner), the units that never started
/// run again in a fresh invocation, at most `max_restarts` times. Units that started are never
/// run again: the one that crashed or hung keeps its failure. Units still without a result in
/// the end are `blocked` with the reason; results for unselected or already recorded units are
/// dropped.
pub(crate) fn run_until_covered<E>(
    selected: &[String],
    max_restarts: usize,
    mut run: impl FnMut(&[String], usize) -> Result<Attempt, E>,
) -> Result<Vec<TestResult>, E> {
    let mut done: HashMap<String, TestResult> = HashMap::new();
    let mut attempt = 0;
    let reason = loop {
        let remaining: Vec<String> = selected
            .iter()
            .filter(|u| !done.contains_key(*u))
            .cloned()
            .collect();
        if remaining.is_empty() {
            break String::new();
        }
        let (results, exit_ok) = run(&remaining, attempt)?;
        let mut progressed = false;
        for result in results {
            if !remaining.contains(&result.name) || done.contains_key(&result.name) {
                eprintln!("  ⚠️  ignoring an unexpected result for {}", result.name);
                continue;
            }
            progressed |= result.status != Status::Blocked;
            done.insert(result.name.clone(), result);
        }
        let left = remaining.iter().filter(|u| !done.contains_key(*u)).count();
        if left == 0 {
            break String::new();
        }
        if exit_ok {
            break "not run: the test binary exited successfully without running this test"
                .to_owned();
        }
        if !progressed {
            break "not run: the test binary exited before this test started".to_owned();
        }
        if attempt == max_restarts {
            break format!(
                "not run: the test binary exited early {} times; the harness restarts it at most \
                 {max_restarts} times per run",
                attempt + 1
            );
        }
        attempt += 1;
        eprintln!(
            "  ↻ the test binary exited early; restarting it for the {left} tests that did not \
             start (restart {attempt} of at most {max_restarts})"
        );
    };
    Ok(selected
        .iter()
        .map(|name| {
            done.remove(name).unwrap_or_else(|| TestResult {
                name: name.clone(),
                status: Status::Blocked,
                duration: 0.0,
                message: Some(reason.clone()),
            })
        })
        .collect())
}

/// Go's own lines at the end of a run (`FAIL`, `FAIL\tpkg\t1.2s`, `exit status 1`, …).
fn is_trailer(line: &str) -> bool {
    let line = line.trim();
    line.is_empty()
        || ["PASS", "FAIL"].contains(&line)
        || ["FAIL\t", "ok \t", "ok\t", "exit status "]
            .iter()
            .any(|p| line.starts_with(p))
}

fn push_bounded(lines: &mut Vec<String>, line: &str, max: usize) {
    if lines.len() == max {
        lines.remove(0);
    }
    lines.push(line.to_owned());
}

/// Parses `--- PASS: TestName (0.12s)`.
fn result_line(line: &str) -> Option<(Status, &str, f64)> {
    let rest = line.strip_prefix("--- ")?;
    let (status, rest) = rest.split_once(": ")?;
    let status = match status {
        "PASS" => Status::Pass,
        "FAIL" => Status::Fail,
        "SKIP" => Status::Skip,
        _ => return None,
    };
    let (name, duration) = match rest.rsplit_once(" (") {
        Some((name, d)) => (
            name,
            d.trim_end_matches(')')
                .trim_end_matches('s')
                .parse()
                .unwrap_or(0.0),
        ),
        None => (rest, 0.0),
    };
    Some((status, name.trim(), duration))
}

/// Drops the `file_test.go:123: ` prefix Go puts in front of logged lines.
fn strip_location(line: &str) -> &str {
    let trimmed = line.trim();
    if let Some((location, rest)) = trimmed.split_once(": ") {
        let mut parts = location.rsplitn(2, ':');
        let line_no = parts.next().unwrap_or_default();
        let file = parts.next().unwrap_or_default();
        if std::path::Path::new(file)
            .extension()
            .is_some_and(|e| e == "go")
            && !line_no.is_empty()
            && line_no.bytes().all(|b| b.is_ascii_digit())
        {
            return rest;
        }
    }
    trimmed
}

fn message(status: Status, output: &[String]) -> Option<String> {
    let lines: Vec<&str> = output
        .iter()
        .map(String::as_str)
        .filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with("--- "))
        .collect();
    match status {
        Status::Pass | Status::Blocked => None,
        Status::Skip => lines.last().map(|l| truncate(strip_location(l))),
        Status::Fail => {
            let start = lines.len().saturating_sub(FAIL_LINES);
            let text: Vec<&str> = lines[start..].iter().map(|l| l.trim_end()).collect();
            (!text.is_empty()).then(|| truncate(&dedent(&text)))
        }
    }
}

fn dedent(lines: &[&str]) -> String {
    let indent = lines
        .iter()
        .map(|l| l.len() - l.trim_start().len())
        .min()
        .unwrap_or(0);
    lines
        .iter()
        .map(|l| l.get(indent..).unwrap_or(l))
        .collect::<Vec<_>>()
        .join("\n")
}

fn truncate(text: &str) -> String {
    if text.chars().count() <= MESSAGE_CHARS {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(MESSAGE_CHARS).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write as _;

    fn run(depth: usize, output: &str, exit_ok: bool, selected: &[&str]) -> Vec<TestResult> {
        let mut parser = Parser::new(depth);
        for line in output.lines() {
            parser.line(line);
        }
        let selected: Vec<String> = selected.iter().map(|s| (*s).to_owned()).collect();
        parser.finish(exit_ok, &selected)
    }

    #[test]
    fn records_top_level_results_with_messages() {
        let output = "\
=== RUN   TestA
--- PASS: TestA (0.12s)
=== RUN   TestB
    cdi_test.go:25: (*Execution).IsRemoteDaemon-fm: cannot run cdi tests with a remote daemon
--- SKIP: TestB (0.00s)
=== RUN   TestC
=== RUN   TestC/sub_case
    c_test.go:10: assertion failed: 1 (got) != 2 (want)
    --- FAIL: TestC/sub_case (0.50s)
--- FAIL: TestC (1.25s)
FAIL
";
        let results = run(1, output, false, &[]);
        assert_eq!(results.len(), 3);
        assert_eq!(
            results[0],
            TestResult {
                name: "TestA".into(),
                status: Status::Pass,
                duration: 0.12,
                message: None
            }
        );
        assert_eq!(results[1].status, Status::Skip);
        assert_eq!(
            results[1].message.as_deref(),
            Some("(*Execution).IsRemoteDaemon-fm: cannot run cdi tests with a remote daemon")
        );
        assert_eq!(results[2].status, Status::Fail);
        assert_eq!(results[2].duration, 1.25);
        assert_eq!(
            results[2].message.as_deref(),
            Some("c_test.go:10: assertion failed: 1 (got) != 2 (want)")
        );
    }

    #[test]
    fn attributes_interleaved_parallel_output() {
        let output = "\
=== RUN   TestP1
=== PAUSE TestP1
=== RUN   TestP2
=== PAUSE TestP2
=== CONT  TestP1
=== CONT  TestP2
    p_test.go:2: from p2
=== NAME  TestP1
    p_test.go:1: from p1
--- FAIL: TestP1 (0.10s)
--- FAIL: TestP2 (0.20s)
";
        let results = run(1, output, false, &[]);
        assert_eq!(results[0].message.as_deref(), Some("p_test.go:1: from p1"));
        assert_eq!(results[1].message.as_deref(), Some("p_test.go:2: from p2"));
    }

    #[test]
    fn records_suite_methods_at_depth_two() {
        let output = "\
=== RUN   TestDockerAPISuite
=== RUN   TestDockerAPISuite/TestExecAPIStart
=== RUN   TestDockerAPISuite/TestExecAPIStart/inner
    --- PASS: TestDockerAPISuite/TestExecAPIStart/inner (0.01s)
    --- PASS: TestDockerAPISuite/TestExecAPIStart (0.30s)
=== RUN   TestDockerAPISuite/TestInfoAPI
    docker_api_info_test.go:9: Error response from daemon: page not found
    --- FAIL: TestDockerAPISuite/TestInfoAPI (0.02s)
--- FAIL: TestDockerAPISuite (0.40s)
";
        let results = run(2, output, false, &[]);
        let names: Vec<_> = results
            .iter()
            .map(|r| (r.name.as_str(), r.status))
            .collect();
        assert_eq!(
            names,
            [
                ("TestDockerAPISuite/TestExecAPIStart", Status::Pass),
                ("TestDockerAPISuite/TestInfoAPI", Status::Fail)
            ]
        );
    }

    #[test]
    fn a_crash_fails_the_running_test() {
        let output = "\
=== RUN   TestA
--- PASS: TestA (0.01s)
=== RUN   TestB
    b_test.go:3: starting
panic: test timed out after 1m0s
	running tests:
		TestB (1m0s)
";
        let results = run(1, output, false, &["TestA", "TestB", "TestC"]);
        assert_eq!(results.len(), 2);
        assert_eq!(results[1].name, "TestB");
        assert_eq!(results[1].status, Status::Fail);
        let message = results[1].message.as_deref().unwrap();
        assert!(
            message.contains("panic: test timed out after 1m0s"),
            "{message}"
        );
    }

    #[test]
    fn a_failed_setup_blocks_every_selected_test() {
        let output = "\
panic: failed to get info from daemon: Error response from daemon: page not found

goroutine 1 [running]:
";
        let results = run(1, output, false, &["TestA", "TestB"]);
        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|r| r.status == Status::Blocked));
        assert!(
            results[0]
                .message
                .as_deref()
                .unwrap()
                .contains("failed to get info from daemon")
        );
        // A clean exit without tests (nothing matched) blocks nothing.
        assert_eq!(run(1, "PASS\n", true, &["TestA"]), Vec::new());
    }

    #[test]
    fn a_panic_in_a_goroutine_fails_the_running_test_once() {
        // TestHealthKillContainer in the run of 2026-12-15: a nil pointer in a poll goroutine.
        let output = "\
=== RUN   TestExecUser
--- FAIL: TestExecUser (0.01s)
=== RUN   TestHealthKillContainer
panic: runtime error: invalid memory address or nil pointer dereference
goroutine 519 [running]:
";
        let results = run(1, output, false, &[]);
        assert_eq!(results[1].name, "TestHealthKillContainer");
        assert_eq!(results[1].status, Status::Fail);
        let message = results[1].message.as_deref().unwrap();
        assert!(message.starts_with("panic: runtime error"), "{message}");
        assert!(
            message.contains("(no result: the test binary exited"),
            "{message}"
        );
        // The panic is the test's own output: the tail of the whole run is not repeated.
        assert_eq!(message.matches("panic:").count(), 1, "{message}");
        assert!(!message.contains("TestExecUser"), "{message}");
    }

    #[test]
    fn a_crash_after_a_result_is_kept_with_that_test() {
        // TestAPIImagesListManifests in the run of 2026-12-15: `--- FAIL` without output, then
        // the binary died starting a local daemon.
        let output = "\
=== RUN   TestAPIImagesListManifests
--- FAIL: TestAPIImagesListManifests (0.01s)
panic: cannot start a daemon: no such file or directory [recovered]
FAIL	github.com/docker/docker/integration/image	0.123s
";
        let results = run(1, output, false, &["TestAPIImagesListManifests", "TestB"]);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].status, Status::Fail);
        let message = results[0].message.as_deref().unwrap();
        assert!(
            message.contains("panic: cannot start a daemon"),
            "{message}"
        );
        // A clean exit after a result adds nothing.
        let output = "=== RUN   TestA\n--- FAIL: TestA (0.01s)\nFAIL\n";
        assert_eq!(run(1, output, true, &["TestA"])[0].message, None);
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    /// A fake test binary: runs `units` in order, dies during `crash` (a panic, a timeout or a
    /// stopped runner), and fails its setup when `setup_fails`.
    fn fake(units: &[String], crash: &[&str], setup_fails: bool) -> Attempt {
        let mut out = String::new();
        if setup_fails {
            out.push_str("panic: failed to get info from daemon\n");
        } else {
            for unit in units {
                let _ = writeln!(out, "=== RUN   {unit}");
                if crash.contains(&unit.as_str()) {
                    out.push_str("panic: test timed out after 60m0s\n");
                    break;
                }
                let _ = writeln!(out, "--- PASS: {unit} (0.01s)");
            }
        }
        let exit_ok = !setup_fails && !units.iter().any(|u| crash.contains(&u.as_str()));
        let mut parser = Parser::new(1);
        for line in out.lines() {
            parser.line(line);
        }
        (parser.finish(exit_ok, units), exit_ok)
    }

    fn statuses(results: &[TestResult]) -> Vec<(&str, Status)> {
        results
            .iter()
            .map(|r| (r.name.as_str(), r.status))
            .collect()
    }

    #[test]
    fn a_crash_restarts_only_the_tests_that_did_not_start() {
        let selected = names(&["TestA", "TestB", "TestC", "TestD"]);
        let mut calls = Vec::new();
        let results = run_until_covered::<()>(&selected, 5, |units, attempt| {
            calls.push((attempt, units.to_vec()));
            Ok(fake(units, &["TestB"], false))
        })
        .unwrap();
        assert_eq!(
            calls,
            [(0, selected.clone()), (1, names(&["TestC", "TestD"]))]
        );
        assert_eq!(
            statuses(&results),
            [
                ("TestA", Status::Pass),
                ("TestB", Status::Fail),
                ("TestC", Status::Pass),
                ("TestD", Status::Pass)
            ]
        );
    }

    #[test]
    fn restarts_are_bounded_and_the_rest_is_blocked() {
        let selected = names(&["TestA", "TestB", "TestC", "TestD", "TestE"]);
        let mut calls = 0;
        // Every test crashes the binary: one failure per run, two restarts allowed.
        let results = run_until_covered::<()>(&selected, 2, |units, _| {
            calls += 1;
            Ok(fake(
                units,
                &["TestA", "TestB", "TestC", "TestD", "TestE"],
                false,
            ))
        })
        .unwrap();
        assert_eq!(calls, 3);
        assert_eq!(
            statuses(&results),
            [
                ("TestA", Status::Fail),
                ("TestB", Status::Fail),
                ("TestC", Status::Fail),
                ("TestD", Status::Blocked),
                ("TestE", Status::Blocked)
            ]
        );
        let message = results[4].message.as_deref().unwrap();
        assert!(message.contains("exited early 3 times"), "{message}");
    }

    #[test]
    fn a_restart_whose_setup_fails_blocks_the_rest() {
        let selected = names(&["TestA", "TestB", "TestC"]);
        let mut calls = 0;
        let results = run_until_covered::<()>(&selected, 5, |units, attempt| {
            calls += 1;
            Ok(fake(units, &["TestA"], attempt > 0))
        })
        .unwrap();
        assert_eq!(calls, 2);
        assert_eq!(
            statuses(&results),
            [
                ("TestA", Status::Fail),
                ("TestB", Status::Blocked),
                ("TestC", Status::Blocked)
            ]
        );
        let message = results[1].message.as_deref().unwrap();
        assert!(
            message.contains("failed to get info from daemon"),
            "{message}"
        );
    }

    #[test]
    fn every_selected_test_has_exactly_one_result() {
        let selected = names(&["TestA", "TestB", "TestC"]);
        let mut calls = 0;
        // A clean exit that skipped TestC, with a duplicate and an unselected result: no
        // restart, the duplicate and the stranger are dropped, TestC is blocked.
        let results = run_until_covered::<()>(&selected, 5, |_, _| {
            calls += 1;
            let mut parser = Parser::new(1);
            for line in [
                "=== RUN   TestA",
                "--- PASS: TestA (0.01s)",
                "--- FAIL: TestA (0.01s)",
                "=== RUN   TestB",
                "--- SKIP: TestB (0.00s)",
                "=== RUN   TestOther",
                "--- PASS: TestOther (0.00s)",
            ] {
                parser.line(line);
            }
            Ok((parser.finish(true, &selected), true))
        })
        .unwrap();
        assert_eq!(calls, 1);
        assert_eq!(
            statuses(&results),
            [
                ("TestA", Status::Pass),
                ("TestB", Status::Skip),
                ("TestC", Status::Blocked)
            ]
        );
        // A harness error (the binary cannot start) is passed on.
        assert_eq!(
            run_until_covered(&selected, 5, |_, _| Err("cannot start")),
            Err("cannot start")
        );
    }

    #[test]
    fn parses_result_lines() {
        assert_eq!(
            result_line("--- SKIP: TestX/a_b (12.5s)"),
            Some((Status::Skip, "TestX/a_b", 12.5))
        );
        assert_eq!(result_line("--- BENCH: X"), None);
        assert_eq!(
            result_line("--- FAIL: TestX"),
            Some((Status::Fail, "TestX", 0.0))
        );
        assert_eq!(strip_location("    a_test.go:12: why"), "why");
        assert_eq!(strip_location("note: a.go:x: y"), "note: a.go:x: y");
    }
}

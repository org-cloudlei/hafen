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
        for name in std::mem::take(&mut self.started) {
            if self.results.iter().any(|r| r.name == name) {
                continue;
            }
            let output = self.output.remove(&name).unwrap_or_default();
            let mut text = output[output.len().saturating_sub(FAIL_LINES)..].join("\n");
            text.push_str("\n(no result: the test binary exited during this test)\n");
            text.push_str(&tail);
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

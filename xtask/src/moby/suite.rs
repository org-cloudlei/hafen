//! The curated test list (`tests/moby/suite.txt`) and the selection of tests to run.
//!
//! The tests of a package are found by scanning its `_test.go` files, not by running the binary:
//! Moby's `TestMain` connects to the engine even for `-test.list`, and the list has to be checked
//! in CI, where no engine runs.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use crate::Result;

/// Endpoint areas of the dashboard, in display order.
pub(crate) const AREAS: [&str; 6] = [
    "containers",
    "exec",
    "images",
    "networks",
    "volumes",
    "system",
];

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Suite {
    pub(crate) packages: Vec<Package>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Package {
    /// Go package path relative to the Moby source tree, e.g. `integration/container`.
    pub(crate) path: String,
    /// Area of tests no `area` rule matches.
    pub(crate) area: String,
    /// Top-level tests are suites whose methods are the units (integration-cli).
    pub(crate) suites: bool,
    /// `(name prefix, area)`; the longest matching prefix wins.
    pub(crate) area_rules: Vec<(String, String)>,
    /// Top-level tests (or suites) to run; empty means all.
    pub(crate) runs: Vec<String>,
    pub(crate) skips: Vec<Skip>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Skip {
    /// A unit name, or a prefix followed by `*`.
    pub(crate) pattern: String,
    pub(crate) reason: String,
}

impl Skip {
    fn matches(&self, unit: &str) -> bool {
        match self.pattern.strip_suffix('*') {
            Some(prefix) => unit.starts_with(prefix),
            None => unit == self.pattern,
        }
    }
}

impl Package {
    /// Depth of a unit name: 2 for `Suite/Method`, 1 otherwise.
    pub(crate) fn depth(&self) -> usize {
        if self.suites { 2 } else { 1 }
    }

    /// File name of the compiled test binary.
    pub(crate) fn binary(&self) -> String {
        format!("{}.test", self.path.replace('/', "-"))
    }

    pub(crate) fn area_of(&self, unit: &str) -> &str {
        self.area_rules
            .iter()
            .filter(|(prefix, _)| unit.starts_with(prefix.as_str()))
            .max_by_key(|(prefix, _)| prefix.len())
            .map_or(self.area.as_str(), |(_, area)| area.as_str())
    }

    fn top_level(unit: &str) -> &str {
        unit.split('/').next().unwrap_or(unit)
    }

    pub(crate) fn skip_of(&self, unit: &str) -> Option<&Skip> {
        self.skips.iter().find(|s| s.matches(unit))
    }

    fn is_run(&self, unit: &str) -> bool {
        self.runs.is_empty() || self.runs.iter().any(|r| r == Self::top_level(unit))
    }
}

impl Suite {
    pub(crate) fn parse(text: &str) -> Result<Self> {
        let mut suite = Suite::default();
        for (number, raw) in text.lines().enumerate() {
            let line = raw.split_once('#').map_or(raw, |(code, _)| code).trim();
            if line.is_empty() {
                continue;
            }
            let at = |msg: &str| format!("suite.txt:{}: {msg}: `{line}`", number + 1);
            let fields: Vec<&str> = line.split_whitespace().collect();
            let check_area = |area: &str| {
                if AREAS.contains(&area) {
                    Ok(area.to_owned())
                } else {
                    Err(at(&format!(
                        "unknown area `{area}` (one of {})",
                        AREAS.join(", ")
                    )))
                }
            };
            match fields.as_slice() {
                ["package", path, area, rest @ ..] => {
                    let suites = match rest {
                        [] => false,
                        ["suites"] => true,
                        _ => return Err(at("expected `package <path> <area> [suites]`")),
                    };
                    if suite.packages.iter().any(|p| p.path == *path) {
                        return Err(at("package listed twice"));
                    }
                    suite.packages.push(Package {
                        path: (*path).to_owned(),
                        area: check_area(area)?,
                        suites,
                        ..Package::default()
                    });
                }
                [kind @ ("area" | "run" | "skip"), path, rest @ ..] => {
                    let package = suite
                        .packages
                        .iter_mut()
                        .find(|p| p.path == *path)
                        .ok_or_else(|| at("package not declared above"))?;
                    match (*kind, rest) {
                        ("area", [prefix, area]) => {
                            package
                                .area_rules
                                .push(((*prefix).to_owned(), check_area(area)?));
                        }
                        ("run", [name]) => package.runs.push((*name).to_owned()),
                        ("skip", [pattern, reason @ ..]) if !reason.is_empty() => {
                            package.skips.push(Skip {
                                pattern: (*pattern).to_owned(),
                                reason: reason.join(" "),
                            });
                        }
                        ("area", _) => return Err(at("expected `area <path> <prefix> <area>`")),
                        ("run", _) => return Err(at("expected `run <path> <test>`")),
                        _ => return Err(at("expected `skip <path> <pattern> <reason…>`")),
                    }
                }
                _ => return Err(at("unknown line")),
            }
        }
        if suite.packages.is_empty() {
            return Err("suite.txt lists no packages".into());
        }
        Ok(suite)
    }
}

/// Build tags that hold for the Linux test binaries (`CGO_ENABLED=0`).
fn tag_is_set(tag: &str, arch: &str) -> bool {
    matches!(tag, "linux" | "unix") || tag == arch || tag.starts_with("go1")
}

/// Evaluates a `//go:build` expression for a Linux build.
fn build_constraint(expr: &str, arch: &str) -> bool {
    struct P<'a> {
        tokens: Vec<&'a str>,
        pos: usize,
        arch: &'a str,
    }
    impl<'a> P<'a> {
        fn next(&mut self) -> Option<&'a str> {
            let t = self.tokens.get(self.pos).copied();
            self.pos += 1;
            t
        }
        fn or(&mut self) -> bool {
            let mut v = self.and();
            while self.tokens.get(self.pos) == Some(&"||") {
                self.pos += 1;
                v |= self.and();
            }
            v
        }
        fn and(&mut self) -> bool {
            let mut v = self.not();
            while self.tokens.get(self.pos) == Some(&"&&") {
                self.pos += 1;
                v &= self.not();
            }
            v
        }
        fn not(&mut self) -> bool {
            match self.next() {
                Some("!") => !self.not(),
                Some("(") => {
                    let v = self.or();
                    self.next(); // ")"
                    v
                }
                Some(tag) => tag_is_set(tag, self.arch),
                None => true,
            }
        }
    }
    let spaced = expr
        .replace('(', " ( ")
        .replace(')', " ) ")
        .replace('!', " ! ")
        .replace("&&", " && ")
        .replace("||", " || ");
    P {
        tokens: spaced.split_whitespace().collect(),
        pos: 0,
        arch,
    }
    .or()
}

/// Whether a Go file is part of a Linux build of its package.
fn file_is_built(name: &str, source: &str, arch: &str) -> bool {
    let stem = name.trim_end_matches(".go").trim_end_matches("_test");
    let other_os = [
        "windows", "darwin", "freebsd", "openbsd", "netbsd", "solaris", "illumos", "aix", "js",
        "wasip1", "plan9", "ios", "android",
    ];
    if other_os.iter().any(|os| stem.ends_with(&format!("_{os}"))) {
        return false;
    }
    source
        .lines()
        .take_while(|l| !l.starts_with("package "))
        .find_map(|l| l.strip_prefix("//go:build "))
        .is_none_or(|expr| build_constraint(expr, arch))
}

/// Unit names in the `_test.go` files of a package directory.
pub(crate) fn scan(dir: &Path, suites: bool, arch: &str) -> Result<BTreeSet<String>> {
    let entries = fs::read_dir(dir).map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
    let mut sources = Vec::new();
    for entry in entries {
        let path = entry.map_err(|e| e.to_string())?.path();
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_owned();
        if !name.ends_with("_test.go") {
            continue;
        }
        let source = fs::read_to_string(&path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        if file_is_built(&name, &source, arch) {
            sources.push(source);
        }
    }
    Ok(scan_sources(&sources, suites))
}

fn test_name(rest: &str) -> Option<&str> {
    let (name, params) = rest.split_once('(')?;
    let is_test = name.starts_with("Test")
        && name != "TestMain"
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    (is_test && params.contains("*testing.T)")).then_some(name)
}

fn scan_sources(sources: &[String], suites: bool) -> BTreeSet<String> {
    let mut units = BTreeSet::new();
    let mut top_level = BTreeSet::new();
    let mut methods = Vec::new();
    for source in sources {
        for line in source.lines() {
            let Some(rest) = line.strip_prefix("func ") else {
                continue;
            };
            if let Some(receiver) = rest.strip_prefix('(') {
                // func (s *DockerAPISuite) TestFoo(c *testing.T)
                let Some((recv, method)) = receiver.split_once(") ") else {
                    continue;
                };
                let recv_type = recv.rsplit(['*', ' ']).next().unwrap_or_default();
                if let Some(name) = test_name(method) {
                    methods.push((format!("Test{recv_type}"), name.to_owned()));
                }
            } else if let Some(name) = test_name(rest) {
                top_level.insert(name.to_owned());
            }
        }
    }
    if suites {
        for (suite, method) in methods {
            if top_level.contains(&suite) {
                units.insert(format!("{suite}/{method}"));
            }
        }
    } else {
        units = top_level;
    }
    units
}

/// One run of a test binary.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Invocation {
    pub(crate) package: String,
    pub(crate) binary: String,
    pub(crate) depth: usize,
    /// `-test.run` argument.
    pub(crate) run: String,
    /// The units it is expected to run.
    pub(crate) units: Vec<String>,
}

/// What `filter` keeps: the areas, and substrings of unit names.
#[derive(Debug, Default)]
pub(crate) struct Filter {
    pub(crate) areas: Vec<String>,
    pub(crate) names: Vec<String>,
}

impl Filter {
    fn keeps(&self, area: &str, unit: &str) -> bool {
        (self.areas.is_empty() || self.areas.iter().any(|a| a == area))
            && (self.names.is_empty() || self.names.iter().any(|n| unit.contains(n.as_str())))
    }
}

/// The invocations for a package's selected units: one for ordinary packages, one per suite.
pub(crate) fn invocations(
    package: &Package,
    units: &BTreeSet<String>,
    filter: &Filter,
) -> Vec<Invocation> {
    let selected: Vec<&String> = units
        .iter()
        .filter(|u| package.is_run(u) && package.skip_of(u).is_none())
        .filter(|u| filter.keeps(package.area_of(u), u))
        .collect();
    let mut groups: Vec<(String, Vec<String>)> = Vec::new();
    for unit in selected {
        let key = if package.suites {
            Package::top_level(unit).to_owned()
        } else {
            String::new()
        };
        match groups.iter_mut().find(|(k, _)| *k == key) {
            Some((_, list)) => list.push(unit.clone()),
            None => groups.push((key, vec![unit.clone()])),
        }
    }
    groups
        .into_iter()
        .map(|(_, units)| Invocation {
            package: package.path.clone(),
            binary: package.binary(),
            depth: package.depth(),
            run: run_pattern(package.suites, &units),
            units,
        })
        .collect()
}

/// The `-test.run` pattern for `units`, which are all top-level tests or all methods of one suite.
fn run_pattern(suites: bool, units: &[String]) -> String {
    let names: Vec<&str> = units
        .iter()
        .map(|u| u.rsplit('/').next().unwrap_or(u))
        .collect();
    let alternation = format!("^({})$", names.join("|"));
    match units.first() {
        Some(first) if suites => format!("^{}$/{alternation}", Package::top_level(first)),
        _ => alternation,
    }
}

impl Invocation {
    /// The same invocation for a subset of its units (a restart after the binary died).
    pub(crate) fn narrowed(&self, units: &[String]) -> Invocation {
        Invocation {
            package: self.package.clone(),
            binary: self.binary.clone(),
            depth: self.depth,
            run: run_pattern(self.depth > 1, units),
            units: units.to_vec(),
        }
    }
}

/// Checks the list against the scanned tests: every `run` and `skip` must match something.
pub(crate) fn check(package: &Package, units: &BTreeSet<String>) -> Vec<String> {
    let mut problems = Vec::new();
    if units.is_empty() {
        problems.push(format!("{}: no tests found", package.path));
    }
    for run in &package.runs {
        if !units.iter().any(|u| Package::top_level(u) == run) {
            problems.push(format!("{}: `run {run}` matches no test", package.path));
        }
    }
    for skip in &package.skips {
        if !units.iter().any(|u| skip.matches(u)) {
            problems.push(format!(
                "{}: `skip {}` matches no test",
                package.path, skip.pattern
            ));
        }
    }
    for (prefix, _) in &package.area_rules {
        if !units.iter().any(|u| u.starts_with(prefix.as_str())) {
            problems.push(format!("{}: `area {prefix}` matches no test", package.path));
        }
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: &str = "\
# comment
package integration/container containers
area    integration/container TestExec exec   # trailing comment
skip    integration/container TestDaemon*  needs its own daemon
package integration-cli containers suites
run     integration-cli TestDockerAPISuite
area    integration-cli TestDockerAPISuite/TestExec exec
area    integration-cli TestDockerAPISuite/TestExecResize system
skip    integration-cli TestDockerAPISuite/TestBuildAPI* builds are Phase 2
";

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn parses_the_list() {
        let suite = Suite::parse(LIST).unwrap();
        assert_eq!(suite.packages.len(), 2);
        let container = &suite.packages[0];
        assert_eq!(container.area_of("TestExecStart"), "exec");
        assert_eq!(container.area_of("TestCreate"), "containers");
        assert_eq!(container.skips[0].reason, "needs its own daemon");
        assert_eq!(container.binary(), "integration-container.test");
        let cli = &suite.packages[1];
        assert!(cli.suites);
        assert_eq!(cli.area_of("TestDockerAPISuite/TestExecResizeX"), "system");
        assert_eq!(cli.area_of("TestDockerAPISuite/TestExecStart"), "exec");
    }

    #[test]
    fn rejects_bad_lines() {
        for (bad, want) in [
            ("package a nowhere", "unknown area"),
            ("run a TestX", "not declared"),
            ("package a images\npackage a images", "twice"),
            ("package a images\nskip a TestX", "expected `skip"),
            ("frobnicate", "unknown line"),
            ("", "no packages"),
        ] {
            let err = Suite::parse(bad).unwrap_err();
            assert!(err.contains(want), "{bad}: {err}");
        }
    }

    #[test]
    fn selects_units_into_invocations() {
        let suite = Suite::parse(LIST).unwrap();
        let container = &suite.packages[0];
        let units = set(&["TestCreate", "TestDaemonRestart", "TestExecStart"]);
        let all = invocations(container, &units, &Filter::default());
        assert_eq!(
            all,
            [Invocation {
                package: "integration/container".into(),
                binary: "integration-container.test".into(),
                depth: 1,
                run: "^(TestCreate|TestExecStart)$".into(),
                units: vec!["TestCreate".into(), "TestExecStart".into()],
            }]
        );
        let exec_only = Filter {
            areas: vec!["exec".into()],
            names: vec![],
        };
        assert_eq!(
            invocations(container, &units, &exec_only)[0].run,
            "^(TestExecStart)$"
        );
        let nothing = Filter {
            areas: vec![],
            names: vec!["Nope".into()],
        };
        assert_eq!(invocations(container, &units, &nothing), Vec::new());

        let cli = &suite.packages[1];
        let units = set(&[
            "TestDockerAPISuite/TestBuildAPIRemote",
            "TestDockerAPISuite/TestExecStart",
            "TestDockerAPISuite/TestInfo",
            "TestDockerCLIRunSuite/TestRun",
        ]);
        let runs = invocations(cli, &units, &Filter::default());
        assert_eq!(runs.len(), 1);
        assert_eq!(
            runs[0].run,
            "^TestDockerAPISuite$/^(TestExecStart|TestInfo)$"
        );
        assert_eq!(runs[0].depth, 2);

        // A restart runs only the units that did not start, in the same suite.
        let rest = runs[0].narrowed(&["TestDockerAPISuite/TestInfo".into()]);
        assert_eq!(rest.run, "^TestDockerAPISuite$/^(TestInfo)$");
        assert_eq!(rest.units, ["TestDockerAPISuite/TestInfo"]);
        assert_eq!(rest.binary, runs[0].binary);
        let rest = all[0].narrowed(&["TestExecStart".into()]);
        assert_eq!(rest.run, "^(TestExecStart)$");
        assert_eq!(rest.depth, 1);
    }

    #[test]
    fn check_reports_stale_entries() {
        let suite = Suite::parse(LIST).unwrap();
        let problems = check(&suite.packages[1], &set(&["TestDockerAPISuite/TestInfo"]));
        assert_eq!(problems.len(), 3, "{problems:?}");
        assert_eq!(
            check(&suite.packages[0], &set(&["TestDaemonX", "TestExecY"])),
            Vec::<String>::new()
        );
    }

    #[test]
    fn scans_tests_and_suite_methods() {
        let sources = vec![
            "package main\n\nfunc TestDockerAPISuite(t *testing.T) {}\nfunc TestMain(m *testing.M) {}\n\
             func (s *DockerAPISuite) TestInfo(c *testing.T) {}\n\
             func (s *DockerAPISuite) helper(c *testing.T) {}\n\
             func (s *OtherSuite) TestNoSuiteFunc(c *testing.T) {}\n"
                .to_owned(),
            "package x\nfunc TestPlain(t *testing.T) {\nfunc TestBench(b *testing.B) {}\n".to_owned(),
        ];
        assert_eq!(
            scan_sources(&sources, true),
            set(&["TestDockerAPISuite/TestInfo"])
        );
        assert_eq!(
            scan_sources(&sources, false),
            set(&["TestDockerAPISuite", "TestPlain"])
        );
    }

    #[test]
    fn evaluates_build_constraints_for_linux() {
        for (expr, want) in [
            ("linux", true),
            ("!windows", true),
            ("windows", false),
            ("!linux", false),
            ("linux && !s390x", true),
            ("(linux || freebsd) && cgo", false),
            ("go1.23", true),
            ("arm64", true),
            ("amd64", false),
        ] {
            assert_eq!(build_constraint(expr, "arm64"), want, "{expr}");
        }
        assert!(!file_is_built("x_windows_test.go", "package x", "arm64"));
        assert!(file_is_built(
            "x_unix_test.go",
            "//go:build !windows\n\npackage x",
            "arm64"
        ));
        assert!(!file_is_built(
            "y_test.go",
            "//go:build windows\n\npackage x",
            "arm64"
        ));
    }
}

//! `tests/compose/e2e.txt`: the area of each Compose E2E test and its engine dependencies,
//! checked against the tests found in the pinned source.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use crate::Result;

/// Engine features tracked by the catalog, with their corresponding API operations.
pub(crate) const DEPENDENCIES: [(&str, &str); 7] = [
    ("build", "image builds (BuildKit/buildx, #52)"),
    (
        "archive",
        "PUT/GET/HEAD /containers/{id}/archive (docker cp)",
    ),
    ("commit", "POST /commit"),
    ("export", "GET /containers/{id}/export"),
    ("pause", "POST /containers/{id}/pause and /unpause"),
    ("top", "GET /containers/{id}/top"),
    ("stats", "GET /containers/{id}/stats"),
];

/// One `needs` line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Need {
    pub(crate) key: String,
    pub(crate) dependency: String,
    pub(crate) reason: String,
}

#[derive(Debug, Default)]
pub(crate) struct Catalog {
    /// `area` lines, by file (`x_test.go`) or test name.
    areas: Vec<(String, String)>,
    needs: Vec<Need>,
}

/// A test of the package with the file that defines it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Test {
    pub(crate) name: String,
    pub(crate) file: String,
    /// The test's first statement is `t.Skip(…)`: upstream disabled it unconditionally, on every
    /// engine. Read from the pinned source, never from `e2e.txt`, so no list kept by hand can
    /// excuse a skip.
    pub(crate) upstream_skip: bool,
}

/// A test with its classification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Classified {
    pub(crate) test: Test,
    pub(crate) area: String,
    /// Dependencies, in `DEPENDENCIES` order.
    pub(crate) needs: Vec<String>,
}

fn is_file(key: &str) -> bool {
    key.ends_with("_test.go")
}

impl Catalog {
    pub(crate) fn parse(text: &str) -> Result<Self> {
        let mut catalog = Catalog::default();
        for (number, raw) in text.lines().enumerate() {
            let line = raw.split_once('#').map_or(raw, |(code, _)| code).trim();
            if line.is_empty() {
                continue;
            }
            let at = || format!("tests/compose/e2e.txt:{}", number + 1);
            let mut words = line.split_whitespace();
            match (words.next(), words.next(), words.next()) {
                (Some("area"), Some(key), Some(area)) if words.next().is_none() => {
                    if catalog.areas.iter().any(|(k, _)| k == key) {
                        return Err(format!("{}: second area for {key}", at()));
                    }
                    catalog.areas.push((key.to_owned(), area.to_owned()));
                }
                (Some("needs"), Some(key), Some(dependency)) => {
                    if !DEPENDENCIES.iter().any(|(d, _)| *d == dependency) {
                        return Err(format!("{}: unknown dependency `{dependency}`", at()));
                    }
                    let reason = words.collect::<Vec<_>>().join(" ");
                    if reason.is_empty() {
                        return Err(format!("{}: `needs` without a reason", at()));
                    }
                    if catalog
                        .needs
                        .iter()
                        .any(|n| n.key == key && n.dependency == dependency)
                    {
                        return Err(format!("{}: {key} needs {dependency} twice", at()));
                    }
                    catalog.needs.push(Need {
                        key: key.to_owned(),
                        dependency: dependency.to_owned(),
                        reason,
                    });
                }
                _ => return Err(format!("{}: cannot parse `{line}`", at())),
            }
        }
        Ok(catalog)
    }

    fn matches(key: &str, test: &Test) -> bool {
        if is_file(key) {
            test.file == key
        } else {
            test.name == key
        }
    }

    /// Lines that match no test, and files without an area.
    pub(crate) fn check(&self, tests: &[Test]) -> Vec<String> {
        let mut problems = Vec::new();
        let keys = self
            .areas
            .iter()
            .map(|(key, _)| key)
            .chain(self.needs.iter().map(|n| &n.key));
        for key in keys {
            if !tests.iter().any(|t| Self::matches(key, t)) {
                problems.push(format!("{key} matches no test"));
            }
        }
        let files: BTreeSet<&str> = tests.iter().map(|t| t.file.as_str()).collect();
        for file in files {
            if !self.areas.iter().any(|(key, _)| key == file) {
                problems.push(format!("{file} has no area"));
            }
        }
        problems
    }

    /// The test's area (its own line before its file's) and dependencies.
    pub(crate) fn classify(&self, test: &Test) -> Classified {
        let area = self
            .areas
            .iter()
            .find(|(key, _)| *key == test.name)
            .or_else(|| self.areas.iter().find(|(key, _)| *key == test.file))
            .map_or_else(|| "other".to_owned(), |(_, area)| area.clone());
        let needs = DEPENDENCIES
            .iter()
            .filter(|(dependency, _)| {
                self.needs
                    .iter()
                    .any(|n| n.dependency == *dependency && Self::matches(&n.key, test))
            })
            .map(|(dependency, _)| (*dependency).to_owned())
            .collect();
        Classified {
            test: test.clone(),
            area,
            needs,
        }
    }

    /// The reasons recorded for the test's dependencies, as `dependency: reason`.
    pub(crate) fn reasons(&self, test: &Test) -> Vec<String> {
        self.needs
            .iter()
            .filter(|n| Self::matches(&n.key, test))
            .map(|n| format!("{}: {}", n.dependency, n.reason))
            .collect()
    }
}

/// Whether a `//go:build` constraint holds for `goos` (Linux or macOS, plugin mode). Only the
/// forms the package uses are understood: `tag`, `!tag` and `&&`.
fn constraint_holds(expr: &str, goos: &str) -> Result<bool> {
    if expr.contains("||") || expr.contains('(') {
        return Err(format!(
            "unsupported build constraint `{expr}` (extend xtask/src/compose/catalog.rs)"
        ));
    }
    let set = |tag: &str| tag == goos || tag == "unix";
    Ok(expr.split("&&").map(str::trim).all(|term| {
        term.strip_prefix('!')
            .map_or_else(|| set(term), |tag| !set(tag.trim()))
    }))
}

fn test_name(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("func ")?;
    let (name, params) = rest.split_once('(')?;
    let is_test = name.starts_with("Test")
        && name != "TestMain"
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    (is_test && params.starts_with("t *testing.T)")).then_some(name)
}

/// Whether the body that starts after a test's `func` line begins with `t.Skip(…)` or
/// `t.SkipNow()`: blank lines and `//` comments before it are allowed, nothing else.
fn skips_unconditionally<'a>(body: impl Iterator<Item = &'a str>) -> bool {
    body.map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with("//"))
        .is_some_and(|line| line.starts_with("t.Skip(") || line == "t.SkipNow()")
}

/// The top-level tests of one source file, if the file is built for `goos`.
pub(crate) fn scan_source(file: &str, source: &str, goos: &str) -> Result<Vec<Test>> {
    for line in source.lines() {
        let line = line.trim();
        if let Some(expr) = line.strip_prefix("//go:build ") {
            if !constraint_holds(expr, goos)? {
                return Ok(Vec::new());
            }
        } else if line.starts_with("package ") {
            break;
        }
    }
    let lines: Vec<&str> = source.lines().collect();
    Ok(lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| {
            let name = test_name(line)?;
            // A one-line body (`func TestX(t *testing.T) {}`) has no statement to look at.
            let opens_body = line.trim_end().ends_with('{');
            Some(Test {
                name: name.to_owned(),
                file: file.to_owned(),
                upstream_skip: opens_body
                    && skips_unconditionally(lines[index + 1..].iter().copied()),
            })
        })
        .collect())
}

/// Every top-level test of the package in `dir`, sorted by name.
pub(crate) fn scan(dir: &Path, goos: &str) -> Result<Vec<Test>> {
    let entries = fs::read_dir(dir).map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
    let mut tests = BTreeMap::new();
    for entry in entries {
        let path = entry.map_err(|e| e.to_string())?.path();
        let Some(file) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !file.ends_with("_test.go") {
            continue;
        }
        let source = fs::read_to_string(&path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        for test in scan_source(file, &source, goos)? {
            if let Some(other) = tests.insert(test.name.clone(), test.clone()) {
                return Err(format!(
                    "{} is defined in {} and {}",
                    test.name, other.file, test.file
                ));
            }
        }
    }
    Ok(tests.into_values().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test(name: &str, file: &str) -> Test {
        Test {
            name: name.into(),
            file: file.into(),
            upstream_skip: false,
        }
    }

    const TEXT: &str = "\
# comment
area  watch_test.go  watch
area  up_test.go     lifecycle
area  TestUpProfile  profiles   # a test's own area wins
needs watch_test.go  build      fixtures build
needs TestWatch      archive    sync
";

    #[test]
    fn classifies_by_test_then_file() {
        let catalog = Catalog::parse(TEXT).unwrap();
        let watch = catalog.classify(&test("TestWatch", "watch_test.go"));
        assert_eq!(watch.area, "watch");
        assert_eq!(watch.needs, ["build", "archive"]);
        assert_eq!(
            catalog.reasons(&test("TestWatch", "watch_test.go")),
            ["build: fixtures build", "archive: sync"]
        );
        let profile = catalog.classify(&test("TestUpProfile", "up_test.go"));
        assert_eq!(profile.area, "profiles");
        assert_eq!(profile.needs, Vec::<String>::new());
        assert_eq!(catalog.classify(&test("TestX", "x_test.go")).area, "other");
    }

    #[test]
    fn check_reports_stale_lines_and_unclassified_files() {
        let catalog = Catalog::parse(TEXT).unwrap();
        let tests = [
            test("TestWatch", "watch_test.go"),
            test("TestNew", "new_test.go"),
        ];
        assert_eq!(
            catalog.check(&tests),
            [
                "up_test.go matches no test",
                "TestUpProfile matches no test",
                "new_test.go has no area"
            ]
        );
    }

    #[test]
    fn rejects_malformed_lines() {
        for (text, error) in [
            ("needs TestX build", "without a reason"),
            ("needs TestX buildkit fixtures", "unknown dependency"),
            ("area TestX", "cannot parse"),
            ("area a_test.go x\narea a_test.go y", "second area"),
            ("skip TestX reason", "cannot parse"),
        ] {
            let message = Catalog::parse(text).unwrap_err();
            assert!(message.contains(error), "{text}: {message}");
        }
    }

    #[test]
    fn scans_tests_and_build_constraints() {
        let source = "//go:build !windows\n\npackage e2e\n\nfunc TestA(t *testing.T) {}\n\
                      func TestMain(m *testing.M) {}\nfunc helper(t *testing.T) {}\n\
                      func TestB(t *testing.T) {\n}\n";
        assert_eq!(
            scan_source("a_test.go", source, "darwin").unwrap(),
            [test("TestA", "a_test.go"), test("TestB", "a_test.go")]
        );
        let none: Vec<Test> = Vec::new();
        assert_eq!(
            scan_source("w_test.go", "//go:build windows\npackage e2e\n", "linux").unwrap(),
            none
        );
        assert_eq!(
            scan_source(
                "s_test.go",
                "//go:build standalone\npackage e2e\nfunc TestS(t *testing.T) {}\n",
                "linux"
            )
            .unwrap(),
            none
        );
        assert!(scan_source("x_test.go", "//go:build linux || darwin\n", "linux").is_err());
    }

    #[test]
    fn finds_only_unconditional_upstream_skips() {
        let source = "package e2e\n\n\
            func TestOff(t *testing.T) {\n\tt.Skip(\"waiting for a release\")\n\tc := NewCLI(t)\n}\n\
            func TestNote(t *testing.T) {\n\n\t// flaky upstream\n\tt.SkipNow()\n}\n\
            func TestCI(t *testing.T) {\n\tif os.Getenv(\"CI\") != \"\" {\n\t\tt.Skip(\"CI\")\n\t}\n}\n\
            func TestLater(t *testing.T) {\n\tc := NewCLI(t)\n\tt.Skip(\"x\")\n}\n\
            func TestEmpty(t *testing.T) {}\n\
            func TestLast(t *testing.T) {\n";
        let skips: Vec<(String, bool)> = scan_source("x_test.go", source, "linux")
            .unwrap()
            .into_iter()
            .map(|t| (t.name, t.upstream_skip))
            .collect();
        let expected = [
            ("TestOff", true),
            ("TestNote", true),
            ("TestCI", false),
            ("TestLater", false),
            ("TestEmpty", false),
            ("TestLast", false),
        ]
        .map(|(n, s)| (n.to_owned(), s));
        assert_eq!(skips, expected);
    }

    #[test]
    fn the_catalog_parses() {
        let text = fs::read_to_string(crate::root().join("tests/compose/e2e.txt")).unwrap();
        let catalog = Catalog::parse(&text).unwrap();
        assert!(catalog.needs.iter().any(|n| n.dependency == "archive"));
    }
}

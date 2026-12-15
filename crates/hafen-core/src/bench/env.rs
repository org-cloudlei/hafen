//! Host state recorded with every run: power, load and source revision.

use std::process::Command;

use serde::{Deserialize, Serialize};

/// Source revision the benchmark ran from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Revision {
    pub commit: String,
    /// Uncommitted changes to tracked files; `None` if unknown (revision set via environment).
    pub dirty: Option<bool>,
}

/// Host state that affects measurements.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Environment {
    /// As reported by `pmset -g batt`, e.g. `AC Power` or `Battery Power`.
    pub power_source: Option<String>,
    pub low_power_mode: Option<bool>,
    /// 1, 5 and 15 minute load averages at the start.
    pub load_average: Option<[f64; 3]>,
}

/// Environment variable that sets the recorded revision (CI, or runs outside a Git checkout).
pub const REVISION_ENV: &str = "HAFEN_BENCH_REVISION";

/// Reads power source, Low Power Mode and load average. Missing values stay `None`.
#[must_use]
pub fn detect() -> Environment {
    Environment {
        power_source: output("/usr/bin/pmset", &["-g", "batt"])
            .as_deref()
            .and_then(parse_power_source),
        low_power_mode: output("/usr/bin/pmset", &["-g"])
            .as_deref()
            .and_then(parse_low_power_mode),
        load_average: output("/usr/sbin/sysctl", &["-n", "vm.loadavg"])
            .as_deref()
            .and_then(parse_load_average),
    }
}

/// `$HAFEN_BENCH_REVISION`, else `HEAD` of the Git checkout in the current directory.
#[must_use]
pub fn revision() -> Option<Revision> {
    if let Some(commit) = std::env::var(REVISION_ENV).ok().filter(|v| !v.is_empty()) {
        return Some(Revision {
            commit,
            dirty: None,
        });
    }
    let commit = output("git", &["rev-parse", "HEAD"])?.trim().to_owned();
    let dirty = output("git", &["status", "--porcelain", "--untracked-files=no"])
        .map(|s| !s.trim().is_empty());
    Some(Revision { commit, dirty })
}

fn output(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout).ok()
}

/// `Now drawing from 'AC Power'` → `AC Power`.
fn parse_power_source(pmset_batt: &str) -> Option<String> {
    let rest = pmset_batt.lines().next()?.split_once("drawing from '")?.1;
    Some(rest.split_once('\'')?.0.to_owned())
}

/// The `lowpowermode` line of `pmset -g` (absent on Macs without the setting).
fn parse_low_power_mode(pmset: &str) -> Option<bool> {
    pmset.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        (parts.next()? == "lowpowermode").then_some(())?;
        Some(parts.next()? != "0")
    })
}

/// `{ 1.74 2.42 2.15 }` → `[1.74, 2.42, 2.15]`.
fn parse_load_average(loadavg: &str) -> Option<[f64; 3]> {
    let values: Vec<f64> = loadavg
        .trim()
        .trim_start_matches('{')
        .trim_end_matches('}')
        .split_whitespace()
        .map(str::parse)
        .collect::<Result<_, _>>()
        .ok()?;
    values.try_into().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_power_source() {
        let batt = "Now drawing from 'Battery Power'\n -InternalBattery-0 (id=1)\t84%; discharging";
        assert_eq!(parse_power_source(batt).as_deref(), Some("Battery Power"));
        assert_eq!(
            parse_power_source("Now drawing from 'AC Power'\n").as_deref(),
            Some("AC Power")
        );
        assert_eq!(parse_power_source(""), None);
    }

    #[test]
    fn parses_low_power_mode() {
        let pmset = "System-wide power settings:\nCurrently in use:\n standby              1\n lowpowermode         1\n";
        assert_eq!(parse_low_power_mode(pmset), Some(true));
        assert_eq!(parse_low_power_mode(" lowpowermode 0"), Some(false));
        assert_eq!(parse_low_power_mode(" standby 1"), None);
    }

    #[test]
    fn parses_load_average() {
        assert_eq!(
            parse_load_average("{ 1.74 2.42 2.15 }\n"),
            Some([1.74, 2.42, 2.15])
        );
        assert_eq!(parse_load_average("{ 1.0 2.0 }"), None);
        assert_eq!(parse_load_average("garbage"), None);
    }
}

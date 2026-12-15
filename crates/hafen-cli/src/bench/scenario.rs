//! Benchmark scenarios and the order in which their iterations run.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use serde::{Deserialize, Serialize};

use super::docker::DockerApi;

/// A scenario that can be measured today, against any Docker API endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, clap::ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Scenario {
    /// `run alpine true` through the Docker Engine API: create, start, wait.
    RunApi,
    /// `docker run --rm alpine true` through the Docker CLI, as a user types it.
    RunCli,
}

impl Scenario {
    pub(crate) const ALL: [Self; 2] = [Self::RunApi, Self::RunCli];

    pub(crate) fn id(self) -> &'static str {
        match self {
            Self::RunApi => "run-api",
            Self::RunCli => "run-cli",
        }
    }

    pub(crate) fn description(self) -> &'static str {
        match self {
            Self::RunApi => "`run alpine true` via the API (create + start + wait)",
            Self::RunCli => "`docker run --rm alpine true` via the CLI",
        }
    }

    /// The v1.0 target from PLAN.md, chapter 4.
    pub(crate) fn slo(self) -> &'static str {
        match self {
            Self::RunApi => "p50 ≤ 5 ms, p99 ≤ 10 ms",
            Self::RunCli => "p50 ≤ 20 ms",
        }
    }

    /// Runs the scenario once and returns the measured time. Setup and cleanup that are not part
    /// of the scenario (removing the container after an API run) happen outside the timer.
    pub(crate) async fn run_once(
        self,
        target: &mut Target,
        image: &str,
    ) -> anyhow::Result<Duration> {
        match self {
            Self::RunApi => run_api(&mut target.api, image).await,
            Self::RunCli => {
                let cli = target
                    .docker_cli
                    .as_deref()
                    .context("the Docker CLI was not found")?;
                run_cli(cli, &target.endpoint, image).await
            }
        }
    }
}

/// One engine as seen by the scenarios.
#[derive(Debug)]
pub(crate) struct Target {
    pub(crate) endpoint: String,
    pub(crate) api: DockerApi,
    pub(crate) docker_cli: Option<PathBuf>,
}

async fn run_api(api: &mut DockerApi, image: &str) -> anyhow::Result<Duration> {
    let start = Instant::now();
    let id = api.create(image, &["true"]).await?;
    let outcome = async {
        api.start(&id).await?;
        api.wait(&id).await
    }
    .await;
    let elapsed = start.elapsed();
    let removed = api.remove(&id).await;
    let code = outcome?;
    removed?;
    if code != 0 {
        bail!("container exited with status {code}");
    }
    Ok(elapsed)
}

async fn run_cli(cli: &Path, endpoint: &str, image: &str) -> anyhow::Result<Duration> {
    let mut command = tokio::process::Command::new(cli);
    command
        .args(["--host", endpoint, "run", "--rm", image, "true"])
        // `--host` must win over the environment; hints would add output and work.
        .env_remove("DOCKER_HOST")
        .env_remove("DOCKER_CONTEXT")
        .env("DOCKER_CLI_HINTS", "false")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let start = Instant::now();
    let output = command
        .output()
        .await
        .with_context(|| format!("could not start {}", cli.display()))?;
    let elapsed = start.elapsed();
    if !output.status.success() {
        bail!(
            "`docker run` failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(elapsed)
}

/// SLOs from PLAN.md, chapter 4, that another entry point measures: `(metric, v1.0 target,
/// command)`. The VM and network benchmarks boot VMs through `hafen-vmm` directly, which needs
/// the virtualization entitlement and must not be linked into the CLI (ADR-003).
pub(crate) const ELSEWHERE: &[(&str, &str, &str)] = &[
    ("VM cold start to ready", "≤ 150 ms", "cargo xtask bench-vm"),
    ("Wake from sleep", "≤ 100 ms", "cargo xtask bench-vm"),
    (
        "Published-port throughput (host ↔ guest part, #22)",
        "≥ 40 Gbit/s",
        "cargo xtask bench-net",
    ),
];

/// SLOs from PLAN.md, chapter 4, that are not measured yet: `(metric, v1.0 target, issue)`.
pub(crate) const PLANNED: &[(&str, &str, &str)] = &[
    ("Daemon RAM while the VM sleeps", "≤ 15 MB", "#79"),
    ("Idle CPU", "0.0 %", "#79"),
    ("Bind mount read, 1 GB (virtiofs)", "≥ 2 GB/s", "#43"),
    (
        "Bind mount, `npm install` on a large repo",
        "≤ 1.5× native",
        "#43",
    ),
    (
        "Kubernetes cluster ready (warm / cold)",
        "≤ 10 s / ≤ 20 s",
        "#73",
    ),
    ("10 idle containers, host RAM", "≤ 400 MB", "#79"),
    ("App: cold start to first frame", "≤ 300 ms", "#30"),
    ("App: idle RAM", "≤ 80 MB", "#30"),
    ("Install size (without k3s)", "≤ 150 MB", "#70"),
];

/// Order of iterations across the (engine, scenario) cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Order {
    /// Round-robin: one iteration per cell per round, rotating the start each round, so slow
    /// drift (thermal state, background load) hits every cell equally.
    Interleaved,
    /// All iterations of one cell, then the next cell.
    Sequential,
}

impl Order {
    pub(crate) fn id(self) -> &'static str {
        match self {
            Self::Interleaved => "interleaved",
            Self::Sequential => "sequential",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase {
    Warmup,
    Measure,
}

/// One iteration of one cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Step {
    pub(crate) cell: usize,
    pub(crate) phase: Phase,
}

/// Plans `warmup` + `iterations` runs for each of `cells` cells. Warm-up always precedes
/// measurement within a cell.
pub(crate) fn schedule(cells: usize, warmup: u32, iterations: u32, order: Order) -> Vec<Step> {
    let mut steps = Vec::with_capacity(cells * (warmup + iterations) as usize);
    match order {
        Order::Sequential => {
            for cell in 0..cells {
                for phase in phases(warmup, iterations) {
                    steps.push(Step { cell, phase });
                }
            }
        }
        Order::Interleaved => {
            for (round, phase) in phases(warmup, iterations).enumerate() {
                for k in 0..cells {
                    let cell = (round + k) % cells;
                    steps.push(Step { cell, phase });
                }
            }
        }
    }
    steps
}

fn phases(warmup: u32, iterations: u32) -> impl Iterator<Item = Phase> {
    let w = std::iter::repeat_n(Phase::Warmup, warmup as usize);
    w.chain(std::iter::repeat_n(Phase::Measure, iterations as usize))
}

/// Finds the Docker CLI: `$PATH` first, then the places engines install it.
pub(crate) fn find_docker_cli(
    path_env: Option<&std::ffi::OsStr>,
    home: &Path,
    exists: &dyn Fn(&Path) -> bool,
) -> Option<PathBuf> {
    let from_path = path_env.map_or_else(Vec::new, |p| std::env::split_paths(p).collect());
    let fallbacks = [
        home.join(".orbstack/bin"),
        PathBuf::from("/usr/local/bin"),
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/Applications/Docker.app/Contents/Resources/bin"),
    ];
    from_path
        .into_iter()
        .chain(fallbacks)
        .map(|dir| dir.join("docker"))
        .find(|p| exists(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cells_of(steps: &[Step]) -> Vec<usize> {
        steps.iter().map(|s| s.cell).collect()
    }

    #[test]
    fn every_cell_gets_warmup_then_iterations() {
        for order in [Order::Interleaved, Order::Sequential] {
            let steps = schedule(3, 2, 30, order);
            assert_eq!(steps.len(), 3 * 32);
            for cell in 0..3 {
                let mine: Vec<Phase> = steps
                    .iter()
                    .filter(|s| s.cell == cell)
                    .map(|s| s.phase)
                    .collect();
                assert_eq!(mine.len(), 32);
                assert!(mine[..2].iter().all(|p| *p == Phase::Warmup));
                assert!(mine[2..].iter().all(|p| *p == Phase::Measure));
            }
        }
    }

    #[test]
    fn interleaved_rotates_the_start() {
        let steps = schedule(3, 0, 3, Order::Interleaved);
        assert_eq!(cells_of(&steps), [0, 1, 2, 1, 2, 0, 2, 0, 1]);
    }

    #[test]
    fn sequential_runs_cells_one_after_another() {
        let steps = schedule(2, 1, 2, Order::Sequential);
        assert_eq!(cells_of(&steps), [0, 0, 0, 1, 1, 1]);
        assert_eq!(steps[0].phase, Phase::Warmup);
        assert_eq!(steps[1].phase, Phase::Measure);
    }

    #[test]
    fn empty_schedules() {
        assert_eq!(schedule(0, 5, 30, Order::Interleaved), []);
        assert_eq!(schedule(2, 0, 0, Order::Sequential), []);
    }

    #[test]
    fn finds_the_docker_cli() {
        let home = Path::new("/Users/me");
        let path = std::ffi::OsString::from("/bin:/usr/bin");
        let orb = |p: &Path| p == Path::new("/Users/me/.orbstack/bin/docker");
        assert_eq!(
            find_docker_cli(Some(&path), home, &orb),
            Some(PathBuf::from("/Users/me/.orbstack/bin/docker"))
        );
        let both = |p: &Path| p.starts_with("/usr/bin") || p.starts_with("/Users/me/.orbstack");
        assert_eq!(
            find_docker_cli(Some(&path), home, &both),
            Some(PathBuf::from("/usr/bin/docker"))
        );
        assert_eq!(find_docker_cli(None, home, &|_| false), None);
    }

    #[test]
    fn scenario_ids_match_the_cli_names() {
        use clap::ValueEnum as _;
        for s in Scenario::ALL {
            let name = s.to_possible_value().expect("not skipped");
            assert_eq!(name.get_name(), s.id());
            assert_eq!(
                serde_json::to_value(s).expect("serializes"),
                serde_json::json!(s.id())
            );
        }
    }
}

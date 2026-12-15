//! `hafen bench`: runs the SLO suite (PLAN.md, chapters 4 and 12) against every reachable engine;
//! `hafen bench compare` applies the regression gate (ADR-010) to two sets of result files
//! ([`compare`]).
//!
//! Layout: pure logic ([`stats`], [`report`], [`scenario::schedule`], engine resolution in
//! [`engine`]) is unit-tested; this module wires it to the system. Methodology:
//! `bench/methodology.md`.

mod compare;
mod docker;
mod engine;
mod report;
mod scenario;

use std::io::IsTerminal as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, SystemTime};

use anyhow::Context as _;
use hafen_core::host::Host;
use serde_json::json;

use self::docker::DockerApi;
use self::engine::{Candidate, KNOWN_ENGINES};
use self::report::Summary;
use self::report::{
    Config, EngineReport, EngineStatus, Report, ResultStatus, ScenarioResult, render_table,
};
use self::scenario::{ELSEWHERE, Order, PLANNED, Phase, Scenario, Target};

/// At least one scenario failed; the results file is still written.
const EXIT_FAILED: u8 = 1;
/// A requested engine is not available, or no engine is reachable at all.
const EXIT_NO_ENGINE: u8 = 3;

/// Minimum iterations the regression gate (ADR-010) works with.
const GATE_MIN_ITERATIONS: u32 = 30;
/// How long an engine may take to answer `/_ping` before it counts as not running.
const PING_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, clap::Args)]
#[command(args_conflicts_with_subcommands = true)]
pub(crate) struct BenchArgs {
    #[command(subcommand)]
    command: Option<BenchCommand>,

    /// Engines to benchmark (repeatable or comma-separated): a known engine (docker-desktop,
    /// orbstack, kiri, colima, podman), `context:<name>`, or `[name=]unix:///path/docker.sock`.
    /// Default: every known engine; those not installed or not running are skipped.
    #[arg(
        long = "engine",
        short = 'e',
        value_delimiter = ',',
        value_name = "ENGINE"
    )]
    engines: Vec<String>,

    /// Scenarios to run (repeatable or comma-separated). Default: all.
    #[arg(
        long = "scenario",
        short = 's',
        value_enum,
        value_delimiter = ',',
        value_name = "SCENARIO"
    )]
    scenarios: Vec<Scenario>,

    /// Measured iterations per engine and scenario.
    #[arg(long, short = 'n', default_value_t = GATE_MIN_ITERATIONS,
          value_parser = clap::value_parser!(u32).range(1..))]
    iterations: u32,

    /// Unmeasured warm-up iterations before measuring.
    #[arg(long, default_value_t = 5)]
    warmup: u32,

    /// Order of iterations across engines and scenarios.
    #[arg(long, value_enum, default_value = "interleaved")]
    order: Order,

    /// Image for the `run` scenarios; pulled before measuring if missing.
    #[arg(long, default_value = "alpine:latest")]
    image: String,

    /// Timeout per iteration, in seconds.
    #[arg(long, default_value_t = 60, value_name = "SECS",
          value_parser = clap::value_parser!(u64).range(1..))]
    timeout: u64,

    /// Results file. Default: `~/.hafen/bench/<timestamp>.json`.
    #[arg(long, short = 'o', value_name = "FILE")]
    output: Option<PathBuf>,

    /// List engines and scenarios without measuring.
    #[arg(long)]
    list: bool,
}

#[derive(Debug, clap::Subcommand)]
enum BenchCommand {
    /// Compare result files of two revisions with the statistical regression gate (ADR-010).
    ///
    /// Mann-Whitney U test plus effect size per engine and scenario. Blocks if the head is
    /// slower with p < 0.01 and by more than 5 %; warns if only one holds. Prints Markdown, or
    /// JSON with `--json`. Exit codes: 0 no regression (warnings included), 1 regression,
    /// 2 usage error, 3 a file is unreadable or not a hafen-bench v1 document.
    Compare(compare::CompareArgs),
}

/// Runs `hafen bench`.
pub(crate) fn run(args: &BenchArgs, json: bool) -> anyhow::Result<ExitCode> {
    if let Some(BenchCommand::Compare(compare)) = &args.command {
        return compare::run(compare, json);
    }
    let home = std::env::home_dir().context("could not determine the home directory")?;
    let candidates = match candidates(&args.engines, &home) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("hafen bench: {e}");
            return Ok(ExitCode::from(2));
        }
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(run_async(args, json, &home, candidates))
}

/// Explicitly requested engines, or every known engine.
fn candidates(specs: &[String], home: &Path) -> Result<Vec<(Candidate, bool)>, String> {
    let contexts = engine::load_contexts(home);
    let tmpdir = std::env::var_os("TMPDIR").map(PathBuf::from);
    let exists = |p: &Path| p.exists();
    if specs.is_empty() {
        return Ok(KNOWN_ENGINES
            .iter()
            .map(|e| {
                let c = engine::resolve_known(e, &contexts, home, tmpdir.as_deref(), &exists);
                (c, false)
            })
            .collect());
    }
    let mut out: Vec<(Candidate, bool)> = Vec::new();
    for spec in specs {
        let c = engine::resolve_spec(spec, &contexts, home, tmpdir.as_deref(), &exists)?;
        if !out.iter().any(|(o, _)| o.id == c.id) {
            out.push((c, true));
        }
    }
    Ok(out)
}

async fn run_async(
    args: &BenchArgs,
    json: bool,
    home: &Path,
    candidates: Vec<(Candidate, bool)>,
) -> anyhow::Result<ExitCode> {
    let started = SystemTime::now();
    let mut engines = Vec::new();
    let mut targets: Vec<Option<Target>> = Vec::new();
    let mut missing_requested = Vec::new();
    let docker_cli =
        scenario::find_docker_cli(std::env::var_os("PATH").as_deref(), home, &|p| p.is_file());
    for (candidate, requested) in candidates {
        let (report, target) = probe(candidate, docker_cli.clone()).await;
        if requested && report.status == EngineStatus::Skipped {
            missing_requested.push(format!(
                "{}: {}",
                report.id,
                report.reason.as_deref().unwrap_or("not available")
            ));
        }
        engines.push(report);
        targets.push(target);
    }

    if args.list {
        print_list(&engines, json)?;
        return Ok(ExitCode::SUCCESS);
    }
    let no_engine = !targets.iter().any(Option::is_some);
    if !missing_requested.is_empty() || no_engine {
        return report_missing(&engines, &missing_requested, json);
    }

    let host = Host::detect();
    let environment = hafen_core::bench::env::detect();
    warn_about_environment(&environment, args.iterations);
    let scenarios = if args.scenarios.is_empty() {
        Scenario::ALL.to_vec()
    } else {
        dedup(&args.scenarios)
    };

    let prepare_errors = prepare_all(&mut engines, &mut targets, &args.image).await;
    let mut results = plan_results(&engines, &targets, &prepare_errors, &scenarios);

    measure(args, &engines, &mut targets, &mut results).await;
    for r in &mut results {
        if r.status == ResultStatus::Ok {
            r.summary = Summary::of(&r.samples);
        }
    }

    let report = Report {
        format: report::FORMAT.to_owned(),
        schema_version: report::SCHEMA_VERSION,
        hafen_version: hafen_core::VERSION.to_owned(),
        revision: hafen_core::bench::env::revision(),
        started_at: hafen_core::bench::rfc3339(started),
        finished_at: hafen_core::bench::rfc3339(SystemTime::now()),
        host,
        environment,
        config: Config {
            iterations: args.iterations,
            warmup: args.warmup,
            order: args.order,
            image: args.image.clone(),
            timeout_secs: args.timeout,
            scenarios,
        },
        engines,
        results,
    };

    let path = match &args.output {
        Some(p) => p.clone(),
        None => hafen_core::paths::home_dir()
            .context("could not determine the home directory")?
            .join("bench")
            .join(format!("{}.json", hafen_core::bench::file_stamp(started))),
    };
    write_report(&report, &path)?;

    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", render_table(&report));
    }
    eprintln!("Results written to {}", path.display());

    let failed = report
        .results
        .iter()
        .any(|r| r.status == ResultStatus::Failed);
    Ok(if failed {
        ExitCode::from(EXIT_FAILED)
    } else {
        ExitCode::SUCCESS
    })
}

/// Aborts because a requested engine is missing or nothing is reachable.
fn report_missing(
    engines: &[EngineReport],
    missing_requested: &[String],
    json: bool,
) -> anyhow::Result<ExitCode> {
    let error = if missing_requested.is_empty() {
        "no engine is reachable; start one or pass --engine".to_owned()
    } else {
        format!(
            "requested engine not available: {}",
            missing_requested.join("; ")
        )
    };
    if json {
        let doc = json!({ "error": error, "engines": engines });
        println!("{}", serde_json::to_string_pretty(&doc)?);
    } else {
        for e in engines {
            eprintln!(
                "  {:<16} {}",
                e.id,
                e.reason.as_deref().unwrap_or("available")
            );
        }
    }
    eprintln!("hafen bench: {error}");
    Ok(ExitCode::from(EXIT_NO_ENGINE))
}

/// Checks whether an engine answers and records its version.
async fn probe(
    candidate: Candidate,
    docker_cli: Option<PathBuf>,
) -> (EngineReport, Option<Target>) {
    let mut report = EngineReport {
        id: candidate.id.clone(),
        name: candidate.name.clone(),
        status: EngineStatus::Skipped,
        reason: None,
        endpoint: candidate.endpoint.clone(),
        source: candidate.source.clone(),
        version: None,
        image_id: None,
    };
    let socket = match candidate.socket() {
        Ok(s) => s,
        Err(reason) => {
            report.reason = Some(reason);
            return (report, None);
        }
    };
    let mut api = DockerApi::new(&socket);
    let answered = tokio::time::timeout(PING_TIMEOUT, async {
        api.ping().await?;
        api.version().await
    })
    .await;
    match answered {
        Ok(Ok(version)) => {
            report.status = EngineStatus::Available;
            report.version = Some(version);
            let target = Target {
                endpoint: candidate.endpoint.unwrap_or_default(),
                api,
                docker_cli,
            };
            (report, Some(target))
        }
        Ok(Err(e)) => {
            report.reason = Some(format!("not running ({e:#})"));
            (report, None)
        }
        Err(_) => {
            report.reason = Some(format!("no answer within {} s", PING_TIMEOUT.as_secs()));
            (report, None)
        }
    }
}

/// Untimed preparation: makes sure the image is present on every available engine. Returns the
/// preparation error per engine.
async fn prepare_all(
    engines: &mut [EngineReport],
    targets: &mut [Option<Target>],
    image: &str,
) -> Vec<Option<String>> {
    let mut errors = Vec::new();
    for (report, target) in engines.iter_mut().zip(targets) {
        let error = match target {
            Some(t) => match prepare(&mut t.api, &report.id, image).await {
                Ok(id) => {
                    report.image_id = id;
                    None
                }
                Err(e) => Some(format!("preparation failed: {e:#}")),
            },
            None => None,
        };
        errors.push(error);
    }
    errors
}

/// One result per engine and scenario, marked skipped or failed where nothing can run.
fn plan_results(
    engines: &[EngineReport],
    targets: &[Option<Target>],
    prepare_errors: &[Option<String>],
    scenarios: &[Scenario],
) -> Vec<ScenarioResult> {
    let mut results = Vec::new();
    for (i, report) in engines.iter().enumerate() {
        for &scenario in scenarios {
            // Skipped engines appear in `engines` with their reason, not here.
            let Some(target) = &targets[i] else {
                continue;
            };
            let (status, reason) = match (target, &prepare_errors[i]) {
                (_, Some(e)) => (ResultStatus::Failed, Some(e.clone())),
                (t, None) if scenario == Scenario::RunCli && t.docker_cli.is_none() => (
                    ResultStatus::Skipped,
                    Some("the Docker CLI (`docker`) was not found".to_owned()),
                ),
                (_, None) => (ResultStatus::Ok, None),
            };
            results.push(ScenarioResult {
                engine: report.id.clone(),
                scenario,
                status,
                reason,
                unit: "ns".to_owned(),
                warmup: Vec::new(),
                samples: Vec::new(),
                summary: None,
            });
        }
    }
    results
}

/// Pulls the image if needed (untimed) and returns its ID.
async fn prepare(api: &mut DockerApi, engine: &str, image: &str) -> anyhow::Result<Option<String>> {
    if let Some(id) = api.image_id(image).await? {
        return Ok(Some(id));
    }
    eprintln!("{engine}: pulling {image} (not measured)");
    api.pull(image).await?;
    api.image_id(image).await
}

/// Runs warm-up and measured iterations in the configured order.
async fn measure(
    args: &BenchArgs,
    engines: &[EngineReport],
    targets: &mut [Option<Target>],
    results: &mut [ScenarioResult],
) {
    let engine_index = |id: &str| engines.iter().position(|e| e.id == id);
    let runnable: Vec<usize> = (0..results.len())
        .filter(|&i| results[i].status == ResultStatus::Ok)
        .collect();
    let steps = scenario::schedule(runnable.len(), args.warmup, args.iterations, args.order);
    let progress = std::io::stderr().is_terminal();
    let timeout = Duration::from_secs(args.timeout);
    for (n, step) in steps.iter().enumerate() {
        if progress {
            eprint!("\rmeasuring {}/{}", n + 1, steps.len());
        }
        let result = &mut results[runnable[step.cell]];
        if result.status != ResultStatus::Ok {
            continue;
        }
        let Some(target) = engine_index(&result.engine).and_then(|i| targets[i].as_mut()) else {
            continue;
        };
        let outcome = tokio::time::timeout(timeout, result.scenario.run_once(target, &args.image))
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("timed out after {} s", args.timeout)));
        match outcome {
            Ok(elapsed) => {
                let ns = u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX);
                match step.phase {
                    Phase::Warmup => result.warmup.push(ns),
                    Phase::Measure => result.samples.push(ns),
                }
            }
            Err(e) => {
                // A cell stops at its first error; a partial sample would bias the statistics.
                result.status = ResultStatus::Failed;
                result.reason = Some(format!("{e:#}"));
                target.api.reset();
            }
        }
    }
    if progress && !steps.is_empty() {
        eprint!("\r\x1b[2K");
    }
}

fn warn_about_environment(environment: &report::Environment, iterations: u32) {
    if environment.power_source.as_deref() == Some("Battery Power") {
        eprintln!("warning: running on battery; connect power for comparable results");
    }
    if environment.low_power_mode == Some(true) {
        eprintln!("warning: Low Power Mode is on; results are not comparable");
    }
    if iterations < GATE_MIN_ITERATIONS {
        eprintln!(
            "warning: {iterations} iterations are fewer than the {GATE_MIN_ITERATIONS} the regression gate needs"
        );
    }
}

fn write_report(report: &Report, path: &Path) -> anyhow::Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("could not create {}", dir.display()))?;
    }
    let mut bytes = serde_json::to_vec_pretty(report)?;
    bytes.push(b'\n');
    std::fs::write(path, bytes).with_context(|| format!("could not write {}", path.display()))
}

fn print_list(engines: &[EngineReport], json: bool) -> anyhow::Result<()> {
    if json {
        let scenarios: Vec<_> = Scenario::ALL
            .iter()
            .map(|s| json!({ "id": s.id(), "description": s.description(), "slo": s.slo() }))
            .collect();
        let planned: Vec<_> = PLANNED
            .iter()
            .map(|(metric, target, issue)| json!({ "metric": metric, "slo": target, "issue": issue }))
            .collect();
        let elsewhere: Vec<_> = ELSEWHERE
            .iter()
            .map(|(metric, target, command)| {
                json!({ "metric": metric, "slo": target, "command": command })
            })
            .collect();
        let doc = json!({
            "engines": engines,
            "scenarios": scenarios,
            "elsewhere": elsewhere,
            "planned": planned,
        });
        println!("{}", serde_json::to_string_pretty(&doc)?);
        return Ok(());
    }
    println!("Engines:");
    for e in engines {
        let state = match (e.status, &e.reason) {
            (EngineStatus::Available, _) => format!(
                "available, {} ({})",
                e.version
                    .as_ref()
                    .and_then(|v| v.version.as_deref())
                    .unwrap_or("unknown version"),
                e.endpoint.as_deref().unwrap_or_default()
            ),
            (EngineStatus::Skipped, reason) => {
                format!("skipped: {}", reason.as_deref().unwrap_or("not available"))
            }
        };
        println!("  {:<16} {state}", e.id);
    }
    println!("\nScenarios:");
    for s in Scenario::ALL {
        println!("  {:<16} {} [v1.0: {}]", s.id(), s.description(), s.slo());
    }
    println!("\nMeasured elsewhere:");
    for (metric, target, command) in ELSEWHERE {
        println!("  {metric} [v1.0: {target}] `{command}`");
    }
    println!("\nPlanned (not measured yet):");
    for (metric, target, issue) in PLANNED {
        println!("  {metric} [v1.0: {target}] {issue}");
    }
    Ok(())
}

fn dedup(scenarios: &[Scenario]) -> Vec<Scenario> {
    let mut out = Vec::new();
    for s in scenarios {
        if !out.contains(s) {
            out.push(*s);
        }
    }
    out
}

//! `hafen bench`: runs the SLO suite (PLAN.md, chapters 4 and 12) against every reachable engine;
//! `hafen bench compare` applies the regression gate (ADR-010) to two sets of result files
//! ([`compare`]); `hafen bench versus` compares one engine with the others ([`versus`]).
//!
//! Layout: pure logic ([`report`], [`scenario::schedule`], engine resolution in [`engine`],
//! image layer checks in [`images`], tree manifests in [`fixture`], the comparison in
//! [`versus`]) is unit-tested; the scenarios' container side is `guest.py` and `npm_timer.js`;
//! this module wires it to the system. Methodology: `bench/methodology.md`.

mod compare;
mod docker;
mod engine;
mod fixture;
mod images;
mod report;
mod scenario;
mod tcp;
mod versus;

use std::io::IsTerminal as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, SystemTime};

use anyhow::Context as _;
use hafen_core::host::Host;
use serde_json::json;

use self::docker::DockerApi;
use self::engine::{Candidate, KNOWN_ENGINES};
use self::images::{ImageCheck, Role, Wanted};
use self::report::Summary;
use self::report::{
    Config, DockerCli, EngineReport, EngineStatus, Report, ResultStatus, ScenarioResult, Workload,
    render_table,
};
use self::scenario::{
    Context, ELSEWHERE, NpmSetup, Order, PLANNED, Phase, Scenario, Shared, Target,
};

/// At least one scenario failed; the results file is still written.
const EXIT_FAILED: u8 = 1;
/// A requested engine is not available, or no engine is reachable at all.
const EXIT_NO_ENGINE: u8 = 3;

/// Minimum iterations the regression gate (ADR-010) works with.
const GATE_MIN_ITERATIONS: u32 = 30;
/// How long an engine may take to answer `/_ping` before it counts as not running.
const PING_TIMEOUT: Duration = Duration::from_secs(5);
/// How long removing a run's containers and volumes from one engine may take.
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(120);

/// Groups of scenarios.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum Suite {
    /// `run-api`, `run-cli`: container start latency.
    Latency,
    /// `read-cold`, `read-warm`, `tcp-upload`, `tcp-download`: bind mount and network throughput.
    Io,
    /// `npm-ci`: a real offline install into a bind mount.
    Install,
    /// Every scenario.
    All,
}

impl Suite {
    fn scenarios(self) -> Vec<Scenario> {
        use Scenario::{NpmCi, ReadCold, ReadWarm, RunApi, RunCli, TcpDownload, TcpUpload};
        match self {
            Self::Latency => vec![RunApi, RunCli],
            Self::Io => vec![ReadCold, ReadWarm, TcpUpload, TcpDownload],
            Self::Install => vec![NpmCi],
            Self::All => Scenario::ALL.to_vec(),
        }
    }
}

#[derive(Debug, clap::Args)]
#[command(args_conflicts_with_subcommands = true)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent command line flags"
)]
pub(crate) struct BenchArgs {
    #[command(subcommand)]
    command: Option<BenchCommand>,

    /// Engines to benchmark (repeatable or comma-separated): a known engine (hafen,
    /// docker-desktop, orbstack, kiri, colima, podman), `context:<name>`, or
    /// `[name=]unix:///path/docker.sock`. Default: every known engine; those not installed or not
    /// running are skipped.
    #[arg(
        long = "engine",
        short = 'e',
        value_delimiter = ',',
        value_name = "ENGINE"
    )]
    engines: Vec<String>,

    /// Scenarios to run (repeatable or comma-separated). Overrides `--suite`.
    #[arg(
        long = "scenario",
        short = 's',
        value_enum,
        value_delimiter = ',',
        value_name = "SCENARIO"
    )]
    scenarios: Vec<Scenario>,

    /// Group of scenarios to run when `--scenario` is not given.
    #[arg(long, value_enum, default_value = "latency")]
    suite: Suite,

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

    /// Image for the `run` scenarios, pulled for linux/arm64 if missing. The default is pinned
    /// by digest with known layers; another image only has to have the same layers on every
    /// engine.
    #[arg(long, default_value = images::ALPINE.name)]
    image: String,

    /// Timeout per iteration, in seconds.
    #[arg(long, default_value_t = 60, value_name = "SECS",
          value_parser = clap::value_parser!(u64).range(1..))]
    timeout: u64,

    /// Engine id the results are compared against (`hafen bench versus`).
    #[arg(long, default_value = versus::DEFAULT_BASELINE, value_name = "ENGINE")]
    baseline: String,

    /// Directory for the run's private test data (read file, npm projects); the run creates a
    /// new `run-<id>` directory in it and removes only that. Default: `~/.hafen/bench`.
    #[arg(long, value_name = "DIR")]
    work_dir: Option<PathBuf>,

    /// Keep the run's test data directory.
    #[arg(long)]
    keep_work_dir: bool,

    /// Size of the shared read file in MiB.
    #[arg(long, default_value_t = 1024, value_name = "MIB",
          value_parser = clap::value_parser!(u64).range(1..))]
    read_mib: u64,

    /// Bytes per TCP sample, in MiB.
    #[arg(long, default_value_t = 1024, value_name = "MIB",
          value_parser = clap::value_parser!(u64).range(1..))]
    tcp_mib: u64,

    /// Project whose `package.json`, `package-lock.json` and `.npmrc` `npm-ci` installs.
    #[arg(long, default_value = "docs", value_name = "DIR")]
    npm_project: PathBuf,

    /// Seconds between removing `node_modules` and a timed `npm-ci` sample.
    #[arg(long, default_value_t = 2, value_name = "SECS")]
    settle: u64,

    /// Prepare and verify everything (images and their layers, test data as the containers see
    /// it, the TCP server, the npm cache), then clean up without measuring.
    #[arg(long)]
    check: bool,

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
    /// Compare one engine (default: hafen) with every other engine in result files.
    ///
    /// Per metric: both values, which direction is better, the gap, the v1.0 target, sample
    /// sizes and a two-sided Mann-Whitney U test. A verdict needs comparable samples (equal
    /// sizes of at least 30, one machine, verified equal image layers); otherwise the row says
    /// why there is none. Prints Markdown, or JSON with `--json`. Exit codes: 0 success,
    /// 2 usage error, 3 a file is unreadable or not a hafen-bench v1 document.
    Versus(versus::VersusArgs),
}

/// Runs `hafen bench`.
pub(crate) fn run(args: &BenchArgs, json: bool) -> anyhow::Result<ExitCode> {
    match &args.command {
        Some(BenchCommand::Compare(compare)) => return compare::run(compare, json),
        Some(BenchCommand::Versus(versus)) => return versus::run(versus, json),
        None => {}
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

#[expect(
    clippy::too_many_lines,
    reason = "the run's steps in order; each step is a function"
)]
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
    for (index, (candidate, requested)) in candidates.into_iter().enumerate() {
        let (report, target) = probe(index, candidate, docker_cli.clone()).await;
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
        args.suite.scenarios()
    } else {
        dedup(&args.scenarios)
    };
    let run_id = format!(
        "{}-{}",
        hafen_core::bench::file_stamp(started),
        std::process::id()
    );
    let wanted = wanted_images(&scenarios, &args.image);

    let image_errors = prepare_images(&mut engines, &mut targets, &wanted).await;
    let Inputs {
        workspace,
        ctx,
        errors: input_errors,
    } = prepare_inputs(args, &scenarios, &run_id, &wanted)?;
    let mut results = plan_results(&engines, &targets, &image_errors, &input_errors, &scenarios);

    let mut shared = Shared::default();
    let mut interrupted = false;
    tokio::select! {
        () = async {
            setup_all(&engines, &mut targets, &ctx, &mut shared, &scenarios, &mut results).await;
            if args.check {
                for r in results.iter_mut().filter(|r| r.status == ResultStatus::Ok) {
                    r.status = ResultStatus::Skipped;
                    r.reason = Some("--check: set up and verified, not measured".to_owned());
                }
            } else {
                measure(args, &engines, &mut targets, &ctx, &mut shared, &mut results).await;
            }
        } => {}
        _ = tokio::signal::ctrl_c() => interrupted = true,
    }
    if interrupted {
        eprintln!("\ninterrupted; removing what this run created");
        for r in results.iter_mut().filter(|r| r.status == ResultStatus::Ok) {
            r.status = ResultStatus::Failed;
            r.reason = Some("interrupted".to_owned());
        }
    }
    cleanup_all(&mut engines, &mut targets, &run_id, &mut results).await;
    let kept = workspace.and_then(fixture::Workspace::finish);
    if let Some(dir) = &kept {
        eprintln!("Test data kept in {}", dir.display());
    }

    for r in &mut results {
        if r.status == ResultStatus::Ok {
            r.summary = Summary::of(&r.samples);
        }
    }
    let docker_cli = docker_cli.as_deref().map(|p| DockerCli {
        path: p.display().to_string(),
        version: cli_version(p),
    });
    let mut report = Report {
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
            scenarios: scenarios.clone(),
            workload: Some(Workload {
                run_id: run_id.clone(),
                platform: images::PLATFORM.to_owned(),
                images: wanted.clone(),
                docker_cli,
                work_dir: ctx
                    .read
                    .as_ref()
                    .and_then(|r| r.dir.parent())
                    .or_else(|| ctx.npm.as_ref().and_then(|n| n.dir.parent()))
                    .map(|d| d.display().to_string()),
                read: ctx.read.clone(),
                tcp_bytes: scenarios
                    .iter()
                    .any(|s| matches!(s, Scenario::TcpUpload | Scenario::TcpDownload))
                    .then_some(ctx.tcp_bytes),
                npm: ctx.npm.as_ref().map(|n| n.project.clone()),
                npm_settle_secs: ctx.npm.as_ref().map(|n| n.settle_secs),
            }),
        },
        engines,
        results,
        comparison: None,
    };
    if report.engines.iter().any(|e| e.id == args.baseline) {
        let options = versus::Options {
            baseline: args.baseline.clone(),
            ..versus::Options::default()
        };
        report.comparison = Some(versus::evaluate(std::slice::from_ref(&report), &options));
    }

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
        if let Some(c) = &report.comparison
            && !args.check
        {
            println!();
            print!("{}", versus::render(c));
        }
    }
    eprintln!("Results written to {}", path.display());

    let failed = report
        .results
        .iter()
        .any(|r| r.status == ResultStatus::Failed);
    Ok(if failed || interrupted {
        ExitCode::from(EXIT_FAILED)
    } else {
        ExitCode::SUCCESS
    })
}

/// The images the scenarios need, one per role.
fn wanted_images(scenarios: &[Scenario], run_image: &str) -> Vec<Wanted> {
    let mut roles: Vec<Role> = scenarios.iter().map(|s| s.role()).collect();
    roles.sort();
    roles.dedup();
    roles
        .into_iter()
        .map(|role| match role {
            Role::Run => Wanted::custom(Role::Run, run_image, &images::ALPINE),
            Role::Io => Wanted::pinned(&images::PYTHON),
            Role::Install => Wanted::pinned(&images::NODE),
        })
        .collect()
}

/// The private test data of a run.
struct Inputs {
    /// `None` if no scenario needs files.
    workspace: Option<fixture::Workspace>,
    ctx: Context,
    /// Scenarios that cannot run, with the reason.
    errors: Vec<(Scenario, String)>,
}

/// Creates the private test data the scenarios need. Errors that only affect one scenario are
/// returned per scenario; others abort the run.
fn prepare_inputs(
    args: &BenchArgs,
    scenarios: &[Scenario],
    run_id: &str,
    wanted: &[Wanted],
) -> anyhow::Result<Inputs> {
    let wants_read = scenarios
        .iter()
        .any(|s| matches!(s, Scenario::ReadCold | Scenario::ReadWarm));
    let wants_npm = scenarios.contains(&Scenario::NpmCi);
    let mut errors = Vec::new();
    let workspace = if wants_read || wants_npm {
        Some(fixture::Workspace::create(
            args.work_dir.as_deref(),
            run_id,
            args.keep_work_dir,
        )?)
    } else {
        None
    };
    let mut ctx = Context {
        run: run_id.to_owned(),
        images: wanted
            .iter()
            .map(|w| (w.role, w.reference.clone()))
            .collect(),
        read: None,
        tcp_bytes: args.tcp_mib << 20,
        npm: None,
        timeout: Duration::from_secs(args.timeout),
    };
    if let Some(ws) = &workspace {
        if wants_read {
            eprintln!("writing the {} MiB read file (not measured)", args.read_mib);
            ctx.read = Some(fixture::write_read_file(
                &ws.root.join("read"),
                args.read_mib << 20,
            )?);
        }
        if wants_npm {
            match fixture::npm_project(&args.npm_project) {
                Ok(project) => {
                    ctx.npm = Some(NpmSetup {
                        project,
                        dir: ws.root.join("npm"),
                        settle_secs: args.settle,
                    });
                }
                Err(e) => errors.push((Scenario::NpmCi, format!("--npm-project: {e:#}"))),
            }
        }
    }
    Ok(Inputs {
        workspace,
        ctx,
        errors,
    })
}

/// The `docker --version` line, if the CLI runs.
fn cli_version(cli: &Path) -> Option<String> {
    let out = std::process::Command::new(cli)
        .arg("--version")
        .env("DOCKER_CLI_HINTS", "false")
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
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
    index: usize,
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
        images: Vec::new(),
        cleanup: None,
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
            let endpoint = candidate.endpoint.unwrap_or_default();
            let target = Target::new(index, candidate.id, endpoint, api, docker_cli);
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

/// Untimed preparation: every image a scenario needs is present for linux/arm64 on every
/// available engine, with the expected layers. Returns `(engine index, role, error)` for images
/// that cannot be used.
async fn prepare_images(
    engines: &mut [EngineReport],
    targets: &mut [Option<Target>],
    wanted: &[Wanted],
) -> Vec<(usize, Role, String)> {
    let mut errors = Vec::new();
    for w in wanted {
        for (i, (report, target)) in engines.iter_mut().zip(targets.iter_mut()).enumerate() {
            let Some(t) = target else { continue };
            let check = prepare_image(&mut t.api, &report.id, w).await;
            if let Some(e) = &check.error {
                errors.push((i, w.role, e.clone()));
            }
            if w.role == Role::Run {
                report.image_id = check.info.as_ref().map(|i| i.id.clone());
            }
            report.images.push(check);
        }
        if w.expected_layers.is_empty() {
            // A user-supplied image: all engines must agree with each other.
            let infos: Vec<(&str, Option<&docker::ImageInfo>)> = engines
                .iter()
                .map(|e| {
                    let info = e
                        .images
                        .iter()
                        .find(|c| c.role == w.role && c.error.is_none())
                        .and_then(|c| c.info.as_ref());
                    (e.id.as_str(), info)
                })
                .collect();
            let mismatches = images::cross_check(&infos);
            for (i, m) in mismatches.into_iter().enumerate() {
                if let Some(m) = m {
                    if let Some(c) = engines[i].images.iter_mut().find(|c| c.role == w.role) {
                        c.error = Some(m.clone());
                    }
                    errors.push((i, w.role, m));
                }
            }
        }
    }
    errors
}

async fn prepare_image(api: &mut DockerApi, engine: &str, w: &Wanted) -> ImageCheck {
    let mut check = ImageCheck {
        role: w.role,
        reference: w.reference.clone(),
        pulled: false,
        info: None,
        error: None,
    };
    let result = async {
        if let Some(info) = api.image_info(&w.reference).await? {
            return anyhow::Ok(info);
        }
        eprintln!(
            "{engine}: pulling {} for {} (not measured)",
            w.name,
            images::PLATFORM
        );
        api.pull_platform(&w.reference, Some(images::PLATFORM))
            .await?;
        check.pulled = true;
        api.image_info(&w.reference)
            .await?
            .context("the image is missing after pulling it")
    }
    .await;
    match result {
        Ok(info) => {
            check.error = images::check(w, &info).err();
            check.info = Some(info);
        }
        Err(e) => check.error = Some(format!("preparing {} failed: {e:#}", w.name)),
    }
    check
}

/// One result per engine and scenario, marked skipped or failed where nothing can run.
fn plan_results(
    engines: &[EngineReport],
    targets: &[Option<Target>],
    image_errors: &[(usize, Role, String)],
    input_errors: &[(Scenario, String)],
    scenarios: &[Scenario],
) -> Vec<ScenarioResult> {
    let mut results = Vec::new();
    for (i, report) in engines.iter().enumerate() {
        for &scenario in scenarios {
            // Skipped engines appear in `engines` with their reason, not here.
            let Some(target) = &targets[i] else {
                continue;
            };
            let image_error = image_errors
                .iter()
                .find(|(e, role, _)| *e == i && *role == scenario.role())
                .map(|(_, _, m)| m.clone());
            let input_error = input_errors
                .iter()
                .find(|(s, _)| *s == scenario)
                .map(|(_, m)| m.clone());
            let (status, reason) = match (image_error.or(input_error), target) {
                (Some(e), _) => (ResultStatus::Failed, Some(e)),
                (None, t) if scenario == Scenario::RunCli && t.docker_cli.is_none() => (
                    ResultStatus::Skipped,
                    Some("the Docker CLI (`docker`) was not found".to_owned()),
                ),
                (None, _) => (ResultStatus::Ok, None),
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
                bytes: None,
            });
        }
    }
    results
}

/// Per-engine setup of the scenarios that can still run (untimed).
async fn setup_all(
    engines: &[EngineReport],
    targets: &mut [Option<Target>],
    ctx: &Context,
    shared: &mut Shared,
    scenarios: &[Scenario],
    results: &mut [ScenarioResult],
) {
    for (report, target) in engines.iter().zip(targets.iter_mut()) {
        let Some(t) = target else { continue };
        let runnable: Vec<Scenario> = scenarios
            .iter()
            .copied()
            .filter(|s| {
                results.iter().any(|r| {
                    r.engine == report.id && r.scenario == *s && r.status == ResultStatus::Ok
                })
            })
            .collect();
        if runnable
            .iter()
            .all(|s| matches!(s, Scenario::RunApi | Scenario::RunCli))
        {
            continue;
        }
        eprintln!("{}: setting up (not measured)", report.id);
        for (scenario, error) in scenario::setup(t, ctx, shared, &runnable).await {
            if let Some(r) = results
                .iter_mut()
                .find(|r| r.engine == report.id && r.scenario == scenario)
            {
                r.status = ResultStatus::Failed;
                r.reason = Some(error);
            }
        }
    }
}

/// Removes what the run created on every engine. A `run-cli` container left behind despite
/// `--rm` fails that result.
async fn cleanup_all(
    engines: &mut [EngineReport],
    targets: &mut [Option<Target>],
    run_id: &str,
    results: &mut [ScenarioResult],
) {
    for (report, target) in engines.iter_mut().zip(targets.iter_mut()) {
        let Some(t) = target else { continue };
        t.api.reset();
        let cleaned = tokio::time::timeout(CLEANUP_TIMEOUT, t.cleanup(run_id))
            .await
            .unwrap_or_else(|_| {
                Err(anyhow::anyhow!(
                    "no answer within {} s",
                    CLEANUP_TIMEOUT.as_secs()
                ))
            });
        match cleaned {
            Ok(0) => {}
            Ok(leftovers) => {
                if let Some(r) = results.iter_mut().find(|r| {
                    r.engine == report.id
                        && r.scenario == Scenario::RunCli
                        && r.status == ResultStatus::Ok
                }) {
                    r.status = ResultStatus::Failed;
                    r.reason = Some(format!(
                        "`docker run --rm` left {leftovers} container(s) behind (removed now)"
                    ));
                }
            }
            Err(e) => {
                eprintln!(
                    "warning: {}: {e:#}; look for leftovers with `docker ps -a --filter \
                     label={}={run_id}`",
                    report.id,
                    docker::RUN_LABEL
                );
                report.cleanup = Some(format!("{e:#}"));
            }
        }
    }
}

/// Runs warm-up and measured iterations in the configured order.
async fn measure(
    args: &BenchArgs,
    engines: &[EngineReport],
    targets: &mut [Option<Target>],
    ctx: &Context,
    shared: &mut Shared,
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
        let outcome = tokio::time::timeout(timeout, result.scenario.run_once(target, ctx, shared))
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("timed out after {} s", args.timeout)));
        match outcome {
            Ok(measured) => {
                let ns = u64::try_from(measured.elapsed.as_nanos()).unwrap_or(u64::MAX);
                result.bytes = measured.bytes;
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

//! Benchmark scenarios, their per-engine setup, and the order in which their iterations run.
//!
//! Timer boundaries are the same for every engine (bench/methodology.md, "Scenarios"):
//! `run-api` and `run-cli` are timed on the host; `read-*` and `npm-ci` are timed inside the
//! container by the same program from the same image layers (the sample container's own start
//! is not part of them); `tcp-*` are timed on the host around one transfer over `127.0.0.1`.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::docker::{DockerApi, Logs, RUN_LABEL, SCENARIO_LABEL, labels};
use super::fixture::{self, NpmProject, ReadFile, Tree};
use super::images::Role;
use super::tcp;

/// The container side of the read and TCP scenarios.
pub(crate) const GUEST_PY: &str = include_str!("guest.py");
/// The container side of `npm-ci`.
pub(crate) const NPM_TIMER: &str = include_str!("npm_timer.js");
/// Port `guest.py serve` listens on in the container.
pub(crate) const TCP_PORT: u16 = 5201;
/// `npm ci` arguments of a sample: offline, from the warm cache, nothing but the install.
pub(crate) const NPM_ARGS: [&str; 7] = [
    "ci",
    "--offline",
    "--ignore-scripts",
    "--no-audit",
    "--no-fund",
    "--no-update-notifier",
    "--loglevel=error",
];

/// A scenario that can be measured against any Docker API endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, clap::ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Scenario {
    /// `run alpine true` through the Docker Engine API: create, start, wait.
    RunApi,
    /// `docker run --rm alpine true` through the Docker CLI, as a user types it.
    RunCli,
    /// Read the shared 1 GiB file through a bind mount, guest page cache dropped, host cache warm.
    ReadCold,
    /// Read the shared file again with the guest page cache warm.
    ReadWarm,
    /// Upload 1 GiB from the host to a published port on `127.0.0.1`.
    TcpUpload,
    /// Download 1 GiB from a published port on `127.0.0.1`.
    TcpDownload,
    /// Offline `npm ci` from a warm cache into a bind-mounted private project directory.
    NpmCi,
}

/// How a scenario's result is read: a duration, or bytes moved per duration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Kind {
    Latency,
    /// GB/s (10⁹ bytes per second).
    ReadThroughput,
    /// Gbit/s (10⁹ bits per second).
    NetThroughput,
}

impl Scenario {
    pub(crate) const ALL: [Self; 7] = [
        Self::RunApi,
        Self::RunCli,
        Self::ReadCold,
        Self::ReadWarm,
        Self::TcpUpload,
        Self::TcpDownload,
        Self::NpmCi,
    ];

    pub(crate) fn id(self) -> &'static str {
        match self {
            Self::RunApi => "run-api",
            Self::RunCli => "run-cli",
            Self::ReadCold => "read-cold",
            Self::ReadWarm => "read-warm",
            Self::TcpUpload => "tcp-upload",
            Self::TcpDownload => "tcp-download",
            Self::NpmCi => "npm-ci",
        }
    }

    pub(crate) fn description(self) -> &'static str {
        match self {
            Self::RunApi => "`run alpine true` via the API (create + start + wait)",
            Self::RunCli => "`docker run --rm alpine true` via the CLI",
            Self::ReadCold => "read the shared file over a bind mount, guest cache dropped",
            Self::ReadWarm => "read the shared file over a bind mount, guest cache warm",
            Self::TcpUpload => "host → container over a published port on 127.0.0.1",
            Self::TcpDownload => "container → host over a published port on 127.0.0.1",
            Self::NpmCi => "offline `npm ci` into a bind-mounted project",
        }
    }

    /// The v1.0 target from PLAN.md, chapter 4.
    pub(crate) fn slo(self) -> &'static str {
        match self {
            Self::RunApi => "p50 ≤ 5 ms, p99 ≤ 10 ms",
            Self::RunCli => "p50 ≤ 20 ms",
            Self::ReadCold => "≥ 2 GB/s (bind mount read, 1 GB)",
            Self::ReadWarm => "none (reference)",
            Self::TcpUpload | Self::TcpDownload => "≥ 40 Gbit/s (published-port throughput)",
            Self::NpmCi => "≤ 1.5× native (bench/npm-install.sh measures native)",
        }
    }

    pub(crate) fn kind(self) -> Kind {
        match self {
            Self::RunApi | Self::RunCli | Self::NpmCi => Kind::Latency,
            Self::ReadCold | Self::ReadWarm => Kind::ReadThroughput,
            Self::TcpUpload | Self::TcpDownload => Kind::NetThroughput,
        }
    }

    /// The image the scenario's containers run.
    pub(crate) fn role(self) -> Role {
        match self {
            Self::RunApi | Self::RunCli => Role::Run,
            Self::ReadCold | Self::ReadWarm | Self::TcpUpload | Self::TcpDownload => Role::Io,
            Self::NpmCi => Role::Install,
        }
    }

    /// Runs the scenario once. Setup and cleanup that are not part of the scenario (removing
    /// the container after an API run, starting a sample container) happen outside the timer.
    pub(crate) async fn run_once(
        self,
        target: &mut Target,
        ctx: &Context,
        shared: &mut Shared,
    ) -> anyhow::Result<Measured> {
        match self {
            Self::RunApi => {
                let elapsed = run_api(&mut target.api, &ctx.image(Role::Run), &ctx.run).await?;
                Ok(Measured::time(elapsed))
            }
            Self::RunCli => {
                let cli = target
                    .docker_cli
                    .as_deref()
                    .context("the Docker CLI was not found")?;
                let elapsed =
                    run_cli(cli, &target.endpoint, &ctx.image(Role::Run), &ctx.run).await?;
                Ok(Measured::time(elapsed))
            }
            Self::ReadCold | Self::ReadWarm => read(self, target, ctx).await,
            Self::TcpUpload | Self::TcpDownload => {
                let addr = target.tcp.context("the TCP server is not running")?;
                let direction = if self == Self::TcpUpload {
                    tcp::Direction::Upload
                } else {
                    tcp::Direction::Download
                };
                let n = ctx.tcp_bytes;
                let timeout = ctx.timeout;
                let elapsed =
                    tokio::task::spawn_blocking(move || tcp::measure(addr, direction, n, timeout))
                        .await?
                        .with_context(|| format!("transfer over {addr} failed"))?;
                Ok(Measured {
                    elapsed,
                    bytes: Some(n),
                })
            }
            Self::NpmCi => npm_ci(target, ctx, shared).await,
        }
    }
}

/// One measured iteration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Measured {
    pub(crate) elapsed: Duration,
    /// Bytes moved, for throughput scenarios.
    pub(crate) bytes: Option<u64>,
}

impl Measured {
    fn time(elapsed: Duration) -> Self {
        Self {
            elapsed,
            bytes: None,
        }
    }
}

/// What every engine shares in one run.
#[derive(Debug, Clone)]
pub(crate) struct Context {
    /// `<UTC stamp>-<pid>`: the value of [`RUN_LABEL`] on everything this run creates.
    pub(crate) run: String,
    /// Image reference per role.
    pub(crate) images: Vec<(Role, String)>,
    pub(crate) read: Option<ReadFile>,
    pub(crate) tcp_bytes: u64,
    pub(crate) npm: Option<NpmSetup>,
    /// Per-iteration timeout; also bounds blocking socket operations.
    pub(crate) timeout: Duration,
}

impl Context {
    pub(crate) fn image(&self, role: Role) -> String {
        self.images
            .iter()
            .find(|(r, _)| *r == role)
            .map_or_default(|(_, i)| i.clone())
    }
}

/// The install scenario's shared input.
#[derive(Debug, Clone)]
pub(crate) struct NpmSetup {
    pub(crate) project: NpmProject,
    /// `<work>/npm`: the seed project, the cache and one project copy per engine.
    pub(crate) dir: PathBuf,
    /// Seconds between removing `node_modules` and the timed install (untimed), so file change
    /// notifications of the removal are delivered before the sample.
    pub(crate) settle_secs: u64,
}

/// State shared across engines while measuring.
#[derive(Debug, Default)]
pub(crate) struct Shared {
    /// The tree the first `npm-ci` sample produced, and on which engine: every other sample must
    /// produce the same.
    pub(crate) npm_reference: Option<(String, Tree)>,
    /// Whether the npm cache in `<work>/npm/cache` has been filled.
    pub(crate) npm_cache_ready: bool,
}

/// One engine as seen by the scenarios.
#[derive(Debug)]
pub(crate) struct Target {
    /// Position of the engine in the run, for private paths and names.
    pub(crate) index: usize,
    /// Engine id in the results.
    pub(crate) id: String,
    pub(crate) endpoint: String,
    pub(crate) api: DockerApi,
    pub(crate) docker_cli: Option<PathBuf>,
    /// Containers this run created on the engine and has not removed yet.
    pub(crate) containers: Vec<String>,
    /// Volumes this run created on the engine.
    pub(crate) volumes: Vec<String>,
    /// The published port of the TCP server.
    pub(crate) tcp: Option<SocketAddr>,
    /// The engine's private project copy (bind-mounted at `/app`) and its npm cache volume.
    pub(crate) npm: Option<(PathBuf, String)>,
}

impl Target {
    pub(crate) fn new(
        index: usize,
        id: String,
        endpoint: String,
        api: DockerApi,
        docker_cli: Option<PathBuf>,
    ) -> Self {
        Self {
            index,
            id,
            endpoint,
            api,
            docker_cli,
            containers: Vec::new(),
            volumes: Vec::new(),
            tcp: None,
            npm: None,
        }
    }

    /// Creates, starts and waits for a container, then reads its output and removes it. Fails
    /// unless it exits with 0. The container is tracked until it is removed, so a timeout in
    /// between still leads to its removal at cleanup.
    pub(crate) async fn run_container(&mut self, body: &Value) -> anyhow::Result<Logs> {
        let id = self.api.create_with(body).await?;
        self.containers.push(id.clone());
        let code = async {
            self.api.start(&id).await?;
            self.api.wait(&id).await
        }
        .await;
        let logs = self.api.logs(&id).await;
        if self.api.remove(&id).await.is_ok() {
            self.containers.retain(|c| *c != id);
        }
        let code = code?;
        let logs = logs?;
        if code != 0 {
            bail!(
                "container exited with status {code}: {}",
                tail(&logs.stderr, 5)
            );
        }
        Ok(logs)
    }

    /// Removes what this run created on the engine: tracked containers and volumes, and any
    /// other container that carries this run's label. Returns how many of those were `run-cli`
    /// containers, i.e. left behind despite `docker run --rm`. Never touches anything else.
    pub(crate) async fn cleanup(&mut self, run: &str) -> anyhow::Result<usize> {
        let mut errors = Vec::new();
        for id in std::mem::take(&mut self.containers) {
            if let Err(e) = self.api.remove(&id).await {
                errors.push(format!("{e:#}"));
            }
        }
        let leftovers = match self.api.containers_with_label(RUN_LABEL, run).await {
            Ok(found) => found,
            Err(e) => {
                errors.push(format!("{e:#}"));
                Vec::new()
            }
        };
        let mut cli_leftovers = 0;
        for (id, labels) in &leftovers {
            if labels.get(SCENARIO_LABEL).and_then(Value::as_str) == Some(Scenario::RunCli.id()) {
                cli_leftovers += 1;
            }
            if let Err(e) = self.api.remove(id).await {
                errors.push(format!("{e:#}"));
            }
        }
        for name in std::mem::take(&mut self.volumes) {
            if let Err(e) = self.api.remove_volume(&name).await {
                errors.push(format!("{e:#}"));
            }
        }
        if errors.is_empty() {
            Ok(cli_leftovers)
        } else {
            bail!("cleanup failed: {}", errors.join("; "))
        }
    }
}

/// The last `lines` lines of `text`, joined with ` | `.
fn tail(text: &str, lines: usize) -> String {
    let all: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    all[all.len().saturating_sub(lines)..].join(" | ")
}

/// The last line of `stdout` that parses as a JSON object.
pub(crate) fn last_json(stdout: &str) -> anyhow::Result<Value> {
    stdout
        .lines()
        .rev()
        .find_map(|l| {
            serde_json::from_str::<Value>(l.trim())
                .ok()
                .filter(Value::is_object)
        })
        .with_context(|| format!("no JSON result in the output: {}", tail(stdout, 3)))
}

/// Nanoseconds from a guest result.
fn guest_ns(v: &Value) -> anyhow::Result<Duration> {
    v.get("ns")
        .and_then(Value::as_u64)
        .filter(|ns| *ns > 0)
        .map(Duration::from_nanos)
        .with_context(|| format!("the result has no positive `ns`: {v}"))
}

async fn run_api(api: &mut DockerApi, image: &str, run: &str) -> anyhow::Result<Duration> {
    let start = Instant::now();
    let id = api.create(image, &["true"], run).await?;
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

/// The arguments of the CLI scenario after the program name.
pub(crate) fn cli_args(endpoint: &str, image: &str, run: &str) -> Vec<String> {
    [
        "--host",
        endpoint,
        "run",
        "--rm",
        "--label",
        &format!("{}=1", super::docker::LABEL),
        "--label",
        &format!("{RUN_LABEL}={run}"),
        "--label",
        &format!("{SCENARIO_LABEL}={}", Scenario::RunCli.id()),
        image,
        "true",
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect()
}

async fn run_cli(cli: &Path, endpoint: &str, image: &str, run: &str) -> anyhow::Result<Duration> {
    let mut command = tokio::process::Command::new(cli);
    command
        .args(cli_args(endpoint, image, run))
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

/// Container body of a `guest.py` command with the read directory mounted read-only at `/data`.
pub(crate) fn guest_body(ctx: &Context, args: &[String], read_dir: Option<&Path>) -> Value {
    let mut cmd = vec![
        "python3".to_owned(),
        "-I".to_owned(),
        "-c".to_owned(),
        GUEST_PY.to_owned(),
    ];
    cmd.extend_from_slice(args);
    let binds: Vec<String> = read_dir
        .map(|d| format!("{}:/data:ro", d.display()))
        .into_iter()
        .collect();
    json!({
        "Image": ctx.image(Role::Io),
        "Cmd": cmd,
        "Labels": labels(&ctx.run),
        "HostConfig": { "Binds": binds, "NetworkMode": "none" },
    })
}

async fn read(scenario: Scenario, target: &mut Target, ctx: &Context) -> anyhow::Result<Measured> {
    let file = ctx.read.as_ref().context("no read file")?;
    let mode = if scenario == Scenario::ReadCold {
        "cold"
    } else {
        "warm"
    };
    let args = [
        "read".to_owned(),
        format!("/data/{}", file.name),
        file.size.to_string(),
        mode.to_owned(),
    ];
    let logs = target
        .run_container(&guest_body(ctx, &args, Some(&file.dir)))
        .await?;
    let v = last_json(&logs.stdout)?;
    let bytes = v.get("bytes").and_then(Value::as_u64);
    if bytes != Some(file.size) {
        bail!("read {bytes:?} bytes, expected {}", file.size);
    }
    if scenario == Scenario::ReadCold && v.get("evicted") != Some(&Value::Bool(true)) {
        bail!("the guest page cache was not dropped: {v}");
    }
    Ok(Measured {
        elapsed: guest_ns(&v)?,
        bytes: Some(file.size),
    })
}

/// Container body of one `npm-ci` sample: remove `node_modules` and wait (untimed), then the
/// timer around `npm ci --offline …`, without network.
pub(crate) fn npm_body(ctx: &Context, app: &Path, volume: &str, settle_secs: u64) -> Value {
    let script = r#"rm -rf /app/node_modules; sleep "$0"; exec node -e "$HAFEN_BENCH_TIMER" "$@""#;
    let mut cmd = vec![
        "sh".to_owned(),
        "-ec".to_owned(),
        script.to_owned(),
        settle_secs.to_string(),
    ];
    cmd.extend(NPM_ARGS.iter().map(|a| (*a).to_owned()));
    json!({
        "Image": ctx.image(Role::Install),
        "Cmd": cmd,
        "Env": [format!("HAFEN_BENCH_TIMER={NPM_TIMER}")],
        "WorkingDir": "/app",
        "Labels": labels(&ctx.run),
        "HostConfig": {
            "Binds": [format!("{}:/app", app.display()), format!("{volume}:/root/.npm")],
            "NetworkMode": "none",
        },
    })
}

async fn npm_ci(
    target: &mut Target,
    ctx: &Context,
    shared: &mut Shared,
) -> anyhow::Result<Measured> {
    let setup = ctx.npm.as_ref().context("no npm project")?;
    let (app, volume) = target
        .npm
        .clone()
        .context("the npm fixture is not set up")?;
    let logs = target
        .run_container(&npm_body(ctx, &app, &volume, setup.settle_secs))
        .await?;
    let v = last_json(&logs.stdout)?;
    if v.get("status").and_then(Value::as_i64) != Some(0) {
        bail!("npm failed: {v} {}", tail(&logs.stderr, 5));
    }
    let elapsed = guest_ns(&v)?;
    // What the Mac sees in the bind mount: paths, types, modes, sizes and link targets.
    let tree = fixture::manifest(&app.join("node_modules"))?;
    if tree.files == 0 {
        bail!("npm ci installed no files");
    }
    match &shared.npm_reference {
        None => shared.npm_reference = Some((target.id.clone(), tree)),
        Some((engine, reference)) if reference.sha256 != tree.sha256 => {
            let diff = fixture::first_differences(&reference.lines, &tree.lines, 5);
            bail!(
                "the installed tree differs from the first one (on {engine}): {} files / {} \
                 bytes vs {} / {}; first differences: {}",
                tree.files,
                tree.bytes,
                reference.files,
                reference.bytes,
                diff.join("; ")
            );
        }
        Some(_) => {}
    }
    Ok(Measured::time(elapsed))
}

/// Per-engine setup before measuring (untimed). Returns an error per scenario that cannot run.
pub(crate) async fn setup(
    target: &mut Target,
    ctx: &Context,
    shared: &mut Shared,
    scenarios: &[Scenario],
) -> Vec<(Scenario, String)> {
    let mut failed = Vec::new();
    let wants = |list: &[Scenario]| scenarios.iter().any(|s| list.contains(s));
    if wants(&[Scenario::ReadCold, Scenario::ReadWarm])
        && let Err(e) = setup_read(target, ctx).await
    {
        for s in [Scenario::ReadCold, Scenario::ReadWarm] {
            failed.push((s, format!("read setup failed: {e:#}")));
        }
    }
    if wants(&[Scenario::TcpUpload, Scenario::TcpDownload])
        && let Err(e) = setup_tcp(target, ctx).await
    {
        for s in [Scenario::TcpUpload, Scenario::TcpDownload] {
            failed.push((s, format!("TCP setup failed: {e:#}")));
        }
    }
    if wants(&[Scenario::NpmCi])
        && let Err(e) = setup_npm(target, ctx, shared).await
    {
        failed.push((Scenario::NpmCi, format!("npm setup failed: {e:#}")));
    }
    failed
}

/// Checks what the container sees of the read file: size, permission bits and content.
async fn setup_read(target: &mut Target, ctx: &Context) -> anyhow::Result<()> {
    let file = ctx.read.as_ref().context("no read file")?;
    let args = ["verify".to_owned(), format!("/data/{}", file.name)];
    let logs = target
        .run_container(&guest_body(ctx, &args, Some(&file.dir)))
        .await?;
    check_verify(&last_json(&logs.stdout)?, file)
}

/// Compares `guest.py verify` output with the host's file.
pub(crate) fn check_verify(v: &Value, file: &ReadFile) -> anyhow::Result<()> {
    let size = v.get("size").and_then(Value::as_u64);
    let mode = v.get("mode").and_then(Value::as_u64);
    let sha = v.get("sha256").and_then(Value::as_str);
    if size != Some(file.size) {
        bail!(
            "the container sees {size:?} bytes, the host wrote {}",
            file.size
        );
    }
    if mode != Some(u64::from(file.mode)) {
        bail!(
            "the container sees mode {}, the host set {:o}",
            mode.map_or_else(|| "?".to_owned(), |m| format!("{m:o}")),
            file.mode
        );
    }
    if sha != Some(file.sha256.as_str()) {
        bail!(
            "the container reads other bytes (SHA-256 {sha:?}, expected {})",
            file.sha256
        );
    }
    Ok(())
}

/// Container body of the TCP server: the guest port published on `127.0.0.1`, host port chosen
/// by the engine (so engines running side by side do not collide).
pub(crate) fn tcp_body(ctx: &Context) -> Value {
    let port = format!("{TCP_PORT}/tcp");
    json!({
        "Image": ctx.image(Role::Io),
        "Cmd": ["python3", "-I", "-c", GUEST_PY, "serve", TCP_PORT.to_string()],
        "Labels": labels(&ctx.run),
        "ExposedPorts": { &port: {} },
        "HostConfig": {
            "PortBindings": { &port: [{ "HostIp": "127.0.0.1", "HostPort": "" }] },
        },
    })
}

/// The host port the engine published `port` on, from `GET /containers/{id}/json`.
pub(crate) fn published_port(inspect: &Value, port: &str) -> Option<u16> {
    inspect
        .get("NetworkSettings")?
        .get("Ports")?
        .get(port)?
        .as_array()?
        .iter()
        .filter(|b| {
            let ip = b.get("HostIp").and_then(Value::as_str).unwrap_or("");
            ip.is_empty() || ip == "127.0.0.1" || ip == "0.0.0.0"
        })
        .find_map(|b| b.get("HostPort")?.as_str()?.parse().ok())
}

async fn setup_tcp(target: &mut Target, ctx: &Context) -> anyhow::Result<()> {
    let id = target.api.create_with(&tcp_body(ctx)).await?;
    target.containers.push(id.clone());
    target.api.start(&id).await?;
    let port_key = format!("{TCP_PORT}/tcp");
    let mut port = None;
    // Some engines fill in the port binding shortly after start.
    for _ in 0..50 {
        port = published_port(&target.api.inspect(&id).await?, &port_key);
        if port.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let port = port.context("the engine reports no published host port")?;
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let timeout = ctx.timeout;
    tokio::task::spawn_blocking(move || tcp::wait_ready(addr, timeout))
        .await?
        .with_context(|| format!("the server on {addr} does not answer"))?;
    target.tcp = Some(addr);
    Ok(())
}

/// A file name for an engine id (`context:x`, `unix:///…` contain `:` and `/`).
pub(crate) fn safe_name(index: usize, id: &str) -> String {
    let mut cleaned = String::new();
    for c in id.chars() {
        let c = if c.is_ascii_alphanumeric() { c } else { '-' };
        if !(c == '-' && cleaned.ends_with('-')) {
            cleaned.push(c);
        }
    }
    let cleaned = cleaned.trim_matches('-');
    let short: String = cleaned
        .chars()
        .rev()
        .take(32)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("{index}-{short}")
}

/// Copies the project for this engine, fills the npm cache once (online, untimed, on the first
/// engine that gets here) and gives the engine a byte-identical copy in a volume of its own.
async fn setup_npm(target: &mut Target, ctx: &Context, shared: &mut Shared) -> anyhow::Result<()> {
    let setup = ctx.npm.as_ref().context("no npm project")?;
    let cache = setup.dir.join("cache");
    let image = ctx.image(Role::Install);
    if !shared.npm_cache_ready {
        let seed = setup.dir.join("seed").join("app");
        fixture::copy_project(&setup.project.source, &seed)?;
        std::fs::create_dir_all(&cache)?;
        let body = json!({
            "Image": image,
            "Cmd": ["npm", "ci", "--ignore-scripts", "--no-audit", "--no-fund",
                    "--no-update-notifier", "--loglevel=error", "--cache", "/cache"],
            "WorkingDir": "/app",
            "Labels": labels(&ctx.run),
            "HostConfig": {
                "Binds": [format!("{}:/app", seed.display()), format!("{}:/cache", cache.display())],
            },
        });
        target
            .run_container(&body)
            .await
            .context("filling the npm cache (online) failed")?;
        shared.npm_cache_ready = true;
    }
    let app = setup
        .dir
        .join(safe_name(target.index, &target.id))
        .join("app");
    fixture::copy_project(&setup.project.source, &app)?;
    let volume = format!("hafen-bench-{}-npm-cache-{}", ctx.run, target.index);
    if target.api.volume_exists(&volume).await? {
        bail!("volume {volume} exists already; it is not this run's, so it is left alone");
    }
    target.api.create_volume(&volume, &labels(&ctx.run)).await?;
    target.volumes.push(volume.clone());
    let fill = json!({
        "Image": image,
        "Cmd": ["cp", "-a", "/seed/.", "/root/.npm/"],
        "Labels": labels(&ctx.run),
        "HostConfig": {
            "Binds": [format!("{}:/seed:ro", cache.display()), format!("{volume}:/root/.npm")],
            "NetworkMode": "none",
        },
    });
    target
        .run_container(&fill)
        .await
        .context("copying the npm cache failed")?;
    target.npm = Some((app, volume));
    Ok(())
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

    fn context() -> Context {
        Context {
            run: "20261216T120000Z-42".into(),
            images: vec![
                (Role::Run, "alpine@sha256:a".into()),
                (Role::Io, "python@sha256:p".into()),
                (Role::Install, "node@sha256:n".into()),
            ],
            read: None,
            tcp_bytes: 1 << 30,
            npm: None,
            timeout: Duration::from_secs(60),
        }
    }

    #[test]
    fn cli_scenario_labels_its_container() {
        let args = cli_args("unix:///tmp/d.sock", "alpine@sha256:a", "r1");
        assert_eq!(
            args,
            [
                "--host",
                "unix:///tmp/d.sock",
                "run",
                "--rm",
                "--label",
                "dev.hafen.bench=1",
                "--label",
                "dev.hafen.bench.run=r1",
                "--label",
                "dev.hafen.bench.scenario=run-cli",
                "alpine@sha256:a",
                "true"
            ]
        );
    }

    #[test]
    fn io_containers_run_the_pinned_python_without_network() {
        let ctx = context();
        let body = guest_body(
            &ctx,
            &[
                "read".into(),
                "/data/read.bin".into(),
                "5".into(),
                "cold".into(),
            ],
            Some(Path::new("/Users/me/.hafen/bench/work-r/read")),
        );
        assert_eq!(body["Image"], "python@sha256:p");
        assert_eq!(body["Cmd"][0], "python3");
        assert_eq!(body["Cmd"][1], "-I");
        assert_eq!(body["Cmd"][3], GUEST_PY);
        assert_eq!(body["Cmd"][4], "read");
        assert_eq!(
            body["HostConfig"]["Binds"][0],
            "/Users/me/.hafen/bench/work-r/read:/data:ro"
        );
        assert_eq!(body["HostConfig"]["NetworkMode"], "none");
        assert_eq!(body["Labels"]["dev.hafen.bench.run"], "20261216T120000Z-42");

        let server = tcp_body(&ctx);
        assert_eq!(
            server["HostConfig"]["PortBindings"]["5201/tcp"][0],
            json!({ "HostIp": "127.0.0.1", "HostPort": "" })
        );
        assert!(server["ExposedPorts"]["5201/tcp"].is_object());
        assert_eq!(server["Cmd"][5], "5201");
    }

    #[test]
    fn npm_samples_are_offline_and_bind_mounted() {
        let ctx = context();
        let body = npm_body(&ctx, Path::new("/w/npm/0-hafen/app"), "vol", 2);
        assert_eq!(body["Image"], "node@sha256:n");
        assert_eq!(body["HostConfig"]["NetworkMode"], "none");
        assert_eq!(
            body["HostConfig"]["Binds"],
            json!(["/w/npm/0-hafen/app:/app", "vol:/root/.npm"])
        );
        let cmd: Vec<&str> = body["Cmd"]
            .as_array()
            .expect("cmd")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(&cmd[..2], ["sh", "-ec"]);
        assert!(cmd[2].starts_with("rm -rf /app/node_modules; sleep \"$0\"; exec node"));
        assert_eq!(cmd[3], "2");
        assert_eq!(&cmd[4..], NPM_ARGS);
        assert!(
            body["Env"][0]
                .as_str()
                .is_some_and(|e| e.starts_with("HAFEN_BENCH_TIMER="))
        );
    }

    #[test]
    fn finds_the_published_port() {
        let inspect = json!({ "NetworkSettings": { "Ports": {
            "5201/tcp": [{ "HostIp": "::1", "HostPort": "1" }, { "HostIp": "127.0.0.1", "HostPort": "49153" }]
        } } });
        assert_eq!(published_port(&inspect, "5201/tcp"), Some(49153));
        assert_eq!(
            published_port(
                &json!({ "NetworkSettings": { "Ports": { "5201/tcp": null } } }),
                "5201/tcp"
            ),
            None
        );
        assert_eq!(published_port(&json!({}), "5201/tcp"), None);
    }

    #[test]
    fn verifies_what_the_container_reads() {
        let file = ReadFile {
            dir: PathBuf::from("/w/read"),
            name: "read.bin".into(),
            size: 10,
            mode: 0o644,
            sha256: "ab".into(),
        };
        let ok = json!({ "size": 10, "mode": 0o644, "sha256": "ab" });
        assert!(check_verify(&ok, &file).is_ok());
        let mode =
            check_verify(&json!({ "size": 10, "mode": 0o600, "sha256": "ab" }), &file).unwrap_err();
        assert!(
            mode.to_string().contains("mode 600, the host set 644"),
            "{mode}"
        );
        let size =
            check_verify(&json!({ "size": 9, "mode": 0o644, "sha256": "ab" }), &file).unwrap_err();
        assert!(size.to_string().contains("Some(9) bytes"), "{size}");
        assert!(
            check_verify(&json!({ "size": 10, "mode": 0o644, "sha256": "cd" }), &file).is_err()
        );
    }

    #[test]
    fn parses_guest_results() {
        let v = last_json("noise\n{\"ns\": 5, \"bytes\": 3}\n\n").expect("json");
        assert_eq!(guest_ns(&v).expect("ns"), Duration::from_nanos(5));
        assert!(last_json("no json").is_err());
        assert!(guest_ns(&json!({ "ns": 0 })).is_err());
    }

    #[test]
    fn safe_names_are_paths_and_unique() {
        assert_eq!(
            safe_name(0, "unix:///tmp/h/docker.sock"),
            "0-unix-tmp-h-docker-sock"
        );
        assert_eq!(safe_name(1, "context:my lab"), "1-context-my-lab");
        assert_eq!(
            safe_name(3, "unix:///Users/me/.orbstack/run/docker.sock"),
            "3-sers-me-orbstack-run-docker-sock"
        );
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

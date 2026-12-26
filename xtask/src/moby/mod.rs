//! `cargo xtask moby`: Moby's integration tests against a Docker-compatible engine.
//!
//! Fetches a pinned Moby release, builds the curated test packages (`tests/moby/suite.txt`) with
//! a pinned Go toolchain, and runs them against `DOCKER_HOST` (by default the running `hafend`).
//! Results go to `target/moby/runs/<date>/` and, with `--publish`, to the docs dashboard
//! (`docs/src/data/moby/`). Details and the reasoning: `tests/moby/README.md`.
//!
//! Moby's test packages only build for Linux, so the test binaries are Linux binaries. On Linux
//! they run directly (`--runner native`); on a Mac they run in a container of another Linux
//! engine (`--runner docker`, another engine on the Mac) and reach the engine under test
//! through `moby-proxy` (`tests/moby/proxy`) on a loopback TCP port.

pub(crate) mod gotest;
pub(crate) mod http;
pub(crate) mod json;
pub(crate) mod report;
mod suite;

use std::collections::BTreeSet;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::{Result, root};
use gotest::{Parser, Status, TestResult};
use http::Endpoint;
use report::{Engine, Meta, Record};
use suite::{Filter, Invocation, Package, Suite};

/// Moby release whose tests run. v28.5.x is the last release line with API 1.51, the newest
/// version `hafen_api_docker::version::MAX_VERSION` serves; raise both together.
const MOBY_REPO: &str = "https://github.com/moby/moby";
const MOBY_TAG: &str = "v28.5.2";
const MOBY_COMMIT: &str = "89c5e8fd66634b6128fc4c0e6f1236e2540e46e0";

/// Go toolchain of that release (`ARG GO_VERSION` in its Dockerfile); `go` downloads it through
/// `GOTOOLCHAIN` and verifies it against the Go checksum database.
const GO_VERSION: &str = "go1.24.9";

/// How often one invocation's test binary is started again for the tests it did not reach
/// after it died mid-run (a panic, `-test.timeout`, a stopped runner). Tests that started are
/// never run again; what is left after the last restart is `blocked`.
const MAX_RESTARTS: usize = 5;

/// Docker CLI for the integration-cli tests (static Linux build, same release as Moby).
const DOCKER_CLI_VERSION: &str = "28.5.2";
const DOCKER_CLI_SHA256: [(&str, &str); 2] = [
    (
        "arm64",
        "9e4f82996ab790724094475ebed33a736434bfe5d45231b676fef22ffb80044d",
    ),
    (
        "amd64",
        "ea90cfd12e1eeb12aa1c971741adb8bd4ed88e2a574eaac13f5029a1dbc6300d",
    ),
];

/// Image of the runner container (`--runner docker`): the Debian image Moby's suite pins.
const RUNNER_IMAGE: &str =
    "debian:bookworm-slim@sha256:2bc5c236e9b262645a323e9088dfa3bb1ecb16cc75811daf40a23a824d665be9";

/// The images the suite's `TestMain` expects, as pinned in Moby's Dockerfile (`frozen-images`),
/// with `hello-world:latest` loaded as `hello-world:frozen` the way the suite retags it.
const FROZEN_IMAGES: [&str; 7] = [
    "busybox:latest@sha256:95cf004f559831017cdf4628aaf1bb30133677be8702a8c5f2994629f637a209",
    "busybox:glibc@sha256:1f81263701cddf6402afe9f33fca0266d9fff379e59b1748f33d3072da71ee85",
    "debian:bookworm-slim@sha256:2bc5c236e9b262645a323e9088dfa3bb1ecb16cc75811daf40a23a824d665be9",
    "hello-world:frozen@sha256:d58e752213a51785838f9eed2b7a498ffa1cb3aa7f946dda11af39286c3db9a9",
    // As in Moby's Dockerfile: `TestCreatePlatformSpecificImageNoPlatform` creates from it.
    "arm32v7/hello-world:latest@sha256:50b8560ad574c779908da71f7ce370c0a2471c098d44d1c8f6b513c5a55eeeb1",
    "hello-world:amd64@sha256:90659bf80b44ce6be8234e6ff90a1ac34acbeb826903b02cfa0da11c82cbc042",
    "hello-world:arm64@sha256:963612c5503f3f1674f315c67089dee577d8cc6afc18565e0b4183ae355fb343",
];

/// Endpoints the suite's setup needs before the first test: `TestMain` (`/info`, `/version`,
/// image inspect/load) and `ProtectAll`/`Clean` around every test (the list endpoints).
/// `true` marks endpoints `moby-proxy` can stub with an empty list.
const SETUP_ENDPOINTS: [(&str, bool); 8] = [
    ("/_ping", false),
    ("/version", false),
    ("/info", false),
    ("/containers/json?all=1", false),
    ("/images/json", false),
    ("/networks", true),
    ("/volumes", true),
    ("/plugins", true),
];

const HELP: &str = "\
cargo xtask moby <command> [options]

Commands:
  list   Show the curated tests (tests/moby/suite.txt) and check the list against the pinned
         Moby source; fails on entries that match no test. Needs no engine.
  build  Fetch the pinned Moby source and Docker CLI, build the test binaries and moby-proxy.
  run    Build, then run the tests against an engine and write the results.

Options of `run` (and `--area`/`--filter` for `list`):
  --docker-host <URL>   Engine under test: unix:///path or tcp://host:port (default: $DOCKER_HOST,
                        else hafend's unix://$HOME/.hafen/run/docker.sock)
  --runner <native|docker>
                        Where the Linux test binaries run (default: native on Linux, docker
                        elsewhere): `docker` runs them in a container of the engine the `docker`
                        CLI reaches without DOCKER_HOST (or --runner-host)
  --runner-host <URL>   DOCKER_HOST of the engine that hosts the runner container
  --runner-gateway <HOST>
                        How the runner container reaches the host's loopback (default:
                        host.docker.internal on macOS; Linux uses --network host)
  --area <a,b>          Only these areas (containers, exec, images, networks, volumes, system)
  --filter <TEXT>       Only tests whose name contains TEXT (repeatable)
  --snapshotter <auto|on|off>
                        Tell the suite the engine uses containerd's image store (auto: from
                        /info, and always for Hafen)
  --no-stub             Do not stub missing setup endpoints; report them as blocking instead
  --no-build            Use the binaries of an earlier build
  --timeout <DURATION>  Go test timeout per test binary run (default 60m); a binary that dies
                        early is started again for the tests it did not reach
  --out <DIR>           Run directory (default target/moby/runs/<date>)
  --publish             Also write docs/src/data/moby/latest.json and append history.jsonl
  --publish-reference   Write docs/src/data/moby/reference.json instead (reference engine run)
";

#[derive(Debug, Default, PartialEq, Eq, Clone, Copy)]
enum Runner {
    #[default]
    Native,
    Docker,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Publish {
    No,
    Latest,
    Reference,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Snapshotter {
    Auto,
    On,
    Off,
}

#[derive(Debug)]
struct Options {
    docker_host: Option<String>,
    runner: Runner,
    runner_host: Option<String>,
    runner_gateway: Option<String>,
    areas: Vec<String>,
    filters: Vec<String>,
    snapshotter: Snapshotter,
    no_stub: bool,
    no_build: bool,
    timeout: String,
    out: Option<PathBuf>,
    publish: Publish,
}

impl Options {
    fn parse(args: &[String]) -> Result<Self> {
        let mut options = Options {
            docker_host: None,
            runner: if cfg!(target_os = "linux") {
                Runner::Native
            } else {
                Runner::Docker
            },
            runner_host: None,
            runner_gateway: None,
            areas: Vec::new(),
            filters: Vec::new(),
            snapshotter: Snapshotter::Auto,
            no_stub: false,
            no_build: false,
            timeout: "60m".into(),
            out: None,
            publish: Publish::No,
        };
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let mut value = || {
                args.next()
                    .cloned()
                    .ok_or_else(|| format!("{arg} needs a value"))
            };
            match arg.as_str() {
                "--docker-host" => options.docker_host = Some(value()?),
                "--runner" => {
                    options.runner = match value()?.as_str() {
                        "native" => Runner::Native,
                        "docker" => Runner::Docker,
                        other => return Err(format!("unknown runner `{other}`")),
                    }
                }
                "--runner-host" => options.runner_host = Some(value()?),
                "--runner-gateway" => options.runner_gateway = Some(value()?),
                "--area" => {
                    for area in value()?.split(',').filter(|a| !a.is_empty()) {
                        if !suite::AREAS.contains(&area) {
                            return Err(format!(
                                "unknown area `{area}` (one of {})",
                                suite::AREAS.join(", ")
                            ));
                        }
                        options.areas.push(area.to_owned());
                    }
                }
                "--filter" => options.filters.push(value()?),
                "--snapshotter" => {
                    options.snapshotter = match value()?.as_str() {
                        "auto" => Snapshotter::Auto,
                        "on" => Snapshotter::On,
                        "off" => Snapshotter::Off,
                        other => return Err(format!("unknown --snapshotter value `{other}`")),
                    }
                }
                "--no-stub" => options.no_stub = true,
                "--no-build" => options.no_build = true,
                "--timeout" => options.timeout = value()?,
                "--out" => options.out = Some(PathBuf::from(value()?)),
                "--publish" => options.publish = Publish::Latest,
                "--publish-reference" => options.publish = Publish::Reference,
                other => return Err(format!("unknown option `{other}`\n\n{HELP}")),
            }
        }
        Ok(options)
    }

    fn filter(&self) -> Filter {
        Filter {
            areas: self.areas.clone(),
            names: self.filters.clone(),
        }
    }
}

pub(crate) fn main(args: &[String]) -> Result {
    match args.first().map(String::as_str) {
        Some("list") => list(&Options::parse(&args[1..])?),
        Some("build") => {
            if args.len() > 1 {
                return Err(format!("`build` takes no options\n\n{HELP}"));
            }
            build(&Dirs::new())
        }
        Some("run") => run(&Options::parse(&args[1..])?),
        Some("-h" | "--help" | "help") | None => {
            print!("{HELP}");
            Ok(())
        }
        Some(other) => Err(format!("unknown moby command `{other}`\n\n{HELP}")),
    }
}

/// `GOARCH` of the test binaries: the host's architecture (the runner engine runs natively).
pub(crate) fn go_arch() -> &'static str {
    match env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        other => other,
    }
}

struct Dirs {
    moby: PathBuf,
    src: PathBuf,
    cache: PathBuf,
    bin: PathBuf,
    host_bin: PathBuf,
}

impl Dirs {
    fn new() -> Self {
        let moby = root().join("target/moby");
        Dirs {
            src: moby.join("src"),
            cache: moby.join("cache"),
            bin: moby.join(format!("bin/linux-{}", go_arch())),
            host_bin: moby.join("bin/host"),
            moby,
        }
    }
}

pub(crate) fn create_dir(dir: &Path) -> Result {
    fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))
}

/// Runs a command in `dir` with extra environment variables.
pub(crate) fn run_in(dir: &Path, env: &[(&str, &str)], program: &str, args: &[&str]) -> Result {
    eprintln!("$ {program} {}", args.join(" "));
    let status = Command::new(program)
        .args(args)
        .current_dir(dir)
        .envs(env.iter().copied())
        .status()
        .map_err(|e| format!("`{program}` could not be started: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("`{program} {}` failed", args.join(" ")))
    }
}

pub(crate) fn output_in(dir: &Path, program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program)
        .args(args)
        .current_dir(dir)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn suite() -> Result<Suite> {
    let path = root().join("tests/moby/suite.txt");
    let text =
        fs::read_to_string(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    Suite::parse(&text)
}

/// Fetches the pinned Moby source into `target/moby/src` (a shallow clone of the tag, checked
/// against the pinned commit).
fn fetch_moby(dirs: &Dirs) -> Result {
    let src = &dirs.src;
    let head = output_in(src, "git", &["rev-parse", "HEAD"]);
    if !(src.join(".git").is_dir() && head.as_deref() == Some(MOBY_COMMIT)) {
        if src.exists() {
            fs::remove_dir_all(src).map_err(|e| format!("cannot remove {}: {e}", src.display()))?;
        }
        create_dir(src)?;
        run_in(src, &[], "git", &["init", "--quiet"])?;
        let tag = format!("refs/tags/{MOBY_TAG}");
        run_in(
            src,
            &[],
            "git",
            &["fetch", "--quiet", "--depth", "1", MOBY_REPO, &tag],
        )?;
        let fetched = output_in(src, "git", &["rev-parse", "FETCH_HEAD^{commit}"]);
        if fetched.as_deref() != Some(MOBY_COMMIT) {
            return Err(format!(
                "Moby {MOBY_TAG} resolves to {}, not the pinned {MOBY_COMMIT}",
                fetched.unwrap_or_default()
            ));
        }
        run_in(
            src,
            &[],
            "git",
            &["checkout", "--quiet", "--force", MOBY_COMMIT],
        )?;
    }
    // Moby is not a Go module yet: vendor.mod plays go.mod (see its hack/with-go-mod.sh).
    for (from, to) in [("vendor.mod", "go.mod"), ("vendor.sum", "go.sum")] {
        fs::copy(src.join(from), src.join(to))
            .map_err(|e| format!("cannot copy {from} to {to}: {e}"))?;
    }
    Ok(())
}

pub(crate) fn sha256(file: &Path) -> Result<String> {
    let path = file.to_string_lossy();
    let out = output_in(Path::new("."), "shasum", &["-a", "256", &path])
        .or_else(|| output_in(Path::new("."), "sha256sum", &[&path]))
        .ok_or("neither `shasum` nor `sha256sum` works")?;
    Ok(out.split_whitespace().next().unwrap_or_default().to_owned())
}

/// Downloads the static Docker CLI the integration-cli tests call.
fn fetch_docker_cli(dirs: &Dirs) -> Result {
    let arch = go_arch();
    let expected = DOCKER_CLI_SHA256
        .iter()
        .find(|(a, _)| *a == arch)
        .map(|(_, sha)| *sha)
        .ok_or_else(|| format!("no Docker CLI pinned for {arch}"))?;
    let cli = dirs.bin.join("docker");
    let tgz = dirs
        .cache
        .join(format!("docker-{DOCKER_CLI_VERSION}-{arch}.tgz"));
    if cli.is_file() && tgz.is_file() && sha256(&tgz)? == expected {
        return Ok(());
    }
    create_dir(&dirs.cache)?;
    let download_arch = if arch == "arm64" { "aarch64" } else { "x86_64" };
    let url = format!(
        "https://download.docker.com/linux/static/stable/{download_arch}/docker-{DOCKER_CLI_VERSION}.tgz"
    );
    let tgz_path = tgz.to_string_lossy().into_owned();
    run_in(
        &dirs.cache,
        &[],
        "curl",
        &["-fsSL", "--retry", "3", "-o", &tgz_path, &url],
    )?;
    let actual = sha256(&tgz)?;
    if actual != expected {
        let _ = fs::remove_file(&tgz);
        return Err(format!("{url}: SHA-256 {actual}, expected {expected}"));
    }
    create_dir(&dirs.bin)?;
    let unpack = dirs.cache.join("docker-cli");
    create_dir(&unpack)?;
    run_in(&unpack, &[], "tar", &["-xzf", &tgz_path, "docker/docker"])?;
    fs::rename(unpack.join("docker/docker"), &cli)
        .map_err(|e| format!("cannot install {}: {e}", cli.display()))?;
    let _ = fs::remove_dir_all(unpack);
    Ok(())
}

fn go_env<'a>(goos: &'a str, goarch: &'a str) -> Vec<(&'a str, &'a str)> {
    vec![
        ("GOTOOLCHAIN", GO_VERSION),
        ("GO111MODULE", "on"),
        ("GOWORK", "off"),
        ("CGO_ENABLED", "0"),
        ("GOOS", goos),
        ("GOARCH", goarch),
    ]
}

fn build(dirs: &Dirs) -> Result {
    if output_in(Path::new("."), "go", &["version"]).is_none() {
        return Err(
            "`go` not found → brew bundle (any Go ≥ 1.21 fetches the pinned toolchain)".into(),
        );
    }
    let suite = suite()?;
    fetch_moby(dirs)?;
    fetch_docker_cli(dirs)?;
    create_dir(&dirs.bin)?;
    let mut env = go_env("linux", go_arch());
    env.push(("GOFLAGS", "-mod=vendor"));
    for package in &suite.packages {
        let out = dirs.bin.join(package.binary());
        let out = out.to_string_lossy();
        let pkg = format!("./{}", package.path);
        run_in(&dirs.src, &env, "go", &["test", "-c", "-o", &out, &pkg])?;
    }
    create_dir(&dirs.host_bin)?;
    let proxy = dirs.host_bin.join("moby-proxy");
    let proxy = proxy.to_string_lossy();
    let host_os = if cfg!(target_os = "macos") {
        "darwin"
    } else {
        env::consts::OS
    };
    run_in(
        &root().join("tests/moby/proxy"),
        &go_env(host_os, go_arch()),
        "go",
        &["build", "-o", &proxy, "."],
    )?;
    if cfg!(target_os = "macos") {
        let relay = dirs.bin.join("moby-proxy");
        run_in(
            &root().join("tests/moby/proxy"),
            &go_env("linux", go_arch()),
            "go",
            &["build", "-o", &relay.to_string_lossy(), "."],
        )?;
    }
    eprintln!("→ {}", dirs.bin.display());
    Ok(())
}

/// Scans the source and checks the list; returns each package with its units.
fn scan_all(dirs: &Dirs, suite: &Suite) -> Result<Vec<BTreeSet<String>>> {
    let mut problems = Vec::new();
    let mut all = Vec::new();
    for package in &suite.packages {
        let units = suite::scan(&dirs.src.join(&package.path), package.suites, go_arch())?;
        problems.extend(suite::check(package, &units));
        all.push(units);
    }
    if problems.is_empty() {
        Ok(all)
    } else {
        Err(format!(
            "tests/moby/suite.txt does not match Moby {MOBY_TAG}:\n  {}",
            problems.join("\n  ")
        ))
    }
}

fn plan(dirs: &Dirs, suite: &Suite, filter: &Filter) -> Result<Vec<Invocation>> {
    let units = scan_all(dirs, suite)?;
    Ok(suite
        .packages
        .iter()
        .zip(&units)
        .flat_map(|(package, units)| suite::invocations(package, units, filter))
        .collect())
}

fn package_of<'a>(suite: &'a Suite, path: &str) -> &'a Package {
    suite
        .packages
        .iter()
        .find(|p| p.path == path)
        .expect("invocations come from the suite's packages")
}

fn list(options: &Options) -> Result {
    let dirs = Dirs::new();
    let suite = suite()?;
    fetch_moby(&dirs)?;
    let invocations = plan(&dirs, &suite, &options.filter())?;
    let mut per_area: Vec<(&str, usize)> = suite::AREAS.iter().map(|&a| (a, 0)).collect();
    for inv in &invocations {
        let package = package_of(&suite, &inv.package);
        println!(
            "{}  ({} tests, -test.run '{}')",
            inv.package,
            inv.units.len(),
            inv.run
        );
        for unit in &inv.units {
            let area = package.area_of(unit);
            println!("  {area:<10} {unit}");
            if let Some(slot) = per_area.iter_mut().find(|(a, _)| *a == area) {
                slot.1 += 1;
            }
        }
    }
    println!("\nExcluded by tests/moby/suite.txt:");
    for package in &suite.packages {
        for skip in &package.skips {
            println!("  {} {}: {}", package.path, skip.pattern, skip.reason);
        }
    }
    let total: usize = per_area.iter().map(|(_, n)| n).sum();
    let summary: Vec<String> = per_area
        .iter()
        .filter(|(_, n)| *n > 0)
        .map(|(a, n)| format!("{a} {n}"))
        .collect();
    println!("\n{total} tests: {}", summary.join(", "));
    eprintln!("✅ tests/moby/suite.txt matches Moby {MOBY_TAG}");
    Ok(())
}

/// `moby-proxy`, stopped when dropped.
struct Proxy {
    child: Child,
    addr: String,
}

impl Proxy {
    fn start(dirs: &Dirs, upstream: &Endpoint, stub_log: &Path, options: &Options) -> Result<Self> {
        let binary = dirs.host_bin.join("moby-proxy");
        let mut command = Command::new(&binary);
        command
            .args([
                "-upstream",
                &upstream.docker_host(),
                "-listen",
                "127.0.0.1:0",
            ])
            .arg("-stub-log")
            .arg(stub_log)
            .stdout(Stdio::piped());
        if options.no_stub {
            command.arg("-no-stub");
        }
        if cfg!(target_os = "macos") && matches!(options.runner, Runner::Docker) {
            command.arg("-from-runner");
        }
        let mut child = command.spawn().map_err(|e| {
            format!(
                "cannot start {}: {e} (run `cargo xtask moby build`)",
                binary.display()
            )
        })?;
        let stdout = child.stdout.take().expect("stdout is piped");
        let mut line = String::new();
        BufReader::new(stdout)
            .read_line(&mut line)
            .map_err(|e| format!("moby-proxy: {e}"))?;
        let addr = line.trim().to_owned();
        if addr.is_empty() {
            let _ = child.kill();
            return Err("moby-proxy exited without listening".into());
        }
        Ok(Proxy { child, addr })
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Outcome of the preflight checks.
#[derive(Debug, Default, PartialEq, Eq)]
struct Preflight {
    stubbed: Vec<String>,
    blocked: Vec<String>,
}

fn preflight(engine: &Endpoint, no_stub: bool) -> Result<Preflight> {
    let mut outcome = Preflight::default();
    for (path, stubbable) in SETUP_ENDPOINTS {
        let response = engine.get(path)?;
        let name = format!("GET {}", path.split('?').next().unwrap_or(path));
        let plugins_unsupported = path == "/plugins" && response.status == 501;
        if (200..300).contains(&response.status) || plugins_unsupported {
            continue;
        }
        if response.is_unknown_route() && stubbable && !no_stub {
            outcome.stubbed.push(name);
        } else if response.is_unknown_route() {
            outcome.blocked.push(name);
        } else {
            outcome.blocked.push(format!(
                "{name} (HTTP {}: {})",
                response.status,
                response.text().trim()
            ));
        }
    }
    Ok(outcome)
}

/// Image name of a frozen image reference (`busybox:latest@sha256:…` → `busybox:latest`).
fn image_name(reference: &str) -> &str {
    reference.split('@').next().unwrap_or(reference)
}

/// A frozen image at the engine: its id, or `None` while the engine lacks it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Frozen {
    name: &'static str,
    id: Option<String>,
}

/// Why a frozen image is loaded again before a test binary runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lost {
    /// The engine no longer has an image of that name.
    Missing,
    /// The name points at another image than at the start of the run.
    Moved,
}

impl Lost {
    fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Moved => "moved",
        }
    }
}

/// The frozen images to load: those the engine lacks, and those whose name points at another
/// image than in `baseline` (the state after the first load).
fn lost_images(baseline: &[Frozen], now: &[Frozen]) -> Vec<(&'static str, Lost)> {
    now.iter()
        .filter_map(|image| {
            let Some(id) = &image.id else {
                return Some((image.name, Lost::Missing));
            };
            let before = baseline.iter().find(|b| b.name == image.name)?;
            (before.id.as_ref().is_some_and(|b| b != id)).then_some((image.name, Lost::Moved))
        })
        .collect()
}

/// The frozen images as the engine has them. `Err`: the endpoint that blocks the check.
fn frozen_state(engine: &Endpoint) -> Result<std::result::Result<Vec<Frozen>, String>> {
    let mut state = Vec::new();
    for reference in FROZEN_IMAGES {
        let name = image_name(reference);
        let response = engine.get(&format!("/images/{name}/json"))?;
        let id = match response.status {
            200 => Some(
                json::parse(&response.text())
                    .map_err(|e| format!("GET /images/{name}/json: {e}"))?
                    .str_or_empty("Id"),
            ),
            404 if response.is_unknown_route() => {
                return Ok(Err("GET /images/{name}/json".into()));
            }
            404 => None,
            status => return Err(format!("GET /images/{name}/json: HTTP {status}")),
        };
        state.push(Frozen { name, id });
    }
    Ok(Ok(state))
}

/// The frozen images of a run: loaded when the engine lacks them at the start, and again before
/// a test binary runs if one went missing or its name moved meanwhile.
///
/// Moby's CI keeps the images in `/docker-frozen-images`, from where the suite's `TestMain`
/// loads the missing ones. Without that directory `TestMain` pulls the pinned digest from the
/// registry, tags it and removes the reference it pulled (`pullTagAndRemove`). An engine with
/// the containerd image store, Moby's own included, resolves that removal to every name of the
/// image, so the tag is gone again and each later test pulls `busybox:latest` itself. Loading
/// here first keeps `TestMain` off that path.
struct FrozenImages<'a> {
    dirs: &'a Dirs,
    engine: &'a Endpoint,
    arch: &'a str,
    out: &'a Path,
    /// The archive of this run, once downloaded.
    tar: Option<PathBuf>,
    /// The state after the first load.
    baseline: Vec<Frozen>,
}

impl<'a> FrozenImages<'a> {
    fn new(dirs: &'a Dirs, engine: &'a Endpoint, arch: &'a str, out: &'a Path) -> Self {
        Self {
            dirs,
            engine,
            arch,
            out,
            tar: None,
            baseline: Vec::new(),
        }
    }

    /// Loads the frozen images the engine lacks. Returns the endpoint that blocks the load, if
    /// any.
    fn preload(&mut self) -> Result<Option<String>> {
        let state = match frozen_state(self.engine)? {
            Ok(state) => state,
            Err(endpoint) => return Ok(Some(endpoint)),
        };
        let missing: Vec<&str> = lost_images(&[], &state).iter().map(|(n, _)| *n).collect();
        if !missing.is_empty() {
            eprintln!("→ loading frozen images ({})", missing.join(", "));
            if let Some(endpoint) = self.load(&missing)? {
                return Ok(Some(endpoint));
            }
        }
        match frozen_state(self.engine)? {
            Ok(state) => self.baseline = state,
            Err(endpoint) => return Ok(Some(endpoint)),
        }
        Ok(None)
    }

    /// Before the test binary logging to `log` runs: loads the frozen images that went missing
    /// or moved since the start, and notes them in `frozen-restored.txt`, so the results show
    /// in which binary an image was lost (the one before).
    fn restore(&mut self, log: &Path) -> Result {
        let state = frozen_state(self.engine)?.map_err(|endpoint| format!("{endpoint} is gone"))?;
        let lost = lost_images(&self.baseline, &state);
        if lost.is_empty() {
            return Ok(());
        }
        let names: Vec<&str> = lost.iter().map(|(name, _)| *name).collect();
        let before = log.file_name().unwrap_or_default().to_string_lossy();
        eprintln!(
            "⚠️  frozen images lost before {before}: {} → loading them again",
            names.join(", ")
        );
        let note = self.out.join("frozen-restored.txt");
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&note)
            .map_err(|e| format!("cannot open {}: {e}", note.display()))?;
        for (name, why) in &lost {
            writeln!(file, "{before}\t{name}\t{}", why.as_str()).map_err(|e| e.to_string())?;
        }
        if let Some(endpoint) = self.load(&names)? {
            return Err(format!("{endpoint} is gone"));
        }
        Ok(())
    }

    /// Downloads the images with Moby's own script (once per run) and loads them with
    /// `POST /images/load`; `names` must exist afterwards. Returns the endpoint that blocks the
    /// load, if any.
    fn load(&mut self, names: &[&str]) -> Result<Option<String>> {
        let tar = if let Some(tar) = &self.tar {
            tar.clone()
        } else {
            let tar = self.download()?;
            self.tar.insert(tar).clone()
        };
        let response = self.engine.request(
            "POST",
            "/images/load?quiet=1",
            Some(("application/x-tar", &tar)),
            Duration::from_secs(600),
        )?;
        if response.is_unknown_route() {
            return Ok(Some("POST /images/load".into()));
        }
        let text = response.text();
        if response.status != 200 || text.contains("\"error") {
            return Err(format!(
                "POST /images/load: HTTP {}: {}",
                response.status,
                text.trim()
            ));
        }
        for name in names {
            if self.engine.get(&format!("/images/{name}/json"))?.status != 200 {
                return Err(format!(
                    "{name} is still missing after POST /images/load: {}",
                    text.trim()
                ));
            }
        }
        Ok(None)
    }

    /// Downloads the frozen images and packs them into the archive to load.
    fn download(&self) -> Result<PathBuf> {
        let (dirs, arch) = (self.dirs, self.arch);
        if output_in(Path::new("."), "jq", &["--version"]).is_none() {
            return Err(
                "`jq` not found (Moby's download-frozen-image-v2.sh needs it) → brew bundle".into(),
            );
        }
        let dir = dirs.moby.join(format!("frozen/{arch}"));
        create_dir(&dir)?;
        let script = dirs.src.join("contrib/download-frozen-image-v2.sh");
        let mut args = vec![
            script.to_string_lossy().into_owned(),
            dir.to_string_lossy().into_owned(),
        ];
        args.extend(FROZEN_IMAGES.iter().map(|s| (*s).to_owned()));
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        // The script is chatty (curl headers, progress bars): keep its output in the run
        // directory.
        let log = self.out.join("frozen-images.log");
        let log_file =
            File::create(&log).map_err(|e| format!("cannot create {}: {e}", log.display()))?;
        let stderr = log_file.try_clone().map_err(|e| e.to_string())?;
        let status = Command::new("bash")
            .args(&args)
            .current_dir(&dirs.moby)
            .envs([("TARGETARCH", arch), ("TARGETVARIANT", "")])
            .stdout(log_file)
            .stderr(stderr)
            .status()
            .map_err(|e| format!("`bash` could not be started: {e}"))?;
        if !status.success() {
            return Err(format!(
                "downloading the frozen images failed, see {}",
                log.display()
            ));
        }
        let tar = dirs.moby.join(format!("frozen-{arch}.tar"));
        let (tar_arg, dir_arg) = (tar.to_string_lossy(), dir.to_string_lossy());
        run_in(
            &dirs.moby,
            &[],
            "tar",
            &["-cf", &tar_arg, "-C", &dir_arg, "."],
        )?;
        Ok(tar)
    }
}

fn default_docker_host() -> Result<String> {
    if let Ok(host) = env::var("DOCKER_HOST")
        && !host.is_empty()
    {
        return Ok(host);
    }
    let home = env::var("HOME").map_err(|_| "HOME is not set")?;
    Ok(format!("unix://{home}/.hafen/run/docker.sock"))
}

/// Environment of the test binaries.
fn test_env(docker_host: &str, cli: &str, snapshotter: bool) -> Vec<(String, String)> {
    let mut env = vec![
        ("DOCKER_HOST".into(), docker_host.into()),
        // The engine is not on this machine: skips tests that start their own daemon or look
        // at the daemon's files and network directly.
        ("DOCKER_REMOTE_DAEMON".into(), "1".into()),
        ("TEST_CLIENT_BINARY".into(), cli.into()),
        ("HOME".into(), "/tmp".into()),
    ];
    if snapshotter {
        env.push(("TEST_INTEGRATION_USE_SNAPSHOTTER".into(), "1".into()));
    }
    env
}

/// The command that runs one invocation, with stderr folded into stdout.
fn test_command(
    options: &Options,
    dirs: &Dirs,
    inv: &Invocation,
    proxy_addr: &str,
    snapshotter: bool,
    name: &str,
) -> Command {
    let test_args = [
        "-test.v".to_owned(),
        "-test.run".to_owned(),
        inv.run.clone(),
        "-test.timeout".to_owned(),
        options.timeout.clone(),
    ];
    let fold = "exec \"$0\" \"$@\" 2>&1";
    match options.runner {
        Runner::Native => {
            let cli = dirs.bin.join("docker");
            let mut command = Command::new("sh");
            command
                .args(["-c", fold])
                .arg(dirs.bin.join(&inv.binary))
                .args(&test_args)
                .current_dir(dirs.src.join(&inv.package));
            for var in [
                "DOCKER_CONTEXT",
                "DOCKER_TLS_VERIFY",
                "DOCKER_CERT_PATH",
                "DOCKER_API_VERSION",
            ] {
                command.env_remove(var);
            }
            let path = format!(
                "{}:{}",
                dirs.bin.display(),
                env::var("PATH").unwrap_or_default()
            );
            command.env("PATH", path);
            command.envs(test_env(
                &format!("tcp://{proxy_addr}"),
                &cli.to_string_lossy(),
                snapshotter,
            ));
            command
        }
        Runner::Docker => {
            let mut command = runner_docker(options);
            command.args(["run", "--rm", "--name", name, "--entrypoint", "sh"]);
            let port = proxy_addr.rsplit(':').next().unwrap_or_default();
            let gateway = options
                .runner_gateway
                .clone()
                .unwrap_or_else(|| "host.docker.internal".into());
            let docker_host = if cfg!(target_os = "linux") && options.runner_gateway.is_none() {
                command.args(["--network", "host"]);
                format!("tcp://{proxy_addr}")
            } else {
                format!("tcp://{gateway}:{port}")
            };
            // As root, like Moby's CI: the `docker cp` tests chown files and create `/some`.
            command
                .arg("--volume")
                // At its own path: failure messages quote the test source by its build path.
                .arg(format!("{0}:{0}", dirs.src.display()))
                .arg("--volume")
                .arg(format!("{}:/moby/bin:ro", dirs.bin.display()))
                .arg("--workdir")
                .arg(dirs.src.join(&inv.package))
                .args(["--env", "PATH=/moby/bin:/usr/local/bin:/usr/bin:/bin"]);
            for (key, value) in test_env(&docker_host, "/moby/bin/docker", snapshotter) {
                command.args(["--env", &format!("{key}={value}")]);
            }
            command.args([RUNNER_IMAGE, "-c", fold]);
            // Preserve a client's half-close across host.docker.internal (#55).
            if cfg!(target_os = "macos") {
                command.args([
                    "/moby/bin/moby-proxy",
                    "-to-host",
                    &format!("{gateway}:{port}"),
                    "--",
                ]);
            }
            command
                .arg(format!("/moby/bin/{}", inv.binary))
                .args(&test_args);
            command
        }
    }
}

/// The `docker` CLI for the runner engine: never the engine under test via `DOCKER_HOST`.
fn runner_docker(options: &Options) -> Command {
    let mut command = Command::new(crate::kernel::docker());
    command.env_remove("DOCKER_HOST");
    if let Some(host) = &options.runner_host {
        command.env("DOCKER_HOST", host);
    }
    command
}

/// Runs one invocation; streams its output into `log` and returns its results and whether the
/// binary exited successfully.
fn run_invocation(command: &mut Command, inv: &Invocation, log: &Path) -> Result<gotest::Attempt> {
    let mut log_file =
        File::create(log).map_err(|e| format!("cannot create {}: {e}", log.display()))?;
    let mut child = command
        .stdout(Stdio::piped())
        .stdin(Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot start the tests of {}: {e}", inv.package))?;
    let mut parser = Parser::new(inv.depth);
    let mut reader = BufReader::new(child.stdout.take().expect("stdout is piped"));
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let n = reader
            .read_until(b'\n', &mut buf)
            .map_err(|e| format!("reading test output: {e}"))?;
        if n == 0 {
            break;
        }
        let _ = log_file.write_all(&buf);
        let line = String::from_utf8_lossy(&buf);
        if let Some(result) = parser.line(line.trim_end_matches(['\n', '\r'])) {
            eprintln!(
                "  {:<5} {} ({:.1} s)",
                result.status.as_str().to_uppercase(),
                result.name,
                result.duration
            );
        }
    }
    let status = child
        .wait()
        .map_err(|e| format!("waiting for the tests: {e}"))?;
    Ok((
        parser.finish(status.success(), &inv.units),
        status.success(),
    ))
}

/// Removes machine-specific path prefixes from a message, so committed results carry no
/// local paths: the Moby checkout (`/…/target/moby/src/integration/x.go` → `integration/x.go`),
/// Go's toolchain (`/…/golang.org/toolchain@…/src/testing/testing.go` → `$GOROOT/src/testing/…`)
/// and the home directory (`~`).
pub(crate) fn scrub_paths(message: &str, src: &Path) -> String {
    const TOOLCHAIN: &str = "/golang.org/toolchain@";
    let mut text = message.replace(&format!("{}/", src.display()), "");
    while let Some(at) = text.find(TOOLCHAIN) {
        let start = text[..at]
            .rfind(|c: char| c.is_whitespace() || c == '"')
            .map_or(0, |i| i + 1);
        let Some(src_at) = text[at..].find("/src/") else {
            break;
        };
        text.replace_range(start..at + src_at, "$GOROOT");
    }
    match std::env::var("HOME") {
        Ok(home) if home.len() > 1 => text.replace(&format!("{home}/"), "~/"),
        _ => text,
    }
}

fn blocked_records(suite: &Suite, invocations: &[Invocation], reason: &str) -> Vec<Record> {
    invocations
        .iter()
        .flat_map(|inv| {
            let package = package_of(suite, &inv.package);
            inv.units.iter().map(move |unit| Record {
                package: inv.package.clone(),
                area: package.area_of(unit).to_owned(),
                result: TestResult {
                    name: unit.clone(),
                    status: Status::Blocked,
                    duration: 0.0,
                    message: Some(reason.to_owned()),
                },
            })
        })
        .collect()
}

pub(crate) fn hafen_commit() -> Option<String> {
    let commit = output_in(&root(), "git", &["rev-parse", "HEAD"])?;
    let dirty = output_in(
        &root(),
        "git",
        &["status", "--porcelain", "--untracked-files=no"],
    )
    .is_some_and(|s| !s.is_empty());
    Some(if dirty {
        format!("{commit}-dirty")
    } else {
        commit
    })
}

fn uses_snapshotter(option: Snapshotter, engine: &Engine, info: &str) -> bool {
    match option {
        Snapshotter::On => true,
        Snapshotter::Off => false,
        // Hafen always uses containerd's image store (ADR-005).
        Snapshotter::Auto => {
            info.contains("io.containerd.snapshotter.v1") || engine.name.starts_with("Hafen")
        }
    }
}

pub(crate) fn write(path: &Path, text: &str) -> Result {
    fs::write(path, text).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// Connects to the engine under test: its endpoint, identity and image store.
fn connect(options: &Options) -> Result<(Endpoint, Engine, bool)> {
    let docker_host = match &options.docker_host {
        Some(host) => host.clone(),
        None => default_docker_host()?,
    };
    let engine_endpoint = Endpoint::parse(&docker_host)?;
    let version = engine_endpoint.get("/version").map_err(|e| {
        format!("engine not reachable: {e}\n(is hafend running? `cargo xtask sign && target/debug/hafend`)")
    })?;
    let engine = json::parse(&version.text())
        .map_or_else(|_| Engine::default(), |v| Engine::from_version(&v));
    let info = engine_endpoint
        .get("/info")
        .map_or_else(|_| String::new(), |r| r.text());
    let snapshotter = uses_snapshotter(options.snapshotter, &engine, &info);
    eprintln!(
        "→ engine: {} (API {}, {}/{}) at {docker_host}",
        engine.label(),
        engine.api_version,
        engine.os,
        engine.arch
    );
    Ok((engine_endpoint, engine, snapshotter))
}

fn meta(
    options: &Options,
    suite: &Suite,
    date: String,
    started: Instant,
    engine: Engine,
    stubbed: BTreeSet<String>,
    blocked: Vec<String>,
) -> Meta {
    Meta {
        date,
        duration: started.elapsed().as_secs_f64(),
        hafen_commit: hafen_commit(),
        moby_tag: MOBY_TAG.into(),
        moby_commit: MOBY_COMMIT.into(),
        go: GO_VERSION.into(),
        runner: match options.runner {
            Runner::Native => "native".into(),
            Runner::Docker => "docker".into(),
        },
        engine,
        stubbed: stubbed.into_iter().collect(),
        blocked,
        excluded: suite
            .packages
            .iter()
            .flat_map(|p| {
                p.skips
                    .iter()
                    .map(|s| (p.path.clone(), s.pattern.clone(), s.reason.clone()))
            })
            .collect(),
    }
}

struct RunContext<'a> {
    options: &'a Options,
    dirs: &'a Dirs,
    suite: &'a Suite,
    proxy_addr: &'a str,
    snapshotter: bool,
    out: &'a Path,
}

/// Runs the invocations one after another (the suite's cleanup is engine-wide).
fn run_tests(
    ctx: &RunContext<'_>,
    invocations: &[Invocation],
    frozen: &mut FrozenImages<'_>,
) -> Result<Vec<Record>> {
    if ctx.options.runner == Runner::Docker {
        let status = runner_docker(ctx.options)
            .args(["pull", "--quiet", RUNNER_IMAGE])
            .status()
            .map_err(|e| format!("docker: {e}"))?;
        if !status.success() {
            return Err(format!("cannot pull the runner image {RUNNER_IMAGE}"));
        }
    }
    let mut records = Vec::new();
    for (index, inv) in invocations.iter().enumerate() {
        let package = package_of(ctx.suite, &inv.package);
        eprintln!("→ {} ({} tests)", inv.package, inv.units.len());
        let results = gotest::run_until_covered(&inv.units, MAX_RESTARTS, |units, attempt| {
            let run = inv.narrowed(units);
            let suffix = if attempt == 0 {
                format!("{index}")
            } else {
                format!("{index}.{attempt}")
            };
            let name = format!("hafen-moby-{}-{suffix}", std::process::id());
            let mut command = test_command(
                ctx.options,
                ctx.dirs,
                &run,
                ctx.proxy_addr,
                ctx.snapshotter,
                &name,
            );
            let log = ctx.out.join(format!(
                "{}-{suffix}.log",
                package.binary().trim_end_matches(".test")
            ));
            // Each binary starts from the frozen images, whatever the one before left behind.
            if let Err(error) = frozen.restore(&log) {
                eprintln!("⚠️  cannot restore the frozen images: {error}");
            }
            run_invocation(&mut command, &run, &log)
        })?;
        records.extend(results.into_iter().map(|mut result| {
            result.message = result.message.map(|m| scrub_paths(&m, &ctx.dirs.src));
            Record {
                package: inv.package.clone(),
                area: package.area_of(&result.name).to_owned(),
                result,
            }
        }));
    }
    let selected: usize = invocations.iter().map(|inv| inv.units.len()).sum();
    eprintln!(
        "→ {} of {selected} selected tests have a result",
        records.len()
    );
    Ok(records)
}

fn run(options: &Options) -> Result {
    let started = Instant::now();
    let dirs = Dirs::new();
    let suite = suite()?;
    if options.no_build {
        fetch_moby(&dirs)?;
    } else {
        build(&dirs)?;
    }
    let invocations = plan(&dirs, &suite, &options.filter())?;
    if invocations.is_empty() {
        return Err("no tests selected (check --area and --filter)".into());
    }

    let (engine_endpoint, engine, snapshotter) = connect(options)?;

    let date = report::now_utc();
    let out = options
        .out
        .clone()
        .unwrap_or_else(|| dirs.moby.join("runs").join(date.replace(':', "-")));
    create_dir(&out)?;
    let stub_log = out.join("stubbed.txt");
    let _ = fs::remove_file(&stub_log);

    let mut setup = preflight(&engine_endpoint, options.no_stub)?;
    let arch = if engine.arch.is_empty() {
        go_arch().to_owned()
    } else {
        engine.arch.clone()
    };
    let mut frozen = FrozenImages::new(&dirs, &engine_endpoint, &arch, &out);
    if setup.blocked.is_empty()
        && let Some(endpoint) = frozen.preload()?
    {
        setup.blocked.push(endpoint);
    }

    let records = if setup.blocked.is_empty() {
        let proxy = Proxy::start(&dirs, &engine_endpoint, &stub_log, options)?;
        let context = RunContext {
            options,
            dirs: &dirs,
            suite: &suite,
            proxy_addr: &proxy.addr,
            snapshotter,
            out: &out,
        };
        run_tests(&context, &invocations, &mut frozen)?
    } else {
        let reason = format!(
            "setup blocked by missing endpoint {}",
            setup.blocked.join(", ")
        );
        eprintln!("⚠️  {reason}");
        blocked_records(&suite, &invocations, &reason)
    };

    let mut stubbed: BTreeSet<String> = setup.stubbed.into_iter().collect();
    if let Ok(text) = fs::read_to_string(&stub_log) {
        stubbed.extend(text.lines().map(str::to_owned));
    }
    let meta = meta(
        options,
        &suite,
        date,
        started,
        engine,
        stubbed,
        setup.blocked,
    );
    let results = report::results(&meta, &records).to_pretty();
    let summary = report::markdown(&meta, &records);
    write(&out.join("results.json"), &results)?;
    write(&out.join("summary.md"), &summary)?;
    println!("{summary}");
    eprintln!("→ {}", out.display());

    publish(options.publish, &meta, &records, &results)
}

/// Writes the results into the docs data directory.
fn publish(publish: Publish, meta: &Meta, records: &[Record], results: &str) -> Result {
    let data_dir = root().join("docs/src/data/moby");
    match publish {
        Publish::No => {}
        Publish::Latest => {
            write(&data_dir.join("latest.json"), results)?;
            let history = data_dir.join("history.jsonl");
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&history)
                .map_err(|e| format!("cannot open {}: {e}", history.display()))?;
            writeln!(file, "{}", report::history_entry(meta, records))
                .map_err(|e| format!("cannot write {}: {e}", history.display()))?;
            eprintln!("→ published to {} (commit it)", data_dir.display());
        }
        Publish::Reference => {
            write(&data_dir.join("reference.json"), results)?;
            eprintln!(
                "→ published to {} (commit it)",
                data_dir.join("reference.json").display()
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn scrub_paths_removes_local_prefixes() {
        let src = Path::new("/work/hafen/target/moby/src");
        let message = "at /work/hafen/target/moby/src/integration-cli/a_test.go:7\n\
                       \t/x/go/pkg/mod/golang.org/toolchain@v0.0.1-go1.24.9.linux-amd64/src/testing/testing.go:1792";
        assert_eq!(
            super::scrub_paths(message, src),
            "at integration-cli/a_test.go:7\n\t$GOROOT/src/testing/testing.go:1792"
        );
    }

    use super::*;

    fn parse(args: &[&str]) -> Result<Options> {
        Options::parse(&args.iter().map(|&a| a.to_owned()).collect::<Vec<_>>())
    }

    #[test]
    fn parses_options() {
        let options = parse(&[
            "--docker-host",
            "tcp://127.0.0.1:2375",
            "--runner",
            "docker",
            "--area",
            "exec,images",
            "--filter",
            "TestExec",
            "--no-stub",
            "--publish",
        ])
        .unwrap();
        assert_eq!(options.docker_host.as_deref(), Some("tcp://127.0.0.1:2375"));
        assert_eq!(options.runner, Runner::Docker);
        assert_eq!(options.areas, ["exec", "images"]);
        assert_eq!(options.filters, ["TestExec"]);
        assert!(options.no_stub);
        assert_eq!(options.publish, Publish::Latest);
        assert!(
            parse(&["--area", "build"])
                .unwrap_err()
                .contains("unknown area")
        );
        assert!(parse(&["--runner"]).unwrap_err().contains("needs a value"));
        assert!(parse(&["--frobnicate"]).is_err());
    }

    #[test]
    fn lost_frozen_images_are_those_missing_or_moved() {
        let image = |name: &'static str, id: Option<&str>| Frozen {
            name,
            id: id.map(str::to_owned),
        };
        let baseline = [
            image("busybox:latest", Some("sha256:a")),
            image("busybox:glibc", Some("sha256:b")),
            image("hello-world:frozen", Some("sha256:c")),
        ];
        assert_eq!(lost_images(&baseline, &baseline), []);
        // What Moby's `TestMain` leaves behind without `/docker-frozen-images`: no tag. And
        // what a test that moves `busybox:latest` leaves behind when it fails halfway.
        let now = [
            image("busybox:latest", None),
            image("busybox:glibc", Some("sha256:b")),
            image("hello-world:frozen", Some("sha256:d")),
        ];
        assert_eq!(
            lost_images(&baseline, &now),
            [
                ("busybox:latest", Lost::Missing),
                ("hello-world:frozen", Lost::Moved)
            ]
        );
        // At the start there is no baseline: only what the engine lacks is loaded.
        assert_eq!(lost_images(&[], &now), [("busybox:latest", Lost::Missing)]);
    }

    #[test]
    fn frozen_images_keep_their_tags() {
        assert_eq!(image_name(FROZEN_IMAGES[3]), "hello-world:frozen");
        assert!(FROZEN_IMAGES.iter().all(|r| r.contains("@sha256:")));
    }

    #[test]
    fn detects_the_containerd_image_store() {
        let hafen = Engine {
            name: "Hafen 0.1.0".into(),
            ..Engine::default()
        };
        let docker = Engine {
            name: "Docker Engine - Community".into(),
            ..Engine::default()
        };
        assert!(uses_snapshotter(Snapshotter::Auto, &hafen, "{}"));
        assert!(!uses_snapshotter(
            Snapshotter::Auto,
            &docker,
            r#"{"Driver":"overlay2"}"#
        ));
        assert!(uses_snapshotter(
            Snapshotter::Auto,
            &docker,
            r#"{"DriverStatus":[["driver-type","io.containerd.snapshotter.v1"]]}"#
        ));
        assert!(!uses_snapshotter(Snapshotter::Off, &hafen, "{}"));
    }

    #[test]
    fn the_curated_list_parses() {
        let suite = suite().unwrap();
        assert!(suite.packages.iter().any(|p| p.suites));
    }
}

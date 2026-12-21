//! `cargo xtask compose`: Docker Compose's own end-to-end tests (`pkg/e2e`) against an engine.
//!
//! Fetches a pinned Compose release, builds its plugin binary and the E2E test binary with a
//! pinned Go toolchain, downloads the pinned docker CLI and buildx (SHA-256 checked), and runs
//! every test of the package against the engine named by `--docker-host`. Each test gets an area
//! and a list of the engine features it exercises from `tests/compose/e2e.txt`. Results go
//! to `target/compose/runs/<date>/`. Details: `tests/compose/README.md`.
//!
//! Compose's tests are client code: unlike Moby's, they build and run natively on the Mac, and
//! they reach published ports at `localhost`.

mod catalog;
mod report;
mod target;

use std::env;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use crate::moby::gotest::{self, Parser};
use crate::moby::http::Endpoint;
use crate::moby::json;
use crate::moby::report::{Engine, now_utc};
use crate::moby::{create_dir, hafen_commit, output_in, run_in, scrub_paths, sha256, write};
use crate::{Result, root};
use catalog::{Catalog, Classified};
use report::{Meta, Record};
use target::{Consent, Observed};

/// Compose release whose tests run: the one Docker 28.5.2 ships, the release line of the Moby
/// suite (`xtask/src/moby/mod.rs`) and of API 1.51 (`hafen_api_docker::version::MAX_VERSION`).
const COMPOSE_REPO: &str = "https://github.com/docker/compose";
const COMPOSE_TAG: &str = "v2.40.3";
const COMPOSE_COMMIT: &str = "49b1c1e932aecd3a4843b392162d4bd56021935e";
/// Go toolchain of that release (`ARG GO_VERSION` in its Dockerfile); `go` downloads it through
/// `GOTOOLCHAIN` and verifies it against the Go checksum database.
const GO_VERSION: &str = "go1.24.9";
/// The package the tests live in.
const PACKAGE: &str = "pkg/e2e";

/// Static docker CLI of the same Docker release, per `(GOOS, GOARCH)`.
const DOCKER_CLI_VERSION: &str = "28.5.2";
const DOCKER_CLI: [(&str, &str, &str, &str); 3] = [
    (
        "darwin",
        "arm64",
        "mac/static/stable/aarch64",
        "b9b9cccc66cc571e5df13f0a3f68ec311a46ab29029468822aeeeffefeca6bc2",
    ),
    (
        "linux",
        "arm64",
        "linux/static/stable/aarch64",
        "9e4f82996ab790724094475ebed33a736434bfe5d45231b676fef22ffb80044d",
    ),
    (
        "linux",
        "amd64",
        "linux/static/stable/x86_64",
        "ea90cfd12e1eeb12aa1c971741adb8bd4ed88e2a574eaac13f5029a1dbc6300d",
    ),
];

/// buildx plugin of the same Docker release, per `(GOOS, GOARCH)`. Without it the build tests
/// would use whatever buildx the machine has (Compose's framework looks in system directories).
const BUILDX_VERSION: &str = "v0.29.1";
const BUILDX: [(&str, &str, &str); 3] = [
    (
        "darwin",
        "arm64",
        "7e65f23fb86c4cf4ebdceec89c741f8a0363100b255cad353a64e24701dd00ba",
    ),
    (
        "linux",
        "arm64",
        "50e85c4e290b698908421161c1aee069bcc5d4a65b7b7201bfac3a176b223a7e",
    ),
    (
        "linux",
        "amd64",
        "7d2d7d6d4680aa349614965aaa33ccec43f1a9a21e908a5ce4cb6adfa5ad5141",
    ),
];

/// How often the test binary is started again for the tests it did not reach after it died
/// mid-run (as in `cargo xtask moby`).
const MAX_RESTARTS: usize = 5;

const HELP: &str = "\
cargo xtask compose <command> [options]

Commands:
  list   Show every test of Compose's pkg/e2e with its area and dependencies, and check
         tests/compose/e2e.txt against the pinned source. Needs no engine.
  build  Fetch the pinned Compose source, docker CLI and buildx; build the Compose plugin, the
         example provider and the E2E test binary.
  run    Build, then run the tests against an engine and write the results.
  verdict <RUN DIR | results.json>
         Recompute a run's acceptance verdict from its results.json and print it. Exits 0
         only if it is green: every test of the package ran against Hafen, none failed or
         was blocked, and every skip is one of upstream's unconditional ones.

Options of `run` (and `--area`/`--filter` for `list`):
  --docker-host <URL>   Engine under test, required: unix:///path or tcp://host:port. Neither
                        DOCKER_HOST nor a docker context is ever used. tests/compose/e2e.sh starts
                        a private hafend and passes its socket.
  --reference           Allow an engine that is not Hafen (a reference run)
  --allow-nonempty      Allow an engine that already has containers or volumes
  --area <a,b>          Only tests of these areas (partial run)
  --filter <TEXT>       Only tests whose name contains TEXT (repeatable; partial run)
  --parallel <N>        Tests run at once (go test -parallel; default 4)
  --timeout <DURATION>  Go test timeout per test binary run (default 90m)
  --no-build            Use the binaries of an earlier build
  --out <DIR>           Run directory (default target/compose/runs/<date>)
";

#[derive(Debug, PartialEq, Eq)]
struct Options {
    docker_host: Option<String>,
    consent: Consent,
    areas: Vec<String>,
    filters: Vec<String>,
    parallel: usize,
    timeout: String,
    no_build: bool,
    out: Option<PathBuf>,
}

impl Options {
    fn parse(args: &[String]) -> Result<Self> {
        let mut options = Options {
            docker_host: None,
            consent: Consent::default(),
            areas: Vec::new(),
            filters: Vec::new(),
            parallel: 4,
            timeout: "90m".into(),
            no_build: false,
            out: None,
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
                "--reference" => options.consent.reference = true,
                "--allow-nonempty" => options.consent.nonempty = true,
                "--area" => options.areas.extend(
                    value()?
                        .split(',')
                        .filter(|a| !a.is_empty())
                        .map(str::to_owned),
                ),
                "--filter" => options.filters.push(value()?),
                "--parallel" => {
                    options.parallel = value()?
                        .parse()
                        .ok()
                        .filter(|&n| n > 0)
                        .ok_or("--parallel needs a positive number")?;
                }
                "--timeout" => options.timeout = value()?,
                "--no-build" => options.no_build = true,
                "--out" => options.out = Some(PathBuf::from(value()?)),
                other => return Err(format!("unknown option `{other}`\n\n{HELP}")),
            }
        }
        Ok(options)
    }

    fn partial(&self) -> bool {
        !self.areas.is_empty() || !self.filters.is_empty()
    }

    fn selects(&self, test: &Classified) -> bool {
        (self.areas.is_empty() || self.areas.contains(&test.area))
            && (self.filters.is_empty() || self.filters.iter().any(|f| test.test.name.contains(f)))
    }
}

pub(crate) fn main(args: &[String]) -> Result {
    match args.first().map(String::as_str) {
        Some("list") => list(&Options::parse(&args[1..])?),
        Some("build") => {
            if args.len() > 1 {
                return Err(format!("`build` takes no options\n\n{HELP}"));
            }
            build(&Dirs::new()?)
        }
        Some("run") => run(&Options::parse(&args[1..])?),
        Some("verdict") => match &args[1..] {
            [path] => verdict(Path::new(path)),
            _ => Err(format!(
                "`verdict` takes one run directory or results.json\n\n{HELP}"
            )),
        },
        Some("-h" | "--help" | "help") | None => {
            print!("{HELP}");
            Ok(())
        }
        Some(other) => Err(format!("unknown compose command `{other}`\n\n{HELP}")),
    }
}

/// `GOOS`/`GOARCH` of this machine: the tests run here, natively.
fn platform() -> Result<(&'static str, &'static str)> {
    let os = match env::consts::OS {
        "macos" => "darwin",
        "linux" => "linux",
        other => return Err(format!("the Compose suite does not run on {other}")),
    };
    let arch = match env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        other => return Err(format!("the Compose suite does not run on {other}")),
    };
    Ok((os, arch))
}

struct Dirs {
    base: PathBuf,
    src: PathBuf,
    cache: PathBuf,
    /// The docker CLI and the test binary.
    bin: PathBuf,
    goos: &'static str,
    goarch: &'static str,
}

impl Dirs {
    fn new() -> Result<Self> {
        let (goos, goarch) = platform()?;
        let base = root().join("target/compose");
        Ok(Dirs {
            src: base.join("src"),
            cache: base.join("cache"),
            bin: base.join(format!("bin/{goos}-{goarch}")),
            base,
            goos,
            goarch,
        })
    }

    /// Where Compose's framework looks for its plugin and the example provider (relative to
    /// its own source file, unless `COMPOSE_E2E_BIN_PATH`, which would also redirect the
    /// provider lookup).
    fn compose_bin(&self) -> PathBuf {
        self.src.join("bin/build")
    }

    /// The tests' `TMPDIR`, emptied at the start of each run.
    fn tmp(&self) -> PathBuf {
        self.base.join("tmp")
    }

    fn buildx(&self) -> PathBuf {
        self.bin.join("docker-buildx")
    }

    fn test_binary(&self) -> PathBuf {
        self.bin.join("e2e.test")
    }
}

fn pinned<'a, T: Copy + 'a>(
    list: &'a [T],
    key: impl Fn(&T) -> (&'a str, &'a str),
    dirs: &Dirs,
) -> Result<T> {
    list.iter()
        .copied()
        .find(|item| key(item) == (dirs.goos, dirs.goarch))
        .ok_or_else(|| format!("nothing pinned for {}/{}", dirs.goos, dirs.goarch))
}

/// Fetches the pinned Compose source into `target/compose/src`, checked against the commit.
fn fetch_compose(dirs: &Dirs) -> Result {
    let src = &dirs.src;
    let head = output_in(src, "git", &["rev-parse", "HEAD"]);
    if src.join(".git").is_dir() && head.as_deref() == Some(COMPOSE_COMMIT) {
        // A dirty tree (an edited test) would no longer be the pinned suite.
        let status = output_in(
            src,
            "git",
            &["status", "--porcelain", "--untracked-files=no"],
        );
        if status.as_deref() == Some("") {
            return Ok(());
        }
    }
    if src.exists() {
        fs::remove_dir_all(src).map_err(|e| format!("cannot remove {}: {e}", src.display()))?;
    }
    create_dir(src)?;
    run_in(src, &[], "git", &["init", "--quiet"])?;
    let tag = format!("refs/tags/{COMPOSE_TAG}");
    run_in(
        src,
        &[],
        "git",
        &["fetch", "--quiet", "--depth", "1", COMPOSE_REPO, &tag],
    )?;
    let fetched = output_in(src, "git", &["rev-parse", "FETCH_HEAD^{commit}"]);
    if fetched.as_deref() != Some(COMPOSE_COMMIT) {
        return Err(format!(
            "Compose {COMPOSE_TAG} resolves to {}, not the pinned {COMPOSE_COMMIT}",
            fetched.unwrap_or_default()
        ));
    }
    run_in(
        src,
        &[],
        "git",
        &["checkout", "--quiet", "--force", COMPOSE_COMMIT],
    )
}

/// Downloads `url` to `file` unless it is there with the expected SHA-256.
fn download(dirs: &Dirs, url: &str, file: &Path, expected: &str) -> Result {
    if file.is_file() && sha256(file)? == expected {
        return Ok(());
    }
    create_dir(&dirs.cache)?;
    let path = file.to_string_lossy();
    run_in(
        &dirs.cache,
        &[],
        "curl",
        &["-fsSL", "--retry", "3", "-o", &path, url],
    )?;
    let actual = sha256(file)?;
    if actual != expected {
        let _ = fs::remove_file(file);
        return Err(format!("{url}: SHA-256 {actual}, expected {expected}"));
    }
    Ok(())
}

fn make_executable(file: &Path) -> Result {
    run_in(
        Path::new("."),
        &[],
        "chmod",
        &["0755", &file.to_string_lossy()],
    )
}

/// The static docker CLI the tests call (`docker compose …` runs the plugin through it).
fn fetch_docker_cli(dirs: &Dirs) -> Result {
    let (_, _, path, expected) = pinned(&DOCKER_CLI, |&(os, arch, _, _)| (os, arch), dirs)?;
    let tgz = dirs.cache.join(format!(
        "docker-{DOCKER_CLI_VERSION}-{}-{}.tgz",
        dirs.goos, dirs.goarch
    ));
    let url = format!("https://download.docker.com/{path}/docker-{DOCKER_CLI_VERSION}.tgz");
    download(dirs, &url, &tgz, expected)?;
    create_dir(&dirs.bin)?;
    let unpack = dirs.cache.join("docker-cli");
    create_dir(&unpack)?;
    run_in(
        &unpack,
        &[],
        "tar",
        &["-xzf", &tgz.to_string_lossy(), "docker/docker"],
    )?;
    let cli = dirs.bin.join("docker");
    fs::rename(unpack.join("docker/docker"), &cli)
        .map_err(|e| format!("cannot install {}: {e}", cli.display()))?;
    let _ = fs::remove_dir_all(unpack);
    Ok(())
}

fn fetch_buildx(dirs: &Dirs) -> Result {
    let (_, _, expected) = pinned(&BUILDX, |&(os, arch, _)| (os, arch), dirs)?;
    let name = format!("buildx-{BUILDX_VERSION}.{}-{}", dirs.goos, dirs.goarch);
    let file = dirs.cache.join(&name);
    let url = format!("https://github.com/docker/buildx/releases/download/{BUILDX_VERSION}/{name}");
    download(dirs, &url, &file, expected)?;
    create_dir(&dirs.bin)?;
    fs::copy(&file, dirs.buildx()).map_err(|e| format!("cannot install buildx: {e}"))?;
    make_executable(&dirs.buildx())
}

fn go_env(dirs: &Dirs) -> Vec<(&'static str, &'static str)> {
    vec![
        ("GOTOOLCHAIN", GO_VERSION),
        ("GO111MODULE", "on"),
        ("GOWORK", "off"),
        ("GOFLAGS", "-mod=readonly"),
        // Compose's release builds use cgo on macOS only (FSEvents for `watch`).
        ("CGO_ENABLED", if dirs.goos == "darwin" { "1" } else { "0" }),
        ("GOOS", dirs.goos),
        ("GOARCH", dirs.goarch),
    ]
}

fn build(dirs: &Dirs) -> Result {
    if output_in(Path::new("."), "go", &["version"]).is_none() {
        return Err(
            "`go` not found → brew bundle (any Go ≥ 1.21 fetches the pinned toolchain)".into(),
        );
    }
    fetch_compose(dirs)?;
    fetch_docker_cli(dirs)?;
    fetch_buildx(dirs)?;
    let env = go_env(dirs);
    let compose_bin = dirs.compose_bin();
    create_dir(&compose_bin)?;
    // As Compose's Makefile: `make build` (with the e2e build tag) and `make example-provider`.
    let ldflags = format!("-w -X github.com/docker/compose/v2/internal.Version={COMPOSE_TAG}");
    let plugin = compose_bin.join("docker-compose");
    run_in(
        &dirs.src,
        &env,
        "go",
        &[
            "build",
            "-trimpath",
            "-tags",
            "e2e",
            "-ldflags",
            &ldflags,
            "-o",
            &plugin.to_string_lossy(),
            "./cmd",
        ],
    )?;
    let provider = compose_bin.join("example-provider");
    run_in(
        &dirs.src,
        &env,
        "go",
        &[
            "build",
            "-o",
            &provider.to_string_lossy(),
            "docs/examples/provider.go",
        ],
    )?;
    // Not trimmed: the framework finds bin/build relative to its own source path.
    let test_binary = dirs.test_binary();
    run_in(
        &dirs.src,
        &env,
        "go",
        &[
            "test",
            "-c",
            "-o",
            &test_binary.to_string_lossy(),
            &format!("./{PACKAGE}"),
        ],
    )?;
    eprintln!("→ {}", dirs.bin.display());
    Ok(())
}

fn catalog() -> Result<Catalog> {
    let path = root().join("tests/compose/e2e.txt");
    let text =
        fs::read_to_string(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    Catalog::parse(&text)
}

/// Every test of the package, classified; fails if `tests/compose/e2e.txt` does not match.
fn classify_all(dirs: &Dirs, catalog: &Catalog) -> Result<Vec<Classified>> {
    let tests = catalog::scan(&dirs.src.join(PACKAGE), dirs.goos)?;
    if tests.is_empty() {
        return Err(format!("no tests found in {PACKAGE}"));
    }
    let problems = catalog.check(&tests);
    if !problems.is_empty() {
        return Err(format!(
            "tests/compose/e2e.txt does not match Compose {COMPOSE_TAG}:\n  {}",
            problems.join("\n  ")
        ));
    }
    Ok(tests.iter().map(|t| catalog.classify(t)).collect())
}

fn list(options: &Options) -> Result {
    let dirs = Dirs::new()?;
    let catalog = catalog()?;
    fetch_compose(&dirs)?;
    let all = classify_all(&dirs, &catalog)?;
    let selected: Vec<&Classified> = all.iter().filter(|t| options.selects(t)).collect();
    for test in &selected {
        let needs = if test.needs.is_empty() {
            String::new()
        } else {
            format!("  needs {}", catalog.reasons(&test.test).join("; "))
        };
        let skip = if test.test.upstream_skip {
            "  (unconditional upstream skip)"
        } else {
            ""
        };
        println!(
            "{:<13} {:<48} {}{needs}{skip}",
            test.area, test.test.name, test.test.file
        );
    }
    let with_dependencies = selected.iter().filter(|t| !t.needs.is_empty()).count();
    let upstream_skips = selected.iter().filter(|t| t.test.upstream_skip).count();
    println!(
        "\n{} of {} tests selected, {with_dependencies} with a listed dependency, \
         {upstream_skips} skipped unconditionally upstream",
        selected.len(),
        all.len()
    );
    eprintln!("✅ tests/compose/e2e.txt matches Compose {COMPOSE_TAG}");
    Ok(())
}

/// `-test.run` for exactly these top-level tests.
fn run_pattern(units: &[String]) -> String {
    format!("^({})$", units.join("|"))
}

/// Connects to the engine under test and applies the guards; returns its endpoint and identity.
fn connect(options: &Options) -> Result<(String, Engine)> {
    let host = options.docker_host.clone().ok_or(
        "--docker-host is required: the suite changes the engine it runs against, so it never \
         picks one from DOCKER_HOST, a docker context or a default socket. \
         tests/compose/e2e.sh starts a private hafend for it.",
    )?;
    let endpoint = Endpoint::parse(&host)?;
    let get = |path: &str| -> Result<String> {
        let response = endpoint
            .get(path)
            .map_err(|e| format!("engine not reachable at {host}: {e}"))?;
        if response.status == 200 {
            Ok(response.text())
        } else {
            Err(format!(
                "GET {path} at {host}: HTTP {}: {}",
                response.status,
                response.text().trim()
            ))
        }
    };
    let version = get("/version")?;
    let observed = Observed::parse(&version, &get("/containers/json?all=1")?, &get("/volumes")?)?;
    target::check(&host, &observed, options.consent)?;
    let engine =
        json::parse(&version).map_or_else(|_| Engine::default(), |v| Engine::from_version(&v));
    eprintln!(
        "→ engine: {} (API {}, {}/{}) at {host}",
        engine.label(),
        engine.api_version,
        engine.os,
        engine.arch
    );
    Ok((endpoint.docker_host(), engine))
}

/// `program` in the tests' own environment (it starts from an empty one) and directory.
fn isolated(program: &Path, dirs: &Dirs, home: &Path) -> Command {
    let mut command = Command::new(program);
    command.current_dir(dirs.src.join(PACKAGE)).env_clear();
    let inherited = |key: &str| env::var(key).ok();
    command.envs(target::environment(
        home,
        &dirs.bin,
        &dirs.tmp(),
        // The pinned CLI and fixtures need only system tools. In particular, keep the
        // host's docker-credential-osxkeychain out of the CLI's discovery path.
        "/usr/bin:/bin:/usr/sbin:/sbin",
        &inherited,
    ));
    command
}

/// The command that runs the test binary for `units`, with stderr folded into stdout.
fn test_command(options: &Options, dirs: &Dirs, home: &Path, units: &[String]) -> Command {
    let mut command = isolated(Path::new("/bin/sh"), dirs, home);
    command
        .args(["-c", "exec \"$0\" \"$@\" 2>&1"])
        .arg(dirs.test_binary())
        .args([
            "-test.v",
            "-test.count",
            "1",
            "-test.run",
            &run_pattern(units),
            "-test.parallel",
            &options.parallel.to_string(),
            "-test.timeout",
            &options.timeout,
        ]);
    command
}

/// Checks that the pinned docker CLI, in the environment the tests get, reaches the engine the
/// guards checked (and not another one through some leftover configuration).
fn check_cli(dirs: &Dirs, home: &Path, engine: &Engine) -> Result {
    let output = isolated(&dirs.bin.join("docker"), dirs, home)
        .args(["version", "--format", "{{.Server.Platform.Name}}"])
        .output()
        .map_err(|e| format!("cannot run the docker CLI: {e}"))?;
    let name = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    // `Engine` calls an engine without a platform name `unknown`.
    let expected = if engine.name == "unknown" {
        ""
    } else {
        engine.name.as_str()
    };
    if !output.status.success() || name != expected {
        return Err(format!(
            "the docker CLI in the tests' environment reaches `{name}`, not `{}`: {}",
            engine.name,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(())
}

/// A frame of a testify `Error Trace:` (a `file.go:line` path, alone or after the label): the
/// full log keeps them, the result message would otherwise lose the `Error:` text to them.
fn is_trace_line(line: &str) -> bool {
    let text = line.trim();
    let text = text.strip_prefix("Error Trace:").map_or(text, str::trim);
    let Some((file, number)) = text.rsplit_once(':') else {
        return false;
    };
    !number.is_empty()
        && number.bytes().all(|b| b.is_ascii_digit())
        && !file.contains(char::is_whitespace)
        && Path::new(file)
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("go") || e.eq_ignore_ascii_case("s"))
}

/// Runs the test binary once; streams its output into `log`.
fn run_once(mut command: Command, units: &[String], log: &Path) -> Result<gotest::Attempt> {
    let mut log_file =
        File::create(log).map_err(|e| format!("cannot create {}: {e}", log.display()))?;
    let mut child = command
        .stdout(Stdio::piped())
        .stdin(Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot start the tests: {e} (run `cargo xtask compose build`)"))?;
    let mut parser = Parser::new(1);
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
        let line = line.trim_end_matches(['\n', '\r']);
        if is_trace_line(line) {
            continue;
        }
        if let Some(result) = parser.line(line) {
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
    Ok((parser.finish(status.success(), units), status.success()))
}

fn run(options: &Options) -> Result {
    let started = Instant::now();
    let dirs = Dirs::new()?;
    let catalog = catalog()?;
    // The guards come first: nothing is built or downloaded for an engine the suite must not use.
    let (host, engine) = connect(options)?;
    if options.no_build {
        fetch_compose(&dirs)?;
    } else {
        build(&dirs)?;
    }
    let all = classify_all(&dirs, &catalog)?;
    let suite_total = all.len();
    let selected: Vec<Classified> = all.into_iter().filter(|t| options.selects(t)).collect();
    if selected.is_empty() {
        return Err("no tests selected (check --area and --filter)".into());
    }

    let date = now_utc();
    let out = options
        .out
        .clone()
        .unwrap_or_else(|| dirs.base.join("runs").join(date.replace(':', "-")));
    create_dir(&out)?;
    // The test binary changes into the Compose tree. HOME must still refer to the
    // isolated directory when the caller supplied a relative --out.
    let out =
        fs::canonicalize(&out).map_err(|e| format!("cannot resolve {}: {e}", out.display()))?;
    let tmp = dirs.tmp();
    if tmp.exists() {
        fs::remove_dir_all(&tmp).map_err(|e| format!("cannot remove {}: {e}", tmp.display()))?;
    }
    create_dir(&tmp)?;
    let home = out.join("home");
    target::prepare_home(&home, &host, &dirs.buildx())?;
    check_cli(&dirs, &home, &engine)?;

    let units: Vec<String> = selected.iter().map(|t| t.test.name.clone()).collect();
    eprintln!("→ {} tests, {} at once", units.len(), options.parallel);
    let results = gotest::run_until_covered(&units, MAX_RESTARTS, |remaining, attempt| {
        let log = out.join(if attempt == 0 {
            "e2e.log".to_owned()
        } else {
            format!("e2e.{attempt}.log")
        });
        run_once(
            test_command(options, &dirs, &home, remaining),
            remaining,
            &log,
        )
    })?;
    let records: Vec<Record> = selected
        .into_iter()
        .zip(results)
        .map(|(test, mut result)| {
            result.message = result.message.map(|m| scrub_paths(&m, &dirs.src));
            Record { test, result }
        })
        .collect();

    let meta = Meta {
        date,
        duration: started.elapsed().as_secs_f64(),
        hafen_commit: hafen_commit(),
        partial: options.partial(),
        areas: options.areas.clone(),
        filters: options.filters.clone(),
        compose_tag: COMPOSE_TAG.into(),
        compose_commit: COMPOSE_COMMIT.into(),
        go: GO_VERSION.into(),
        docker_cli: DOCKER_CLI_VERSION.into(),
        buildx: BUILDX_VERSION.into(),
        parallel: options.parallel,
        engine,
        suite_total,
    };
    let summary = report::markdown(&meta, &records);
    write(
        &out.join("results.json"),
        &report::results(&meta, &records).to_pretty(),
    )?;
    write(&out.join("summary.md"), &summary)?;
    println!("{summary}");
    eprintln!("→ {}", out.display());
    Ok(())
}

/// `cargo xtask compose verdict`: the verdict of a finished run, recomputed from its
/// `results.json` (a run directory or the file itself). `Ok` only when it is green.
fn verdict(path: &Path) -> Result {
    let file = if path.is_dir() {
        path.join("results.json")
    } else {
        path.to_owned()
    };
    let text =
        fs::read_to_string(&file).map_err(|e| format!("cannot read {}: {e}", file.display()))?;
    let doc = json::parse(&text).map_err(|e| format!("{}: not JSON: {e}", file.display()))?;
    let outcome =
        report::Outcome::from_results(&doc).map_err(|e| format!("{}: {e}", file.display()))?;
    let verdict = report::judge(&outcome);
    let stored = doc.get("verdict").and_then(|v| v.get("green"));
    if stored != Some(&json::Value::Bool(verdict.green)) {
        return Err(format!(
            "{}: the stored verdict does not match its tests (edited or truncated file)",
            file.display()
        ));
    }
    let tests = outcome.tests.len();
    if verdict.green {
        println!(
            "green: {tests} of {} tests against {}; skips only upstream's unconditional ones",
            outcome.suite_total, outcome.engine
        );
        Ok(())
    } else {
        Err(format!(
            "not green ({}):\n  {}",
            file.display(),
            verdict.reasons.join("\n  ")
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use catalog::Test;

    fn parse(args: &[&str]) -> Result<Options> {
        Options::parse(&args.iter().map(|&a| a.to_owned()).collect::<Vec<_>>())
    }

    fn classified(name: &str, area: &str) -> Classified {
        Classified {
            test: Test {
                name: name.into(),
                file: "x_test.go".into(),
                upstream_skip: false,
            },
            area: area.into(),
            needs: Vec::new(),
        }
    }

    #[test]
    fn parses_options() {
        let options = parse(&[
            "--docker-host",
            "unix:///tmp/hfc.x/docker.sock",
            "--reference",
            "--area",
            "watch,profiles",
            "--filter",
            "TestUp",
            "--parallel",
            "2",
        ])
        .unwrap();
        assert_eq!(
            options.docker_host.as_deref(),
            Some("unix:///tmp/hfc.x/docker.sock")
        );
        assert!(options.consent.reference && !options.consent.nonempty);
        assert_eq!(options.areas, ["watch", "profiles"]);
        assert_eq!(options.parallel, 2);
        assert!(options.partial());
        assert!(parse(&["--parallel", "0"]).is_err());
        assert!(
            parse(&["--docker-host"])
                .unwrap_err()
                .contains("needs a value")
        );
        assert!(parse(&["--frobnicate"]).is_err());

        let defaults = parse(&[]).unwrap();
        assert_eq!(defaults.docker_host, None);
        assert_eq!(defaults.consent, Consent::default());
        assert!(!defaults.partial());
    }

    #[test]
    fn requires_an_explicit_engine() {
        // Even with DOCKER_HOST set by the caller: only --docker-host names the engine.
        let error = connect(&parse(&[]).unwrap()).unwrap_err();
        assert!(error.contains("--docker-host is required"));
    }

    #[test]
    fn selects_by_area_and_name() {
        let options = parse(&["--area", "watch", "--filter", "Exec"]).unwrap();
        assert!(options.selects(&classified("TestWatchExec", "watch")));
        assert!(!options.selects(&classified("TestWatch", "watch")));
        assert!(!options.selects(&classified("TestExec", "exec")));
        assert!(parse(&[]).unwrap().selects(&classified("TestExec", "exec")));
    }

    #[test]
    fn drops_only_testify_trace_frames() {
        for line in [
            "        \tError Trace:\t/src/pkg/e2e/framework.go:252",
            "        \t            \t\t\t\t/src/pkg/e2e/cp_test.go:29",
            "\t/go/src/runtime/asm_amd64.s:1700",
        ] {
            assert!(is_trace_line(line), "{line}");
        }
        for line in [
            "    cp_test.go:29: ",
            "        \tError:      \tReceived unexpected error:",
            "=== RUN   TestCopy",
            "--- FAIL: TestCopy (0.00s)",
            "    ps_test.go:32: expected 2 containers",
            "time=\"…\" level=warning msg=\"x\"",
        ] {
            assert!(!is_trace_line(line), "{line}");
        }
    }

    #[test]
    fn verdict_reads_a_run_directory_and_rejects_edits() {
        let dir = env::temp_dir().join(format!("hafen-compose-verdict-{}", std::process::id()));
        create_dir(&dir).unwrap();
        let meta = Meta {
            engine: Engine {
                name: "Hafen 0.1.0".into(),
                ..Engine::default()
            },
            suite_total: 1,
            ..Meta::default()
        };
        let mut record = Record {
            test: classified("TestUp", "lifecycle"),
            result: gotest::TestResult {
                name: "TestUp".into(),
                status: gotest::Status::Pass,
                duration: 1.0,
                message: None,
            },
        };
        let file = dir.join("results.json");
        let save = |record: &Record| {
            let text = report::results(&meta, std::slice::from_ref(record)).to_pretty();
            write(&file, &text).unwrap();
            text
        };
        let text = save(&record);
        assert_eq!(verdict(&dir), Ok(()));
        // A pass written over a failure without the verdict: refused, not trusted.
        write(&file, &text.replace("\"pass\"", "\"fail\"")).unwrap();
        assert!(verdict(&file).unwrap_err().contains("does not match"));
        record.result.status = gotest::Status::Fail;
        save(&record);
        let error = verdict(&file).unwrap_err();
        assert!(error.contains("not green") && error.contains("1 failed: TestUp"));
        fs::remove_dir_all(&dir).unwrap();
        assert!(verdict(&dir).unwrap_err().contains("cannot read"));
    }

    /// `tests/compose/e2e.sh` writes its machine-readable result on every exit, also when setup
    /// fails before a daemon starts. Runs a copy in a scratch tree: on Linux it stops at the
    /// platform check, on a Mac at the missing kernel, before it builds or starts anything.
    #[cfg(unix)]
    #[test]
    fn e2e_script_reports_a_setup_error_as_json() {
        let dir = env::temp_dir().join(format!("hafen-compose-e2e-{}", std::process::id()));
        let script = dir.join("tests/compose/e2e.sh");
        create_dir(script.parent().unwrap()).unwrap();
        fs::copy(root().join("tests/compose/e2e.sh"), &script).unwrap();
        let output = Command::new("bash")
            .arg(&script)
            .env("HAFEN_KERNEL", dir.join("missing-kernel"))
            .env("GIT_CEILING_DIRECTORIES", &dir)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        let runs: Vec<PathBuf> = fs::read_dir(dir.join("target/compose/runs"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(runs.len(), 1);
        let doc = json::parse(&fs::read_to_string(runs[0].join("e2e.json")).unwrap()).unwrap();
        assert_eq!(doc.get("exit_code"), Some(&json::Value::from(2usize)));
        assert_eq!(doc.get("hafen_commit"), Some(&json::Value::Null));
        assert_eq!(doc.get("exercises"), Some(&json::Value::Array(Vec::new())));
        let suite = doc.get("suite").unwrap();
        assert_eq!(suite.str_or_empty("state"), "not-run");
        assert_eq!(suite.get("results"), Some(&json::Value::Null));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn runs_exactly_the_given_tests() {
        assert_eq!(
            run_pattern(&["TestUp".into(), "TestUpWait".into()]),
            "^(TestUp|TestUpWait)$"
        );
    }

    #[test]
    fn every_platform_with_a_cli_has_buildx() {
        for (os, arch, _, sha) in DOCKER_CLI {
            assert_eq!(sha.len(), 64);
            assert!(
                BUILDX
                    .iter()
                    .any(|&(o, a, s)| (o, a) == (os, arch) && s.len() == 64)
            );
        }
    }
}

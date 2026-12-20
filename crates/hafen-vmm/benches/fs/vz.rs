//! The file system benchmark on Virtualization.framework: one VM with a virtiofs share, the
//! guest's reads and workload over the share, the same work natively, and the result document.

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context as _, bail};
use clap::{Parser, ValueEnum};
use hafen_core::bench::stats::{Summary, percentile_sorted};
use hafen_core::bench::{self, env};
use hafen_core::host::Host;
use hafen_fs::{Bridge, BridgeConfig, Mapping, ShareMap};
use hafen_fsbench::protocol::{self, Caches, FNV_OFFSET, Request, fnv1a};
use hafen_fsbench::workload::{self, Timings, Workload};
use hafen_guest_api::CONTROL_PORT;
use hafen_guest_api::client::{AttemptError, ControlClient, RetryPolicy};
use hafen_guest_api::v1::Share;
use hafen_vmm::vz::VzHypervisor;
use hafen_vmm::{
    BootConfig, ConsoleOutput, GuestRoot, Hypervisor, KernelCmdline, SharedDirectory,
    VirtualMachine, VmConfig, VmState, VmmError, VsockStream,
};
use serde_json::{Value, json};

/// Engine id of this benchmark in the result document.
const ENGINE: &str = "hafen-vmm";
/// Upper bound for the boot and one operation.
const TIMEOUT: Duration = Duration::from_secs(600);
/// The share's tag and where the guest mounts it.
const TAG: &str = "bench";
const MOUNT_POINT: &str = "/mnt/bench";
/// The file the read scenarios read, inside the share.
const READ_FILE: &str = "read.bin";
/// A path the stat scenarios look up that never exists.
const MISSING_FILE: &str = "missing.json";
/// Host read size, like the guest's.
const BUFFER: usize = 1024 * 1024;
/// The v1.0 targets from PLAN.md, chapter 4.
const SLO_READ_GB_S: f64 = 2.0;
const SLO_NPM_RATIO: f64 = 1.5;

/// One measured operation (the command line names are the result ids).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, ValueEnum)]
enum Scenario {
    /// The guest reads the file after dropping its caches (the host's cache is warm).
    #[value(name = "virtiofs-read-cold")]
    ReadCold,
    /// The guest reads the file again with its caches kept.
    #[value(name = "virtiofs-read-warm")]
    ReadWarm,
    /// The host reads the file natively (reference).
    #[value(name = "native-read")]
    ReadNative,
    /// The workload in the share, run by the guest.
    #[value(name = "virtiofs-npm")]
    NpmGuest,
    /// The workload in the share directory, run natively on the host.
    #[value(name = "native-npm")]
    NpmNative,
    /// The guest `stat`s one existing file in the share again and again.
    #[value(name = "virtiofs-stat")]
    StatGuest,
    /// The host `stat`s the same file natively.
    #[value(name = "native-stat")]
    StatNative,
    /// The guest `stat`s a missing path in the share again and again.
    #[value(name = "virtiofs-stat-miss")]
    StatMissGuest,
    /// The host `stat`s the same missing path natively.
    #[value(name = "native-stat-miss")]
    StatMissNative,
}

impl Scenario {
    const ALL: [Self; 9] = [
        Self::ReadCold,
        Self::ReadWarm,
        Self::ReadNative,
        Self::NpmGuest,
        Self::NpmNative,
        Self::StatGuest,
        Self::StatNative,
        Self::StatMissGuest,
        Self::StatMissNative,
    ];

    fn id(self) -> &'static str {
        match self {
            Self::ReadCold => "virtiofs-read-cold",
            Self::ReadWarm => "virtiofs-read-warm",
            Self::ReadNative => "native-read",
            Self::NpmGuest => "virtiofs-npm",
            Self::NpmNative => "native-npm",
            Self::StatGuest => "virtiofs-stat",
            Self::StatNative => "native-stat",
            Self::StatMissGuest => "virtiofs-stat-miss",
            Self::StatMissNative => "native-stat-miss",
        }
    }

    fn is_stat(self) -> bool {
        matches!(
            self,
            Self::StatGuest | Self::StatNative | Self::StatMissGuest | Self::StatMissNative
        )
    }

    fn is_read(self) -> bool {
        matches!(self, Self::ReadCold | Self::ReadWarm | Self::ReadNative)
    }
}

/// virtiofs bind mount benchmark. Run it with `cargo xtask bench-fs`.
#[derive(Debug, Parser)]
#[command(name = "fs-bench")]
struct Args {
    /// Guest kernel (uncompressed arm64 Image).
    #[arg(long, env = "HAFEN_TEST_KERNEL")]
    kernel: PathBuf,

    /// The file system benchmark initramfs (`hafen-fsbench` as /init plus `hafen-init`).
    #[arg(long, env = "HAFEN_FSBENCH_INITRAMFS")]
    initramfs: PathBuf,

    /// Host directory to share (created, emptied first and removed afterwards). Default: a new
    /// directory under `~/.hafen/bench`, on the volume a project in `~` lives on.
    #[arg(long)]
    dir: Option<PathBuf>,

    /// Scenarios (comma-separated). Default: all.
    #[arg(long = "scenario", short = 's', value_enum, value_delimiter = ',')]
    scenarios: Vec<Scenario>,

    /// Size of the file the read scenarios read, in MiB.
    #[arg(long, default_value_t = 1024, value_parser = clap::value_parser!(u64).range(1..))]
    read_mib: u64,

    /// Packages of the many-small-files workload (1500: about 20 000 files, 180 MB).
    #[arg(long, default_value_t = 1500, value_parser = clap::value_parser!(u32).range(1..))]
    packages: u32,

    /// Threads of the workload (4: libuv's pool under Node).
    #[arg(long, default_value_t = 4, value_parser = clap::value_parser!(u32).range(1..=64))]
    threads: u32,

    /// `stat` calls per sample of the stat scenarios (the sample is the time per call).
    #[arg(long, default_value_t = 10_000, value_parser = clap::value_parser!(u32).range(1..))]
    stats: u32,

    /// Measured samples per scenario.
    #[arg(long, short = 'n', default_value_t = 10, value_parser = clap::value_parser!(u32).range(1..))]
    iterations: u32,

    /// Unmeasured rounds before measuring.
    #[arg(long, default_value_t = 1)]
    warmup: u32,

    /// Virtual CPUs.
    #[arg(long, default_value_t = 4)]
    cpus: u32,

    /// Guest memory in MiB (enough to keep the read file in the guest's cache).
    #[arg(long, default_value_t = 2048)]
    memory_mib: u64,

    /// Write the guest console (kernel and `hafen-init` log) to this file.
    #[arg(long, value_name = "FILE")]
    console: Option<PathBuf>,

    /// Results file. Default: `~/.hafen/bench/fs-<timestamp>.json`.
    #[arg(long, short = 'o')]
    output: Option<PathBuf>,

    /// Print the result document instead of the table.
    #[arg(long)]
    json: bool,

    /// Run the `FSEvents` → inotify bridge on the share during the run, as `hafend` does: the
    /// guest's own writes come back as host events and are forwarded (or suppressed).
    #[arg(long)]
    file_events: bool,

    /// Passed by `cargo bench`; ignored.
    #[arg(long, hide = true)]
    bench: bool,
}

impl Args {
    fn read_bytes(&self) -> u64 {
        self.read_mib * 1024 * 1024
    }

    fn scenarios(&self) -> Vec<Scenario> {
        let mut scenarios = if self.scenarios.is_empty() {
            Scenario::ALL.to_vec()
        } else {
            self.scenarios.clone()
        };
        scenarios.sort();
        scenarios.dedup();
        scenarios
    }

    fn workload(&self) -> Workload {
        Workload {
            packages: self.packages,
            threads: self.threads,
            ..Workload::default()
        }
    }
}

pub(crate) fn main() -> ExitCode {
    let args = Args::parse();
    match run(&args) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("fs-bench: {error:#}");
            ExitCode::FAILURE
        }
    }
}

/// Samples of one scenario, or the error that ended it.
#[derive(Default)]
struct Measured {
    warmup: Vec<Duration>,
    samples: Vec<Duration>,
    /// Phase times of the workload samples.
    phases: Vec<Timings>,
    error: Option<String>,
}

struct Guest {
    kernel_release: String,
    init_version: String,
}

/// Removes the shared directory when the benchmark ends.
struct ShareDir(PathBuf);

impl Drop for ShareDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run(args: &Args) -> anyhow::Result<ExitCode> {
    let scenarios = args.scenarios();
    let started = SystemTime::now();
    let host = Host::detect();
    let environment = env::detect();

    let dir = match &args.dir {
        Some(dir) => dir.clone(),
        None => std::env::home_dir()
            .context("could not determine the home directory")?
            .join(".hafen/bench")
            .join(format!("fs-share-{}", std::process::id())),
    };
    if dir.exists() {
        fs::remove_dir_all(&dir).with_context(|| format!("cannot empty {}", dir.display()))?;
    }
    fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let share = ShareDir(fs::canonicalize(&dir)?);
    let checksum = if scenarios.iter().any(|s| s.is_read() || s.is_stat()) {
        eprintln!(
            "writing {} MiB to {}",
            args.read_mib,
            share.0.join(READ_FILE).display()
        );
        write_read_file(&share.0.join(READ_FILE), args.read_bytes())?
    } else {
        0
    };

    let (vm, guest, control) = boot(args, &share.0, scenarios.len())?;
    let forwarded = Arc::new(AtomicU64::new(0));
    let bridge = if args.file_events {
        Some(start_bridge(&share.0, control, Arc::clone(&forwarded))?)
    } else {
        None
    };

    let bench = Bench {
        vm: &vm,
        share: &share.0,
        args,
        checksum,
    };
    let measured = measure(&bench, &scenarios, args);
    drop(bridge);
    if args.file_events {
        eprintln!(
            "file change bridge: {} paths forwarded into the guest",
            forwarded.load(Ordering::Relaxed)
        );
    }
    let _ = vm.stop();
    drop(share);

    let results: Vec<Value> = scenarios
        .iter()
        .map(|s| result(*s, &measured[s], args))
        .collect();
    let failed = measured.values().any(|m| m.error.is_some());
    let mut document = document(args, &scenarios, started, &environment, &guest, &results);
    document["config"]["fs"]["file_events"] = json!(args.file_events);
    if args.file_events {
        document["config"]["fs"]["paths_forwarded"] = json!(forwarded.load(Ordering::Relaxed));
    }
    let output = match &args.output {
        Some(path) => path.clone(),
        None => std::env::home_dir()
            .context("could not determine the home directory")?
            .join(".hafen/bench")
            .join(format!("fs-{}.json", bench::file_stamp(started))),
    };
    if let Some(parent) = output.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    let text = serde_json::to_string_pretty(&document)?;
    fs::write(&output, format!("{text}\n"))
        .with_context(|| format!("cannot write {}", output.display()))?;
    if args.json {
        println!("{text}");
    } else {
        print!("{}", render_table(&host, &guest, args, &document));
    }
    eprintln!("Results: {}", output.display());
    Ok(if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

/// Starts the `FSEvents` → inotify bridge on the share, like `hafend`, notifying over `control`
/// and counting the forwarded paths.
fn start_bridge(
    share: &Path,
    mut control: ControlClient<VsockStream>,
    forwarded: Arc<AtomicU64>,
) -> anyhow::Result<Bridge> {
    let shares = ShareMap::new(
        vec![Mapping {
            host: share.to_path_buf(),
            guest: MOUNT_POINT.into(),
        }],
        Vec::new(),
    );
    Bridge::start(BridgeConfig::new(shares), move |paths| {
        forwarded.fetch_add(paths.len() as u64, Ordering::Relaxed);
        control
            .notify_file_changes(paths)
            .map(drop)
            .map_err(|e| e.to_string())
    })
    .context("starting the file change bridge")
}

/// Boots the VM and mounts the share.
fn boot(
    args: &Args,
    share: &Path,
    scenarios: usize,
) -> anyhow::Result<(hafen_vmm::vz::VzVm, Guest, ControlClient<VsockStream>)> {
    let hypervisor = VzHypervisor::new()?;
    let vm = hypervisor.create_vm(&vm_config(args, share))?;
    vm.start()?;
    let policy = RetryPolicy {
        timeout: Duration::from_secs(60),
        ..RetryPolicy::default()
    };
    let mut control = ControlClient::connect(&policy, || match vm.connect_vsock(CONTROL_PORT) {
        Ok(stream) => Ok(stream),
        Err(error @ VmmError::Backend { .. }) if vm.state() == VmState::Running => {
            Err(AttemptError::retry(error))
        }
        Err(error) => Err(AttemptError::fatal(error)),
    })
    .context("no control connection to hafen-init")?;
    let info = control.get_info()?;
    let guest = Guest {
        kernel_release: info.kernel_release,
        init_version: info.init_version,
    };
    let mounted = Instant::now();
    control
        .mount_shares(vec![Share {
            tag: TAG.into(),
            mount_point: MOUNT_POINT.into(),
            read_only: false,
            transport: 0,
            read_ahead_kb: 0,
            backing_tag: String::new(),
        }])
        .context("mounting the share")?;
    eprintln!(
        "share {} mounted at {MOUNT_POINT} in {:?}; {} scenarios × ({} warm-up + {} samples)",
        share.display(),
        mounted.elapsed(),
        scenarios,
        args.warmup,
        args.iterations,
    );

    Ok((vm, guest, control))
}

/// Writes `bytes` of incompressible data and returns the checksum the guest reports for it.
fn write_read_file(path: &Path, bytes: u64) -> anyhow::Result<u64> {
    let mut file =
        File::create(path).with_context(|| format!("cannot create {}", path.display()))?;
    let mut state: u64 = 0x2545_f491_4f6c_dd1d;
    let mut buffer = vec![0u8; BUFFER];
    let mut left = bytes;
    let mut checksum = None;
    while left > 0 {
        for chunk in buffer.as_chunks_mut::<8>().0 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            chunk.copy_from_slice(&state.to_le_bytes());
        }
        let n = usize::try_from(left).map_or(BUFFER, |left| left.min(BUFFER));
        file.write_all(&buffer[..n])?;
        checksum.get_or_insert_with(|| fnv1a(FNV_OFFSET, &buffer[..n.min(4096)]));
        left -= n as u64;
    }
    file.sync_all()?;
    Ok(checksum.unwrap_or(FNV_OFFSET))
}

fn vm_config(args: &Args, share: &Path) -> VmConfig {
    let mut boot = BootConfig::new(&args.kernel);
    boot.cmdline = KernelCmdline::guest_defaults();
    let mut config = VmConfig {
        cpus: args.cpus,
        memory_mib: args.memory_mib,
        console: args
            .console
            .clone()
            .map_or(ConsoleOutput::None, ConsoleOutput::File),
        shares: vec![SharedDirectory::new(TAG, share)],
        ..VmConfig::new(boot)
    };
    GuestRoot::Initramfs(args.initramfs.clone()).apply(&mut config);
    config
}

struct Bench<'a, V> {
    vm: &'a V,
    share: &'a Path,
    args: &'a Args,
    checksum: u64,
}

/// What one sample measured.
struct Sample {
    elapsed: Duration,
    phases: Option<Timings>,
}

impl<V: VirtualMachine> Bench<'_, V> {
    /// Sends one request to the guest server and returns its answer line.
    fn request(&self, request: &Request) -> anyhow::Result<String> {
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut stream: VsockStream = loop {
            match self.vm.connect_vsock(protocol::PORT) {
                Ok(stream) => break stream,
                Err(error) if Instant::now() > deadline => {
                    return Err(error).context("hafen-fsbench does not listen on vsock");
                }
                Err(_) => thread::sleep(Duration::from_millis(5)),
            }
        };
        stream.set_read_timeout(Some(TIMEOUT))?;
        stream.write_all(format!("{}\n", request.encode()).as_bytes())?;
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line)?;
        Ok(line)
    }

    fn sample(&self, scenario: Scenario, round: u32) -> anyhow::Result<Sample> {
        let guest_file = format!("{MOUNT_POINT}/{READ_FILE}");
        match scenario {
            Scenario::ReadCold | Scenario::ReadWarm => {
                let caches = if scenario == Scenario::ReadCold {
                    Caches::Cold
                } else {
                    Caches::Warm
                };
                let line = self.request(&Request::Read {
                    caches,
                    path: guest_file,
                })?;
                let reply = protocol::parse_read_reply(&line).map_err(anyhow::Error::msg)?;
                self.check_read(reply.bytes, reply.checksum)?;
                Ok(Sample {
                    elapsed: reply.elapsed,
                    phases: None,
                })
            }
            Scenario::ReadNative => {
                let started = Instant::now();
                let (bytes, checksum) = read_natively(&self.share.join(READ_FILE))?;
                let elapsed = started.elapsed();
                self.check_read(bytes, checksum)?;
                Ok(Sample {
                    elapsed,
                    phases: None,
                })
            }
            Scenario::NpmGuest => {
                let name = format!("npm-guest-{round}");
                let line = self.request(&Request::Workload {
                    workload: self.args.workload(),
                    dir: format!("{MOUNT_POINT}/{name}"),
                })?;
                let timings = protocol::parse_workload_reply(&line).map_err(anyhow::Error::msg);
                // Cleaning up natively is faster and not part of the measurement.
                fs::remove_dir_all(self.share.join(&name))?;
                let timings = timings?;
                Ok(Sample {
                    elapsed: timings.total(),
                    phases: Some(timings),
                })
            }
            Scenario::StatGuest | Scenario::StatMissGuest => {
                let file = if scenario == Scenario::StatGuest {
                    READ_FILE
                } else {
                    MISSING_FILE
                };
                let line = self.request(&Request::Stat {
                    count: self.args.stats,
                    path: format!("{MOUNT_POINT}/{file}"),
                })?;
                let reply = protocol::parse_stat_reply(&line).map_err(anyhow::Error::msg)?;
                self.check_stat(scenario, reply.found)?;
                Ok(Sample {
                    elapsed: reply.elapsed / self.args.stats,
                    phases: None,
                })
            }
            Scenario::StatNative | Scenario::StatMissNative => {
                let file = if scenario == Scenario::StatNative {
                    READ_FILE
                } else {
                    MISSING_FILE
                };
                let reply = workload::stat_loop(&self.share.join(file), self.args.stats);
                self.check_stat(scenario, reply.found)?;
                Ok(Sample {
                    elapsed: reply.elapsed / self.args.stats,
                    phases: None,
                })
            }
            Scenario::NpmNative => {
                let dir = self.share.join(format!("npm-native-{round}"));
                let timings = workload::run(&dir, &self.args.workload());
                fs::remove_dir_all(&dir)?;
                let timings = timings?;
                Ok(Sample {
                    elapsed: timings.total(),
                    phases: Some(timings),
                })
            }
        }
    }

    fn check_stat(&self, scenario: Scenario, found: u32) -> anyhow::Result<()> {
        let expected = if matches!(scenario, Scenario::StatGuest | Scenario::StatNative) {
            self.args.stats
        } else {
            0
        };
        if found != expected {
            bail!("{found} of {} stat calls found the path", self.args.stats);
        }
        Ok(())
    }

    fn check_read(&self, bytes: u64, checksum: u64) -> anyhow::Result<()> {
        if bytes != self.args.read_bytes() {
            bail!("read {bytes} of {} bytes", self.args.read_bytes());
        }
        if checksum != self.checksum {
            bail!("the content read differs from the content written");
        }
        Ok(())
    }
}

/// Reads `path` like the guest does; returns the bytes and the checksum of the first block.
fn read_natively(path: &Path) -> anyhow::Result<(u64, u64)> {
    let mut file = File::open(path)?;
    let mut buffer = vec![0; BUFFER];
    let mut bytes = 0;
    let mut checksum = FNV_OFFSET;
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        bytes += n as u64;
        if bytes == n as u64 {
            checksum = fnv1a(checksum, &buffer[..n.min(4096)]);
        }
    }
    Ok((bytes, checksum))
}

/// Runs warm-up and measured rounds; every round runs every scenario once, in order (a cold
/// read before a warm one). The first failure ends a scenario; the others keep running.
fn measure<V: VirtualMachine>(
    bench: &Bench<'_, V>,
    scenarios: &[Scenario],
    args: &Args,
) -> std::collections::BTreeMap<Scenario, Measured> {
    let mut measured: std::collections::BTreeMap<Scenario, Measured> = scenarios
        .iter()
        .map(|s| (*s, Measured::default()))
        .collect();
    let rounds = args.warmup + args.iterations;
    for round in 0..rounds {
        for &scenario in scenarios {
            let entry = measured.entry(scenario).or_default();
            if entry.error.is_some() {
                continue;
            }
            match bench.sample(scenario, round) {
                Ok(sample) if round < args.warmup => entry.warmup.push(sample.elapsed),
                Ok(sample) => {
                    entry.samples.push(sample.elapsed);
                    entry.phases.extend(sample.phases);
                }
                Err(error) => {
                    eprintln!("{}: failed: {error:#}", scenario.id());
                    entry.error = Some(format!("round {}: {error:#}", round + 1));
                }
            }
        }
        eprintln!("round {}/{rounds} done", round + 1);
    }
    measured
}

fn nanos(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

/// GB/s (10⁹ bytes per second) of `bytes` in `elapsed`.
fn gb_per_s(bytes: u64, elapsed: Duration) -> f64 {
    #[allow(clippy::cast_precision_loss, reason = "bytes far below 2^52")]
    let bytes = bytes as f64;
    bytes / elapsed.as_secs_f64() / 1e9
}

fn percentiles(mut values: Vec<f64>) -> Value {
    if values.is_empty() {
        return Value::Null;
    }
    values.sort_by(f64::total_cmp);
    json!({
        "median": percentile_sorted(&values, 0.50),
        "p5": percentile_sorted(&values, 0.05),
        "p95": percentile_sorted(&values, 0.95),
        "min": values[0],
        "max": values[values.len() - 1],
    })
}

fn median_ms(durations: impl Iterator<Item = Duration>) -> Value {
    percentiles(durations.map(|d| d.as_secs_f64() * 1e3).collect())["median"].clone()
}

fn result(scenario: Scenario, measured: &Measured, args: &Args) -> Value {
    let samples: Vec<u64> = measured.samples.iter().map(|d| nanos(*d)).collect();
    let (status, reason, samples, summary) = match &measured.error {
        Some(error) => ("failed", Some(error.clone()), Vec::new(), None),
        None => ("ok", None, samples.clone(), Summary::of(&samples)),
    };
    let ok = status == "ok";
    let mut result = json!({
        "engine": ENGINE,
        "scenario": scenario.id(),
        "status": status,
        "reason": reason,
        "unit": "ns",
        "warmup": measured.warmup.iter().map(|d| nanos(*d)).collect::<Vec<_>>(),
        "summary": summary,
        "samples": samples,
    });
    if scenario.is_read() {
        result["bytes"] = json!(args.read_bytes());
        result["gb_per_s"] = if ok {
            percentiles(
                measured
                    .samples
                    .iter()
                    .map(|d| gb_per_s(args.read_bytes(), *d))
                    .collect(),
            )
        } else {
            Value::Null
        };
    } else if scenario.is_stat() {
        result["stats_per_sample"] = json!(args.stats);
    } else if ok {
        let phases = &measured.phases;
        result["phases_median_ms"] = json!({
            "extract": median_ms(phases.iter().map(|t| t.extract)),
            "resolve": median_ms(phases.iter().map(|t| t.resolve)),
            "scan": median_ms(phases.iter().map(|t| t.scan)),
        });
        result["files"] = json!(phases.first().map(|t| t.files));
        result["bytes"] = json!(phases.first().map(|t| t.bytes));
    }
    result
}

fn file_size(path: &Path) -> Option<u64> {
    fs::metadata(path).ok().map(|m| m.len())
}

/// The `hafen-bench` result document (schema v1; `config.fs`, `results[].gb_per_s`,
/// `.phases_median_ms`, `.files` and `.bytes` are this suite's additions).
fn document(
    args: &Args,
    scenarios: &[Scenario],
    started: SystemTime,
    environment: &env::Environment,
    guest: &Guest,
    results: &[Value],
) -> Value {
    json!({
        "format": bench::FORMAT,
        "schema_version": bench::SCHEMA_VERSION,
        "hafen_version": hafen_core::VERSION,
        "revision": env::revision(),
        "started_at": bench::rfc3339(started),
        "finished_at": bench::rfc3339(SystemTime::now()),
        "host": Host::detect(),
        "environment": environment,
        "config": {
            "suite": "fs",
            "iterations": args.iterations,
            "warmup": args.warmup,
            "order": "sequential per round",
            "timeout_secs": TIMEOUT.as_secs(),
            "scenarios": scenarios.iter().map(|s| s.id()).collect::<Vec<_>>(),
            "fs": {
                "read_bytes": args.read_bytes(),
                "packages": args.packages,
                "seed": args.workload().seed,
                "threads": args.threads,
                "share": "virtiofs (VZSingleDirectoryShare)",
                "mount_point": MOUNT_POINT,
            },
            "vm": {
                "cpus": args.cpus,
                "memory_mib": args.memory_mib,
                "kernel": args.kernel,
                "kernel_bytes": file_size(&args.kernel),
                "root": "initramfs",
                "root_path": args.initramfs,
                "root_bytes": file_size(&args.initramfs),
                "console": args.console.is_some(),
            },
        },
        "engines": [{
            "id": ENGINE,
            "name": "hafen-vmm (Virtualization.framework)",
            "status": "available",
            "reason": null,
            "endpoint": null,
            "source": null,
            "version": {
                "version": guest.init_version,
                "os": "linux",
                "arch": "arm64",
                "kernel_version": guest.kernel_release,
                "cpus": args.cpus,
                "memory_bytes": args.memory_mib * 1024 * 1024,
            },
            "image_id": null,
        }],
        "results": results,
    })
}

fn median_of(document: &Value, scenario: Scenario) -> Option<f64> {
    document["results"]
        .as_array()?
        .iter()
        .find(|r| r["scenario"] == scenario.id())?["summary"]["p50"]
        .as_f64()
}

fn render_table(host: &Host, guest: &Guest, args: &Args, document: &Value) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Host:     {} {}, macOS {}",
        host.model.as_deref().unwrap_or("unknown model"),
        host.chip.as_deref().unwrap_or("unknown chip"),
        host.macos_version
            .map_or_else(|| "unknown".to_owned(), |v| v.to_string()),
    );
    let _ = writeln!(
        out,
        "Guest:    Linux {}, hafen-init {}, {} CPUs, {} MiB",
        guest.kernel_release, guest.init_version, args.cpus, args.memory_mib
    );
    let _ = writeln!(
        out,
        "Config:   {} samples after {} warm-up rounds; read {} MiB; workload {} packages on {} threads\n",
        args.iterations, args.warmup, args.read_mib, args.packages, args.threads
    );
    let _ = writeln!(
        out,
        "{:<20} {:>3} {:>10} {:>10} {:>10}   (GB/s, or ms per run)",
        "SCENARIO", "N", "MEDIAN", "WORST", "BEST"
    );
    for result in document["results"].as_array().into_iter().flatten() {
        let id = result["scenario"].as_str().unwrap_or("?");
        if result["status"] != "ok" {
            let _ = writeln!(
                out,
                "{id:<20} FAILED: {}",
                result["reason"].as_str().unwrap_or("")
            );
            continue;
        }
        let n = result["samples"].as_array().map_or(0, Vec::len);
        if let Some(rates) = result.get("gb_per_s").filter(|r| !r.is_null()) {
            let value = |key: &str| rates[key].as_f64().unwrap_or(f64::NAN);
            let _ = writeln!(
                out,
                "{id:<20} {n:>3} {:>10.2} {:>10.2} {:>10.2}",
                value("median"),
                value("min"),
                value("max"),
            );
        } else if result.get("phases_median_ms").is_none() {
            let us = |key: &str| result["summary"][key].as_f64().unwrap_or(f64::NAN) / 1e3;
            let _ = writeln!(
                out,
                "{id:<20} {n:>3} {:>10.2} {:>10.2} {:>10.2}   µs per stat",
                us("p50"),
                us("max"),
                us("min"),
            );
        } else {
            let ms = |key: &str| result["summary"][key].as_f64().unwrap_or(f64::NAN) / 1e6;
            let phases = &result["phases_median_ms"];
            let _ = writeln!(
                out,
                "{id:<20} {n:>3} {:>10.0} {:>10.0} {:>10.0}   extract {:.0} / resolve {:.0} / scan {:.0}",
                ms("p50"),
                ms("max"),
                ms("min"),
                phases["extract"].as_f64().unwrap_or(f64::NAN),
                phases["resolve"].as_f64().unwrap_or(f64::NAN),
                phases["scan"].as_f64().unwrap_or(f64::NAN),
            );
        }
    }
    let _ = writeln!(out);
    render_verdicts(&mut out, document);
    out
}

/// The SLO lines under the table.
fn render_verdicts(out: &mut String, document: &Value) {
    use std::fmt::Write as _;
    let cold = document["results"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|r| r["scenario"] == Scenario::ReadCold.id())
        .and_then(|r| r["gb_per_s"]["median"].as_f64());
    if let Some(cold) = cold {
        let verdict = if cold >= SLO_READ_GB_S {
            "met"
        } else {
            "MISSED"
        };
        let _ = writeln!(
            out,
            "SLO read 1 GB ≥ {SLO_READ_GB_S} GB/s: {cold:.2} GB/s (cold guest cache) → {verdict}"
        );
    }
    if let (Some(guest), Some(native)) = (
        median_of(document, Scenario::NpmGuest),
        median_of(document, Scenario::NpmNative),
    ) {
        let ratio = guest / native;
        let verdict = if ratio <= SLO_NPM_RATIO {
            "met"
        } else {
            "MISSED"
        };
        let _ = writeln!(
            out,
            "SLO npm install ≤ {SLO_NPM_RATIO}× native: {ratio:.2}× (medians) → {verdict}"
        );
    }
}

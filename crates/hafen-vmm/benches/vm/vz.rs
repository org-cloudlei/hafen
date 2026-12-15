//! The benchmark on Virtualization.framework: argument parsing, the three scenarios and the
//! result document.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use anyhow::Context as _;
use clap::Parser;
use hafen_core::bench::stats::{Summary, percentile_sorted};
use hafen_core::bench::{self, env};
use hafen_core::host::Host;
use hafen_guest_api::CONTROL_PORT;
use hafen_guest_api::client::{AttemptError, ControlClient, RetryPolicy};
use hafen_vmm::vz::VzHypervisor;
use hafen_vmm::{
    BootConfig, ConsoleOutput, GuestRoot, Hypervisor, KernelCmdline, VirtualMachine, VmConfig,
    VmState, VmmError, VsockStream,
};
use serde_json::{Value, json};

use crate::parse::{self, ConsoleTimes};

/// Engine id of this benchmark in the result document.
const ENGINE: &str = "hafen-vmm";

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum Scenario {
    /// Create a VM, boot it, wait for `Hello` and the first `Ping` over vsock.
    ColdStart,
    /// Resume a paused VM and answer a `Ping` on the connection opened before the pause.
    Resume,
    /// Restore a VM from a saved state file (VM stopped, memory released), resume it, open a
    /// new control connection and answer a `Ping`.
    Restore,
}

impl Scenario {
    const ALL: [Self; 3] = [Self::ColdStart, Self::Resume, Self::Restore];

    fn id(self) -> &'static str {
        match self {
            Self::ColdStart => "vm-cold-start",
            Self::Resume => "vm-resume",
            Self::Restore => "vm-restore",
        }
    }

    /// The v1.0 target from PLAN.md, chapter 4 (definitions: `bench/methodology.md`).
    fn slo(self) -> &'static str {
        match self {
            Self::ColdStart => "≤ 150 ms (cold start to ready)",
            Self::Resume => "≤ 100 ms (wake from sleep)",
            // Deep sleep, reported alongside; the SLO is measured by `vm-resume`.
            Self::Restore => "none (deep sleep)",
        }
    }
}

/// The guest root of the benchmark VMs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum Root {
    /// The read-only erofs image on the first disk (production).
    Erofs,
    /// The test initramfs (the boot before #105).
    Initramfs,
}

impl Args {
    /// The guest root from `--root` and the matching path.
    fn guest_root(&self) -> anyhow::Result<GuestRoot> {
        Ok(match self.root {
            Root::Erofs => GuestRoot::Erofs(
                self.rootfs
                    .clone()
                    .context("--root erofs needs --rootfs or HAFEN_TEST_ROOTFS")?,
            ),
            Root::Initramfs => GuestRoot::Initramfs(
                self.initramfs
                    .clone()
                    .context("--root initramfs needs --initramfs or HAFEN_TEST_INITRAMFS")?,
            ),
        })
    }
}

/// VM cold start and wake benchmark. Run it with `cargo xtask bench-vm`.
#[derive(Debug, Parser)]
#[command(name = "vm-bench")]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent command-line switches"
)]
struct Args {
    /// Guest kernel (uncompressed arm64 Image).
    #[arg(long, env = "HAFEN_TEST_KERNEL")]
    kernel: PathBuf,

    /// What the guest boots from: the erofs root file system image as `/dev/vda`, as `hafend`
    /// boots, or the test initramfs.
    #[arg(long, value_enum, default_value_t = Root::Erofs)]
    root: Root,

    /// Root file system image (`cargo xtask rootfs`), for `--root erofs`.
    #[arg(long, env = "HAFEN_TEST_ROOTFS")]
    rootfs: Option<PathBuf>,

    /// Initramfs with hafen-init as /init, for `--root initramfs`.
    #[arg(long, env = "HAFEN_TEST_INITRAMFS")]
    initramfs: Option<PathBuf>,

    /// Scenarios to run (comma-separated). Default: all.
    #[arg(long = "scenario", short = 's', value_enum, value_delimiter = ',')]
    scenarios: Vec<Scenario>,

    /// Measured iterations per scenario.
    #[arg(long, short = 'n', default_value_t = 30, value_parser = clap::value_parser!(u32).range(1..))]
    iterations: u32,

    /// Unmeasured warm-up iterations before measuring.
    #[arg(long, default_value_t = 5)]
    warmup: u32,

    /// Virtual CPUs.
    #[arg(long, default_value_t = 2)]
    cpus: u32,

    /// Guest memory in MiB.
    #[arg(long, default_value_t = 1024)]
    memory_mib: u64,

    /// Fixed delay between vsock connection attempts while the guest boots, in milliseconds.
    /// 0 uses `RetryPolicy::default()` (1 ms during the first 2 s, then backing off), as
    /// `hafend` does.
    #[arg(long, default_value_t = 0)]
    retry_delay_ms: u64,

    /// How long the VM stays paused (resume) or saved (restore) before each wake, untimed.
    #[arg(long, default_value_t = 100)]
    idle_ms: u64,

    /// Leave out the virtio-rng device (on by default in `VmConfig`).
    #[arg(long)]
    no_entropy: bool,

    /// Leave out the virtio-balloon device (on by default in `VmConfig`).
    #[arg(long)]
    no_balloon: bool,

    /// Boot with only `panic=-1` instead of the production defaults
    /// (`KernelCmdline::guest_defaults`), to measure the defaults against the baseline of #16.
    #[arg(long)]
    bare_cmdline: bool,

    /// Extra kernel command line parameters (`name` or `name=value`, repeatable), e.g. to try
    /// an optimization before changing the default.
    #[arg(long, value_name = "PARAM")]
    append: Vec<String>,

    /// Attach a console and break boot down into kernel and hafen-init phases from its log.
    /// The console costs boot time: use it to see where time goes, not for the headline number.
    #[arg(long)]
    console: bool,

    /// Keep the console logs (with `--console`) instead of deleting them; prints where.
    #[arg(long)]
    keep_logs: bool,

    /// Results file. Default: `~/.hafen/bench/vm-<timestamp>.json`.
    #[arg(long, short = 'o')]
    output: Option<PathBuf>,

    /// Print the result document instead of the table.
    #[arg(long)]
    json: bool,

    /// Passed by `cargo bench`; ignored.
    #[arg(long, hide = true)]
    bench: bool,
}

/// Timings of one iteration: consecutive phases (their sum is the total) and extra values
/// that are not part of the total.
#[derive(Debug)]
struct Iteration {
    start: Instant,
    total: Duration,
    phases: Vec<(&'static str, Duration)>,
}

impl Iteration {
    fn start() -> Self {
        Self {
            start: Instant::now(),
            total: Duration::ZERO,
            phases: Vec::new(),
        }
    }

    /// Ends the current phase: records the time since the previous one under `name`.
    fn lap(&mut self, name: &'static str) {
        let now = self.start.elapsed();
        self.phases.push((name, now.saturating_sub(self.total)));
        self.total = now;
    }

    /// Records a value that is not a phase of the total (an estimate or a guest-side time).
    fn extra(&mut self, name: &'static str, value: Duration) {
        self.phases.push((name, value));
    }
}

/// Measured and warm-up iterations of one scenario, plus scenario-level facts.
#[derive(Debug, Default)]
struct Measured {
    warmup: Vec<Iteration>,
    samples: Vec<Iteration>,
    facts: serde_json::Map<String, Value>,
}

pub(crate) fn main() -> ExitCode {
    let args = Args::parse();
    match run(&args) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("vm-bench: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: &Args) -> anyhow::Result<ExitCode> {
    let scenarios = if args.scenarios.is_empty() {
        Scenario::ALL.to_vec()
    } else {
        args.scenarios.clone()
    };
    let started = SystemTime::now();
    let host = Host::detect();
    let scratch = Scratch::new(args.keep_logs)?;
    let bench = Bench {
        hypervisor: VzHypervisor::new()?,
        args,
        root: args.guest_root()?,
        scratch: &scratch.0,
    };

    // Identify the guest once (kernel release, hafen-init version), untimed.
    let guest = bench.identify().context("first boot failed")?;

    let mut results = Vec::new();
    let mut failed = false;
    for scenario in &scenarios {
        eprintln!(
            "{}: {} warm-up + {} iterations …",
            scenario.id(),
            args.warmup,
            args.iterations
        );
        let result = match bench.measure(*scenario) {
            Ok(measured) => result_ok(*scenario, &measured),
            Err(error) => {
                failed = true;
                eprintln!("{}: failed: {error:#}", scenario.id());
                result_failed(*scenario, &error)
            }
        };
        results.push(result);
    }

    let document = document(args, &bench.root, &scenarios, started, &guest, &results)?;
    let output = match &args.output {
        Some(path) => path.clone(),
        None => std::env::home_dir()
            .context("could not determine the home directory")?
            .join(".hafen/bench")
            .join(format!("vm-{}.json", bench::file_stamp(started))),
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

/// The `hafen-bench` result document (schema v1; `config.vm` and `results[].phases` are this
/// suite's additions).
fn document(
    args: &Args,
    root: &GuestRoot,
    scenarios: &[Scenario],
    started: SystemTime,
    guest: &Guest,
    results: &[Value],
) -> anyhow::Result<Value> {
    Ok(json!({
        "format": bench::FORMAT,
        "schema_version": bench::SCHEMA_VERSION,
        "hafen_version": hafen_core::VERSION,
        "revision": env::revision(),
        "started_at": bench::rfc3339(started),
        "finished_at": bench::rfc3339(SystemTime::now()),
        "host": Host::detect(),
        "environment": env::detect(),
        "config": {
            "suite": "vm",
            "iterations": args.iterations,
            "warmup": args.warmup,
            "order": "sequential",
            "timeout_secs": TIMEOUT.as_secs(),
            "scenarios": scenarios.iter().map(|s| s.id()).collect::<Vec<_>>(),
            "vm": {
                "cpus": args.cpus,
                "memory_mib": args.memory_mib,
                "kernel": args.kernel,
                "kernel_bytes": file_size(&args.kernel),
                "root": root.kind(),
                "root_path": root.path(),
                "root_bytes": file_size(root.path()),
                "cmdline": bench_config(args, root, None)?.boot.cmdline.render()?,
                "console": args.console,
                "entropy": !args.no_entropy,
                "memory_balloon": !args.no_balloon,
                "retry_delay_ms": args.retry_delay_ms,
                "idle_ms": args.idle_ms,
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
    }))
}

/// Upper bound for one boot or wake.
const TIMEOUT: Duration = Duration::from_secs(30);

struct Bench<'a> {
    hypervisor: VzHypervisor,
    args: &'a Args,
    root: GuestRoot,
    scratch: &'a Path,
}

struct Guest {
    kernel_release: String,
    init_version: String,
}

impl Bench<'_> {
    fn config(&self, console: Option<PathBuf>) -> anyhow::Result<VmConfig> {
        bench_config(self.args, &self.root, console)
    }

    /// Console log path for a VM of the given name, if `--console` is on.
    fn console_log(&self, name: &str) -> Option<PathBuf> {
        self.args
            .console
            .then(|| self.scratch.join(format!("console-{name}.log")))
    }

    fn policy(&self) -> RetryPolicy {
        if self.args.retry_delay_ms == 0 {
            RetryPolicy {
                timeout: TIMEOUT,
                ..RetryPolicy::default()
            }
        } else {
            let delay = Duration::from_millis(self.args.retry_delay_ms);
            RetryPolicy {
                timeout: TIMEOUT,
                interval: delay,
                fast_for: TIMEOUT,
                max_interval: delay,
                ..RetryPolicy::default()
            }
        }
    }

    fn identify(&self) -> anyhow::Result<Guest> {
        let vm = self.hypervisor.create_vm(&self.config(None)?)?;
        vm.start()?;
        let mut client = connect(&vm, &self.policy())?;
        let info = client.get_info()?;
        vm.stop()?;
        Ok(Guest {
            kernel_release: info.kernel_release,
            init_version: info.init_version,
        })
    }

    fn measure(&self, scenario: Scenario) -> anyhow::Result<Measured> {
        match scenario {
            Scenario::ColdStart => self.repeat(|i| self.cold_start(i)),
            Scenario::Resume => self.resume(),
            Scenario::Restore => self.restore(),
        }
    }

    /// Runs warm-up and measured iterations of `once` (which gets the iteration number).
    fn repeat(
        &self,
        mut once: impl FnMut(u32) -> anyhow::Result<Iteration>,
    ) -> anyhow::Result<Measured> {
        let mut measured = Measured::default();
        for i in 0..self.args.warmup + self.args.iterations {
            let iteration = once(i).with_context(|| format!("iteration {}", i + 1))?;
            if i < self.args.warmup {
                measured.warmup.push(iteration);
            } else {
                measured.samples.push(iteration);
            }
        }
        Ok(measured)
    }

    /// `vm-cold-start`: create → start → `Hello` → `Ping`.
    fn cold_start(&self, i: u32) -> anyhow::Result<Iteration> {
        let console = self.console_log(&i.to_string());
        let config = self.config(console.clone())?;
        let policy = self.policy();

        let mut it = Iteration::start();
        let vm = self.hypervisor.create_vm(&config)?;
        it.lap("create");
        vm.start()?;
        it.lap("start");
        let mut client = connect(&vm, &policy)?;
        it.lap("hello");
        client.ping()?;
        it.lap("ping");

        // Untimed: the guest's clock, to split host and guest time.
        let info = client.get_info()?;
        let info_at = it.start.elapsed();
        vm.stop()?;
        drop(vm);

        // The guest kernel's clock started `uptime` before GetInfo was answered. /proc/uptime
        // has a resolution of 10 ms (and is truncated), so this is an estimate.
        let uptime = Duration::from_millis(info.uptime_ms);
        if let Some(offset) = info_at.checked_sub(uptime) {
            it.extra("guest_clock_start", offset);
        }
        if let Some(path) = console {
            let log = fs::read_to_string(&path).unwrap_or_default();
            let ConsoleTimes {
                run_init,
                init_listening,
            } = parse::console_times(&log);
            if let Some(run_init) = run_init {
                it.extra("kernel_to_run_init", run_init);
            }
            if let Some(listening) = init_listening {
                it.extra("init_to_listening", listening);
            }
        }
        Ok(it)
    }

    /// `vm-resume`: one VM, paused and resumed repeatedly; the control connection stays open.
    fn resume(&self) -> anyhow::Result<Measured> {
        let vm = self
            .hypervisor
            .create_vm(&self.config(self.console_log("resume"))?)?;
        vm.start()?;
        let mut client = connect(&vm, &self.policy())?;
        client.ping()?;
        let idle = Duration::from_millis(self.args.idle_ms);
        let measured = self.repeat(|_| {
            vm.pause()?;
            thread::sleep(idle);
            let mut it = Iteration::start();
            vm.resume()?;
            it.lap("resume");
            client.ping()?;
            it.lap("ping");
            Ok(it)
        });
        vm.stop()?;
        measured
    }

    /// `vm-restore`: boot once, pause, save the state; then repeatedly restore it into the
    /// stopped VM, resume, connect and ping, and stop the VM again (untimed).
    fn restore(&self) -> anyhow::Result<Measured> {
        let vm = self
            .hypervisor
            .create_vm(&self.config(self.console_log("restore"))?)?;
        vm.start()?;
        let mut client = connect(&vm, &self.policy())?;
        client.ping()?;
        drop(client);
        vm.pause()?;
        let state = self.scratch.join("vm.state");
        let save_started = Instant::now();
        vm.save_state(&state)
            .context("saving the VM state (does the configuration support it?)")?;
        let saved = save_started.elapsed();
        let state_bytes = file_size(&state).unwrap_or(0);
        eprintln!(
            "vm-restore: saved {:.1} MiB of state in {:.1} ms",
            mib(state_bytes),
            ms(saved)
        );
        vm.stop()?;

        let idle = Duration::from_millis(self.args.idle_ms);
        let policy = self.policy();
        let mut measured = self.repeat(|_| {
            thread::sleep(idle);
            let mut it = Iteration::start();
            vm.restore_state(&state)?;
            it.lap("restore");
            vm.resume()?;
            it.lap("resume");
            let mut client = connect(&vm, &policy)?;
            it.lap("hello");
            // The guest may reset the connection after Hello; a reconnect counts as ping time.
            client.call_or_reconnect(&policy, || attempt(&vm), ControlClient::ping)?;
            it.lap("ping");
            drop(client);
            vm.stop()?;
            Ok(it)
        })?;
        let _ = fs::remove_file(&state);
        measured
            .facts
            .insert("state_bytes".into(), json!(state_bytes));
        measured.facts.insert("save_ns".into(), json!(nanos(saved)));
        Ok(measured)
    }
}

/// The configuration of every benchmark VM.
fn bench_config(
    args: &Args,
    root: &GuestRoot,
    console: Option<PathBuf>,
) -> anyhow::Result<VmConfig> {
    let mut boot = BootConfig::new(&args.kernel);
    boot.cmdline = cmdline(args)?;
    let mut config = VmConfig {
        cpus: args.cpus,
        memory_mib: args.memory_mib,
        console: console.map_or(ConsoleOutput::None, ConsoleOutput::File),
        entropy: !args.no_entropy,
        memory_balloon: !args.no_balloon,
        ..VmConfig::new(boot)
    };
    root.apply(&mut config);
    Ok(config)
}

/// Kernel command line of every benchmark VM (before the root parameters): the production defaults, as `hafend` boots. With a
/// console, hafen-init logs every mount (for the breakdown).
fn cmdline(args: &Args) -> anyhow::Result<KernelCmdline> {
    let mut cmdline = if args.bare_cmdline {
        KernelCmdline::new().with("panic", "-1")?
    } else {
        KernelCmdline::guest_defaults()
    };
    if args.console {
        cmdline.push("HAFEN_LOG", "debug")?;
    }
    for param in &args.append {
        match param.split_once('=') {
            Some((name, value)) => cmdline.push(name, value)?,
            None => cmdline.push_flag(param)?,
        };
    }
    Ok(cmdline)
}

/// Opens a control connection, retrying while the guest boots (like `tests/boot.rs`).
fn connect(
    vm: &impl VirtualMachine,
    policy: &RetryPolicy,
) -> anyhow::Result<ControlClient<VsockStream>> {
    ControlClient::connect(policy, || attempt(vm)).context("no control connection")
}

/// One connection attempt: a backend error while the VM runs means the guest does not listen yet.
fn attempt(vm: &impl VirtualMachine) -> Result<VsockStream, AttemptError> {
    match vm.connect_vsock(CONTROL_PORT) {
        Ok(stream) => Ok(stream),
        Err(error @ VmmError::Backend { .. }) if vm.state() == VmState::Running => {
            Err(AttemptError::retry(error))
        }
        Err(error) => Err(AttemptError::fatal(error)),
    }
}

fn nanos(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

#[expect(
    clippy::cast_precision_loss,
    reason = "file sizes stay far below 2^53 bytes"
)]
fn mib(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "nanosecond latencies stay far below 2^53"
)]
fn as_f64(v: u64) -> f64 {
    v as f64
}

fn file_size(path: &Path) -> Option<u64> {
    fs::metadata(path).ok().map(|m| m.len())
}

fn result_ok(scenario: Scenario, measured: &Measured) -> Value {
    let samples: Vec<u64> = measured.samples.iter().map(|i| nanos(i.total)).collect();
    let mut phases: BTreeMap<&str, Vec<u64>> = BTreeMap::new();
    for iteration in &measured.samples {
        for (name, duration) in &iteration.phases {
            phases.entry(name).or_default().push(nanos(*duration));
        }
    }
    let mut result = json!({
        "engine": ENGINE,
        "scenario": scenario.id(),
        "status": "ok",
        "reason": null,
        "unit": "ns",
        "warmup": measured.warmup.iter().map(|i| nanos(i.total)).collect::<Vec<_>>(),
        "summary": Summary::of(&samples),
        "samples": samples,
        "phases": phases,
    });
    if let Some(object) = result.as_object_mut() {
        object.extend(measured.facts.clone());
    }
    result
}

fn result_failed(scenario: Scenario, error: &anyhow::Error) -> Value {
    json!({
        "engine": ENGINE,
        "scenario": scenario.id(),
        "status": "failed",
        "reason": format!("{error:#}"),
        "unit": "ns",
        "warmup": [],
        "samples": [],
        "summary": null,
    })
}

/// Percentile of nanosecond values, in milliseconds.
fn percentile_ms(values: &[u64], p: f64) -> f64 {
    let mut sorted: Vec<f64> = values.iter().map(|&v| as_f64(v)).collect();
    sorted.sort_by(f64::total_cmp);
    percentile_sorted(&sorted, p) / 1e6
}

fn values(v: &Value) -> Vec<u64> {
    v.as_array()
        .map_or_else(Vec::new, |a| a.iter().filter_map(Value::as_u64).collect())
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
        "Guest:    Linux {}, hafen-init {}, root {}, {} CPUs, {} MiB{}",
        guest.kernel_release,
        guest.init_version,
        args.guest_root().map_or("?", |r| r.kind()),
        args.cpus,
        args.memory_mib,
        if args.console { ", console on" } else { "" }
    );
    let _ = writeln!(
        out,
        "Config:   {} iterations after {} warm-up\n",
        args.iterations, args.warmup
    );
    let _ = writeln!(
        out,
        "{:<14} {:>4} {:>10} {:>10} {:>10} {:>10} {:>10}  TARGET",
        "SCENARIO", "N", "P50", "P95", "P99", "MIN", "MAX"
    );
    let results = document["results"].as_array().cloned().unwrap_or_default();
    for (result, scenario) in results.iter().zip(
        document["config"]["scenarios"]
            .as_array()
            .cloned()
            .unwrap_or_default(),
    ) {
        let id = scenario.as_str().unwrap_or("?");
        let slo = Scenario::ALL
            .iter()
            .find(|s| s.id() == id)
            .map_or("", |s| s.slo());
        let samples = values(&result["samples"]);
        if samples.is_empty() {
            let _ = writeln!(
                out,
                "{id:<14} FAILED: {}",
                result["reason"].as_str().unwrap_or("")
            );
            continue;
        }
        let row = |values: &[u64]| {
            format!(
                "{:>4} {:>7.2} ms {:>7.2} ms {:>7.2} ms {:>7.2} ms {:>7.2} ms",
                values.len(),
                percentile_ms(values, 0.50),
                percentile_ms(values, 0.95),
                percentile_ms(values, 0.99),
                percentile_ms(values, 0.0),
                percentile_ms(values, 1.0),
            )
        };
        let _ = writeln!(out, "{id:<14} {}  {slo}", row(&samples));
        if let Some(phases) = result["phases"].as_object() {
            for (name, values_json) in phases {
                let _ = writeln!(out, "  {name:<12} {}", row(&values(values_json)));
            }
        }
    }
    out
}

/// A scratch directory for console logs and the saved state, removed at the end unless kept.
struct Scratch(PathBuf, bool);

impl Scratch {
    fn new(keep: bool) -> anyhow::Result<Self> {
        let dir = std::env::temp_dir().join(format!("hafen-vm-bench-{}", std::process::id()));
        fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
        Ok(Self(dir, keep))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if self.1 {
            eprintln!("Console logs: {}", self.0.display());
        } else {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

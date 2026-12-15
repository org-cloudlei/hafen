//! The network benchmark on Virtualization.framework: one VM with a NAT network device, the
//! published port through `hafen-init`, the transfers and the result document.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpStream};
use std::path::{Path as FsPath, PathBuf};
use std::process::ExitCode;
use std::sync::Barrier;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context as _, bail};
use clap::Parser;
use hafen_core::bench::stats::{Summary, percentile_sorted};
use hafen_core::bench::{self, env};
use hafen_core::host::Host;
use hafen_guest_api::CONTROL_PORT;
use hafen_guest_api::client::{AttemptError, ControlClient, RetryPolicy};
use hafen_guest_api::v1::{PortMapping, PortProtocol};
use hafen_netbench::protocol::{self, Command};
use hafen_vmm::vz::VzHypervisor;
use hafen_vmm::{
    BootConfig, ConsoleOutput, GuestRoot, Hypervisor, KernelCmdline, Network, VirtualMachine,
    VmConfig, VmState, VmmError, VsockStream,
};
use serde_json::{Value, json};

use crate::scenario::{self, Direction, Path, Scenario};

/// Engine id of this benchmark in the result document.
const ENGINE: &str = "hafen-vmm";
/// Upper bound for the boot, the guest's DHCP and one transfer.
const TIMEOUT: Duration = Duration::from_secs(60);
/// Size of the host's reads and writes.
const BUFFER: usize = 1024 * 1024;
/// The v1.0 target from PLAN.md, chapter 4.
const SLO: &str = "≥ 40 Gbit/s published-port throughput (stretch ≥ 60)";

/// Host ↔ guest network throughput benchmark. Run it with `cargo xtask bench-net`.
#[derive(Debug, Parser)]
#[command(name = "net-bench")]
struct Args {
    /// Guest kernel (uncompressed arm64 Image).
    #[arg(long, env = "HAFEN_TEST_KERNEL")]
    kernel: PathBuf,

    /// The network benchmark initramfs (`hafen-netbench` as /init plus `hafen-init`).
    #[arg(long, env = "HAFEN_NETBENCH_INITRAMFS")]
    initramfs: PathBuf,

    /// Paths to measure (comma-separated). Default: all.
    #[arg(long = "path", short = 'p', value_enum, value_delimiter = ',')]
    paths: Vec<Path>,

    /// Directions to measure (comma-separated). Default: both.
    #[arg(long = "direction", short = 'd', value_enum, value_delimiter = ',')]
    directions: Vec<Direction>,

    /// Parallel connections per sample (comma-separated list).
    #[arg(long, value_delimiter = ',', default_values_t = [1, 4],
          value_parser = clap::value_parser!(u32).range(1..=64))]
    streams: Vec<u32>,

    /// MiB transferred per sample (shared by the streams).
    #[arg(long, default_value_t = 1024, value_parser = clap::value_parser!(u64).range(1..))]
    mib: u64,

    /// Measured samples per scenario.
    #[arg(long, short = 'n', default_value_t = 30, value_parser = clap::value_parser!(u32).range(1..))]
    iterations: u32,

    /// Unmeasured rounds before measuring.
    #[arg(long, default_value_t = 3)]
    warmup: u32,

    /// Virtual CPUs.
    #[arg(long, default_value_t = 2)]
    cpus: u32,

    /// Guest memory in MiB.
    #[arg(long, default_value_t = 1024)]
    memory_mib: u64,

    /// Port published through `hafen-init` (DNAT to the guest server's port).
    #[arg(long, default_value_t = 8080)]
    published_port: u16,

    /// Write the guest console (kernel and `hafen-init` log) to this file.
    #[arg(long, value_name = "FILE")]
    console: Option<PathBuf>,

    /// Results file. Default: `~/.hafen/bench/net-<timestamp>.json`.
    #[arg(long, short = 'o')]
    output: Option<PathBuf>,

    /// Print the result document instead of the table.
    #[arg(long)]
    json: bool,

    /// Passed by `cargo bench`; ignored.
    #[arg(long, hide = true)]
    bench: bool,
}

impl Args {
    fn bytes(&self) -> u64 {
        self.mib * 1024 * 1024
    }

    fn scenarios(&self) -> Vec<Scenario> {
        let paths = if self.paths.is_empty() {
            Path::ALL.to_vec()
        } else {
            self.paths.clone()
        };
        let directions = if self.directions.is_empty() {
            Direction::ALL.to_vec()
        } else {
            self.directions.clone()
        };
        scenario::scenarios(&paths, &directions, &self.streams)
    }
}

pub(crate) fn main() -> ExitCode {
    let args = Args::parse();
    match run(&args) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("net-bench: {error:#}");
            ExitCode::FAILURE
        }
    }
}

/// What the benchmark learned about the guest, untimed.
struct Guest {
    kernel_release: String,
    init_version: String,
    address: Ipv4Addr,
    dhcp: Duration,
}

/// Samples of one scenario, or the error that ended it.
#[derive(Default)]
struct Measured {
    warmup: Vec<Duration>,
    samples: Vec<Duration>,
    error: Option<String>,
}

fn run(args: &Args) -> anyhow::Result<ExitCode> {
    let scenarios = args.scenarios();
    let started = SystemTime::now();
    let host = Host::detect();
    // Load average and power state before the VM adds its own load.
    let environment = env::detect();
    let hypervisor = VzHypervisor::new()?;
    let vm = hypervisor.create_vm(&vm_config(args))?;
    vm.start()?;
    let booted = Instant::now();

    let policy = RetryPolicy {
        timeout: TIMEOUT,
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
    let address = guest_address(&vm).context("the guest has no network address")?;
    let guest = Guest {
        kernel_release: info.kernel_release,
        init_version: info.init_version,
        address,
        dhcp: booted.elapsed(),
    };
    control
        .add_port_mappings(vec![PortMapping {
            protocol: PortProtocol::Tcp.into(),
            published_port: u32::from(args.published_port),
            target_address: address.to_string(),
            target_port: u32::from(protocol::PORT),
            owner: "bench".into(),
        }])
        .context("publishing the benchmark port")?;
    eprintln!(
        "guest {address}: port {} → {address}:{} (DNAT), {} scenarios × ({} warm-up + {} samples) × {} MiB",
        args.published_port,
        protocol::PORT,
        scenarios.len(),
        args.warmup,
        args.iterations,
        args.mib,
    );

    let bench = Bench {
        vm: &vm,
        address,
        published_port: args.published_port,
        bytes: args.bytes(),
    };
    let measured = measure(&bench, &scenarios, args);
    let _ = vm.stop();

    let results: Vec<Value> = scenarios
        .iter()
        .map(|s| result(*s, &measured[s], args.bytes()))
        .collect();
    let failed = measured.values().any(|m| m.error.is_some());
    let document = document(args, &scenarios, started, &environment, &guest, &results);
    let output = match &args.output {
        Some(path) => path.clone(),
        None => std::env::home_dir()
            .context("could not determine the home directory")?
            .join(".hafen/bench")
            .join(format!("net-{}.json", bench::file_stamp(started))),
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

/// Runs warm-up and measured rounds, interleaved: each round runs every scenario once, starting
/// one further each round. The first failure ends a scenario; the others keep running.
fn measure<V: VirtualMachine>(
    bench: &Bench<'_, V>,
    scenarios: &[Scenario],
    args: &Args,
) -> BTreeMap<Scenario, Measured> {
    let mut measured: BTreeMap<Scenario, Measured> = scenarios
        .iter()
        .map(|s| (*s, Measured::default()))
        .collect();
    let rounds = args.warmup + args.iterations;
    for round in 0..rounds {
        for scenario in scenario::round_order(scenarios, round as usize) {
            let entry = measured.entry(scenario).or_default();
            if entry.error.is_some() {
                continue;
            }
            match bench.transfer(scenario) {
                Ok(elapsed) if round < args.warmup => entry.warmup.push(elapsed),
                Ok(elapsed) => entry.samples.push(elapsed),
                Err(error) => {
                    eprintln!("{scenario}: failed: {error:#}");
                    entry.error = Some(format!("round {}: {error:#}", round + 1));
                }
            }
        }
        eprintln!("round {}/{rounds} done", round + 1);
    }
    measured
}

fn vm_config(args: &Args) -> VmConfig {
    let mut boot = BootConfig::new(&args.kernel);
    boot.cmdline = KernelCmdline::guest_defaults();
    let mut config = VmConfig {
        cpus: args.cpus,
        memory_mib: args.memory_mib,
        console: args
            .console
            .clone()
            .map_or(ConsoleOutput::None, ConsoleOutput::File),
        network: Network::Nat { mac: None },
        ..VmConfig::new(boot)
    };
    GuestRoot::Initramfs(args.initramfs.clone()).apply(&mut config);
    config
}

/// Asks the guest server for its address; it answers once DHCP is done.
fn guest_address(vm: &impl VirtualMachine) -> anyhow::Result<Ipv4Addr> {
    let deadline = Instant::now() + TIMEOUT;
    let stream = loop {
        match vm.connect_vsock(u32::from(protocol::PORT)) {
            Ok(stream) => break stream,
            Err(error) if Instant::now() > deadline => {
                return Err(error).context("hafen-netbench does not listen on vsock");
            }
            Err(_) => thread::sleep(Duration::from_millis(5)),
        }
    };
    stream.set_read_timeout(Some(TIMEOUT))?;
    let mut stream = stream;
    stream.write_all(&Command::Info.encode())?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line)?;
    protocol::parse_info_reply(&line).map_err(anyhow::Error::msg)
}

struct Bench<'a, V> {
    vm: &'a V,
    address: Ipv4Addr,
    published_port: u16,
    bytes: u64,
}

/// A connection to the guest server over one of the paths.
enum Connection {
    Tcp(TcpStream),
    Vsock(VsockStream),
}

impl Connection {
    fn stream(&mut self) -> &mut dyn ReadWrite {
        match self {
            Self::Tcp(stream) => stream,
            Self::Vsock(stream) => stream,
        }
    }
}

trait ReadWrite: Read + Write {}
impl<T: Read + Write> ReadWrite for T {}

impl<V: VirtualMachine> Bench<'_, V> {
    fn connect(&self, path: Path) -> anyhow::Result<Connection> {
        Ok(match path {
            Path::Dnat | Path::Direct => {
                let port = if path == Path::Dnat {
                    self.published_port
                } else {
                    protocol::PORT
                };
                let address = SocketAddrV4::new(self.address, port).into();
                let stream = TcpStream::connect_timeout(&address, TIMEOUT)
                    .with_context(|| format!("TCP connect to {address}"))?;
                stream.set_read_timeout(Some(TIMEOUT))?;
                stream.set_write_timeout(Some(TIMEOUT))?;
                Connection::Tcp(stream)
            }
            Path::Vsock => {
                let stream = self.vm.connect_vsock(u32::from(protocol::PORT))?;
                stream.set_read_timeout(Some(TIMEOUT))?;
                stream.set_write_timeout(Some(TIMEOUT))?;
                Connection::Vsock(stream)
            }
        })
    }

    /// One sample: opens the connections (untimed), then times from the moment all streams are
    /// released until every stream has finished: for host → guest, until the guest confirmed
    /// that it received every byte.
    fn transfer(&self, scenario: Scenario) -> anyhow::Result<Duration> {
        let shares = scenario::split(self.bytes, scenario.streams);
        let mut connections = shares
            .iter()
            .map(|_| self.connect(scenario.path))
            .collect::<anyhow::Result<Vec<_>>>()?;
        let barrier = Barrier::new(connections.len() + 1);
        let (elapsed, results) = thread::scope(|scope| {
            let workers: Vec<_> = connections
                .iter_mut()
                .zip(&shares)
                .map(|(connection, &bytes)| {
                    let barrier = &barrier;
                    scope.spawn(move || {
                        barrier.wait();
                        stream_once(connection.stream(), scenario.direction, bytes)
                    })
                })
                .collect();
            barrier.wait();
            let start = Instant::now();
            let results: Vec<_> = workers
                .into_iter()
                .map(|w| {
                    w.join()
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("worker panicked")))
                })
                .collect();
            (start.elapsed(), results)
        });
        for result in results {
            result?;
        }
        Ok(elapsed)
    }
}

/// Sends or receives `bytes` on one connection.
fn stream_once(stream: &mut dyn ReadWrite, direction: Direction, bytes: u64) -> anyhow::Result<()> {
    match direction {
        Direction::H2g => {
            stream.write_all(&Command::Sink(bytes).encode())?;
            let buffer = vec![0x5a; BUFFER];
            let mut left = bytes;
            while left > 0 {
                let chunk = usize::try_from(left).map_or(BUFFER, |left| left.min(BUFFER));
                stream.write_all(&buffer[..chunk])?;
                left -= chunk as u64;
            }
            let mut count = [0; 8];
            stream
                .read_exact(&mut count)
                .context("no confirmation from the guest")?;
            let received = u64::from_be_bytes(count);
            if received != bytes {
                bail!("the guest received {received} of {bytes} bytes");
            }
        }
        Direction::G2h => {
            stream.write_all(&Command::Source(bytes).encode())?;
            let mut buffer = vec![0; BUFFER];
            let mut left = bytes;
            while left > 0 {
                let chunk = usize::try_from(left).map_or(BUFFER, |left| left.min(BUFFER));
                let n = stream.read(&mut buffer[..chunk])?;
                if n == 0 {
                    bail!("the guest closed the stream {left} bytes early");
                }
                left -= n as u64;
            }
        }
    }
    Ok(())
}

fn nanos(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

/// Throughput percentiles (Gbit/s) of samples that each moved `bytes`.
fn rates(samples: &[Duration], bytes: u64) -> Value {
    if samples.is_empty() {
        return Value::Null;
    }
    let mut rates: Vec<f64> = samples
        .iter()
        .map(|d| scenario::gbit_per_s(bytes, *d))
        .collect();
    rates.sort_by(f64::total_cmp);
    json!({
        "median": percentile_sorted(&rates, 0.50),
        "p5": percentile_sorted(&rates, 0.05),
        "p95": percentile_sorted(&rates, 0.95),
        "min": rates[0],
        "max": rates[rates.len() - 1],
    })
}

fn result(scenario: Scenario, measured: &Measured, bytes: u64) -> Value {
    let samples: Vec<u64> = measured.samples.iter().map(|d| nanos(*d)).collect();
    let (status, reason, samples, summary) = match &measured.error {
        // A partial sample would bias the statistics (methodology.md).
        Some(error) => ("failed", Some(error.clone()), Vec::new(), None),
        None => ("ok", None, samples.clone(), Summary::of(&samples)),
    };
    json!({
        "engine": ENGINE,
        "scenario": scenario.to_string(),
        "status": status,
        "reason": reason,
        "unit": "ns",
        "warmup": measured.warmup.iter().map(|d| nanos(*d)).collect::<Vec<_>>(),
        "summary": summary,
        "samples": samples,
        "bytes": bytes,
        "streams": scenario.streams,
        "gbit_per_s": if status == "ok" { rates(&measured.samples, bytes) } else { Value::Null },
    })
}

fn file_size(path: &FsPath) -> Option<u64> {
    fs::metadata(path).ok().map(|m| m.len())
}

/// The `hafen-bench` result document (schema v1; `config.net`, `results[].bytes`, `.streams`
/// and `.gbit_per_s` are this suite's additions).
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
            "suite": "net",
            "iterations": args.iterations,
            "warmup": args.warmup,
            "order": "interleaved",
            "timeout_secs": TIMEOUT.as_secs(),
            "scenarios": scenarios.iter().map(ToString::to_string).collect::<Vec<_>>(),
            "net": {
                "bytes_per_sample": args.bytes(),
                "network": "nat",
                "guest_address": guest.address,
                "published_port": args.published_port,
                "server_port": protocol::PORT,
                "boot_to_address_ms": guest.dhcp.as_millis(),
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
        "Guest:    Linux {}, hafen-init {}, {} CPUs, {} MiB, {} (VZ NAT)",
        guest.kernel_release, guest.init_version, args.cpus, args.memory_mib, guest.address
    );
    let _ = writeln!(
        out,
        "Config:   {} samples of {} MiB after {} warm-up rounds, interleaved",
        args.iterations, args.mib, args.warmup
    );
    let _ = writeln!(out, "Target:   {SLO}\n");
    let _ = writeln!(
        out,
        "{:<22} {:>4} {:>10} {:>10} {:>10} {:>10}   (Gbit/s)",
        "SCENARIO", "N", "MEDIAN", "P5", "MIN", "MAX"
    );
    for result in document["results"].as_array().into_iter().flatten() {
        let id = result["scenario"].as_str().unwrap_or("?");
        let rates = &result["gbit_per_s"];
        if rates.is_null() {
            let _ = writeln!(
                out,
                "{id:<22} FAILED: {}",
                result["reason"].as_str().unwrap_or("")
            );
            continue;
        }
        let value = |key: &str| rates[key].as_f64().unwrap_or(f64::NAN);
        let _ = writeln!(
            out,
            "{id:<22} {:>4} {:>10.2} {:>10.2} {:>10.2} {:>10.2}",
            result["samples"].as_array().map_or(0, Vec::len),
            value("median"),
            value("p5"),
            value("min"),
            value("max"),
        );
    }
    out
}

//! `hafen`: the command line for everything the Docker CLI does not cover.

mod bench;
mod data_disk;

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::Context as _;
use clap::{Parser, Subcommand};
use hafen_client::Client;
use hafen_client::v1::{GetInfoRequest, GetInfoResponse, VmState};
use hafen_core::host::Host;
use hafen_core::paths;
use serde::Serialize;

use crate::data_disk::{DataDiskCheck, DataDiskReport, ServiceReport};

#[derive(Debug, Parser)]
#[command(
    name = "hafen",
    version,
    about = "Containers and Kubernetes on the Mac"
)]
struct Cli {
    /// Print output as JSON (for scripts and integrations).
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Show the CLI version.
    Version,
    /// Check whether this system can run Hafen, and the data disk.
    Doctor,
    /// Show whether the daemon and its VM are running.
    Status,
    /// Benchmark container engines such as Docker Desktop or `OrbStack` through their Docker API.
    ///
    /// Exit codes: 0 success, 1 a scenario failed, 2 usage error, 3 a requested engine is not
    /// available or no engine is reachable. `hafen bench compare` compares two runs with the
    /// statistical regression gate.
    Bench(Box<bench::BenchArgs>),
}

#[derive(Debug, Serialize)]
struct DoctorReport {
    host: Host,
    supported: bool,
    problem: Option<String>,
    /// The data disk on the host (`~/.hafen/vm/data.img`).
    data_disk: DataDiskCheck,
    /// Why the running daemon could not use the data disk.
    data_disk_daemon_error: Option<String>,
}

#[derive(Debug, Serialize)]
struct StatusReport {
    running: bool,
    socket: String,
    docker_socket: Option<String>,
    daemon_version: Option<String>,
    vm_running: Option<bool>,
    /// `disabled`, `starting`, `running`, `stopping`, `stopped` or `failed`.
    vm_state: Option<&'static str>,
    /// Why the VM failed.
    vm_error: Option<String>,
    /// CPUs and memory the daemon gives the VM; unknown from older daemons and without a VM.
    vm_cpus: Option<u32>,
    vm_memory_bytes: Option<u64>,
    /// Version of containerd in the guest, if it answered.
    containerd_version: Option<String>,
    /// Why containerd did not answer while the VM runs.
    containerd_error: Option<String>,
    /// containerd's supervision in the guest, while the VM runs.
    containerd: Option<ServiceReport>,
    /// The persistent data disk (the guest's `/var/lib`).
    data_disk: Option<DataDiskReport>,
    error: Option<String>,
}

/// The VM state name of a `GetInfo` answer. Daemons that predate `vm_state` only report
/// `vm_running`.
fn vm_state_name(info: &GetInfoResponse) -> &'static str {
    match info.vm_state() {
        VmState::Unspecified if info.vm_running => "running",
        VmState::Unspecified | VmState::Stopped => "stopped",
        VmState::Disabled => "disabled",
        VmState::Starting => "starting",
        VmState::Running => "running",
        VmState::Stopping => "stopping",
        VmState::Failed => "failed",
    }
}

fn main() -> anyhow::Result<ExitCode> {
    let cli = Cli::parse();
    match cli.command {
        Command::Version => {
            if cli.json {
                println!("{}", serde_json::json!({ "version": hafen_core::VERSION }));
            } else {
                println!("hafen {}", hafen_core::VERSION);
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Doctor => doctor(cli.json),
        Command::Status => status(cli.json),
        Command::Bench(args) => bench::run(&args, cli.json),
    }
}

/// The data disk and its template where `hafend` looks by default (or `HAFEN_DATA_DISK` and
/// `HAFEN_DATA_TEMPLATE`, as for `hafend`).
fn data_disk_paths() -> Option<(PathBuf, PathBuf)> {
    let env_or = |name: &str, default: fn() -> Option<PathBuf>| {
        std::env::var_os(name)
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .or_else(default)
    };
    Some((
        env_or("HAFEN_DATA_DISK", paths::data_disk_path)?,
        env_or("HAFEN_DATA_TEMPLATE", paths::data_template_path)?,
    ))
}

/// The daemon's `GetInfo`, if it runs.
fn get_info(timeout: Duration) -> anyhow::Result<GetInfoResponse> {
    let socket = paths::socket_path().context("could not determine the home directory")?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        tokio::time::timeout(timeout, async {
            let client = Client::connect(&socket).await?;
            let info = client.system().get_info(GetInfoRequest {}).await?;
            anyhow::Ok(info.into_inner())
        })
        .await
        .context("hafend did not answer in time")?
    })
}

fn doctor(json: bool) -> anyhow::Result<ExitCode> {
    let host = Host::detect();
    let problem = host.check_supported().err().map(|e| e.to_string());
    let (image, template) = data_disk_paths().context("could not determine the home directory")?;
    let data_disk = DataDiskCheck::run(&image, &template);
    // A running daemon knows whether the guest could mount the disk.
    let data_disk_daemon_error = get_info(Duration::from_secs(5))
        .ok()
        .and_then(|info| info.data_disk)
        .map(|disk| DataDiskReport::from_api(&disk))
        .filter(|disk| disk.state == "failed")
        .map(|disk| disk.error.unwrap_or_else(|| "failed".to_owned()));
    let report = DoctorReport {
        supported: problem.is_none(),
        host,
        problem,
        data_disk,
        data_disk_daemon_error,
    };
    // A missing template only means Hafen is not installed yet; a broken disk needs the user.
    let healthy = report.supported
        && report.data_disk.state != "broken"
        && report.data_disk_daemon_error.is_none();
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        let version = report
            .host
            .macos_version
            .map_or_else(|| "unknown".to_owned(), |v| v.to_string());
        println!(
            "System:  {} {} ({})",
            report.host.os, version, report.host.arch
        );
        match &report.problem {
            None => println!("Result:  ✅ supported"),
            Some(p) => println!("Result:  ❌ {p}"),
        }
        println!("Data:    {}", report.data_disk.line(&image));
        if let Some(error) = &report.data_disk_daemon_error {
            println!("         ❌ hafend: {error}");
        }
    }
    Ok(exit_code(healthy))
}

fn status(json: bool) -> anyhow::Result<ExitCode> {
    let socket = paths::socket_path().context("could not determine the home directory")?;
    let report = match get_info(Duration::from_secs(10)) {
        Ok(info) => StatusReport {
            running: true,
            socket: socket.display().to_string(),
            vm_state: Some(vm_state_name(&info)),
            docker_socket: Some(info.docker_socket).filter(|path| !path.is_empty()),
            vm_error: Some(info.vm_error).filter(|e| !e.is_empty()),
            vm_cpus: Some(info.vm_cpus).filter(|&n| n > 0),
            vm_memory_bytes: Some(info.vm_memory_bytes).filter(|&n| n > 0),
            containerd_version: Some(info.containerd_version).filter(|v| !v.is_empty()),
            containerd_error: Some(info.containerd_error).filter(|e| !e.is_empty()),
            containerd: info.containerd.as_ref().map(ServiceReport::from_api),
            data_disk: info.data_disk.as_ref().map(DataDiskReport::from_api),
            daemon_version: Some(info.version),
            vm_running: Some(info.vm_running),
            error: None,
        },
        Err(e) => StatusReport {
            running: false,
            socket: socket.display().to_string(),
            daemon_version: None,
            docker_socket: None,
            vm_running: None,
            vm_state: None,
            vm_error: None,
            vm_cpus: None,
            vm_memory_bytes: None,
            containerd_version: None,
            containerd_error: None,
            containerd: None,
            data_disk: None,
            error: Some(format!("{e:#}")),
        },
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else if let Some(version) = &report.daemon_version {
        println!("hafend:  ✅ running (version {version})");
        if let Some(path) = &report.docker_socket {
            println!("Docker:  unix://{path}");
        }
        let vm = report.vm_state.unwrap_or("unknown");
        let size = match (report.vm_cpus, report.vm_memory_bytes) {
            (Some(cpus), Some(bytes)) => format!(" ({cpus} CPUs, {} MiB)", bytes >> 20),
            _ => String::new(),
        };
        match &report.vm_error {
            Some(error) => println!("VM:      ❌ {vm}{size}: {error}"),
            None => println!("VM:      {vm}{size}"),
        }
        let supervision = report.containerd.as_ref().and_then(ServiceReport::suffix);
        match (&report.containerd_version, &report.containerd_error) {
            (Some(version), _) => match supervision {
                Some(supervision) => println!("containerd: {version} ({supervision})"),
                None => println!("containerd: {version}"),
            },
            (None, Some(error)) => println!("containerd: ❌ {error}"),
            (None, None) => {}
        }
        if let Some(disk) = &report.data_disk {
            println!("Data:    {}", disk.line());
        }
    } else {
        println!("hafend:  ❌ not running ({})", report.socket);
    }
    Ok(exit_code(report.running))
}

fn exit_code(ok: bool) -> ExitCode {
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(vm_running: bool, vm_state: VmState) -> GetInfoResponse {
        GetInfoResponse {
            vm_running,
            vm_state: vm_state.into(),
            ..GetInfoResponse::default()
        }
    }

    #[test]
    fn vm_state_names() {
        assert_eq!(vm_state_name(&info(true, VmState::Running)), "running");
        assert_eq!(vm_state_name(&info(false, VmState::Starting)), "starting");
        assert_eq!(vm_state_name(&info(false, VmState::Failed)), "failed");
        assert_eq!(vm_state_name(&info(false, VmState::Disabled)), "disabled");
    }

    #[test]
    fn old_daemons_only_report_vm_running() {
        assert_eq!(vm_state_name(&info(true, VmState::Unspecified)), "running");
        assert_eq!(vm_state_name(&info(false, VmState::Unspecified)), "stopped");
    }
}

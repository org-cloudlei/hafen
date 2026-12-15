//! `hafen`: the command line for everything the Docker CLI does not cover.

mod bench;

use std::process::ExitCode;

use anyhow::Context as _;
use clap::{Parser, Subcommand};
use hafen_client::Client;
use hafen_client::v1::{GetInfoRequest, GetInfoResponse, VmState};
use hafen_core::host::Host;
use hafen_core::paths;
use serde::Serialize;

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
    /// Check whether this system can run Hafen.
    Doctor,
    /// Show whether the daemon and its VM are running.
    Status,
    /// Benchmark container engines such as Docker Desktop or `OrbStack` through their Docker API.
    ///
    /// Exit codes: 0 success, 1 a scenario failed, 2 usage error, 3 a requested engine is not
    /// available or no engine is reachable. `hafen bench compare` compares two runs with the
    /// statistical regression gate.
    Bench(bench::BenchArgs),
}

#[derive(Debug, Serialize)]
struct DoctorReport {
    host: Host,
    supported: bool,
    problem: Option<String>,
}

#[derive(Debug, Serialize)]
struct StatusReport {
    running: bool,
    socket: String,
    daemon_version: Option<String>,
    vm_running: Option<bool>,
    /// `disabled`, `starting`, `running`, `stopping`, `stopped` or `failed`.
    vm_state: Option<&'static str>,
    /// Why the VM failed.
    vm_error: Option<String>,
    /// Version of containerd in the guest, if it answered.
    containerd_version: Option<String>,
    /// Why containerd did not answer while the VM runs.
    containerd_error: Option<String>,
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

fn doctor(json: bool) -> anyhow::Result<ExitCode> {
    let host = Host::detect();
    let problem = host.check_supported().err().map(|e| e.to_string());
    let report = DoctorReport {
        supported: problem.is_none(),
        host,
        problem,
    };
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
    }
    Ok(exit_code(report.supported))
}

fn status(json: bool) -> anyhow::Result<ExitCode> {
    let socket = paths::socket_path().context("could not determine the home directory")?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let info = runtime.block_on(async {
        let client = Client::connect(&socket).await?;
        let info = client.system().get_info(GetInfoRequest {}).await?;
        anyhow::Ok(info.into_inner())
    });
    let report = match info {
        Ok(info) => StatusReport {
            running: true,
            socket: socket.display().to_string(),
            vm_state: Some(vm_state_name(&info)),
            vm_error: Some(info.vm_error).filter(|e| !e.is_empty()),
            containerd_version: Some(info.containerd_version).filter(|v| !v.is_empty()),
            containerd_error: Some(info.containerd_error).filter(|e| !e.is_empty()),
            daemon_version: Some(info.version),
            vm_running: Some(info.vm_running),
            error: None,
        },
        Err(e) => StatusReport {
            running: false,
            socket: socket.display().to_string(),
            daemon_version: None,
            vm_running: None,
            vm_state: None,
            vm_error: None,
            containerd_version: None,
            containerd_error: None,
            error: Some(format!("{e:#}")),
        },
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else if let Some(version) = &report.daemon_version {
        println!("hafend:  ✅ running (version {version})");
        let vm = report.vm_state.unwrap_or("unknown");
        match &report.vm_error {
            Some(error) => println!("VM:      ❌ {vm}: {error}"),
            None => println!("VM:      {vm}"),
        }
        match (&report.containerd_version, &report.containerd_error) {
            (Some(version), _) => println!("containerd: {version}"),
            (None, Some(error)) => println!("containerd: ❌ {error}"),
            (None, None) => {}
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

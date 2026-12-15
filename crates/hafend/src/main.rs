//! `hafend`: the Hafen daemon.
//!
//! Checks the host, boots the guest VM ([`vm`]), serves the gRPC API (`hafen.v1`) and the Docker
//! Engine API ([`hafen_api_docker`]) on one Unix socket each, and on SIGINT/SIGTERM shuts the VM
//! down in order before it exits. Both APIs keep answering until the VM has stopped.

mod vm;

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, bail};
use clap::Parser;
use hafen_api::v1::system_service_server::{SystemService, SystemServiceServer};
use hafen_api::v1::{GetInfoRequest, GetInfoResponse, VmState};
use hafen_api_docker::{Api as DockerApi, Engine as DockerEngine, SystemState};
use hafen_core::host::Host;
use hafen_core::paths;
use hafen_vmm::{BootConfig, ConsoleOutput, GuestRoot, KernelCmdline, VmConfig};
use tokio::net::{UnixListener, UnixStream};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;
use tokio_stream::wrappers::UnixListenerStream;
use tonic::{Request, Response, Status};
use tracing_subscriber::EnvFilter;

use crate::vm::{Phase, VmStatus};

/// How long the guest may take from `start` until `hafen-init` answers.
const BOOT_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Parser)]
#[command(name = "hafend", version, about = "The Hafen daemon")]
struct Args {
    /// Log filter, e.g. `info` or `hafend=debug,hafen_core=trace`.
    #[arg(long, env = "HAFEN_LOG", default_value = "info")]
    log: String,

    /// Path of the gRPC socket [default: ~/.hafen/run/hafend.sock].
    #[arg(long, env = paths::SOCKET_ENV)]
    socket: Option<PathBuf>,

    /// Path of the Docker Engine API socket [default: ~/.hafen/run/docker.sock].
    #[arg(long, env = paths::DOCKER_SOCKET_ENV)]
    docker_socket: Option<PathBuf>,

    /// Run without a guest VM (only the API; for tests and development).
    #[arg(long)]
    no_vm: bool,

    /// Guest kernel, an uncompressed arm64 `Image` [default: ~/.hafen/vm/Image].
    #[arg(long, env = "HAFEN_KERNEL", conflicts_with = "no_vm")]
    kernel: Option<PathBuf>,

    /// Guest root file system, the read-only erofs image from `cargo xtask rootfs`
    /// [default: ~/.hafen/vm/rootfs.erofs].
    #[arg(long, env = "HAFEN_ROOTFS", conflicts_with = "no_vm")]
    rootfs: Option<PathBuf>,

    /// Boot this initramfs with `hafen-init` as `/init` instead of the root file system (for
    /// development: `cargo xtask initramfs`).
    #[arg(long, env = "HAFEN_INITRAMFS", conflicts_with_all = ["no_vm", "rootfs"])]
    initramfs: Option<PathBuf>,

    /// File the guest console is written to; truncated on every start
    /// [default: ~/.hafen/vm/console.log].
    #[arg(long, env = "HAFEN_CONSOLE_LOG", conflicts_with = "no_vm")]
    console_log: Option<PathBuf>,

    /// Seconds the guest gets to shut down in order before the VM is stopped hard.
    #[arg(long, value_name = "SECONDS", default_value_t = 15)]
    stop_timeout: u64,
}

/// Files the VM boots from.
#[derive(Debug, Clone)]
struct VmFiles {
    kernel: PathBuf,
    root: GuestRoot,
    console_log: PathBuf,
}

impl VmFiles {
    /// Paths from the arguments, defaults under `~/.hafen/vm`.
    fn from_args(args: &Args) -> anyhow::Result<Self> {
        let or_default = |path: &Option<PathBuf>, default: fn() -> Option<PathBuf>| {
            path.clone()
                .or_else(default)
                .context("could not determine the home directory")
        };
        let root = match &args.initramfs {
            Some(initramfs) => GuestRoot::Initramfs(initramfs.clone()),
            None => GuestRoot::Erofs(or_default(&args.rootfs, paths::rootfs_path)?),
        };
        Ok(Self {
            kernel: or_default(&args.kernel, paths::kernel_path)?,
            root,
            console_log: or_default(&args.console_log, paths::console_log_path)?,
        })
    }
}

#[derive(Debug)]
struct System {
    vm: watch::Receiver<VmStatus>,
}

/// The API's view of a VM status: `(vm_running, vm_state, vm_error)`.
fn api_vm_state(status: &VmStatus) -> (bool, VmState, String) {
    let state = match status.phase {
        Phase::Disabled => VmState::Disabled,
        Phase::Starting => VmState::Starting,
        Phase::Running => VmState::Running,
        Phase::Stopping => VmState::Stopping,
        Phase::Stopped => VmState::Stopped,
        Phase::Failed => VmState::Failed,
    };
    (
        status.phase == Phase::Running,
        state,
        status.error.clone().unwrap_or_default(),
    )
}

#[tonic::async_trait]
impl SystemService for System {
    async fn get_info(
        &self,
        _request: Request<GetInfoRequest>,
    ) -> Result<Response<GetInfoResponse>, Status> {
        let (vm_running, vm_state, vm_error) = api_vm_state(&self.vm.borrow());
        Ok(Response::new(GetInfoResponse {
            version: hafen_core::VERSION.to_owned(),
            vm_running,
            vm_state: vm_state.into(),
            vm_error,
        }))
    }
}

/// The daemon as the Docker API sees it.
#[derive(Debug)]
struct Docker {
    vm: watch::Receiver<VmStatus>,
    /// CPUs and memory (bytes) of the VM; zero without one.
    resources: (u32, u64),
}

impl DockerEngine for Docker {
    fn system(&self) -> SystemState {
        let status = self.vm.borrow();
        SystemState {
            vm_state: status.phase.to_string(),
            vm_error: status.error.clone(),
            kernel_version: status.kernel_release.clone(),
            cpus: self.resources.0,
            memory_bytes: self.resources.1,
        }
    }
}

/// Environment variable of the macOS allocator that makes it return freed pages to the system
/// right away instead of keeping them dirty for reuse.
const MALLOC_SPACE_EFFICIENT: &str = "MallocSpaceEfficient";

fn main() -> anyhow::Result<()> {
    let reexec_error = use_space_efficient_malloc();
    // One thread is enough while the daemon only coordinates. Target: ≤ 15 MB RAM when idle.
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("cannot start the tokio runtime")?
        .block_on(run(reexec_error))
}

/// Starts `hafend` again (same process, same arguments) with [`MALLOC_SPACE_EFFICIENT`] set,
/// unless it is set already; the allocator only reads it at process start.
///
/// Creating a Virtualization.framework VM allocates and frees a few MB inside the framework (it
/// reads the disk image to probe its format, among others). The default allocator keeps those
/// pages dirty, so they stay in the daemon's footprint (about 10 MB idle instead of 3.5 MB, see
/// `bench/memory.md`). The daemon allocates little after the boot, so the slower reuse costs
/// nothing measurable. `MallocSpaceEfficient=0` turns it off.
///
/// Returns only if `exec` failed (or was not needed), with the error to log.
fn use_space_efficient_malloc() -> Option<std::io::Error> {
    use std::os::unix::process::CommandExt as _;

    if !cfg!(target_os = "macos") || std::env::var_os(MALLOC_SPACE_EFFICIENT).is_some() {
        return None;
    }
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(error) => return Some(error),
    };
    let mut args = std::env::args_os();
    let mut command = std::process::Command::new(exe);
    if let Some(arg0) = args.next() {
        command.arg0(arg0);
    }
    Some(command.args(args).env(MALLOC_SPACE_EFFICIENT, "1").exec())
}

async fn run(reexec_error: Option<std::io::Error>) -> anyhow::Result<()> {
    let args = Args::parse();
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_new(&args.log).context("invalid log filter")?)
        .init();
    if let Some(error) = reexec_error {
        tracing::warn!(%error, "could not restart with {MALLOC_SPACE_EFFICIENT}=1; idle memory is higher");
    }

    let host = Host::detect();
    host.check_supported()
        .context("this system is not supported")?;

    let home = || anyhow::anyhow!("could not determine the home directory");
    let socket = args
        .socket
        .clone()
        .or_else(paths::socket_path)
        .ok_or_else(home)?;
    let docker_socket = args
        .docker_socket
        .clone()
        .or_else(paths::docker_socket_path)
        .ok_or_else(home)?;
    let vm_files = if args.no_vm {
        None
    } else {
        Some(VmFiles::from_args(&args)?)
    };
    let listener = bind(&socket).await?;
    let docker_listener = match bind(&docker_socket).await {
        Ok(listener) => listener,
        Err(error) => {
            remove_socket(&socket);
            return Err(error);
        }
    };
    tracing::info!(
        version = hafen_core::VERSION,
        ?host,
        socket = %socket.display(),
        docker_socket = %docker_socket.display(),
        "hafend started"
    );

    let (vm_status, vm_status_rx) = watch::channel(VmStatus::disabled());
    let docker = DockerApi::new(
        host,
        Docker {
            vm: vm_status_rx.clone(),
            resources: vm_files.as_ref().map_or((0, 0), |files| {
                let config = vm_config(files);
                (config.cpus, config.memory_bytes())
            }),
        },
    );
    let supervisor = vm_files.map(|files| {
        let timeouts = vm::Timeouts {
            boot: BOOT_TIMEOUT,
            stop: Duration::from_secs(args.stop_timeout),
        };
        vm::spawn(move || create_vm(&files), vm_status, timeouts)
    });

    // The APIs keep answering while the VM shuts down, so clients see `stopping`.
    let (stopped, stopped_rx) = watch::channel(false);
    let shutdown = async move {
        shutdown_signal().await;
        tracing::info!("shutting down");
        if let Some(supervisor) = supervisor {
            supervisor.shutdown().await;
        }
        stopped.send_replace(true);
    };
    let when_stopped = |mut stopped: watch::Receiver<bool>| async move {
        // An error means the sender is gone: the shutdown ended without finishing.
        let _ = stopped.wait_for(|stopped| *stopped).await;
    };
    // Also stops once `shutdown` is dropped, e.g. because the gRPC server failed.
    let docker = tokio::spawn(hafen_api_docker::server::serve(
        docker_listener,
        Arc::new(docker),
        when_stopped(stopped_rx),
    ));
    let result = tonic::transport::Server::builder()
        .add_service(SystemServiceServer::new(System { vm: vm_status_rx }))
        .serve_with_incoming_shutdown(UnixListenerStream::new(listener), shutdown)
        .await
        .context("gRPC server failed");
    if let Err(error) = docker.await {
        tracing::error!(%error, "Docker API server failed");
    }

    remove_socket(&socket);
    remove_socket(&docker_socket);
    tracing::info!("hafend stopped");
    result
}

fn remove_socket(socket: &Path) {
    if let Err(e) = std::fs::remove_file(socket) {
        tracing::warn!(error = %e, socket = %socket.display(), "could not remove socket");
    }
}

/// The VM's configuration: the default resources, booting `files`.
fn vm_config(files: &VmFiles) -> VmConfig {
    let mut boot = BootConfig::new(&files.kernel);
    // Among others, a kernel panic ends the VM at once (reported as an unexpected stop).
    boot.cmdline = KernelCmdline::guest_defaults();
    let mut config = VmConfig {
        console: ConsoleOutput::File(files.console_log.clone()),
        ..VmConfig::new(boot)
    };
    // The erofs image as `/dev/vda` (plus `root=`), or the initramfs.
    files.root.apply(&mut config);
    config
}

/// Creates the guest VM. Blocking.
#[cfg(target_os = "macos")]
fn create_vm(files: &VmFiles) -> anyhow::Result<hafen_vmm::vz::VzVm> {
    use std::os::unix::fs::DirBuilderExt as _;

    use hafen_vmm::Hypervisor as _;
    use hafen_vmm::vz::VzHypervisor;

    if let Some(dir) = files
        .console_log
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
    {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("could not create {}", dir.display()))?;
    }
    // One boot per file: the backend appends.
    std::fs::File::create(&files.console_log)
        .with_context(|| format!("could not create {}", files.console_log.display()))?;

    let config = vm_config(files);
    tracing::info!(
        kernel = %files.kernel.display(),
        root = files.root.kind(),
        root_path = %files.root.path().display(),
        console = %files.console_log.display(),
        cpus = config.cpus,
        memory_mib = config.memory_mib,
        "creating the VM"
    );
    Ok(VzHypervisor::new()?.create_vm(&config)?)
}

#[cfg(not(target_os = "macos"))]
fn create_vm(_files: &VmFiles) -> anyhow::Result<NoVm> {
    bail!("hafend can only run the guest VM on macOS")
}

/// Stand-in VM type where no hypervisor backend exists; never constructed.
#[cfg(not(target_os = "macos"))]
enum NoVm {}

#[cfg(not(target_os = "macos"))]
impl vm::GuestVm for NoVm {
    fn start(&self) -> Result<(), hafen_vmm::VmmError> {
        match *self {}
    }
    fn kill(&self) -> Result<(), hafen_vmm::VmmError> {
        match *self {}
    }
    fn wait_for_stop(&self) -> Result<hafen_vmm::StopReason, hafen_vmm::VmmError> {
        match *self {}
    }
    fn wait_for_guest(&self, _: Duration) -> anyhow::Result<String> {
        match *self {}
    }
    fn request_shutdown(&self, _: Duration) -> anyhow::Result<()> {
        match *self {}
    }
}

/// Binds the socket: directory `0700`, socket `0600`, stale sockets are replaced.
async fn bind(socket: &Path) -> anyhow::Result<UnixListener> {
    if socket.as_os_str().len() >= paths::MAX_SOCKET_PATH {
        bail!(
            "socket path is longer than {} bytes: {}",
            paths::MAX_SOCKET_PATH - 1,
            socket.display()
        );
    }
    // New directories are private (0700); existing ones (e.g. /tmp) are left untouched.
    if let Some(dir) = socket.parent().filter(|d| !d.as_os_str().is_empty()) {
        tokio::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .await
            .with_context(|| format!("could not create {}", dir.display()))?;
    }
    if tokio::fs::try_exists(socket).await? {
        if UnixStream::connect(socket).await.is_ok() {
            bail!("hafend is already running ({})", socket.display());
        }
        tracing::debug!(socket = %socket.display(), "removing stale socket");
        tokio::fs::remove_file(socket).await?;
    }
    let listener = UnixListener::bind(socket)
        .with_context(|| format!("could not bind {}", socket.display()))?;
    tokio::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))
        .await
        .context("could not restrict socket permissions")?;
    Ok(listener)
}

async fn shutdown_signal() {
    let mut term = match signal(SignalKind::terminate()) {
        Ok(s) => s,
        Err(e) => {
            tracing::error!(error = %e, "could not install SIGTERM handler");
            let _ = tokio::signal::ctrl_c().await;
            return;
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {},
        _ = term.recv() => {},
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(args: &[&str]) -> anyhow::Result<VmFiles> {
        let args = Args::try_parse_from(std::iter::once("hafend").chain(args.iter().copied()))?;
        VmFiles::from_args(&args)
    }

    #[test]
    fn boots_the_rootfs_by_default() {
        let Some(default) = paths::rootfs_path() else {
            return; // no home directory
        };
        let defaults = files(&[]).expect("valid arguments");
        assert_eq!(defaults.root, GuestRoot::Erofs(default));
        let explicit = files(&["--rootfs", "/vm/root.erofs"]).expect("valid arguments");
        assert_eq!(explicit.root, GuestRoot::Erofs("/vm/root.erofs".into()));
    }

    #[test]
    fn initramfs_replaces_the_rootfs() {
        let files = files(&["--kernel", "/vm/Image", "--initramfs", "/vm/initramfs.cpio"])
            .expect("valid arguments");
        assert_eq!(
            files.root,
            GuestRoot::Initramfs("/vm/initramfs.cpio".into())
        );
        assert_eq!(files.kernel, PathBuf::from("/vm/Image"));
    }

    #[test]
    fn rootfs_and_initramfs_conflict() {
        assert!(files(&["--rootfs", "/a.erofs", "--initramfs", "/b.cpio"]).is_err());
        assert!(files(&["--no-vm", "--rootfs", "/a.erofs"]).is_err());
    }
}

//! The PID 1 runtime (Linux only): mounts, signals, reaping, containerd, control channel and
//! power-off.
//!
//! Event-driven: one `poll(2)` over a signalfd, the vsock listeners, containerd's restart timer
//! and the open control connections. When idle, PID 1 sleeps in `poll` with no timeout, so it
//! costs no CPU (the restart timer is only armed while containerd is down; no polling loops).
//! During volume copy-up the worker's completion pipe takes the place of its control socket
//! in the poll set. Other connections continue to serve requests.
//!
//! Signals are blocked and read through the signalfd:
//!
//! | Signal | Effect |
//! |---|---|
//! | `SIGCHLD` | reap every exited child, including orphans reparented to PID 1 |
//! | `SIGTERM`, `SIGPWR` | orderly power-off |
//! | `SIGINT` | orderly reboot (the kernel sends it for Ctrl-Alt-Del) |
//! | others | ignored |
//!
//! Boot: kernel file systems, the data file system on `/var/lib` (`hafen.data=` disk or tmpfs),
//! the control channel, then containerd (`supervisor`), which is restarted whenever it ends.
//! `buildkitd` starts with the host's first connection to `BUILDKIT_PORT` and is supervised the
//! same way from then on.
//! With `hafen.selftest=<disk>` the self-test on that disk runs next, and its end powers the VM
//! off.
//!
//! An orderly shutdown stops the containers first (SIGTERM to every process in a container
//! cgroup, wait for most of the grace period, `cgroup.kill`), then sends SIGTERM to every other
//! process (containerd, shims) and waits for the rest of the grace period while reaping, sends
//! SIGKILL to whatever is left, unmounts container mounts and the data disk, syncs, remounts `/`
//! read-only and powers off or reboots. PID 1 never exits: that would panic the kernel. Fatal
//! errors and panics power the VM off.
//!
//! Processes spawned from PID 1 get an empty signal mask (the standard library resets the
//! inherited one), since PID 1 blocks every signal.

mod docker;

use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixStream;
use std::panic;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use hafen_guest_api::v1::{GuestMessage, HostMessage, Request, host_message, request};
use hafen_guest_api::{
    ARCHIVE_PORT, BUILDKIT_PORT, CONTAINERD_PORT, CONTROL_PORT, EXPORT_PORT, FUSE_PORT,
    FrameDecoder, REGISTRY_PORT, STDIO_PORT, encode_frame,
};
use nix::errno::Errno;
use nix::libc::{VMADDR_CID_ANY, VMADDR_CID_HOST};
use nix::mount::{MntFlags, MsFlags, mount, umount2};
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::reboot::{RebootMode, reboot, set_cad_enabled};
use nix::sys::signal::{SigSet, Signal, kill};
use nix::sys::signalfd::{SfdFlags, SignalFd};
use nix::sys::socket::{
    AddressFamily, Backlog, SockFlag, SockType, VsockAddr, accept4, bind, getpeername, listen,
    socket,
};
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::{Pid, getpid, sync};
use tracing::{debug, error, info, trace, warn};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::time::Uptime;

use hafen_guest_api::v1::ServiceStatus;

use crate::archive;
use crate::boot::BootOptions;
use crate::bridge::Networking;
use crate::control::{self, GuestInfo, INIT_VERSION, parse_proc_uptime};
use crate::copyup;
use crate::export;
use crate::mounts::{DATA_MOUNT_POINT, DEV_SYMLINKS, MOUNTS, Mount, unmount_order};
use crate::netdev::LinuxNet;
use crate::netlink::NftFirewall;
use crate::ports::PortForwarding;
use crate::procs;
use crate::registry;
use crate::relay::Relays;
use crate::rootfs;
use crate::service;
use crate::shares::{Mounter, Share, Shares};
use crate::shutdown::{PowerAction, ShutdownPlan};
use crate::stats;
use crate::stdio::Sessions;
use crate::subpath;
use crate::supervisor::{self, Supervised};
use crate::workdir;

/// More concurrent control connections than hafend ever needs; extra ones are closed at once.
const MAX_CONNECTIONS: usize = 8;

/// More concurrent connections to containerd than hafend ever opens (it keeps one HTTP/2
/// connection and dials again when that breaks); extra ones are closed at once.
const MAX_CONTAINERD_RELAYS: usize = 16;

/// More concurrent stdio sessions (one per running container process with connected streams)
/// than a developer machine runs; extra ones are closed at once.
const MAX_STDIO_SESSIONS: usize = 1024;

/// Most registry connections (`REGISTRY_PORT`) open at a time; the host opens one per request.
const MAX_REGISTRY_SESSIONS: usize = 16;

/// Most container exports (`EXPORT_PORT`) running at a time; each holds a read-only mount of a
/// root file system and a thread.
const MAX_EXPORT_SESSIONS: usize = 8;

/// Most `docker cp` operations (`ARCHIVE_PORT`) at a time; each holds a thread and a mount
/// namespace while it streams.
const MAX_ARCHIVE_SESSIONS: usize = 16;

/// Most connections to `buildkitd` at a time: `hafend` keeps one, and every `docker buildx`
/// client (`/grpc`) and session (`/session`, a build's own) adds one while it runs.
const MAX_BUILDKIT_RELAYS: usize = 64;

/// How long a connection to `buildkitd` waits for its socket while `buildkitd` starts.
const BUILDKIT_START_TIMEOUT: Duration = Duration::from_secs(30);

/// How often a waiting connection tries `buildkitd`'s socket again while it starts.
const BUILDKIT_START_INTERVAL: Duration = Duration::from_millis(20);

/// How long to wait for processes to die after SIGKILL before powering off anyway (processes
/// stuck in uninterruptible sleep never die).
const KILL_TIMEOUT: Duration = Duration::from_secs(2);

/// Entry point of the `hafen-init` binary on Linux. Never returns.
pub fn main() -> ! {
    init_logging();
    if getpid() != Pid::from_raw(1) {
        error!("hafen-init must run as PID 1: it mounts file systems and powers off the machine");
        std::process::exit(1);
    }
    info!(version = INIT_VERSION, "hafen-init starting");

    let action = match panic::catch_unwind(run) {
        Ok(Ok(action)) => action,
        Ok(Err(error)) => {
            error!("fatal: {error:#}");
            PowerAction::PowerOff
        }
        Err(_) => {
            error!("hafen-init panicked");
            PowerAction::PowerOff
        }
    };
    power_down(action)
}

/// Log filter from `HAFEN_LOG` (the kernel passes unknown `KEY=value` command line parameters to
/// PID 1 as environment variables), written to the console.
fn init_logging() {
    let filter = EnvFilter::try_from_env("HAFEN_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_timer(Uptime::default())
        .with_writer(io::stderr)
        .init();
}

/// Boots, serves the control channel until a shutdown is requested and stops all processes.
fn run() -> Result<PowerAction> {
    let signals = block_signals().context("cannot set up signal handling")?;
    // Ctrl-Alt-Del becomes SIGINT to PID 1 instead of an immediate reboot.
    if let Err(error) = set_cad_enabled(false) {
        warn!(%error, "cannot disable Ctrl-Alt-Del reboot");
    }
    mount_all()?;
    let boot = boot_options();
    crate::data::mount(boot.data_disk.as_deref());
    supervisor::prepare_system_cgroup();
    crate::uplink::start(boot.uplink_napi);
    let listener = listen_vsock(CONTROL_PORT)
        .with_context(|| format!("cannot listen on vsock port {CONTROL_PORT}"))?;
    info!(port = CONTROL_PORT, "control channel listening");
    // Without the forward the host cannot reach containerd, but the control channel still
    // works (status, shutdown), so this is not fatal.
    let containerd_listener = listen_vsock(CONTAINERD_PORT)
        .inspect(|_| info!(port = CONTAINERD_PORT, "forwarding to containerd's socket"))
        .inspect_err(|error| error!(%error, port = CONTAINERD_PORT, "cannot listen on vsock"))
        .ok();
    // Without it, containers run but their standard streams cannot be connected.
    let stdio_listener = listen_vsock(STDIO_PORT)
        .inspect(|_| info!(port = STDIO_PORT, "relaying standard streams of containers"))
        .inspect_err(|error| error!(%error, port = STDIO_PORT, "cannot listen on vsock"))
        .ok();
    // Without it, pulls work but `docker pull --all-tags` cannot list tags.
    let registry_listener = listen_vsock(REGISTRY_PORT)
        .inspect(|_| info!(port = REGISTRY_PORT, "connecting the host to registries"))
        .inspect_err(|error| error!(%error, port = REGISTRY_PORT, "cannot listen on vsock"))
        .ok();
    // Without it, containers run but `docker export` fails.
    let export_listener = listen_vsock(EXPORT_PORT)
        .inspect(|_| info!(port = EXPORT_PORT, "exporting container root file systems"))
        .inspect_err(|error| error!(%error, port = EXPORT_PORT, "cannot listen on vsock"))
        .ok();

    // Without it, everything but builds works.
    let buildkit_listener = listen_vsock(BUILDKIT_PORT)
        .inspect(|_| info!(port = BUILDKIT_PORT, "forwarding to buildkitd's socket"))
        .inspect_err(|error| error!(%error, port = BUILDKIT_PORT, "cannot listen on vsock"))
        .ok();

    let docker = docker::DockerSocket::bind()
        .inspect_err(|error| error!(%error, "cannot listen for Docker API clients"))
        .ok();
    let mut init = Init::new(
        signals,
        listener,
        containerd_listener,
        stdio_listener,
        registry_listener,
        docker,
    )?;
    init.export_listener = export_listener;
    // Without it, everything but `docker cp` works.
    init.archive_listener = listen_vsock(ARCHIVE_PORT)
        .inspect(|_| info!(port = ARCHIVE_PORT, "serving container archives"))
        .inspect_err(|error| error!(%error, port = ARCHIVE_PORT, "cannot listen on vsock"))
        .ok();
    init.buildkit_listener = buildkit_listener;
    // Only used by the experimental FUSE transport for shares; without it, virtiofs shares work.
    init.fuse_listener = listen_vsock(FUSE_PORT)
        .inspect_err(|error| error!(%error, port = FUSE_PORT, "cannot listen on vsock"))
        .ok();
    init.containerd.start();
    let plan = match boot
        .selftest_disk
        .as_deref()
        .map(supervisor::start_selftest)
    {
        None => init.serve()?,
        Some(Ok(pid)) => {
            init.selftest = Some(pid);
            init.serve()?
        }
        Some(Err(error)) => {
            error!("selftest failed: {error:#}");
            ShutdownPlan::POWER_OFF
        }
    };
    init.stop_processes(plan)?;
    Ok(plan.action)
}

/// Boot options from `/proc/cmdline`; problems are logged, never fatal.
fn boot_options() -> BootOptions {
    let cmdline = fs::read_to_string("/proc/cmdline").unwrap_or_else(|error| {
        warn!(%error, "cannot read /proc/cmdline");
        String::new()
    });
    let (options, invalid) = BootOptions::parse(&cmdline);
    for problem in invalid {
        warn!("{problem}");
    }
    options
}

fn block_signals() -> nix::Result<SignalFd> {
    let mask = SigSet::all();
    mask.thread_block()?;
    SignalFd::with_flags(&mask, SfdFlags::SFD_NONBLOCK | SfdFlags::SFD_CLOEXEC)
}

fn mount_all() -> Result<()> {
    for spec in MOUNTS {
        match mount_one(spec) {
            Ok(()) => debug!(target = spec.target, fstype = spec.fstype, "mounted"),
            Err(error) if spec.required => return Err(error),
            Err(error) => warn!("{error:#}"),
        }
    }
    for (link, target) in DEV_SYMLINKS {
        match symlink(target, link) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => warn!(link, %error, "cannot create symlink"),
        }
    }
    Ok(())
}

fn mount_one(spec: &Mount) -> Result<()> {
    fs::create_dir_all(spec.target)
        .with_context(|| format!("cannot create mount point {}", spec.target))?;
    let mut flags = MsFlags::empty();
    flags.set(MsFlags::MS_NOSUID, spec.flags.nosuid);
    flags.set(MsFlags::MS_NODEV, spec.flags.nodev);
    flags.set(MsFlags::MS_NOEXEC, spec.flags.noexec);
    match mount(
        Some(spec.source),
        spec.target,
        Some(spec.fstype),
        flags,
        spec.data,
    ) {
        // The kernel may have mounted it already (CONFIG_DEVTMPFS_MOUNT).
        Ok(()) | Err(Errno::EBUSY) => Ok(()),
        Err(error) => {
            Err(error).with_context(|| format!("cannot mount {} on {}", spec.fstype, spec.target))
        }
    }
}

fn listen_vsock(port: u32) -> nix::Result<OwnedFd> {
    let fd = socket(
        AddressFamily::Vsock,
        SockType::Stream,
        SockFlag::SOCK_NONBLOCK | SockFlag::SOCK_CLOEXEC,
        None,
    )?;
    bind(fd.as_raw_fd(), &VsockAddr::new(VMADDR_CID_ANY, port))?;
    listen(&fd, Backlog::new(16)?)?;
    Ok(fd)
}

struct Init {
    signals: SignalFd,
    /// `None` once a shutdown has started.
    listener: Option<OwnedFd>,
    /// vsock listener forwarded to containerd's socket; `None` if it could not be created or a
    /// shutdown has started.
    containerd_listener: Option<OwnedFd>,
    /// The running forwards to containerd.
    relays: Relays,
    /// vsock listener for the standard streams of container processes ([`crate::stdio`]);
    /// `None` if it could not be created or a shutdown has started.
    stdio_listener: Option<OwnedFd>,
    stdio: Sessions,
    /// vsock listener for registry connections from the host ([`crate::registry`]); `None` if
    /// it could not be created or a shutdown has started.
    registry_listener: Option<OwnedFd>,
    registry: registry::Sessions,
    /// vsock listener for container exports from the host ([`crate::export`]); `None` if it
    /// could not be created or a shutdown has started.
    export_listener: Option<OwnedFd>,
    export: export::Sessions,
    /// vsock listener for `docker cp` from the host ([`crate::archive`]); `None` if it could
    /// not be created or a shutdown has started.
    archive_listener: Option<OwnedFd>,
    archive: archive::Sessions,
    /// vsock listener forwarded to `buildkitd`'s socket; `None` if it could not be created or a
    /// shutdown has started.
    buildkit_listener: Option<OwnedFd>,
    /// The running forwards to `buildkitd`.
    buildkit_relays: Relays,
    /// `buildkitd`, started on demand and restarted whenever it ends.
    buildkitd: Supervised,
    docker: Option<docker::DockerSocket>,
    connections: Vec<Connection>,
    /// Published ports; applied to `nf_tables` on every change.
    ports: PortForwarding<NftFirewall>,
    /// vsock listener for the experimental FUSE transport of shares ([`crate::fuse`]).
    fuse_listener: Option<OwnedFd>,
    /// FUSE shares waiting for their host connection.
    fuse: crate::fuse::Pending,
    /// Mounted shares.
    shares: Shares<Virtiofs>,
    /// Docker's bridge networks and the containers' sandboxes.
    net: Networking<LinuxNet>,
    /// containerd, restarted whenever it ends.
    containerd: Supervised,
    /// The running self-test (`hafen.selftest=`); its end powers the VM off.
    selftest: Option<Pid>,
}

impl Init {
    fn new(
        signals: SignalFd,
        listener: OwnedFd,
        containerd_listener: Option<OwnedFd>,
        stdio_listener: Option<OwnedFd>,
        registry_listener: Option<OwnedFd>,
        docker: Option<docker::DockerSocket>,
    ) -> Result<Self> {
        let fuse = crate::fuse::Pending::default();
        Ok(Self {
            signals,
            listener: Some(listener),
            containerd_listener,
            relays: Relays::new("containerd", MAX_CONTAINERD_RELAYS),
            stdio_listener,
            docker,
            stdio: Sessions::new(MAX_STDIO_SESSIONS),
            registry_listener,
            registry: registry::Sessions::new(MAX_REGISTRY_SESSIONS),
            export_listener: None,
            export: export::Sessions::new(MAX_EXPORT_SESSIONS),
            archive_listener: None,
            archive: archive::Sessions::new(MAX_ARCHIVE_SESSIONS),
            buildkit_listener: None,
            buildkit_relays: Relays::new("buildkit", MAX_BUILDKIT_RELAYS),
            buildkitd: Supervised::buildkitd().context("cannot create the restart timer")?,
            connections: Vec::new(),
            ports: PortForwarding::new(NftFirewall::new()),
            fuse_listener: None,
            fuse: fuse.clone(),
            shares: Shares::new(Virtiofs { fuse }),
            net: Networking::new(LinuxNet::new()),
            containerd: Supervised::containerd().context("cannot create the restart timer")?,
            selftest: None,
        })
    }

    /// Runs the event loop until a shutdown is requested.
    fn serve(&mut self) -> Result<ShutdownPlan> {
        loop {
            let Some(listener) = &self.listener else {
                unreachable!("the listener is only dropped after serve() returns");
            };
            let connections = self.connections.len();
            let mut fds = Vec::with_capacity(4 + connections);
            fds.push(PollFd::new(self.signals.as_fd(), PollFlags::POLLIN));
            fds.push(PollFd::new(listener.as_fd(), PollFlags::POLLIN));
            fds.push(PollFd::new(self.containerd.timer(), PollFlags::POLLIN));
            fds.extend(
                self.connections
                    .iter()
                    .map(|c| PollFd::new(c.ready_fd(), PollFlags::POLLIN)),
            );
            // Last, so the connections keep their indices whether it exists or not.
            let forward = self.containerd_listener.as_ref().map(|forward| {
                fds.push(PollFd::new(forward.as_fd(), PollFlags::POLLIN));
                fds.len() - 1
            });
            let stdio = self.stdio_listener.as_ref().map(|stdio| {
                fds.push(PollFd::new(stdio.as_fd(), PollFlags::POLLIN));
                fds.len() - 1
            });
            let registry = self.registry_listener.as_ref().map(|registry| {
                fds.push(PollFd::new(registry.as_fd(), PollFlags::POLLIN));
                fds.len() - 1
            });
            let export = self.export_listener.as_ref().map(|export| {
                fds.push(PollFd::new(export.as_fd(), PollFlags::POLLIN));
                fds.len() - 1
            });
            let archive = self.archive_listener.as_ref().map(|archive| {
                fds.push(PollFd::new(archive.as_fd(), PollFlags::POLLIN));
                fds.len() - 1
            });
            let docker = self.docker.as_ref().map(|socket| {
                fds.push(PollFd::new(socket.listener(), PollFlags::POLLIN));
                fds.len() - 1
            });
            fds.push(PollFd::new(self.buildkitd.timer(), PollFlags::POLLIN));
            let buildkitd_timer = fds.len() - 1;
            let buildkit = self.buildkit_listener.as_ref().map(|listener| {
                fds.push(PollFd::new(listener.as_fd(), PollFlags::POLLIN));
                fds.len() - 1
            });
            let fuse = poll_also(&mut fds, self.fuse_listener.as_ref());
            match poll(&mut fds, PollTimeout::NONE) {
                Ok(_) | Err(Errno::EINTR) => {}
                Err(error) => return Err(error).context("poll failed"),
            }
            let ready: Vec<bool> = fds
                .iter()
                .map(|fd| fd.revents().is_some_and(|r| !r.is_empty()))
                .collect();
            drop(fds);

            if ready[0]
                && let Some(plan) = self.handle_signals()?
            {
                return Ok(plan);
            }
            if ready[2] {
                self.containerd.on_timer();
            }
            if ready[buildkitd_timer] {
                self.buildkitd.on_timer();
            }
            if let Some(plan) = self.handle_connections(&ready[3..3 + connections]) {
                return Ok(plan);
            }
            if ready[1] {
                self.accept_connections();
            }
            if forward.is_some_and(|index| ready[index]) {
                self.accept_containerd_connections();
            }
            if stdio.is_some_and(|index| ready[index]) {
                self.accept_stdio_connections();
            }
            if registry.is_some_and(|index| ready[index]) {
                self.accept_registry_connections();
            }
            if export.is_some_and(|index| ready[index]) {
                self.accept_export_connections();
            }
            if archive.is_some_and(|index| ready[index]) {
                self.accept_archive_connections();
            }
            if buildkit.is_some_and(|index| ready[index]) {
                self.accept_buildkit_connections();
            }
            if fuse.is_some_and(|index| ready[index]) {
                self.accept_fuse_connections();
            }
            if docker.is_some_and(|index| ready[index])
                && let Some(socket) = &mut self.docker
                && let Err(error) = socket.accept()
            {
                warn!(%error, "cannot relay a Docker socket connection");
            }
        }
    }

    /// Drains the signalfd and reaps children. Returns a plan if a signal asks for a shutdown.
    fn handle_signals(&mut self) -> Result<Option<ShutdownPlan>> {
        let mut plan = None;
        while let Some(info) = self.signals.read_signal().context("cannot read signalfd")? {
            let signal = i32::try_from(info.ssi_signo)
                .ok()
                .and_then(|n| Signal::try_from(n).ok());
            match signal {
                Some(Signal::SIGCHLD) => {}
                Some(Signal::SIGTERM | Signal::SIGPWR) => {
                    info!(?signal, "power-off requested");
                    plan.get_or_insert(ShutdownPlan::POWER_OFF);
                }
                Some(Signal::SIGINT) => {
                    info!("reboot requested (Ctrl-Alt-Del)");
                    plan.get_or_insert(ShutdownPlan::REBOOT);
                }
                _ => debug!(signo = info.ssi_signo, "signal ignored"),
            }
        }
        reap_children(|status| {
            if self.containerd.on_exit(status) || self.buildkitd.on_exit(status) {
                return;
            }
            if status.pid().is_some() && status.pid() == self.selftest {
                let how = supervisor::describe(status);
                if matches!(status, WaitStatus::Exited(_, 0)) {
                    info!("selftest passed");
                } else {
                    error!(how, "selftest failed");
                }
                self.selftest = None;
                plan.get_or_insert(ShutdownPlan::POWER_OFF);
            }
        });
        Ok(plan)
    }

    /// Serves the connections that are readable (`ready[i]` belongs to `connections[i]`).
    fn handle_connections(&mut self, ready: &[bool]) -> Option<ShutdownPlan> {
        let mut shutdown = None;
        let containerd = self.containerd.status();
        let connections = std::mem::take(&mut self.connections);
        for (connection, &ready) in connections.into_iter().zip(ready) {
            if !ready || shutdown.is_some() {
                self.connections.push(connection);
                continue;
            }
            let mut connection = connection;
            match serve_connection(
                &mut connection,
                &mut self.ports,
                &mut self.shares,
                &mut self.net,
                &containerd,
            ) {
                Ok(Flow::Open) => self.connections.push(connection),
                Ok(Flow::Closed) => debug!("control connection closed by the host"),
                Ok(Flow::Shutdown(plan)) => {
                    info!(?plan, "shutdown requested by the host");
                    shutdown = Some(plan);
                }
                Err(error) => warn!(%error, "dropping control connection"),
            }
        }
        shutdown
    }

    fn accept_connections(&mut self) {
        let Some(listener) = &self.listener else {
            return;
        };
        loop {
            match accept4(
                listener.as_fd(),
                SockFlag::SOCK_NONBLOCK | SockFlag::SOCK_CLOEXEC,
            ) {
                Ok(fd) => {
                    // The host's port tells connections apart in the log.
                    let peer = getpeername::<VsockAddr>(fd.as_raw_fd())
                        .map_or(u32::MAX, |addr| addr.port());
                    if self.connections.len() >= MAX_CONNECTIONS {
                        warn!(max = MAX_CONNECTIONS, peer, "too many control connections");
                        continue;
                    }
                    let mut connection = Connection::new(fd);
                    match connection.send(&control::hello()) {
                        Ok(()) => {
                            debug!(peer, "control connection accepted");
                            self.connections.push(connection);
                        }
                        Err(error) => warn!(%error, peer, "cannot greet control connection"),
                    }
                }
                Err(Errno::EAGAIN) => return,
                Err(Errno::EINTR | Errno::ECONNABORTED) => {}
                Err(error) => {
                    warn!(%error, "accept failed");
                    return;
                }
            }
        }
    }

    /// Accepts connections to containerd and relays each one to containerd's socket.
    /// Connecting happens on the relay's thread, so a slow containerd never blocks PID 1; if
    /// containerd is down, the host sees the connection close and dials again later.
    fn accept_containerd_connections(&mut self) {
        let Some(listener) = &self.containerd_listener else {
            return;
        };
        loop {
            // Blocking: the relay threads block in `read`.
            match accept4(listener.as_fd(), SockFlag::SOCK_CLOEXEC) {
                Ok(fd) => {
                    let client = UnixStream::from(fd);
                    let connect = || UnixStream::connect(service::containerd::SOCKET);
                    if let Err(error) = self.relays.spawn(client, connect) {
                        warn!(%error, "dropping a connection to containerd");
                    }
                }
                Err(Errno::EAGAIN) => return,
                Err(Errno::EINTR | Errno::ECONNABORTED) => {}
                Err(error) => {
                    warn!(%error, "accept failed");
                    return;
                }
            }
        }
    }

    /// Closes the control channel, stops the containers, then sends SIGTERM to every other
    /// process and waits for the rest of the grace period.
    /// Accepts connections for standard streams; each gets its own session thread.
    fn accept_stdio_connections(&mut self) {
        let Some(listener) = &self.stdio_listener else {
            return;
        };
        loop {
            match accept4(listener.as_fd(), SockFlag::SOCK_CLOEXEC) {
                Ok(fd) => {
                    if let Err(error) = self.stdio.spawn(fd) {
                        warn!(%error, "dropping a stdio connection");
                    }
                }
                Err(Errno::EAGAIN) => return,
                Err(Errno::EINTR | Errno::ECONNABORTED) => {}
                Err(error) => {
                    warn!(%error, "accept failed");
                    return;
                }
            }
        }
    }

    /// Accepts registry connections; each gets its own thread. Only the host may open them
    /// (a vsock peer other than `VMADDR_CID_HOST` is refused): the guest's own processes, a
    /// container's included, never get a way out through `hafen-init`.
    fn accept_registry_connections(&mut self) {
        let Some(listener) = &self.registry_listener else {
            return;
        };
        loop {
            match accept4(listener.as_fd(), SockFlag::SOCK_CLOEXEC) {
                Ok(fd) => {
                    let peer = getpeername::<VsockAddr>(fd.as_raw_fd()).map(|addr| addr.cid());
                    if peer != Ok(VMADDR_CID_HOST) {
                        warn!(
                            ?peer,
                            "refusing a registry connection that is not from the host"
                        );
                        continue;
                    }
                    if let Err(error) = self.registry.spawn(fd) {
                        warn!(%error, "dropping a registry connection");
                    }
                }
                Err(Errno::EAGAIN) => return,
                Err(Errno::EINTR | Errno::ECONNABORTED) => {}
                Err(error) => {
                    warn!(%error, "accept failed");
                    return;
                }
            }
        }
    }

    /// Accepts export connections; each gets its own thread. Only the host may open them: a
    /// container must not read other containers' root file systems through `hafen-init`.
    fn accept_export_connections(&mut self) {
        let Some(listener) = &self.export_listener else {
            return;
        };
        loop {
            match accept4(listener.as_fd(), SockFlag::SOCK_CLOEXEC) {
                Ok(fd) => {
                    let peer = getpeername::<VsockAddr>(fd.as_raw_fd()).map(|addr| addr.cid());
                    if peer != Ok(VMADDR_CID_HOST) {
                        warn!(
                            ?peer,
                            "refusing an export connection that is not from the host"
                        );
                        continue;
                    }
                    if let Err(error) = self.export.spawn(fd) {
                        warn!(%error, "dropping an export connection");
                    }
                }
                Err(Errno::EAGAIN) => return,
                Err(Errno::EINTR | Errno::ECONNABORTED) => {}
                Err(error) => {
                    warn!(%error, "accept failed");
                    return;
                }
            }
        }
    }

    /// Accepts `docker cp` connections; each gets its own thread. Only the host may open them,
    /// like registry connections: they reach every container's files.
    fn accept_archive_connections(&mut self) {
        let Some(listener) = &self.archive_listener else {
            return;
        };
        loop {
            match accept4(listener.as_fd(), SockFlag::SOCK_CLOEXEC) {
                Ok(fd) => {
                    let peer = getpeername::<VsockAddr>(fd.as_raw_fd()).map(|addr| addr.cid());
                    if peer != Ok(VMADDR_CID_HOST) {
                        warn!(
                            ?peer,
                            "refusing an archive connection that is not from the host"
                        );
                        continue;
                    }
                    if let Err(error) = self.archive.spawn(fd) {
                        warn!(%error, "dropping an archive connection");
                    }
                }
                Err(Errno::EAGAIN) => return,
                Err(Errno::EINTR | Errno::ECONNABORTED) => {}
                Err(error) => {
                    warn!(%error, "accept failed");
                    return;
                }
            }
        }
    }

    /// Accepts connections to `buildkitd` (from the host only, like registry connections),
    /// starts it on the first one and relays each to its socket; a relay waits, bounded, while
    /// `buildkitd` starts. Without `buildkitd` in the guest the connection is closed.
    fn accept_buildkit_connections(&mut self) {
        let Some(listener) = &self.buildkit_listener else {
            return;
        };
        loop {
            match accept4(listener.as_fd(), SockFlag::SOCK_CLOEXEC) {
                Ok(fd) => {
                    let peer = getpeername::<VsockAddr>(fd.as_raw_fd()).map(|addr| addr.cid());
                    if peer != Ok(VMADDR_CID_HOST) {
                        warn!(
                            ?peer,
                            "refusing a BuildKit connection that is not from the host"
                        );
                        continue;
                    }
                    if !self.buildkitd.start_on_demand() {
                        debug!("buildkitd is not available; closing the connection");
                        continue;
                    }
                    let client = UnixStream::from(fd);
                    let connect = || {
                        crate::relay::connect_when_ready(
                            std::path::Path::new(service::buildkitd::SOCKET),
                            BUILDKIT_START_TIMEOUT,
                            BUILDKIT_START_INTERVAL,
                        )
                    };
                    if let Err(error) = self.buildkit_relays.spawn(client, connect) {
                        warn!(%error, "dropping a connection to buildkitd");
                    }
                }
                Err(Errno::EAGAIN) => return,
                Err(Errno::EINTR | Errno::ECONNABORTED) => {}
                Err(error) => {
                    warn!(%error, "accept failed");
                    return;
                }
            }
        }
    }

    /// Accepts connections of the experimental FUSE transport (from the host only); each reads
    /// its tag on a short-lived thread and is handed to its pending mount.
    fn accept_fuse_connections(&mut self) {
        let Some(listener) = &self.fuse_listener else {
            return;
        };
        loop {
            match accept4(listener.as_fd(), SockFlag::SOCK_CLOEXEC) {
                Ok(fd) => {
                    let peer = getpeername::<VsockAddr>(fd.as_raw_fd()).map(|addr| addr.cid());
                    if peer != Ok(VMADDR_CID_HOST) {
                        warn!(
                            ?peer,
                            "refusing a FUSE connection that is not from the host"
                        );
                        continue;
                    }
                    let pending = self.fuse.clone();
                    let stream = UnixStream::from(fd);
                    let spawned = std::thread::Builder::new()
                        .name("fuse-accept".into())
                        .stack_size(64 * 1024)
                        .spawn(move || crate::fuse::accept(&pending, stream));
                    if let Err(error) = spawned {
                        warn!(%error, "dropping a FUSE connection");
                    }
                }
                Err(Errno::EAGAIN) => return,
                Err(Errno::EINTR | Errno::ECONNABORTED) => {}
                Err(error) => {
                    warn!(%error, "accept failed");
                    return;
                }
            }
        }
    }

    fn stop_processes(mut self, plan: ShutdownPlan) -> Result<()> {
        let start = Instant::now();
        self.listener = None;
        self.containerd_listener = None;
        self.stdio_listener = None;
        self.registry_listener = None;
        self.export_listener = None;
        self.archive_listener = None;
        self.buildkit_listener = None;
        self.fuse_listener = None;
        self.docker = None;
        // Finish writes before stopping containerd and unmounting the data disk.
        for connection in self.connections.drain(..) {
            if let Some(copy) = connection.pending {
                let _ = copy.worker.join();
            }
        }
        self.containerd.stop();
        self.buildkitd.stop();
        info!(?plan, "stopping all processes");
        supervisor::stop_containers(&self.signals, start + plan.container_grace_period(), || {
            reap_children(|_| {});
        });
        info!("stopping services");
        signal_all(Signal::SIGTERM);
        if !self.wait_for_children(start + plan.grace_period)? {
            warn!(
                grace_period = ?plan.grace_period,
                "processes still running after the grace period"
            );
        }
        Ok(())
    }

    /// Reaps until no children are left (`true`) or `deadline` passes (`false`).
    fn wait_for_children(&mut self, deadline: Instant) -> Result<bool> {
        loop {
            if reap_children(|status| {
                let _ = self.containerd.on_exit(status) || self.buildkitd.on_exit(status);
            }) {
                return Ok(true);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(false);
            }
            let timeout = PollTimeout::try_from(remaining).unwrap_or(PollTimeout::MAX);
            let mut fds = [PollFd::new(self.signals.as_fd(), PollFlags::POLLIN)];
            match poll(&mut fds, timeout) {
                Ok(_) | Err(Errno::EINTR) => {}
                Err(error) => return Err(error).context("poll failed"),
            }
            // Further shutdown signals change nothing now; just drain them.
            while self
                .signals
                .read_signal()
                .context("cannot read signalfd")?
                .is_some()
            {}
        }
    }
}

enum Flow {
    Open,
    Closed,
    Shutdown(ShutdownPlan),
}

fn serve_connection(
    connection: &mut Connection,
    ports: &mut PortForwarding<NftFirewall>,
    shares: &mut Shares<Virtiofs>,
    net: &mut Networking<LinuxNet>,
    containerd: &ServiceStatus,
) -> io::Result<Flow> {
    let (mut messages, closed) = if let Some(pending) = connection.pending.take() {
        let reply = pending
            .worker
            .join()
            .map_err(|_| io::Error::other("copy-up worker panicked"))?;
        connection.send(&reply)?;
        (pending.remaining, pending.closed)
    } else {
        let received = connection.receive()?;
        (received.messages.into_iter(), received.closed)
    };
    while let Some(message) = messages.next() {
        if let Some(host_message::Message::Request(Request {
            id,
            kind: Some(request::Kind::CopyUp(request)),
        })) = message.message
        {
            // One worker per busy connection, bounded by MAX_CONNECTIONS. Keep any
            // pipelined frames in order, even if the host already half-closed.
            let (done, signal) = io::pipe()?;
            let worker = thread::Builder::new()
                .name("copy-up".into())
                .spawn(move || {
                    let _signal = signal; // POLLHUP on return, including during unwinding.
                    control::reply(id, control::copy_up_kind(&request, copyup::copy))
                })?;
            connection.pending = Some(PendingCopy {
                done,
                worker,
                remaining: messages,
                closed,
            });
            return Ok(Flow::Open);
        }
        if let Some(host_message::Message::Request(Request {
            id,
            kind: Some(request::Kind::MakeWorkdir(request)),
        })) = &message.message
        {
            // A few directories in a freshly mounted overlay: answered in place.
            let kind = control::make_workdir_kind(request, workdir::make);
            connection.send(&control::reply(*id, kind))?;
            continue;
        }
        if let Some(host_message::Message::Request(Request {
            id,
            kind: Some(request::Kind::MountSubpaths(request)),
        })) = &message.message
        {
            // A few `openat2` calls and bind mounts: answered in place.
            let kind = control::mount_subpaths_kind(request, subpath::mount);
            connection.send(&control::reply(*id, kind))?;
            continue;
        }
        if let Some(host_message::Message::Request(Request {
            id,
            kind: Some(request::Kind::UnmountSubpaths(request)),
        })) = &message.message
        {
            let kind = control::unmount_subpaths_kind(request, |what| match what {
                control::Unmount::Container(id) => subpath::unmount(id),
                control::Unmount::All => subpath::unmount_all(),
            });
            connection.send(&control::reply(*id, kind))?;
            continue;
        }
        if let Some(host_message::Message::Request(Request {
            id,
            kind: Some(request::Kind::ListProcesses(request)),
        })) = &message.message
        {
            // A few small `/proc` files per PID, at most `MAX_LIST_PROCESSES`: answered in place.
            let kind =
                control::list_processes_kind(request, |pids| procs::list(Path::new("/proc"), pids));
            connection.send(&control::reply(*id, kind))?;
            continue;
        }
        if let Some(host_message::Message::Request(Request {
            id,
            kind: Some(request::Kind::ReadStats(request)),
        })) = &message.message
        {
            // A few small `/proc` reads: answered in place.
            let kind = control::read_stats_kind(request, stats::read_proc_file);
            connection.send(&control::reply(*id, kind))?;
            continue;
        }
        let Some(handled) = control::handle(
            message,
            || guest_info(containerd.clone()),
            ports,
            shares,
            net,
            rootfs::read,
            |_| unreachable!("CopyUp dispatched above"),
        ) else {
            trace!("ignoring host message without a request (the host's probe)");
            continue;
        };
        connection.send(&handled.reply)?;
        if let Some(plan) = handled.shutdown {
            return Ok(Flow::Shutdown(plan));
        }
    }
    Ok(if closed { Flow::Closed } else { Flow::Open })
}

/// Adds `fd`, if any, to the poll set and returns its index.
fn poll_also<'fd>(fds: &mut Vec<PollFd<'fd>>, fd: Option<&'fd OwnedFd>) -> Option<usize> {
    fds.push(PollFd::new(fd?.as_fd(), PollFlags::POLLIN));
    Some(fds.len() - 1)
}

/// Mounts shares with `mount(2)`: virtiofs devices, or the experimental FUSE transport.
#[derive(Debug)]
struct Virtiofs {
    fuse: crate::fuse::Pending,
}

impl Mounter for Virtiofs {
    fn mount(&mut self, share: &Share) -> io::Result<()> {
        // Fails on the read-only root unless the mount point is in the image or on a tmpfs: a
        // share below `/Users` (without `/Users` itself) gets a tmpfs on `/Users` first.
        if let Err(error) = fs::create_dir_all(&share.mount_point) {
            let base = crate::shares::tmpfs_base(&share.mount_point, std::path::Path::exists);
            // Only the bare image directory: never over a share already mounted there (a
            // read-only `/Users` share also fails with EROFS).
            let Some(base) = base.filter(|base| {
                error.raw_os_error() == Some(Errno::EROFS as i32) && on_root_fs(base)
            }) else {
                return Err(error);
            };
            mount(
                Some("tmpfs"),
                &base,
                Some("tmpfs"),
                MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
                Some("mode=0755,size=1m"),
            )?;
            info!(path = %base.display(), "tmpfs for share mount points");
            fs::create_dir_all(&share.mount_point)?;
        }
        let mut flags = MsFlags::empty();
        flags.set(MsFlags::MS_RDONLY, share.read_only);
        if share.transport == crate::shares::Transport::HafenFuse {
            crate::fuse::mount(share, &self.fuse, |share, options| {
                Ok(mount(
                    Some(share.tag.as_str()),
                    &share.mount_point,
                    Some("fuse.hafen"),
                    flags,
                    Some(options),
                )?)
            })?;
            info!(
                tag = share.tag,
                mount_point = %share.mount_point.display(),
                read_only = share.read_only,
                "share mounted (experimental FUSE transport, waiting for the host)"
            );
            return Ok(());
        }
        // Linux's virtiofs takes no cache options (only `dax`, which Virtualization.framework
        // does not offer): the file server decides the attribute and entry timeouts.
        mount(
            Some(share.tag.as_str()),
            &share.mount_point,
            Some("virtiofs"),
            flags,
            None::<&str>,
        )?;
        // Only speed depends on the window, not what the share returns: a failure keeps the
        // share with the kernel's window and says so.
        let read_ahead_kb = share
            .read_ahead_kb
            .and_then(|kb| match read_ahead(&share.mount_point, kb) {
                Ok(now) => Some(now),
                Err(error) => {
                    warn!(%error, tag = share.tag, kb, "cannot raise the share's read-ahead window");
                    None
                }
            });
        info!(
            tag = share.tag,
            mount_point = %share.mount_point.display(),
            read_only = share.read_only,
            read_ahead_kb,
            "share mounted"
        );
        Ok(())
    }
}

/// Raises the read-ahead window of a freshly mounted virtiofs or FUSE share at `mount_point`
/// to `kb` KiB and returns the window in effect.
///
/// `statfs` is the barrier for the FUSE `INIT` exchange: virtiofs sends `INIT` in the
/// background (and the FUSE transport once the host connected), and every other request waits
/// until its reply was processed, which lowers the window to the server's `max_readahead`.
/// Setting the window before that would be undone.
pub(crate) fn read_ahead(mount_point: &std::path::Path, kb: u32) -> io::Result<u32> {
    use std::os::unix::fs::MetadataExt as _;
    nix::sys::statfs::statfs(mount_point)?;
    let dev = fs::metadata(mount_point)?.dev();
    let dev = (nix::sys::stat::major(dev), nix::sys::stat::minor(dev));
    crate::shares::set_read_ahead(std::path::Path::new("/sys"), dev, kb)
}

/// Whether `path` lies on the same file system as `/` (nothing is mounted on it).
fn on_root_fs(path: &std::path::Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    match (fs::metadata(path), fs::metadata("/")) {
        (Ok(path), Ok(root)) => path.dev() == root.dev(),
        _ => false,
    }
}

fn guest_info(containerd: ServiceStatus) -> GuestInfo {
    let kernel_release = fs::read_to_string("/proc/sys/kernel/osrelease").map_or_else(
        |error| {
            warn!(%error, "cannot read kernel release");
            String::new()
        },
        |s| s.trim().to_owned(),
    );
    let uptime = fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|s| parse_proc_uptime(&s))
        .unwrap_or_default();
    GuestInfo {
        kernel_release,
        uptime,
        containerd,
        data_disk: crate::data::status(),
        uplink: crate::network::current_lease(),
    }
}

/// Reaps every exited child without blocking and passes each status to `on_exit`. Returns
/// `true` when no children are left.
fn reap_children(mut on_exit: impl FnMut(WaitStatus)) -> bool {
    loop {
        match waitpid(None, Some(WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::StillAlive) => return false,
            Ok(status) => {
                debug!(?status, "reaped");
                on_exit(status);
            }
            Err(Errno::ECHILD) => return true,
            Err(Errno::EINTR) => {}
            Err(error) => {
                warn!(%error, "waitpid failed");
                return false;
            }
        }
    }
}

/// Sends `signal` to every process except PID 1.
fn signal_all(signal: Signal) {
    match kill(Pid::from_raw(-1), signal) {
        // ESRCH: there is no other process.
        Ok(()) | Err(Errno::ESRCH) => {}
        Err(error) => warn!(?signal, %error, "cannot signal processes"),
    }
}

/// Kills what is left, flushes the disks and powers off or reboots.
fn power_down(action: PowerAction) -> ! {
    signal_all(Signal::SIGKILL);
    // A short, bounded wait. This polls, but only during the last moments before power-off.
    let deadline = Instant::now() + KILL_TIMEOUT;
    while !reap_children(|_| {}) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    unmount_all();
    sync();
    if let Err(error) = mount(
        None::<&str>,
        "/",
        None::<&str>,
        MsFlags::MS_REMOUNT | MsFlags::MS_RDONLY,
        None::<&str>,
    ) {
        debug!(%error, "cannot remount / read-only");
    }
    let mode = match action {
        PowerAction::PowerOff => RebootMode::RB_POWER_OFF,
        PowerAction::Reboot => RebootMode::RB_AUTOBOOT,
    };
    info!(?action, "goodbye");
    let Err(error) = reboot(mode);
    error!(%error, "reboot(2) failed; halting");
    loop {
        std::thread::park();
    }
}

/// Unmounts what the containers left behind and the data disk (`mounts::unmount_order`), so
/// its ext4 is clean. Failures only matter for the data disk, whose journal is then replayed at
/// the next mount.
fn unmount_all() {
    let mountinfo = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    for target in unmount_order(&mountinfo) {
        match umount2(target.as_str(), MntFlags::empty()) {
            Ok(()) => debug!(target, "unmounted"),
            Err(error) if target == DATA_MOUNT_POINT => warn!(%error, "cannot unmount /var/lib"),
            Err(error) => debug!(%error, target, "cannot unmount"),
        }
    }
}

/// One control connection from the host. The socket must be non-blocking.
#[derive(Debug)]
pub struct Connection {
    stream: File,
    decoder: FrameDecoder,
    pending: Option<PendingCopy>,
}

#[derive(Debug)]
struct PendingCopy {
    done: io::PipeReader,
    worker: thread::JoinHandle<GuestMessage>,
    remaining: std::vec::IntoIter<HostMessage>,
    closed: bool,
}

/// What [`Connection::receive`] read.
#[derive(Debug, Default)]
pub struct Received {
    /// Complete messages, in order.
    pub messages: Vec<HostMessage>,
    /// The host closed its end.
    pub closed: bool,
}

impl Connection {
    /// Wraps a connected, non-blocking stream socket.
    #[must_use]
    pub fn new(socket: OwnedFd) -> Self {
        Self {
            stream: File::from(socket),
            decoder: FrameDecoder::new(),
            pending: None,
        }
    }

    fn ready_fd(&self) -> BorrowedFd<'_> {
        self.pending
            .as_ref()
            .map_or_else(|| self.as_fd(), |copy| copy.done.as_fd())
    }

    /// Sends one message. Never blocks: a host that does not read its replies gets
    /// `WouldBlock` and is disconnected by the caller.
    pub fn send(&mut self, message: &GuestMessage) -> io::Result<()> {
        let frame = encode_frame(message).map_err(io::Error::other)?;
        self.stream.write_all(&frame)
    }

    /// Reads everything available without blocking and decodes complete messages.
    /// Invalid frames are `InvalidData` errors; the connection must then be dropped.
    pub fn receive(&mut self) -> io::Result<Received> {
        let mut received = Received::default();
        let mut buf = [0; 4096];
        loop {
            match self.stream.read(&mut buf) {
                Ok(0) => {
                    received.closed = true;
                    break;
                }
                Ok(n) => {
                    self.decoder.push(&buf[..n]);
                    while let Some(message) = self
                        .decoder
                        .next_frame()
                        .map_err(|e| io::Error::new(ErrorKind::InvalidData, e))?
                    {
                        received.messages.push(message);
                    }
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        Ok(received)
    }
}

impl AsFd for Connection {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.stream.as_fd()
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixListener;

    use hafen_guest_api::v1::{
        CopyUpRequest, CopyUpResponse, PingRequest, PingResponse, RootfsMount, ShutdownRequest,
        ShutdownResponse, response,
    };

    use super::*;

    const TIMEOUT: Duration = Duration::from_secs(5);

    fn pair() -> (Connection, UnixStream) {
        let (guest, host) = UnixStream::pair().unwrap();
        guest.set_nonblocking(true).unwrap();
        host.set_read_timeout(Some(TIMEOUT)).unwrap();
        (Connection::new(guest.into()), host)
    }

    fn send(host: &mut UnixStream, id: u64, kind: request::Kind) {
        let request = Request {
            id,
            kind: Some(kind),
        };
        let message = HostMessage {
            message: Some(host_message::Message::Request(request)),
        };
        host.write_all(&encode_frame(&message).unwrap()).unwrap();
    }

    fn expect_reply(host: &mut UnixStream, id: u64, kind: response::Kind) {
        let expected = encode_frame(&control::reply(id, kind)).unwrap();
        let mut actual = vec![0; expected.len()];
        host.read_exact(&mut actual).unwrap();
        assert_eq!(actual, expected);
    }

    #[test]
    fn ping_on_another_connection_completes_during_copy_up() {
        let dir = std::env::temp_dir().join(format!("hafen-ping-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let target = dir.join("volume");
        fs::create_dir(&target).unwrap();
        fs::create_dir(dir.join("data")).unwrap();
        File::create(dir.join("data/content"))
            .unwrap()
            .set_len(8 << 20)
            .unwrap();

        // Hold the volume lock so even a fast machine cannot finish before Ping.
        let lock = File::open(&target).unwrap();
        lock.lock().unwrap();
        let (busy, mut host) = pair();
        let (other, mut probe) = pair();
        let copy = CopyUpRequest {
            mounts: vec![RootfsMount {
                r#type: "bind".into(),
                source: dir.to_str().unwrap().into(),
                options: vec![],
            }],
            path: "/data".into(),
            target: target.to_str().unwrap().into(),
        };
        send(&mut host, 1, request::Kind::CopyUp(copy));
        send(&mut host, 2, request::Kind::Ping(PingRequest {}));
        send(&mut probe, 3, request::Kind::Ping(PingRequest {}));

        // Both sockets are readable on the first poll. PID 1 serves the copy
        // connection first and must still answer the other in the same round.
        let listener = UnixListener::bind(dir.join("control")).unwrap();
        let signals = SignalFd::with_flags(&SigSet::empty(), SfdFlags::SFD_NONBLOCK).unwrap();
        let mut init = Init::new(signals, listener.into(), None, None, None, None).unwrap();
        init.connections = vec![busy, other];
        let server = thread::spawn(move || init.serve().unwrap());
        expect_reply(&mut probe, 3, response::Kind::Ping(PingResponse {}));

        // No more input on the busy socket. Completion must wake poll and
        // preserve the order of the already decoded requests.
        drop(lock);
        expect_reply(
            &mut host,
            1,
            response::Kind::CopyUp(CopyUpResponse { copied: true }),
        );
        expect_reply(&mut host, 2, response::Kind::Ping(PingResponse {}));
        assert_eq!(fs::metadata(target.join("content")).unwrap().len(), 8 << 20);
        send(
            &mut probe,
            4,
            request::Kind::Shutdown(ShutdownRequest::default()),
        );
        expect_reply(&mut probe, 4, response::Kind::Shutdown(ShutdownResponse {}));
        server.join().unwrap();
        fs::remove_dir_all(dir).unwrap();
    }
}

//! The PID 1 runtime (Linux only): mounts, signals, reaping, control channel and power-off.
//!
//! Single-threaded and event-driven: one `poll(2)` over a signalfd, the vsock listener and the
//! open control connections. When idle, PID 1 sleeps in `poll` with no timeout, so it costs no
//! CPU (no timers, no polling loops).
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
//! An orderly shutdown sends SIGTERM to every process, waits for the grace period while reaping,
//! sends SIGKILL to whatever is left, syncs, remounts `/` read-only and powers off or reboots.
//! PID 1 never exits: that would panic the kernel. Fatal errors and panics power the VM off.
//!
//! Processes spawned from PID 1 later (containerd) must get an empty signal mask, since the
//! mask is inherited across `fork` and `exec`.

use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::symlink;
use std::panic;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use hafen_guest_api::v1::{GuestMessage, HostMessage};
use hafen_guest_api::{CONTROL_PORT, FrameDecoder, encode_frame};
use nix::errno::Errno;
use nix::libc::VMADDR_CID_ANY;
use nix::mount::{MsFlags, mount};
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

use crate::control::{self, GuestInfo, INIT_VERSION, parse_proc_uptime};
use crate::mounts::{DEV_SYMLINKS, MOUNTS, Mount};
use crate::netlink::NftFirewall;
use crate::ports::PortForwarding;
use crate::shutdown::{PowerAction, ShutdownPlan};

/// More concurrent control connections than hafend ever needs; extra ones are closed at once.
const MAX_CONNECTIONS: usize = 8;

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
    let listener = listen_vsock(CONTROL_PORT)
        .with_context(|| format!("cannot listen on vsock port {CONTROL_PORT}"))?;
    info!(port = CONTROL_PORT, "control channel listening");

    let mut init = Init {
        signals,
        listener: Some(listener),
        connections: Vec::new(),
        ports: PortForwarding::new(NftFirewall::new()),
    };
    let plan = init.serve()?;
    init.stop_processes(plan)?;
    Ok(plan.action)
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
    connections: Vec<Connection>,
    /// Published ports; applied to `nf_tables` on every change.
    ports: PortForwarding<NftFirewall>,
}

impl Init {
    /// Runs the event loop until a shutdown is requested.
    fn serve(&mut self) -> Result<ShutdownPlan> {
        loop {
            let Some(listener) = &self.listener else {
                unreachable!("the listener is only dropped after serve() returns");
            };
            let mut fds = Vec::with_capacity(2 + self.connections.len());
            fds.push(PollFd::new(self.signals.as_fd(), PollFlags::POLLIN));
            fds.push(PollFd::new(listener.as_fd(), PollFlags::POLLIN));
            fds.extend(
                self.connections
                    .iter()
                    .map(|c| PollFd::new(c.as_fd(), PollFlags::POLLIN)),
            );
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
            if let Some(plan) = self.handle_connections(&ready[2..]) {
                return Ok(plan);
            }
            if ready[1] {
                self.accept_connections();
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
        reap_children();
        Ok(plan)
    }

    /// Serves the connections that are readable (`ready[i]` belongs to `connections[i]`).
    fn handle_connections(&mut self, ready: &[bool]) -> Option<ShutdownPlan> {
        let mut shutdown = None;
        let connections = std::mem::take(&mut self.connections);
        for (connection, &ready) in connections.into_iter().zip(ready) {
            if !ready || shutdown.is_some() {
                self.connections.push(connection);
                continue;
            }
            let mut connection = connection;
            match serve_connection(&mut connection, &mut self.ports) {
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

    /// Closes the control channel, sends SIGTERM to every process and waits for the grace period.
    fn stop_processes(mut self, plan: ShutdownPlan) -> Result<()> {
        self.listener = None;
        self.connections.clear();
        info!(?plan, "stopping all processes");
        signal_all(Signal::SIGTERM);
        if !self.wait_for_children(Instant::now() + plan.grace_period)? {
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
            if reap_children() {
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
) -> io::Result<Flow> {
    let received = connection.receive()?;
    for message in received.messages {
        let Some(handled) = control::handle(message, guest_info, ports) else {
            trace!("ignoring host message without a request (the host's probe)");
            continue;
        };
        connection.send(&handled.reply)?;
        if let Some(plan) = handled.shutdown {
            return Ok(Flow::Shutdown(plan));
        }
    }
    Ok(if received.closed {
        Flow::Closed
    } else {
        Flow::Open
    })
}

fn guest_info() -> GuestInfo {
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
    }
}

/// Reaps every exited child without blocking. Returns `true` when no children are left.
fn reap_children() -> bool {
    loop {
        match waitpid(None, Some(WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::StillAlive) => return false,
            Ok(status) => debug!(?status, "reaped"),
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
    while !reap_children() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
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

/// One control connection from the host. The socket must be non-blocking.
#[derive(Debug)]
pub struct Connection {
    stream: File,
    decoder: FrameDecoder,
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
        }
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

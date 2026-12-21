//! The guest VM: boot on start, supervision, orderly shutdown.
//!
//! One supervisor task owns the VM ([`spawn`]). It boots the VM, waits for `hafen-init` to answer
//! on the control channel and then waits for one of two events: a shutdown request from the
//! daemon ([`Supervisor::shutdown`]) or the VM stopping by itself. Every state change is
//! published through a [`watch`] channel that the gRPC API reads. While the VM runs, it is
//! attached to a [`GuestLink`], through which the containerd handle dials.
//!
//! Once `hafen-init` answers, the supervisor mounts the shared directories ([`GuestSetup`]) and
//! starts the `FSEvents` → inotify bridge (`hafen_fs::Bridge`), which forwards host changes over
//! its own control connection, before it reports the VM as running.
//!
//! Nothing polls. Blocking `hafen-vmm` and control-channel calls run on tokio's blocking pool; a
//! dedicated watcher thread blocks in [`VirtualMachine::wait_for_stop`], which the backend wakes
//! when the VM stops, and hands the reason to the supervisor through a oneshot channel.

use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use hafen_fs::{Bridge, BridgeConfig};
use hafen_guest_api::client::{AttemptError, ClientError, ControlClient, RetryPolicy};
use hafen_guest_api::v1::{Share, ShutdownAction};
use hafen_guest_api::{CONTROL_PORT, FUSE_PORT};
use hafen_vmm::{StopReason, VirtualMachine, VmmError, VsockStream};
use tokio::sync::{oneshot, watch};

use crate::containerd::{GuestLink, VsockConnect};

/// Time the guest gets between `Shutdown` and powering off, minus the guest's grace period:
/// syncing and unmounting after every process has exited.
const POWEROFF_MARGIN: Duration = Duration::from_secs(5);

/// Upper bound for a hard stop to take effect.
const KILL_TIMEOUT: Duration = Duration::from_secs(10);

/// Lifecycle phase of the VM, as reported by the API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase {
    /// The daemon runs without a VM.
    Disabled,
    /// Booting; `hafen-init` has not answered yet.
    Starting,
    /// Running, and `hafen-init` answers.
    Running,
    /// An orderly shutdown is in progress.
    Stopping,
    /// Shut down on purpose.
    Stopped,
    /// Could not boot, or stopped unexpectedly (see [`VmStatus::error`]).
    Failed,
}

impl fmt::Display for Phase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Disabled => "disabled",
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Stopping => "stopping",
            Self::Stopped => "stopped",
            Self::Failed => "failed",
        })
    }
}

/// What the daemon knows about its VM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VmStatus {
    /// The lifecycle phase.
    pub(crate) phase: Phase,
    /// Why the VM is [`Phase::Failed`].
    pub(crate) error: Option<String>,
    /// Guest kernel release (`uname -r`), while [`Phase::Running`] and if the guest reported it.
    pub(crate) kernel_release: Option<String>,
}

impl VmStatus {
    /// The status of a daemon without a VM.
    pub(crate) fn disabled() -> Self {
        Self::new(Phase::Disabled)
    }

    fn new(phase: Phase) -> Self {
        Self {
            phase,
            error: None,
            kernel_release: None,
        }
    }

    fn running(guest: GuestInfo) -> Self {
        Self {
            kernel_release: guest.kernel_release,
            ..Self::new(Phase::Running)
        }
    }

    fn failed(error: String) -> Self {
        Self {
            error: Some(error),
            ..Self::new(Phase::Failed)
        }
    }
}

/// What `hafen-init` reports once it answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GuestInfo {
    pub(crate) init_version: String,
    /// `None` if the guest could not say (the boot does not fail for it).
    pub(crate) kernel_release: Option<String>,
}

/// Timeouts of the lifecycle.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Timeouts {
    /// From `start` until `hafen-init` has answered.
    pub(crate) boot: Duration,
    /// From the shutdown request until the VM must have stopped; then it is stopped hard.
    pub(crate) stop: Duration,
}

impl Timeouts {
    /// The grace period the guest gives its processes between SIGTERM and SIGKILL, chosen so
    /// that the guest powers off within [`Timeouts::stop`].
    fn guest_grace_period(&self) -> Duration {
        self.stop
            .saturating_sub(POWEROFF_MARGIN)
            .max(Duration::from_millis(1))
    }
}

/// What to set up in the guest once it answers.
#[derive(Debug, Clone, Default)]
pub(crate) struct GuestSetup {
    /// Shares to mount, in order.
    pub(crate) shares: Vec<Share>,
    /// Forward host changes in the shares as inotify events; `None` turns the bridge off.
    pub(crate) bridge: Option<BridgeConfig>,
    /// The experimental FUSE transport (RFC 0001): the servers to connect after mounting.
    pub(crate) fuse: Option<FuseSetup>,
}

/// Servers for shares mounted with the experimental FUSE transport.
#[derive(Debug, Clone)]
pub(crate) struct FuseSetup {
    /// Caching and features, the same for every share.
    pub(crate) profile: hafen_fuse::Profile,
    /// Offer verified backing reads to relays with a backing (`hafen_fuse::Config::backing`).
    pub(crate) backing: bool,
    /// One server per share.
    pub(crate) shares: Vec<FuseShare>,
}

/// One share served by `hafen-fuse`.
#[derive(Debug, Clone)]
pub(crate) struct FuseShare {
    /// The tag the guest mounted it with.
    pub(crate) tag: String,
    /// Canonical host directory (as `FSEvents` reports paths).
    pub(crate) root: std::path::PathBuf,
    pub(crate) read_only: bool,
}

/// The validator of `--experimental-fuse-shares=validated`: APFS's data generation of the open
/// host file. Unknown (no cache kept) on volumes without one and while a file is mapped
/// writable.
#[derive(Debug)]
struct ApfsGenerations;

impl hafen_fuse::Generations for ApfsGenerations {
    fn generation(&self, file: &std::fs::File) -> Option<std::num::NonZeroU64> {
        hafen_fs::generation::generation(file)
    }
}

/// Number of threads answering requests per FUSE share.
const FUSE_WORKERS: usize = 8;

/// Connects every FUSE share to its server: one vsock connection to [`FUSE_PORT`] each, the tag
/// first, then the server's session on its own thread until the VM goes away. Blocks while
/// connecting. Returns the servers with their roots, for invalidation.
fn connect_fuse_shares<V: VsockConnect + ?Sized>(
    vm: &V,
    setup: &FuseSetup,
) -> anyhow::Result<Vec<(std::path::PathBuf, Arc<hafen_fuse::Server>)>> {
    use std::io::Write as _;

    let mut servers = Vec::new();
    for share in &setup.shares {
        let server = Arc::new(
            hafen_fuse::Server::new(
                &share.root,
                hafen_fuse::Config {
                    profile: setup.profile.clone(),
                    read_only: share.read_only,
                    generations: setup
                        .profile
                        .validated_cache
                        .then(|| Arc::new(ApfsGenerations) as Arc<dyn hafen_fuse::Generations>),
                    backing: setup.backing,
                    ..hafen_fuse::Config::default()
                },
            )
            .with_context(|| format!("cannot serve {}", share.root.display()))?,
        );
        let mut stream = vm
            .connect_port(FUSE_PORT)
            .with_context(|| format!("cannot connect FUSE share {}", share.tag))?;
        stream
            .write_all(format!("{}\n", share.tag).as_bytes())
            .context("cannot send the FUSE share's tag")?;
        let reader = stream.try_clone().context("cannot clone the FUSE stream")?;
        let session = Arc::clone(&server);
        let tag = share.tag.clone();
        std::thread::Builder::new()
            .name(format!("fuse-{tag}"))
            .spawn(move || {
                let result = hafen_fuse::serve(
                    &session,
                    hafen_fuse::StreamSource::requests(reader),
                    Arc::new(hafen_fuse::StreamSink::new(stream)),
                    FUSE_WORKERS,
                );
                match result {
                    Ok(()) => tracing::info!(tag, "FUSE share session ended"),
                    Err(error) => tracing::warn!(tag, %error, "FUSE share session failed"),
                }
                tracing::debug!(tag, requests = %session.stats().to_json(), "FUSE requests");
            })
            .context("cannot start the FUSE session thread")?;
        servers.push((share.root.clone(), server));
    }
    Ok(servers)
}

/// Drops the guest's cached entries for the changed host paths, in the share each lies in.
fn invalidate(
    servers: &[(std::path::PathBuf, Arc<hafen_fuse::Server>)],
    changes: &[hafen_fs::Change],
) {
    for (root, server) in servers {
        let paths: Vec<&std::path::Path> = changes
            .iter()
            .filter_map(|change| change.path.strip_prefix(root).ok())
            .collect();
        if !paths.is_empty() {
            server.invalidate(&paths);
        }
    }
}

/// Calls on an open control connection to `hafen-init`. All methods block.
pub(crate) trait GuestControl: Send {
    /// Mounts virtiofs shares.
    fn mount_shares(&mut self, shares: Vec<Share>) -> anyhow::Result<()>;

    /// Raises inotify events for changed guest paths.
    fn notify_file_changes(&mut self, paths: Vec<String>) -> anyhow::Result<()>;
}

impl GuestControl for ControlClient<VsockStream> {
    fn mount_shares(&mut self, shares: Vec<Share>) -> anyhow::Result<()> {
        ControlClient::mount_shares(self, shares).context("MountShares request failed")
    }

    fn notify_file_changes(&mut self, paths: Vec<String>) -> anyhow::Result<()> {
        ControlClient::notify_file_changes(self, paths)
            .map(drop)
            .context("NotifyFileChanges request failed")
    }
}

/// What the supervisor needs from a VM. Every [`VirtualMachine`] implements it, talking to
/// `hafen-init` over the control channel; tests use a fake. All methods block.
pub(crate) trait GuestVm: VsockConnect {
    /// Boots the VM.
    fn start(&self) -> Result<(), VmmError>;

    /// Stops the VM immediately (power cord).
    fn kill(&self) -> Result<(), VmmError>;

    /// Blocks until the VM has stopped, without polling.
    fn wait_for_stop(&self) -> Result<StopReason, VmmError>;

    /// Waits up to `timeout` until `hafen-init` answers; returns what it reports.
    fn wait_for_guest(&self, timeout: Duration) -> anyhow::Result<GuestInfo>;

    /// Asks `hafen-init` to stop its processes (SIGTERM, `grace_period`, SIGKILL) and power off.
    /// Returns once the guest accepted, not when the VM has stopped.
    fn request_shutdown(&self, grace_period: Duration) -> anyhow::Result<()>;

    /// Opens a control connection to the running guest.
    fn control(&self) -> anyhow::Result<Box<dyn GuestControl>>;
}

impl<V: VirtualMachine + 'static> VsockConnect for V {
    fn connect_port(&self, port: u32) -> Result<VsockStream, VmmError> {
        VirtualMachine::connect_vsock(self, port)
    }
}

impl<V: VirtualMachine + 'static> GuestVm for V {
    fn start(&self) -> Result<(), VmmError> {
        VirtualMachine::start(self)
    }

    fn kill(&self) -> Result<(), VmmError> {
        VirtualMachine::stop(self)
    }

    fn wait_for_stop(&self) -> Result<StopReason, VmmError> {
        VirtualMachine::wait_for_stop(self, None)
    }

    fn wait_for_guest(&self, timeout: Duration) -> anyhow::Result<GuestInfo> {
        let mut client = connect(self, timeout)?;
        let init_version = client.hello().init_version.clone();
        let kernel_release = match client.get_info() {
            Ok(info) => Some(info.kernel_release).filter(|r| !r.is_empty()),
            Err(error) => {
                tracing::warn!(%error, "the guest did not report its kernel");
                None
            }
        };
        Ok(GuestInfo {
            init_version,
            kernel_release,
        })
    }

    fn request_shutdown(&self, grace_period: Duration) -> anyhow::Result<()> {
        // The guest is up, so a connection succeeds at once or not at all.
        let mut client = connect(self, Duration::from_secs(2))?;
        client.set_request_timeout(Duration::from_secs(5))?;
        client
            .shutdown(ShutdownAction::PowerOff, grace_period)
            .context("Shutdown request failed")
    }

    fn control(&self) -> anyhow::Result<Box<dyn GuestControl>> {
        let mut client = connect(self, Duration::from_secs(2))?;
        client.set_request_timeout(Duration::from_secs(10))?;
        Ok(Box::new(client))
    }
}

/// Opens a control connection, retrying while the guest boots. A backend error means the guest
/// does not listen yet; anything else, or a VM that no longer runs, ends the retries.
fn connect<V: VirtualMachine>(
    vm: &V,
    timeout: Duration,
) -> Result<ControlClient<VsockStream>, ClientError> {
    let policy = RetryPolicy {
        timeout,
        ..RetryPolicy::default()
    };
    ControlClient::connect(&policy, || match vm.connect_vsock(CONTROL_PORT) {
        Ok(stream) => Ok(stream),
        Err(error @ VmmError::Backend { .. }) if vm.state() == hafen_vmm::VmState::Running => {
            Err(AttemptError::retry(error))
        }
        Err(error) => Err(AttemptError::fatal(error)),
    })
}

/// Handle of the supervisor task.
#[derive(Debug)]
pub(crate) struct Supervisor {
    shutdown: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

impl Supervisor {
    /// Shuts the VM down in order and returns once it has stopped (or never ran). The VM gets
    /// [`Timeouts::stop`], then it is stopped hard.
    pub(crate) async fn shutdown(self) {
        // Fails only if the supervisor has already ended (boot failed, VM stopped by itself).
        let _ = self.shutdown.send(());
        if let Err(error) = self.task.await {
            tracing::error!(%error, "VM supervisor failed");
        }
    }
}

/// Starts the supervisor: creates the VM with `create`, boots it and keeps `status` up to date.
/// The VM is attached to `link` while it is running. Returns at once; the boot runs in the
/// background.
pub(crate) fn spawn<V, F>(
    create: F,
    status: watch::Sender<VmStatus>,
    link: GuestLink,
    timeouts: Timeouts,
    setup: GuestSetup,
) -> Supervisor
where
    V: GuestVm,
    F: FnOnce() -> anyhow::Result<V> + Send + 'static,
{
    let (shutdown, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(async move {
        supervise(create, status, &link, timeouts, setup, shutdown_rx).await;
        // Whatever way the VM ended, nobody may dial through it any more.
        link.detach();
    });
    Supervisor { shutdown, task }
}

async fn supervise<V, F>(
    create: F,
    status: watch::Sender<VmStatus>,
    link: &GuestLink,
    timeouts: Timeouts,
    setup: GuestSetup,
    mut shutdown: oneshot::Receiver<()>,
) where
    V: GuestVm,
    F: FnOnce() -> anyhow::Result<V> + Send + 'static,
{
    status.send_replace(VmStatus::new(Phase::Starting));
    let started = Instant::now();
    // Creating and starting are not interrupted by a shutdown request: both are short
    // (milliseconds), and the VM must not be left half-started.
    let vm = match blocking(move || {
        let vm = Arc::new(create().context("cannot create the VM")?);
        vm.start().context("cannot start the VM")?;
        Ok(vm)
    })
    .await
    {
        Ok(vm) => vm,
        Err(error) => {
            let error = format!("{error:#}");
            tracing::error!(%error, "VM did not boot");
            status.send_replace(VmStatus::failed(error));
            return;
        }
    };
    let mut stopped = watch_for_stop(Arc::clone(&vm));
    tracing::info!("VM started, waiting for hafen-init");

    let answer = {
        let vm = Arc::clone(&vm);
        blocking(move || vm.wait_for_guest(timeouts.boot))
    };
    let guest = tokio::select! {
        result = answer => match result {
            Ok(guest) => {
                tracing::info!(
                    init_version = guest.init_version,
                    kernel = guest.kernel_release.as_deref().unwrap_or("unknown"),
                    boot_ms = started.elapsed().as_millis(),
                    "hafen-init answers"
                );
                guest
            }
            Err(error) => {
                let error = format!("hafen-init did not answer: {error:#}");
                tracing::error!(%error, "VM did not boot; stopping it");
                status.send_replace(VmStatus::failed(error));
                kill(&vm, &mut stopped).await;
                return;
            }
        },
        reason = &mut stopped => {
            fail_unexpected(&status, &reason);
            return;
        }
        _ = &mut shutdown => {
            // The guest cannot take an orderly shutdown before it answers.
            tracing::info!("shutdown during boot, stopping the VM");
            status.send_replace(VmStatus::new(Phase::Stopping));
            kill(&vm, &mut stopped).await;
            status.send_replace(VmStatus::new(Phase::Stopped));
            return;
        }
    };

    let bridge = set_up_guest(&vm, setup).await;
    tracing::info!(boot_ms = started.elapsed().as_millis(), "VM running");
    link.attach(Arc::clone(&vm) as Arc<dyn VsockConnect>);
    status.send_replace(VmStatus::running(guest));

    tokio::select! {
        reason = &mut stopped => {
            link.detach();
            fail_unexpected(&status, &reason);
        }
        _ = &mut shutdown => {
            link.detach();
            status.send_replace(VmStatus::new(Phase::Stopping));
            // No more file events into a guest that shuts down.
            stop_bridge(bridge).await;
            stop_in_order(&vm, &mut stopped, timeouts).await;
            status.send_replace(VmStatus::new(Phase::Stopped));
            return;
        }
    }
    stop_bridge(bridge).await;
}

/// Mounts the shares and starts the file change bridge. Failures are logged, not fatal: the VM
/// is still useful without bind mounts.
async fn set_up_guest<V: GuestVm>(vm: &Arc<V>, setup: GuestSetup) -> Option<Bridge> {
    if setup.shares.is_empty() {
        return None;
    }
    let count = setup.shares.len();
    let mounted = {
        let vm = Arc::clone(vm);
        let shares = setup.shares;
        blocking(move || vm.control()?.mount_shares(shares)).await
    };
    if let Err(error) = mounted {
        tracing::error!(error = %format!("{error:#}"), "cannot mount the shared directories");
        return None;
    }
    tracing::info!(shares = count, "shared directories mounted");
    let servers = match setup.fuse {
        Some(fuse) => {
            let vm = Arc::clone(vm);
            match blocking(move || connect_fuse_shares(&*vm, &fuse)).await {
                Ok(servers) => {
                    tracing::warn!(
                        shares = servers.len(),
                        "EXPERIMENTAL: shares served by Hafen's FUSE server (RFC 0001)"
                    );
                    servers
                }
                Err(error) => {
                    // The guest aborts mounts nobody connects (ENOTCONN, no hang).
                    tracing::error!(error = %format!("{error:#}"), "cannot connect the FUSE shares");
                    return None;
                }
            }
        }
        None => Vec::new(),
    };
    let config = setup.bridge?;
    let vm = Arc::clone(vm);
    let started = blocking(move || {
        let mut control: Option<Box<dyn GuestControl>> = None;
        let notify = move |paths: Vec<String>| {
            if control.is_none() {
                control = Some(vm.control().map_err(|e| format!("{e:#}"))?);
            }
            let result = control
                .as_mut()
                .map_or_else(|| Ok(()), |c| c.notify_file_changes(paths));
            if result.is_err() {
                // Reconnect for the next batch.
                control = None;
            }
            result.map_err(|e| format!("{e:#}"))
        };
        if servers.is_empty() {
            Ok(Bridge::start(config, notify)?)
        } else {
            Ok(Bridge::start_with(
                config,
                move |changes| invalidate(&servers, changes),
                notify,
            )?)
        }
    })
    .await;
    match started {
        Ok(bridge) => {
            tracing::info!("forwarding host file changes into the guest (FSEvents → inotify)");
            Some(bridge)
        }
        Err(error) => {
            tracing::warn!(error = %format!("{error:#}"), "cannot watch the shared directories");
            None
        }
    }
}

/// Stops the bridge; joining its thread blocks, so it runs on the blocking pool.
async fn stop_bridge(bridge: Option<Bridge>) {
    if let Some(bridge) = bridge {
        let _ = blocking(move || {
            drop(bridge);
            Ok(())
        })
        .await;
    }
}

/// The reason from the watcher thread; `Err` if it ended without one.
type StopEvent = Result<Result<StopReason, VmmError>, oneshot::error::RecvError>;

/// Starts a thread that blocks until the VM stops and then reports why. Blocking in the
/// backend's wait costs no CPU; the thread ends with the VM.
fn watch_for_stop<V: GuestVm>(vm: Arc<V>) -> oneshot::Receiver<Result<StopReason, VmmError>> {
    let (sender, receiver) = oneshot::channel();
    let spawned = std::thread::Builder::new()
        .name("hafen-vm-watch".into())
        .spawn(move || {
            // The receiver is gone only if the supervisor ended; nobody is left to tell.
            let _ = sender.send(vm.wait_for_stop());
        });
    if let Err(error) = spawned {
        // Without the thread the stop event never arrives; the receiver reports `RecvError`.
        tracing::error!(%error, "cannot start the VM watcher thread");
    }
    receiver
}

fn describe(event: &StopEvent) -> String {
    match event {
        Ok(Ok(StopReason::Guest)) => "the guest powered off".into(),
        Ok(Ok(StopReason::Host)) => "stopped by the host".into(),
        Ok(Ok(StopReason::Error(message))) => format!("hypervisor error: {message}"),
        Ok(Err(error)) => format!("cannot wait for the VM: {error}"),
        Err(_) => "the VM watcher ended".into(),
    }
}

fn fail_unexpected(status: &watch::Sender<VmStatus>, event: &StopEvent) {
    let error = format!("the VM stopped unexpectedly: {}", describe(event));
    tracing::error!(%error, "VM stopped");
    status.send_replace(VmStatus::failed(error));
}

/// Asks the guest to power off and waits; stops the VM hard if that fails or takes too long.
async fn stop_in_order<V: GuestVm>(
    vm: &Arc<V>,
    stopped: &mut oneshot::Receiver<Result<StopReason, VmmError>>,
    timeouts: Timeouts,
) {
    let deadline = tokio::time::Instant::now() + timeouts.stop;
    let grace_period = timeouts.guest_grace_period();
    tracing::info!(?grace_period, "asking the guest to shut down");
    let request = {
        let vm = Arc::clone(vm);
        blocking(move || vm.request_shutdown(grace_period))
    };
    let requested = tokio::select! {
        result = request => result,
        // The guest stopped before it answered: done.
        event = &mut *stopped => {
            tracing::info!(reason = %describe(&event), "VM stopped");
            return;
        }
    };
    if let Err(error) = requested {
        tracing::warn!(error = %format!("{error:#}"), "orderly shutdown failed, stopping the VM");
        kill(vm, stopped).await;
        return;
    }
    if let Ok(event) = tokio::time::timeout_at(deadline, &mut *stopped).await {
        tracing::info!(reason = %describe(&event), "VM stopped");
    } else {
        tracing::warn!(timeout = ?timeouts.stop, "the guest did not power off, stopping the VM");
        kill(vm, stopped).await;
    }
}

/// Stops the VM hard and waits for the stop event.
async fn kill<V: GuestVm>(
    vm: &Arc<V>,
    stopped: &mut oneshot::Receiver<Result<StopReason, VmmError>>,
) {
    let result = {
        let vm = Arc::clone(vm);
        blocking(move || vm.kill().context("hard stop failed")).await
    };
    if let Err(error) = result {
        // Typically the VM stopped by itself in the meantime; the wait below tells.
        tracing::debug!(error = %format!("{error:#}"), "hard stop");
    }
    if let Ok(event) = tokio::time::timeout(KILL_TIMEOUT, stopped).await {
        tracing::info!(reason = %describe(&event), "VM stopped");
    } else {
        tracing::error!(timeout = ?KILL_TIMEOUT, "the VM did not stop");
    }
}

/// Runs blocking `f` on tokio's blocking pool.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .context("blocking VM task panicked")?
}

#[cfg(test)]
mod tests {
    use std::sync::{Condvar, Mutex};

    use super::*;

    /// How the fake guest behaves.
    #[derive(Debug, Clone, Copy, Default)]
    #[allow(clippy::struct_excessive_bools, reason = "independent test switches")]
    struct Behavior {
        start_fails: bool,
        /// `hafen-init` never answers: `wait_for_guest` blocks until the VM stops, then fails.
        guest_silent: bool,
        /// The guest accepts `Shutdown` but never powers off.
        ignores_shutdown: bool,
        /// `MountShares` fails.
        mount_fails: bool,
    }

    #[derive(Debug, Default)]
    struct Inner {
        stopped: Option<StopReason>,
        started: bool,
        kills: u32,
        shutdown_grace: Option<Duration>,
        mounted: Vec<Share>,
    }

    /// A VM whose stop is signalled through a condition variable, like the real backend.
    #[derive(Debug, Default)]
    struct FakeVm {
        behavior: Behavior,
        inner: Mutex<Inner>,
        changed: Condvar,
    }

    impl FakeVm {
        fn new(behavior: Behavior) -> Arc<Self> {
            Arc::new(Self {
                behavior,
                ..Self::default()
            })
        }

        fn set_stopped(&self, reason: StopReason) {
            let mut inner = self.inner.lock().expect("lock");
            inner.stopped.get_or_insert(reason);
            self.changed.notify_all();
        }

        fn inner(&self) -> std::sync::MutexGuard<'_, Inner> {
            self.inner.lock().expect("lock")
        }

        fn wait_until_stopped(&self) -> StopReason {
            let inner = self.inner();
            let inner = self
                .changed
                .wait_while(inner, |i| i.stopped.is_none())
                .expect("lock");
            inner.stopped.clone().expect("stopped")
        }
    }

    /// The supervisor owns its VM; the test keeps a second handle.
    struct Shared(Arc<FakeVm>);

    impl std::ops::Deref for Shared {
        type Target = FakeVm;
        fn deref(&self) -> &FakeVm {
            &self.0
        }
    }

    impl VsockConnect for Shared {
        fn connect_port(&self, port: u32) -> Result<VsockStream, VmmError> {
            Err(VmmError::Backend {
                operation: "vsock connect",
                message: format!("the fake has no port {port}"),
            })
        }
    }

    impl GuestVm for Shared {
        fn start(&self) -> Result<(), VmmError> {
            if self.behavior.start_fails {
                return Err(VmmError::Backend {
                    operation: "start",
                    message: "no entitlement".into(),
                });
            }
            self.inner().started = true;
            Ok(())
        }

        fn kill(&self) -> Result<(), VmmError> {
            self.inner().kills += 1;
            self.set_stopped(StopReason::Host);
            Ok(())
        }

        fn wait_for_stop(&self) -> Result<StopReason, VmmError> {
            Ok(self.wait_until_stopped())
        }

        fn wait_for_guest(&self, _timeout: Duration) -> anyhow::Result<GuestInfo> {
            if self.behavior.guest_silent {
                self.wait_until_stopped();
                anyhow::bail!("the VM stopped");
            }
            Ok(GuestInfo {
                init_version: "0.0.0-test".into(),
                kernel_release: Some("6.12.0-test".into()),
            })
        }

        fn request_shutdown(&self, grace_period: Duration) -> anyhow::Result<()> {
            self.inner().shutdown_grace = Some(grace_period);
            if !self.behavior.ignores_shutdown {
                self.set_stopped(StopReason::Guest);
            }
            Ok(())
        }

        fn control(&self) -> anyhow::Result<Box<dyn GuestControl>> {
            Ok(Box::new(FakeControl(Arc::clone(&self.0))))
        }
    }

    struct FakeControl(Arc<FakeVm>);

    impl GuestControl for FakeControl {
        fn mount_shares(&mut self, shares: Vec<Share>) -> anyhow::Result<()> {
            if self.0.behavior.mount_fails {
                anyhow::bail!("no such device");
            }
            self.0.inner().mounted.extend(shares);
            Ok(())
        }

        fn notify_file_changes(&mut self, _paths: Vec<String>) -> anyhow::Result<()> {
            Ok(())
        }
    }

    const TIMEOUTS: Timeouts = Timeouts {
        boot: Duration::from_secs(1),
        stop: Duration::from_secs(15),
    };

    fn start(vm: &Arc<FakeVm>) -> (Supervisor, watch::Receiver<VmStatus>) {
        start_linked(vm, GuestLink::default())
    }

    fn start_linked(vm: &Arc<FakeVm>, link: GuestLink) -> (Supervisor, watch::Receiver<VmStatus>) {
        let (sender, receiver) = watch::channel(VmStatus::disabled());
        let vm = Arc::clone(vm);
        (
            spawn(move || Ok(Shared(vm)), sender, link, TIMEOUTS, setup()),
            receiver,
        )
    }

    /// One share, no bridge (that needs `FSEvents` and a real file system).
    fn setup() -> GuestSetup {
        GuestSetup {
            shares: vec![Share {
                tag: "hafen0".into(),
                mount_point: "/Users".into(),
                read_only: false,
                transport: 0,
                read_ahead_kb: 0,
                backing_tag: String::new(),
            }],
            bridge: None,
            fuse: None,
        }
    }

    async fn wait_for(status: &mut watch::Receiver<VmStatus>, phase: Phase) -> VmStatus {
        let waited = tokio::time::timeout(
            Duration::from_secs(5),
            status.wait_for(|s| s.phase == phase),
        )
        .await
        .map(|result| result.expect("supervisor alive").clone());
        waited.unwrap_or_else(|_| panic!("no {phase} within 5 s, last: {:?}", *status.borrow()))
    }

    #[tokio::test]
    async fn boots_and_shuts_down_in_order() {
        let vm = FakeVm::new(Behavior::default());
        let (supervisor, mut status) = start(&vm);
        let running = wait_for(&mut status, Phase::Running).await;
        assert!(vm.inner().started);
        assert_eq!(running.kernel_release.as_deref(), Some("6.12.0-test"));
        assert_eq!(vm.inner().mounted, setup().shares, "mounted before running");

        supervisor.shutdown().await;
        assert_eq!(*status.borrow(), VmStatus::new(Phase::Stopped));
        let inner = vm.inner();
        assert_eq!(inner.stopped, Some(StopReason::Guest));
        assert_eq!(inner.kills, 0, "no hard stop");
        assert_eq!(inner.shutdown_grace, Some(Duration::from_secs(10)));
    }

    #[tokio::test(start_paused = true)]
    async fn stops_hard_when_the_guest_does_not_power_off() {
        let vm = FakeVm::new(Behavior {
            ignores_shutdown: true,
            ..Behavior::default()
        });
        let (supervisor, mut status) = start(&vm);
        wait_for(&mut status, Phase::Running).await;

        supervisor.shutdown().await;
        assert_eq!(status.borrow().phase, Phase::Stopped);
        assert_eq!(vm.inner().kills, 1);
        assert_eq!(vm.inner().stopped, Some(StopReason::Host));
    }

    #[tokio::test]
    async fn detects_an_unexpected_stop() {
        let vm = FakeVm::new(Behavior::default());
        let (supervisor, mut status) = start(&vm);
        wait_for(&mut status, Phase::Running).await;

        vm.set_stopped(StopReason::Error("guest crashed".into()));
        let failed = wait_for(&mut status, Phase::Failed).await;
        let error = failed.error.expect("error");
        assert!(error.contains("unexpectedly"), "{error}");
        assert!(error.contains("guest crashed"), "{error}");

        // Shutting down a stopped VM is a no-op.
        supervisor.shutdown().await;
        assert_eq!(status.borrow().phase, Phase::Failed);
        assert_eq!(vm.inner().kills, 0);
    }

    #[tokio::test]
    async fn a_failed_start_is_reported() {
        let vm = FakeVm::new(Behavior {
            start_fails: true,
            ..Behavior::default()
        });
        let (supervisor, mut status) = start(&vm);
        let failed = wait_for(&mut status, Phase::Failed).await;
        let error = failed.error.expect("error");
        assert!(error.contains("cannot start the VM"), "{error}");
        assert!(error.contains("no entitlement"), "{error}");
        supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn a_failed_create_is_reported() {
        let (sender, mut status) = watch::channel(VmStatus::disabled());
        let supervisor = spawn(
            || -> anyhow::Result<Shared> { anyhow::bail!("kernel /x/Image: not found") },
            sender,
            GuestLink::default(),
            TIMEOUTS,
            GuestSetup::default(),
        );
        let failed = wait_for(&mut status, Phase::Failed).await;
        assert!(failed.error.expect("error").contains("/x/Image"));
        supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn a_silent_guest_fails_the_boot_and_stops_the_vm() {
        let vm = FakeVm::new(Behavior {
            guest_silent: true,
            ..Behavior::default()
        });
        let (sender, mut status) = watch::channel(VmStatus::disabled());
        let fake = Arc::clone(&vm);
        let supervisor = spawn(
            move || Ok(Shared(fake)),
            sender,
            GuestLink::default(),
            TIMEOUTS,
            GuestSetup::default(),
        );
        // The fake blocks until stopped; stand in for the backend's connect timeout.
        wait_for(&mut status, Phase::Starting).await;
        let killer = Arc::clone(&vm);
        tokio::task::spawn_blocking(move || {
            std::thread::sleep(Duration::from_millis(50));
            killer.set_stopped(StopReason::Error("boot hung".into()));
        });
        let failed = wait_for(&mut status, Phase::Failed).await;
        assert!(failed.error.is_some());
        supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn shutdown_during_boot_stops_the_vm_hard() {
        let vm = FakeVm::new(Behavior {
            guest_silent: true,
            ..Behavior::default()
        });
        let (supervisor, mut status) = start(&vm);
        wait_for(&mut status, Phase::Starting).await;

        supervisor.shutdown().await;
        assert_eq!(status.borrow().phase, Phase::Stopped);
        assert_eq!(vm.inner().kills, 1);
    }

    #[tokio::test]
    async fn a_failed_mount_does_not_fail_the_vm() {
        let vm = FakeVm::new(Behavior {
            mount_fails: true,
            ..Behavior::default()
        });
        let (supervisor, mut status) = start(&vm);
        let running = wait_for(&mut status, Phase::Running).await;
        assert_eq!(running.error, None);
        assert_eq!(vm.inner().mounted, []);
        supervisor.shutdown().await;
        assert_eq!(status.borrow().phase, Phase::Stopped);
    }

    #[tokio::test]
    async fn the_vm_is_linked_only_while_it_runs() {
        let vm = FakeVm::new(Behavior::default());
        let link = GuestLink::default();
        let (supervisor, mut status) = start_linked(&vm, link.clone());
        wait_for(&mut status, Phase::Running).await;
        assert!(link.is_attached(), "attached once running");
        supervisor.shutdown().await;
        assert!(!link.is_attached(), "detached after the shutdown");

        let vm = FakeVm::new(Behavior::default());
        let (supervisor, mut status) = start_linked(&vm, link.clone());
        wait_for(&mut status, Phase::Running).await;
        vm.set_stopped(StopReason::Error("guest crashed".into()));
        wait_for(&mut status, Phase::Failed).await;
        assert!(!link.is_attached(), "detached after an unexpected stop");
        supervisor.shutdown().await;
    }

    #[test]
    fn grace_period_leaves_room_to_power_off() {
        assert_eq!(TIMEOUTS.guest_grace_period(), Duration::from_secs(10));
        let short = Timeouts {
            stop: Duration::from_secs(2),
            ..TIMEOUTS
        };
        assert_eq!(short.guest_grace_period(), Duration::from_millis(1));
    }
}

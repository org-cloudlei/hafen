//! The daemon's connection to containerd in the guest.
//!
//! [`connect`] returns a [`Containerd`] handle that dials through the running VM: a vsock
//! connection to [`CONTAINERD_PORT`], which `hafen-init` relays to containerd's socket. The
//! handle exists for the daemon's whole life; it only connects on the first request and dials
//! again after the VM restarted or the connection broke (see `hafen-containerd`). While no VM
//! runs, requests fail at once with `Unavailable`.
//!
//! [`GuestLink`] is how the handle finds the VM: the supervisor ([`crate::vm`]) attaches the VM
//! when it is running and detaches it when it stops. It also serves the Docker API's other
//! guest needs ([`Guest`]): reading files from container root file systems, copying image
//! content into new volumes and reading container processes for `docker top` (control requests),
//! and connecting containers' standard streams ([`STDIO_PORT`]), exports ([`EXPORT_PORT`]) and
//! file copies ([`ARCHIVE_PORT`]).
//! [`buildkit`] dials `buildkitd` over [`BUILDKIT_PORT`]. The first connection starts it.
//!
//! Control requests reuse up to [`IDLE_CONTROL_CONNECTIONS`] idle control connections to the
//! attached VM instead of connecting and waiting for `Hello` each time (`GuestLink::control`):
//! a container's start and exit send up to six of them. Attaching or detaching a VM closes them.

use std::io;
use std::os::fd::OwnedFd;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use hafen_api::v1::{GuestService, GuestServiceState};
use hafen_api_docker::containerd::{Guest, Workdir};
use hafen_api_docker::volumes::runtime::SubpathError;
use hafen_buildkit::Buildkit;
use hafen_containerd::Containerd;
use hafen_containerd::types::Mount;
use hafen_guest_api::client::{ClientError, ControlClient, GuestErrorCode};
use hafen_guest_api::v1::{
    GetInfoResponse, ListProcessesResponse, ReadStatsResponse, RootfsMount, ServiceState,
    ServiceStatus, StatsTarget, SubpathFailure, SubpathFailureKind, SubpathMount, WorkdirState,
};
use hafen_guest_api::{
    ARCHIVE_PORT, BUILDKIT_PORT, CONTAINERD_PORT, CONTROL_PORT, DOCKER_CONNECTED, DOCKER_PORT,
    EXPORT_PORT, REGISTRY_PORT, STDIO_PORT,
};
use hafen_vmm::{VmmError, VsockStream};
use tokio::net::UnixStream;

/// Opens vsock connections to the guest. Blocking.
pub(crate) trait VsockConnect: Send + Sync + 'static {
    /// A stream to `port` in the guest.
    fn connect_port(&self, port: u32) -> Result<VsockStream, VmmError>;
}

/// The VM to dial through, while one is running. Cheap to clone; clones share the slot.
#[derive(Clone, Default)]
pub(crate) struct GuestLink(Arc<Mutex<Slot>>);

/// Most control connections kept open between requests. A `run` sends its guest requests one
/// after another except for two at once (`ConfigureSandbox` while the user's files are read), so
/// two cover it. `hafen-init` accepts eight control connections at a time; requests beyond
/// these two open their own connections as before, and those are closed after use.
const IDLE_CONTROL_CONNECTIONS: usize = 2;

#[derive(Default)]
struct Slot {
    vm: Option<Arc<dyn VsockConnect>>,
    /// Changes whenever a VM is attached or detached. A control connection is only kept for the
    /// VM it was opened to: one taken out before the change is closed when it comes back.
    generation: u64,
    /// Control connections to `vm` that answered their last request and wait for the next one.
    idle: Vec<ControlClient<VsockStream>>,
}

impl Slot {
    /// Forgets the VM's connections. They are returned so the caller closes them after unlocking.
    fn replace(&mut self, vm: Option<Arc<dyn VsockConnect>>) -> Vec<ControlClient<VsockStream>> {
        self.vm = vm;
        self.generation += 1;
        std::mem::take(&mut self.idle)
    }
}

impl std::fmt::Debug for GuestLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("GuestLink")
            .field(&self.current().is_some())
            .finish()
    }
}

impl GuestLink {
    /// Dial through `vm` from now on. Control connections to an earlier VM are closed.
    pub(crate) fn attach(&self, vm: Arc<dyn VsockConnect>) {
        drop(self.slot().replace(Some(vm)));
    }

    /// No VM to dial through any more. Its idle control connections are closed.
    pub(crate) fn detach(&self) {
        drop(self.slot().replace(None));
    }

    fn slot(&self) -> std::sync::MutexGuard<'_, Slot> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Is a VM attached?
    #[cfg(test)]
    pub(crate) fn is_attached(&self) -> bool {
        self.current().is_some()
    }

    fn current(&self) -> Option<Arc<dyn VsockConnect>> {
        self.slot().vm.clone()
    }

    /// Keep a stream ready for PID 1 to pair with the next Docker socket client.
    pub(crate) async fn accept_docker(&self) -> io::Result<UnixStream> {
        let stream = self.dial(DOCKER_PORT, "Docker socket relay").await?;
        docker_client(stream).await
    }

    /// A connection to `port` in the guest, `what` naming the service in errors. The blocking
    /// vsock connect runs on tokio's blocking pool.
    async fn dial(&self, port: u32, what: &str) -> io::Result<UnixStream> {
        let vm = self
            .current()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "the VM is not running"))?;
        let stream = tokio::task::spawn_blocking(move || vm.connect_port(port))
            .await
            .map_err(io::Error::other)?
            .map_err(|error| {
                io::Error::new(
                    io::ErrorKind::ConnectionRefused,
                    format!("cannot reach {what} in the VM: {error}"),
                )
            })?;
        // The backend hands over a connected stream socket.
        let socket = std::os::unix::net::UnixStream::from(OwnedFd::from(stream));
        socket.set_nonblocking(true)?;
        UnixStream::from_std(socket)
    }
}

async fn docker_client(mut stream: UnixStream) -> io::Result<UnixStream> {
    use tokio::io::AsyncReadExt as _;

    if stream.read_u8().await? != DOCKER_CONNECTED {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid Docker relay greeting",
        ));
    }
    Ok(stream)
}

/// Registry connections for `hafen-api-docker`'s registry client: each one is a connection to
/// `hafen-init`'s `REGISTRY_PORT`, which connects to the registry from the guest (TLS there).
impl hafen_api_docker::registry::Dialer for GuestLink {
    fn dial(
        &self,
        target: hafen_api_docker::registry::Target,
    ) -> std::pin::Pin<
        Box<
            dyn Future<Output = Result<hafen_api_docker::registry::Connection, String>> + Send + '_,
        >,
    > {
        Box::pin(async move {
            let stream = GuestLink::dial(self, REGISTRY_PORT, "the registry relay")
                .await
                .map_err(|error| error.to_string())?;
            let stream = hafen_api_docker::registry::guest_handshake(stream, &target).await?;
            Ok(Box::new(stream) as hafen_api_docker::registry::Connection)
        })
    }
}

/// How long reading root file system files may take, handshake included.
const READ_FILES_TIMEOUT: Duration = Duration::from_secs(10);

/// How long reading the `/proc` entries of one batch of container processes (`docker top`) may
/// take, handshake included.
const LIST_PROCESSES_TIMEOUT: Duration = Duration::from_secs(10);

/// How long reading the guest's statistics may take (`docker stats`, once a second while a
/// client watches): a few small `/proc` reads.
const READ_STATS_TIMEOUT: Duration = Duration::from_secs(5);

/// How long copying image content into a new volume may take: content of any size, but
/// `docker create` waits for it.
const COPY_UP_TIMEOUT: Duration = Duration::from_secs(600);

fn workdir(state: WorkdirState) -> Workdir {
    match state {
        WorkdirState::Exists | WorkdirState::Unspecified => Workdir::Exists,
        WorkdirState::Created => Workdir::Created,
        WorkdirState::NotADirectory => Workdir::NotADirectory,
    }
}

/// The outcome of `MountSubpaths`: the client's mistakes apart from the engine's failures.
fn subpath_result(answer: Result<Option<SubpathFailure>, ClientError>) -> Result<(), SubpathError> {
    match answer {
        Ok(None) => Ok(()),
        Ok(Some(failure)) => Err(match failure.kind() {
            SubpathFailureKind::NotAccessible => SubpathError::NotAccessible(failure.message),
            SubpathFailureKind::EscapesBase => SubpathError::EscapesBase(failure.message),
            SubpathFailureKind::Unspecified => SubpathError::Failed(format!(
                "the guest cannot mount the volume subpath: {}",
                failure.message
            )),
        }),
        Err(ClientError::Guest(error)) if error.code == GuestErrorCode::Unsupported => {
            Err(SubpathError::Failed(
                "the guest is older than volume subpaths; update it (cargo xtask install-vm)"
                    .to_owned(),
            ))
        }
        Err(error) => Err(SubpathError::Failed(format!(
            "the guest cannot mount the volume subpath: {error}"
        ))),
    }
}

/// A container ID no container has (Docker's are 64 hex digits): unmounting its subpaths
/// changes nothing and tells whether the guest knows `UnmountSubpaths` at all.
const SUBPATH_PROBE_ID: &str = "hafen-subpath-probe";

/// Whether the answer to the probe shows a guest that resolves volume subpaths. Anything but a
/// plain success refuses, so an older guest never sees a subpath it would ignore.
fn subpath_support(answer: Result<(), ClientError>) -> Result<(), String> {
    match answer {
        Ok(()) => Ok(()),
        Err(ClientError::Guest(error)) if error.code == GuestErrorCode::Unsupported => Err(
            "the guest is older than volume subpaths; update it (cargo xtask install-vm)"
                .to_owned(),
        ),
        Err(error) => Err(format!(
            "the guest cannot confirm that it resolves volume subpaths: {error}"
        )),
    }
}

fn rootfs_mounts(mounts: Vec<Mount>) -> Vec<RootfsMount> {
    mounts
        .into_iter()
        .map(|mount| RootfsMount {
            r#type: mount.r#type,
            source: mount.source,
            options: mount.options,
        })
        .collect()
}

impl GuestLink {
    /// Runs `call` on a control connection to the guest, on tokio's blocking pool.
    pub(crate) async fn control<T: Send + 'static>(
        &self,
        timeout: Duration,
        call: impl FnOnce(&mut ControlClient<VsockStream>) -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        self.request(READ_FILES_TIMEOUT, timeout, call).await
    }

    /// Runs `call` on a control connection with a request timeout of `timeout`, waiting up to
    /// `handshake` for the guest's `Hello` if a new connection is needed.
    ///
    /// An idle connection to the attached VM is reused if [`ControlClient::is_reusable`] still
    /// finds it open; otherwise a new one is opened. The connection is kept for the next request
    /// only after `call` succeeded, and only while the same VM is attached: after any error it is
    /// closed, so a timed-out request's late answer or a broken stream never meets another
    /// request. `hafen-init` serves its control connections one request at a time either way.
    async fn request<T: Send + 'static>(
        &self,
        handshake: Duration,
        timeout: Duration,
        call: impl FnOnce(&mut ControlClient<VsockStream>) -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        let (vm, generation) = {
            let slot = self.slot();
            let vm = slot
                .vm
                .clone()
                .ok_or_else(|| "the VM is not running".to_owned())?;
            (vm, slot.generation)
        };
        let link = self.clone();
        let (result, client) = tokio::task::spawn_blocking(move || {
            let mut client = if let Some(client) = link.take_idle(generation) {
                client
            } else {
                let stream = vm
                    .connect_port(CONTROL_PORT)
                    .map_err(|error| format!("cannot reach the guest: {error}"))?;
                ControlClient::handshake(stream, handshake)
                    .map_err(|error| format!("cannot reach the guest: {error}"))?
            };
            let result = client
                .set_request_timeout(timeout)
                .map_err(|error| error.to_string())
                .and_then(|()| call(&mut client));
            Ok::<_, String>((result, client))
        })
        .await
        .map_err(|error| error.to_string())??;
        if result.is_ok() {
            self.keep(generation, client);
        }
        result
    }

    /// An idle control connection to the VM of `generation` that is still open, if there is one.
    /// Connections the guest closed meanwhile are dropped. Blocking only briefly: the check is
    /// local.
    fn take_idle(&self, generation: u64) -> Option<ControlClient<VsockStream>> {
        loop {
            let client = {
                let mut slot = self.slot();
                if slot.generation != generation {
                    return None;
                }
                slot.idle.pop()?
            };
            if client.is_reusable() {
                return Some(client);
            }
        }
    }

    /// Keeps `client` for the next request if the VM it belongs to is still attached and fewer
    /// than [`IDLE_CONTROL_CONNECTIONS`] wait; closes it otherwise.
    fn keep(&self, generation: u64, client: ControlClient<VsockStream>) {
        let mut slot = self.slot();
        if slot.generation == generation
            && slot.vm.is_some()
            && slot.idle.len() < IDLE_CONTROL_CONNECTIONS
        {
            slot.idle.push(client);
        } else {
            drop(slot);
            drop(client);
        }
    }
}

impl Guest for GuestLink {
    async fn read_rootfs_files(
        &self,
        mounts: Vec<Mount>,
        paths: Vec<String>,
    ) -> Result<Vec<Option<Vec<u8>>>, String> {
        let mounts = rootfs_mounts(mounts);
        self.control(READ_FILES_TIMEOUT, move |client| {
            client
                .read_rootfs_files(mounts, paths)
                .map_err(|error| format!("the guest cannot read the root file system: {error}"))
        })
        .await
    }

    async fn copy_up(
        &self,
        mounts: Vec<Mount>,
        path: String,
        target: String,
    ) -> Result<bool, String> {
        let mounts = rootfs_mounts(mounts);
        self.control(COPY_UP_TIMEOUT, move |client| {
            client
                .copy_up(mounts, path, target)
                .map_err(|error| format!("the guest cannot copy the image content: {error}"))
        })
        .await
    }

    async fn mount_subpaths(
        &self,
        container_id: String,
        mounts: Vec<SubpathMount>,
    ) -> Result<(), SubpathError> {
        self.control(READ_FILES_TIMEOUT, move |client| {
            Ok(subpath_result(client.mount_subpaths(container_id, mounts)))
        })
        .await
        .unwrap_or_else(|error| Err(SubpathError::Failed(error)))
    }

    async fn unmount_subpaths(&self, container_id: String) -> Result<(), String> {
        self.control(READ_FILES_TIMEOUT, move |client| {
            client
                .unmount_subpaths(container_id)
                .map_err(|error| format!("the guest cannot unmount volume subpaths: {error}"))
        })
        .await
    }

    async fn unmount_all_subpaths(&self) -> Result<(), String> {
        self.control(READ_FILES_TIMEOUT, move |client| {
            match client.unmount_all_subpaths() {
                // An older guest mounts no subpaths, so none can be left over.
                Err(ClientError::Guest(error)) if error.code == GuestErrorCode::Unsupported => {
                    Ok(())
                }
                result => result
                    .map_err(|error| format!("the guest cannot unmount volume subpaths: {error}")),
            }
        })
        .await
    }

    async fn check_subpaths(&self) -> Result<(), String> {
        self.control(READ_FILES_TIMEOUT, move |client| {
            subpath_support(client.unmount_subpaths(SUBPATH_PROBE_ID.to_owned()))
        })
        .await
    }

    async fn make_workdir(&self, mounts: Vec<Mount>, path: String) -> Result<Workdir, String> {
        let mounts = rootfs_mounts(mounts);
        self.control(READ_FILES_TIMEOUT, move |client| {
            match client.make_workdir(mounts, path) {
                Ok(state) => Ok(workdir(state)),
                Err(ClientError::Guest(error)) if error.code == GuestErrorCode::Unsupported => {
                    Ok(Workdir::Unsupported)
                }
                Err(error) => Err(format!("the guest cannot create it: {error}")),
            }
        })
        .await
    }

    async fn list_processes(&self, pids: Vec<u32>) -> Result<ListProcessesResponse, String> {
        self.control(LIST_PROCESSES_TIMEOUT, move |client| {
            client.list_processes(pids).map_err(|error| match error {
                ClientError::Guest(error) if error.code == GuestErrorCode::Unsupported => {
                    "the guest is older than docker top; update it (cargo xtask install-vm)"
                        .to_owned()
                }
                error => format!("the guest cannot read them: {error}"),
            })
        })
        .await
    }

    async fn read_stats(
        &self,
        targets: Vec<StatsTarget>,
    ) -> Result<Option<ReadStatsResponse>, String> {
        self.control(READ_STATS_TIMEOUT, move |client| {
            match client.read_stats(targets) {
                Ok(response) => Ok(Some(response)),
                Err(ClientError::Guest(error)) if error.code == GuestErrorCode::Unsupported => {
                    Ok(None)
                }
                Err(error) => Err(format!("the guest did not report its statistics: {error}")),
            }
        })
        .await
    }

    async fn connect_stdio(&self) -> Result<UnixStream, String> {
        self.dial(STDIO_PORT, "the stdio relay")
            .await
            .map_err(|error| error.to_string())
    }

    async fn connect_export(&self) -> Result<UnixStream, String> {
        self.dial(EXPORT_PORT, "the export stream")
            .await
            .map_err(|error| {
                // A guest from before `docker export` does not listen on the port.
                format!("{error} (if the guest is older than this hafend: cargo xtask install-vm)")
            })
    }

    async fn connect_archive(&self) -> Result<UnixStream, String> {
        self.dial(ARCHIVE_PORT, "the container archive service")
            .await
            .map_err(|error| error.to_string())
    }
}

impl GuestLink {
    /// What `hafen-init` reports (`GetInfo`: containerd's supervision, the data disk), within
    /// `timeout`.
    pub(crate) async fn guest_info(&self, timeout: Duration) -> Result<GetInfoResponse, String> {
        self.request(timeout, timeout, |client| {
            client
                .get_info()
                .map_err(|error| format!("the guest did not report its state: {error}"))
        })
        .await
    }
}

/// The API's view of containerd's supervision in the guest.
pub(crate) fn api_service(status: &ServiceStatus) -> GuestService {
    let state = match status.state() {
        ServiceState::Unspecified => GuestServiceState::Unspecified,
        ServiceState::Running => GuestServiceState::Running,
        ServiceState::Restarting => GuestServiceState::Restarting,
        ServiceState::Unavailable => GuestServiceState::Unavailable,
        ServiceState::Stopped => GuestServiceState::Stopped,
    };
    GuestService {
        state: state.into(),
        pid: status.pid,
        restarts: status.restarts,
        last_exit: status.last_exit.clone(),
    }
}

/// The daemon's containerd handle, dialing through `link`. Must be called inside the runtime.
pub(crate) fn connect(link: GuestLink) -> Containerd {
    Containerd::lazy(move || {
        let link = link.clone();
        async move { link.dial(CONTAINERD_PORT, "containerd").await }
    })
}

/// The daemon's `buildkitd` handle, dialing through `link`. Must be called inside the runtime.
pub(crate) fn buildkit(link: GuestLink) -> Buildkit {
    Buildkit::lazy(move || {
        let link = link.clone();
        async move { link.dial(BUILDKIT_PORT, "buildkitd").await }
    })
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};
    use std::sync::atomic::{AtomicU32, Ordering};

    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use super::*;

    #[test]
    fn only_a_guest_that_knows_subpaths_passes_the_probe() {
        assert_eq!(subpath_support(Ok(())), Ok(()));
        let guest = |code| {
            Err(ClientError::Guest(hafen_guest_api::client::GuestError {
                code,
                message: "no".to_owned(),
            }))
        };
        let old = subpath_support(guest(GuestErrorCode::Unsupported)).expect_err("old guest");
        assert!(old.contains("older than volume subpaths"), "{old}");
        assert!(subpath_support(guest(GuestErrorCode::Internal)).is_err());
        assert!(subpath_support(guest(GuestErrorCode::Invalid)).is_err());
    }

    #[test]
    fn subpath_failures_stay_apart_from_engine_errors() {
        let failure = |kind: SubpathFailureKind| {
            Ok(Some(SubpathFailure {
                kind: kind.into(),
                index: 0,
                message: "m".to_owned(),
            }))
        };
        assert_eq!(subpath_result(Ok(None)), Ok(()));
        assert_eq!(
            subpath_result(failure(SubpathFailureKind::NotAccessible)),
            Err(SubpathError::NotAccessible("m".to_owned()))
        );
        assert_eq!(
            subpath_result(failure(SubpathFailureKind::EscapesBase)),
            Err(SubpathError::EscapesBase("m".to_owned()))
        );
        assert!(matches!(
            subpath_result(failure(SubpathFailureKind::Unspecified)),
            Err(SubpathError::Failed(_))
        ));
        let guest = |code| {
            Err(ClientError::Guest(hafen_guest_api::client::GuestError {
                code,
                message: "no".to_owned(),
            }))
        };
        let Err(SubpathError::Failed(old)) = subpath_result(guest(GuestErrorCode::Unsupported))
        else {
            panic!("an old guest is an engine error");
        };
        assert!(old.contains("update it"), "{old}");
        assert!(matches!(
            subpath_result(guest(GuestErrorCode::Internal)),
            Err(SubpathError::Failed(_))
        ));
    }

    /// Hands out one end of a socket pair per connect and records the port.
    #[derive(Default)]
    struct Pairs {
        port: AtomicU32,
        peers: Mutex<Vec<std::os::unix::net::UnixStream>>,
    }

    impl VsockConnect for Pairs {
        fn connect_port(&self, port: u32) -> Result<VsockStream, VmmError> {
            self.port.store(port, Ordering::SeqCst);
            let (ours, theirs) = std::os::unix::net::UnixStream::pair()?;
            self.peers.lock().expect("lock").push(theirs);
            Ok(VsockStream::from_fd(ours.into()))
        }
    }

    #[tokio::test]
    async fn docker_relay_consumes_only_the_greeting() {
        let (client, mut guest) = UnixStream::pair().expect("pair");
        guest
            .write_all(&[DOCKER_CONNECTED, 0, 255])
            .await
            .expect("send");
        let mut client = docker_client(client).await.expect("greeting");
        let mut bytes = [0; 2];
        client.read_exact(&mut bytes).await.expect("payload");
        assert_eq!(bytes, [0, 255]);
        guest.write_u8(0).await.expect("invalid greeting");
        assert_eq!(
            docker_client(client).await.expect_err("invalid").kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[tokio::test]
    async fn dials_containerds_port_through_the_attached_vm() {
        let link = GuestLink::default();
        let error = link
            .dial(CONTAINERD_PORT, "containerd")
            .await
            .expect_err("no VM yet");
        assert_eq!(error.kind(), io::ErrorKind::NotConnected);

        let vm = Arc::new(Pairs::default());
        link.attach(Arc::clone(&vm) as Arc<dyn VsockConnect>);
        let mut stream = link
            .dial(CONTAINERD_PORT, "containerd")
            .await
            .expect("dial");
        assert_eq!(vm.port.load(Ordering::SeqCst), CONTAINERD_PORT);

        // The stream is usable from tokio.
        stream.write_all(b"ping").await.expect("write");
        let mut peer = vm.peers.lock().expect("lock").pop().expect("peer");
        let mut buf = [0; 4];
        peer.read_exact(&mut buf).expect("read");
        assert_eq!(&buf, b"ping");
        peer.write_all(b"pong").expect("write");
        stream.read_exact(&mut buf).await.expect("read");
        assert_eq!(&buf, b"pong");

        link.detach();
        assert!(
            link.dial(CONTAINERD_PORT, "containerd").await.is_err(),
            "detached"
        );
    }

    #[test]
    fn maps_containerds_supervision_to_the_api() {
        let status = ServiceStatus {
            state: ServiceState::Restarting.into(),
            pid: 0,
            restarts: 3,
            last_exit: "exited with status 1".into(),
        };
        assert_eq!(
            api_service(&status),
            GuestService {
                state: GuestServiceState::Restarting.into(),
                pid: 0,
                restarts: 3,
                last_exit: "exited with status 1".into(),
            }
        );
        let running = ServiceStatus {
            state: ServiceState::Running.into(),
            pid: 42,
            ..ServiceStatus::default()
        };
        assert_eq!(api_service(&running).state(), GuestServiceState::Running);
        assert_eq!(api_service(&running).pid, 42);
    }

    #[tokio::test]
    async fn guest_info_without_a_vm_fails() {
        let error = GuestLink::default()
            .guest_info(Duration::from_secs(1))
            .await
            .expect_err("no VM");
        assert!(error.contains("not running"), "{error}");
    }

    #[tokio::test]
    async fn buildkit_dials_its_port_through_the_attached_vm() {
        let link = GuestLink::default();
        let buildkit = buildkit(link.clone());
        let error = buildkit.connect().await.expect_err("no VM yet");
        assert_eq!(error.kind(), io::ErrorKind::NotConnected);
        let vm = Arc::new(Pairs::default());
        link.attach(Arc::clone(&vm) as Arc<dyn VsockConnect>);
        let _stream = buildkit.connect().await.expect("dial");
        assert_eq!(vm.port.load(Ordering::SeqCst), BUILDKIT_PORT);
    }

    #[tokio::test]
    async fn requests_without_a_vm_fail_as_unavailable() {
        let containerd = connect(GuestLink::default());
        let status = containerd.version().await.expect_err("no VM");
        assert_eq!(status.code(), tonic::Code::Unavailable, "{status:?}");
    }

    /// A guest that answers control requests like `hafen-init`, one thread per connection,
    /// counting connections and closing them as told.
    #[derive(Default)]
    struct ControlGuest {
        /// Connections opened to it.
        connects: AtomicU32,
        /// Connections it has seen closed by the host.
        closed: Arc<AtomicU32>,
        /// Requests it answered.
        requests: Arc<AtomicU32>,
        /// Answer every request with an error.
        fail: Arc<std::sync::atomic::AtomicBool>,
        /// Close each connection after one answer, like a guest that drops idle connections.
        close_after_answer: Arc<std::sync::atomic::AtomicBool>,
        /// Time a connect takes (the vsock connect through the framework).
        connect_delay: Duration,
        /// Time the guest takes before it answers a request.
        answer_delay: Duration,
    }

    impl VsockConnect for ControlGuest {
        fn connect_port(&self, port: u32) -> Result<VsockStream, VmmError> {
            assert_eq!(port, CONTROL_PORT);
            if !self.connect_delay.is_zero() {
                std::thread::sleep(self.connect_delay);
            }
            self.connects.fetch_add(1, Ordering::SeqCst);
            let (ours, theirs) = std::os::unix::net::UnixStream::pair()?;
            let closed = Arc::clone(&self.closed);
            let requests = Arc::clone(&self.requests);
            let fail = Arc::clone(&self.fail);
            let close = Arc::clone(&self.close_after_answer);
            let delay = self.answer_delay;
            std::thread::spawn(move || {
                serve_control(theirs, &requests, &fail, &close, delay);
                closed.fetch_add(1, Ordering::SeqCst);
            });
            Ok(VsockStream::from_fd(ours.into()))
        }
    }

    /// Greets, then answers each request until the host closes its end (or after one answer if
    /// `close` is set). Returns when the connection is gone.
    fn serve_control(
        mut stream: std::os::unix::net::UnixStream,
        requests: &AtomicU32,
        fail: &std::sync::atomic::AtomicBool,
        close: &std::sync::atomic::AtomicBool,
        delay: Duration,
    ) {
        use hafen_guest_api::v1::{
            ConfigureNetworksResponse, ConfigureSandboxResponse, Error as WireError, GuestMessage,
            Hello, HostMessage, MakeWorkdirResponse, PingResponse, ReadRootfsFilesResponse,
            RemoveSandboxResponse, Response, RootfsFile, guest_message, host_message, request,
            response,
        };
        use hafen_guest_api::{FrameDecoder, PROTOCOL_VERSION, encode_frame};

        let send = |stream: &mut std::os::unix::net::UnixStream, message| {
            let frame = encode_frame::<GuestMessage>(&message).expect("frame");
            stream.write_all(&frame).is_ok()
        };
        let hello = GuestMessage {
            message: Some(guest_message::Message::Hello(Hello {
                protocol_version: PROTOCOL_VERSION,
                init_version: "test".to_owned(),
            })),
        };
        if !send(&mut stream, hello) {
            return;
        }
        let mut decoder = FrameDecoder::new();
        let mut buf = [0; 4096];
        loop {
            let message = loop {
                if let Some(message) = decoder.next_frame::<HostMessage>().expect("frame") {
                    break message;
                }
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => decoder.push(&buf[..n]),
                }
            };
            // The probe carries no request.
            let Some(host_message::Message::Request(request)) = message.message else {
                continue;
            };
            if !delay.is_zero() {
                std::thread::sleep(delay);
            }
            let kind = match request.kind {
                _ if fail.load(Ordering::SeqCst) => response::Kind::Error(WireError {
                    code: hafen_guest_api::v1::ErrorCode::Internal.into(),
                    message: "failed on purpose".to_owned(),
                }),
                Some(request::Kind::GetInfo(_)) => {
                    response::Kind::GetInfo(GetInfoResponse::default())
                }
                Some(request::Kind::ConfigureNetworks(_)) => {
                    response::Kind::ConfigureNetworks(ConfigureNetworksResponse {})
                }
                Some(request::Kind::ConfigureSandbox(configure)) => {
                    let id = configure.sandbox.unwrap_or_default().id;
                    response::Kind::ConfigureSandbox(ConfigureSandboxResponse {
                        network_namespace: hafen_guest_api::netns_path(&id),
                    })
                }
                Some(request::Kind::ReadRootfsFiles(read)) => {
                    response::Kind::ReadRootfsFiles(ReadRootfsFilesResponse {
                        files: read
                            .paths
                            .iter()
                            .map(|_| RootfsFile {
                                found: true,
                                content: b"root:x:0:0:root:/root:/bin/sh\n".to_vec(),
                            })
                            .collect(),
                    })
                }
                Some(request::Kind::MakeWorkdir(_)) => {
                    response::Kind::MakeWorkdir(MakeWorkdirResponse {
                        state: WorkdirState::Exists.into(),
                    })
                }
                Some(request::Kind::RemoveSandbox(_)) => {
                    response::Kind::RemoveSandbox(RemoveSandboxResponse {})
                }
                _ => response::Kind::Ping(PingResponse {}),
            };
            requests.fetch_add(1, Ordering::SeqCst);
            let reply = GuestMessage {
                message: Some(guest_message::Message::Response(Response {
                    id: request.id,
                    kind: Some(kind),
                })),
            };
            if !send(&mut stream, reply) || close.load(Ordering::SeqCst) {
                return;
            }
        }
    }

    fn attached(guest: &Arc<ControlGuest>) -> GuestLink {
        let link = GuestLink::default();
        link.attach(Arc::clone(guest) as Arc<dyn VsockConnect>);
        link
    }

    async fn ping(link: &GuestLink) -> Result<(), String> {
        link.control(Duration::from_secs(5), |client| {
            client.ping().map_err(|error| error.to_string())
        })
        .await
    }

    /// Waits (bounded) until `counter` reaches `expected`: the guest threads notice a closed
    /// connection on their own time.
    async fn eventually(counter: &AtomicU32, expected: u32) {
        for _ in 0..500 {
            if counter.load(Ordering::SeqCst) == expected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert_eq!(counter.load(Ordering::SeqCst), expected);
    }

    #[tokio::test]
    async fn sequential_control_requests_share_one_connection() {
        let guest = Arc::new(ControlGuest::default());
        let link = attached(&guest);
        link.guest_info(Duration::from_secs(5)).await.expect("info");
        for _ in 0..4 {
            ping(&link).await.expect("ping");
        }
        assert_eq!(guest.connects.load(Ordering::SeqCst), 1);
        assert_eq!(guest.requests.load(Ordering::SeqCst), 5);
        assert_eq!(guest.closed.load(Ordering::SeqCst), 0, "kept open");
    }

    #[tokio::test]
    async fn concurrent_requests_get_their_own_connections_and_two_are_kept() {
        let guest = Arc::new(ControlGuest::default());
        let link = attached(&guest);
        // Three requests that overlap for sure: each waits until all three run.
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let overlapping = || {
            let barrier = Arc::clone(&barrier);
            link.control(Duration::from_secs(5), move |client| {
                barrier.wait();
                client.ping().map_err(|error| error.to_string())
            })
        };
        let (a, b, c) = tokio::join!(overlapping(), overlapping(), overlapping());
        a.and(b).and(c).expect("pings");
        assert_eq!(guest.connects.load(Ordering::SeqCst), 3);
        eventually(&guest.closed, 1).await;
        assert_eq!(link.slot().idle.len(), IDLE_CONTROL_CONNECTIONS);

        // Two at once (sandbox and user files) now find both waiting.
        let (a, b) = tokio::join!(ping(&link), ping(&link));
        a.and(b).expect("pings");
        assert_eq!(guest.connects.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn a_failed_request_closes_its_connection() {
        let guest = Arc::new(ControlGuest::default());
        let link = attached(&guest);
        ping(&link).await.expect("ping");
        guest.fail.store(true, Ordering::SeqCst);
        let error = ping(&link).await.expect_err("guest error");
        assert!(error.contains("failed on purpose"), "{error}");
        eventually(&guest.closed, 1).await;
        assert!(link.slot().idle.is_empty());
        guest.fail.store(false, Ordering::SeqCst);
        ping(&link).await.expect("ping on a new connection");
        assert_eq!(guest.connects.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_timed_out_request_closes_its_connection() {
        let guest = Arc::new(ControlGuest {
            answer_delay: Duration::from_millis(200),
            ..ControlGuest::default()
        });
        let link = attached(&guest);
        let error = link
            .control(Duration::from_millis(20), |client| {
                client.ping().map_err(|error| error.to_string())
            })
            .await
            .expect_err("timeout");
        assert!(error.contains("no reply"), "{error}");
        assert!(link.slot().idle.is_empty(), "not kept");
        // The late answer never meets the next request: it goes out on a new connection.
        ping(&link).await.expect("ping");
        assert_eq!(guest.connects.load(Ordering::SeqCst), 2);
        eventually(&guest.closed, 1).await;
    }

    #[tokio::test]
    async fn a_cancelled_request_does_not_return_its_connection() {
        let guest = Arc::new(ControlGuest::default());
        let link = attached(&guest);
        let (entered, wait_entered) = std::sync::mpsc::channel();
        let (release, wait_release) = std::sync::mpsc::channel::<()>();
        let request = tokio::spawn({
            let link = link.clone();
            async move {
                link.control(Duration::from_secs(5), move |client| {
                    entered.send(()).expect("entered");
                    wait_release.recv().expect("release");
                    client.ping().map_err(|error| error.to_string())
                })
                .await
            }
        });
        tokio::task::spawn_blocking(move || wait_entered.recv().expect("entered"))
            .await
            .expect("join");
        // The caller gives up (a client went away); the blocking call still finishes.
        request.abort();
        assert!(request.await.expect_err("aborted").is_cancelled());
        release.send(()).expect("release");
        eventually(&guest.closed, 1).await;
        assert!(link.slot().idle.is_empty(), "not kept");
        ping(&link).await.expect("ping");
        assert_eq!(guest.connects.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_connection_the_guest_dropped_is_replaced_before_the_request() {
        let guest = Arc::new(ControlGuest::default());
        guest.close_after_answer.store(true, Ordering::SeqCst);
        let link = attached(&guest);
        for round in 1..=3 {
            ping(&link).await.expect("ping");
            eventually(&guest.closed, round).await;
        }
        // Every request went out on an open connection: none failed, each got its own.
        assert_eq!(guest.connects.load(Ordering::SeqCst), 3);
        assert_eq!(guest.requests.load(Ordering::SeqCst), 3);
        // A request that is not idempotent goes out once, on a fresh connection.
        let network = crate::network::GuestNetwork::new(link.clone());
        hafen_api_docker::NetworkDriver::remove_sandbox(&network, "c1")
            .await
            .expect("remove");
        assert_eq!(guest.requests.load(Ordering::SeqCst), 4);
        assert_eq!(guest.connects.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn another_vm_gets_new_connections() {
        let first = Arc::new(ControlGuest::default());
        let link = attached(&first);
        ping(&link).await.expect("ping");
        assert_eq!(link.slot().idle.len(), 1);

        link.detach();
        eventually(&first.closed, 1).await;
        let error = ping(&link).await.expect_err("detached");
        assert!(error.contains("not running"), "{error}");

        let second = Arc::new(ControlGuest::default());
        link.attach(Arc::clone(&second) as Arc<dyn VsockConnect>);
        ping(&link).await.expect("ping");
        assert_eq!(first.connects.load(Ordering::SeqCst), 1);
        assert_eq!(first.requests.load(Ordering::SeqCst), 1);
        assert_eq!(second.connects.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_connection_in_use_while_the_vm_changes_is_not_kept() {
        let first = Arc::new(ControlGuest::default());
        let second = Arc::new(ControlGuest::default());
        let link = attached(&first);
        let (entered, wait_entered) = std::sync::mpsc::channel();
        let (release, wait_release) = std::sync::mpsc::channel::<()>();
        let request = tokio::spawn({
            let link = link.clone();
            async move {
                link.control(Duration::from_secs(5), move |client| {
                    entered.send(()).expect("entered");
                    wait_release.recv().expect("release");
                    client.ping().map_err(|error| error.to_string())
                })
                .await
            }
        });
        tokio::task::spawn_blocking(move || wait_entered.recv().expect("entered"))
            .await
            .expect("join");
        // The VM is replaced while the request runs on a connection to the first one.
        link.attach(Arc::clone(&second) as Arc<dyn VsockConnect>);
        release.send(()).expect("release");
        request.await.expect("join").expect("ping");
        eventually(&first.closed, 1).await;
        assert!(link.slot().idle.is_empty());
        ping(&link).await.expect("ping");
        assert_eq!(second.connects.load(Ordering::SeqCst), 1);
        assert_eq!(first.requests.load(Ordering::SeqCst), 1);
    }

    /// The guest requests of one container's start and exit, as `hafen-api-docker` sends them
    /// on the default bridge (`ContainerdRuntime` and `Containers::start`): the uplink, the
    /// networks, the sandbox while the user's files are read, then the sandbox's removal.
    async fn run_requests(network: &crate::network::GuestNetwork, link: &GuestLink, id: &str) {
        use hafen_api_docker::NetworkDriver as _;
        use hafen_api_docker::networks::driver::{BridgeSpec, EndpointSpec, SandboxSpec};

        network.uplink().await.expect("uplink");
        let bridge = BridgeSpec {
            bridge: "docker0".to_owned(),
            subnet: "172.17.0.0/16".parse().expect("subnet"),
            gateway: std::net::Ipv4Addr::new(172, 17, 0, 1),
            internal: false,
            masquerade: true,
            mtu: 1500,
        };
        network
            .configure_networks(vec![bridge])
            .await
            .expect("networks");
        let sandbox = SandboxSpec {
            id: id.to_owned(),
            host_network: false,
            endpoints: vec![EndpointSpec {
                bridge: "docker0".to_owned(),
                interface: "eth0".to_owned(),
                mac_address: "02:42:ac:11:00:02".to_owned(),
                address: std::net::Ipv4Addr::new(172, 17, 0, 2),
                prefix: 16,
                default_route: true,
                network_name: "bridge".to_owned(),
                dns_names: Vec::new(),
            }],
            hostname: id[..12].to_owned(),
            hosts: String::new(),
            resolv_conf: String::new(),
            embedded_dns: false,
            dns_upstream: Vec::new(),
        };
        let mounts = vec![Mount {
            r#type: "overlay".to_owned(),
            source: "overlay".to_owned(),
            target: String::new(),
            options: Vec::new(),
        }];
        let (sandbox, files) = tokio::join!(
            network.configure_sandbox(sandbox),
            link.read_rootfs_files(
                mounts,
                vec!["/etc/passwd".to_owned(), "/etc/group".to_owned()]
            ),
        );
        sandbox.expect("sandbox");
        files.expect("files");
        network.remove_sandbox(id).await.expect("remove");
    }

    #[tokio::test]
    async fn the_guest_requests_of_a_run_reuse_connections() {
        let guest = Arc::new(ControlGuest::default());
        let link = attached(&guest);
        let network = crate::network::GuestNetwork::new(link.clone());
        run_requests(&network, &link, &"a".repeat(64)).await;
        let first = guest.connects.load(Ordering::SeqCst);
        assert!(first <= 2, "{first} connections for the first run");
        for _ in 0..5 {
            run_requests(&network, &link, &"b".repeat(64)).await;
        }
        assert_eq!(guest.connects.load(Ordering::SeqCst), first, "no new ones");
        assert_eq!(guest.requests.load(Ordering::SeqCst), 6 * 5);
    }

    /// Linux proxy, not a Mac latency: the guest requests of `run alpine true` through the real
    /// `GuestNetwork` and `GuestLink` against an in-process guest over socket pairs, with each
    /// connect taking `HAFEN_CONNECT_DELAY_US` (default 0) like a vsock connect would.
    /// `cargo test -p hafend --release --lib -- --ignored --nocapture control_cost`
    #[tokio::test]
    #[ignore = "measurement"]
    async fn control_cost() {
        let delay = std::env::var("HAFEN_CONNECT_DELAY_US")
            .ok()
            .and_then(|value| value.parse().ok())
            .map_or(Duration::ZERO, Duration::from_micros);
        let guest = Arc::new(ControlGuest {
            connect_delay: delay,
            ..ControlGuest::default()
        });
        let link = attached(&guest);
        let network = crate::network::GuestNetwork::new(link.clone());
        let id = "c".repeat(64);
        for _ in 0..20 {
            run_requests(&network, &link, &id).await;
        }
        let connects = guest.connects.load(Ordering::SeqCst);
        let mut samples = Vec::new();
        for _ in 0..500 {
            let started = std::time::Instant::now();
            run_requests(&network, &link, &id).await;
            samples.push(started.elapsed());
        }
        samples.sort();
        let at = |q: f64| {
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                clippy::cast_precision_loss,
                reason = "an index into 500 samples"
            )]
            let index = ((samples.len() - 1) as f64 * q).round() as usize;
            samples[index].as_secs_f64() * 1e6
        };
        println!(
            "control_cost connect_delay_us={} runs={} p50_us={:.1} p99_us={:.1} max_us={:.1} \
             connects_per_run={:.2}",
            delay.as_micros(),
            samples.len(),
            at(0.5),
            at(0.99),
            at(1.0),
            f64::from(guest.connects.load(Ordering::SeqCst) - connects) / 500.0,
        );
    }
}

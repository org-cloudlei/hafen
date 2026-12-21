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
//! content into new volumes and reading container processes for `docker top` (one control
//! connection per request), and connecting containers'
//! standard streams ([`STDIO_PORT`]), exports ([`EXPORT_PORT`]) and file copies ([`ARCHIVE_PORT`]).
//! [`buildkit`] dials `buildkitd` over [`BUILDKIT_PORT`]. The first connection starts it.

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
pub(crate) struct GuestLink(Arc<Mutex<Option<Arc<dyn VsockConnect>>>>);

impl std::fmt::Debug for GuestLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("GuestLink")
            .field(&self.current().is_some())
            .finish()
    }
}

impl GuestLink {
    /// Dial through `vm` from now on.
    pub(crate) fn attach(&self, vm: Arc<dyn VsockConnect>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(vm);
    }

    /// No VM to dial through any more.
    pub(crate) fn detach(&self) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// Is a VM attached?
    #[cfg(test)]
    pub(crate) fn is_attached(&self) -> bool {
        self.current().is_some()
    }

    fn current(&self) -> Option<Arc<dyn VsockConnect>> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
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
    /// Runs `call` on a new control connection to the guest, on tokio's blocking pool.
    pub(crate) async fn control<T: Send + 'static>(
        &self,
        timeout: Duration,
        call: impl FnOnce(&mut ControlClient<VsockStream>) -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        let vm = self
            .current()
            .ok_or_else(|| "the VM is not running".to_owned())?;
        tokio::task::spawn_blocking(move || {
            let stream = vm
                .connect_port(CONTROL_PORT)
                .map_err(|error| format!("cannot reach the guest: {error}"))?;
            let mut client = ControlClient::handshake(stream, READ_FILES_TIMEOUT)
                .map_err(|error| format!("cannot reach the guest: {error}"))?;
            client
                .set_request_timeout(timeout)
                .map_err(|error| error.to_string())?;
            call(&mut client)
        })
        .await
        .map_err(|error| error.to_string())?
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
    /// What `hafen-init` reports (`GetInfo`: containerd's supervision, the data disk), over a
    /// control connection of its own, within `timeout`.
    pub(crate) async fn guest_info(&self, timeout: Duration) -> Result<GetInfoResponse, String> {
        let vm = self
            .current()
            .ok_or_else(|| "the VM is not running".to_owned())?;
        tokio::task::spawn_blocking(move || {
            let stream = vm
                .connect_port(CONTROL_PORT)
                .map_err(|error| format!("cannot reach the guest: {error}"))?;
            let mut client = ControlClient::handshake(stream, timeout)
                .map_err(|error| format!("cannot reach the guest: {error}"))?;
            client
                .set_request_timeout(timeout)
                .map_err(|error| error.to_string())?;
            client
                .get_info()
                .map_err(|error| format!("the guest did not report its state: {error}"))
        })
        .await
        .map_err(|error| error.to_string())?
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
}

//! Host side of the control channel (feature `client`): connect, wait for `Hello`, typed calls.
//!
//! The client is **synchronous** on purpose. The streams it talks over are blocking
//! (`hafen_vmm::VsockStream`, a `UnixStream` socketpair in tests), the VM boot test is synchronous,
//! and the protocol has exactly one request in flight per connection. A blocking core needs no
//! async runtime and no extra dependencies; `hafend` (tokio, `current_thread`) drives it from
//! `tokio::task::spawn_blocking` or a dedicated thread, the same way it calls `hafen-vmm`.
//!
//! The transport is any connected stream socket: `S: Read + Write + AsFd`. Read timeouts are set
//! through a duplicate of the socket's file descriptor, so the stream type itself needs no
//! timeout API and `hafen-vmm` does not have to depend on this crate (or the other way round).
//!
//! How to obtain a stream is the caller's business: [`ControlClient::connect`] takes a closure
//! that makes one attempt and retries it ([`RetryPolicy`]: every millisecond while the guest
//! boots, slower later) until the guest answers with `Hello` or the timeout runs out. A
//! connection on which `Hello` does not come in time is dropped and retried. Right after a VM
//! was restored, make the first request through [`ControlClient::call_or_reconnect`].
//!
//! ```no_run
//! use std::os::unix::net::UnixStream;
//! use std::time::Duration;
//!
//! use hafen_guest_api::client::{AttemptError, ControlClient, RetryPolicy};
//! use hafen_guest_api::v1::ShutdownAction;
//!
//! # fn main() -> Result<(), hafen_guest_api::client::ClientError> {
//! // hafend passes `|| vm.connect_vsock(CONTROL_PORT)` here, mapping its errors.
//! let mut client = ControlClient::connect(&RetryPolicy::default(), || {
//!     UnixStream::connect("/tmp/guest.sock").map_err(AttemptError::retry)
//! })?;
//! println!("hafen-init {}", client.hello().init_version);
//! client.ping()?;
//! let info = client.get_info()?;
//! println!("kernel {}", info.kernel_release);
//! client.shutdown(ShutdownAction::PowerOff, Duration::ZERO)?;
//! # Ok(())
//! # }
//! ```

use std::error::Error as StdError;
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::thread;
use std::time::{Duration, Instant};

use crate::v1::{
    AddPortMappingsRequest, BridgeNetwork, ConfigureNetworksRequest, ConfigureSandboxRequest,
    CopyUpRequest, ErrorCode, GetInfoRequest, GetInfoResponse, GuestMessage, Hello, HostMessage,
    ListPortMappingsRequest, ListProcessesRequest, ListProcessesResponse, MakeWorkdirRequest,
    MountSharesRequest, MountSubpathsRequest, NotifyFileChangesRequest, NotifyFileChangesResponse,
    PingRequest, PortMapping, PortMappingKey, ReadRootfsFilesRequest, ReadStatsRequest,
    ReadStatsResponse, RemovePortMappingsRequest, RemoveSandboxRequest, Request, Response,
    RootfsMount, Sandbox, Share, ShutdownAction, ShutdownRequest, StatsTarget, SubpathFailure,
    SubpathMount, UnmountSubpathsRequest, WorkdirState, guest_message, host_message, request,
    response,
};
use crate::{FrameDecoder, FrameError, PROTOCOL_VERSION, encode_frame};

/// Boxed error from the caller's connect closure.
pub type BoxError = Box<dyn StdError + Send + Sync + 'static>;

/// Frame of an empty `HostMessage`, which the guest ignores. The host sends it right after
/// connecting, before it waits for `Hello`.
///
/// A connection can be dead on the guest side while the host still sees it open: after a VM is
/// restored from a saved state, Virtualization.framework resets the guest's vsock transport
/// (`VIRTIO_VSOCK_EVENT_TRANSPORT_RESET`), and a connection the guest kernel accepted just before
/// it processed that event is reset with it. The guest sends no RST for it, so the host would wait
/// for a `Hello` that never comes. Any packet on such a connection makes the guest kernel answer
/// with RST, which closes the host's end, so the probe turns the silent connection into a closed
/// one that [`ControlClient::connect`] retries at once. If the probe itself arrives before the
/// reset, it is lost with the connection; the per-attempt `Hello` timeout
/// ([`RetryPolicy::hello_timeout`]) catches that case. If the guest handles the reset only after
/// it sent `Hello`, the first request finds the connection closed instead;
/// [`ControlClient::call_or_reconnect`] retries such a request on a new connection.
const PROBE: [u8; 4] = [0; 4];

/// Default time a request may take until its response arrives.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// How long and how often [`ControlClient::connect`] retries while the guest boots.
///
/// The host cannot learn that the guest listens before a connection succeeds, so it polls, but
/// only for a bounded time: attempts follow each other every `interval` during the first
/// `fast_for` (a booting guest starts listening within ≈ 150 ms, and every millisecond of
/// delay adds to the cold start), then the delay doubles up to `max_interval`, so a guest that
/// never comes up costs few wakeups. Nothing is attempted after `timeout`.
///
/// A connection that the guest accepts but stays silent on is given up after `hello_timeout`
/// and retried on a fresh connection; the per-attempt timeout doubles after every silent
/// connection, so a guest that is merely slow still gets enough time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Total time for all attempts, including waiting for `Hello`.
    pub timeout: Duration,
    /// Delay between attempts during the first `fast_for`.
    pub interval: Duration,
    /// How long attempts follow each other at `interval`.
    pub fast_for: Duration,
    /// Upper bound for a single delay once the fast phase is over.
    pub max_interval: Duration,
    /// How long the first connection may stay silent before `Hello`.
    pub hello_timeout: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(30),
            interval: Duration::from_millis(1),
            fast_for: Duration::from_secs(2),
            max_interval: Duration::from_millis(100),
            hello_timeout: Duration::from_millis(100),
        }
    }
}

impl RetryPolicy {
    /// Delay after a failed attempt, `elapsed` after the first one started, ignoring the
    /// deadline: `interval` during the fast phase, then twice that, doubling again every 100 ms,
    /// up to `max_interval`.
    #[must_use]
    pub fn delay(&self, elapsed: Duration) -> Duration {
        let interval = self.interval.min(self.max_interval);
        let Some(past) = elapsed.checked_sub(self.fast_for) else {
            return interval;
        };
        let doublings = u32::try_from(past.as_millis() / 100 + 1)
            .unwrap_or(u32::MAX)
            .min(31);
        interval
            .max(Duration::from_millis(1))
            .saturating_mul(1 << doublings)
            .min(self.max_interval)
    }

    /// Delay before the next attempt, or `None` when `elapsed` has used up the timeout.
    #[must_use]
    pub fn next_delay(&self, elapsed: Duration) -> Option<Duration> {
        let remaining = self
            .timeout
            .checked_sub(elapsed)
            .filter(|remaining| !remaining.is_zero())?;
        Some(self.delay(elapsed).min(remaining))
    }

    /// How long connection number `silent + 1` may wait for `Hello`, after `silent` connections
    /// stayed silent, with `remaining` time left. At least 1 ms.
    #[must_use]
    pub fn hello_timeout(&self, silent: u32, remaining: Duration) -> Duration {
        self.hello_timeout
            .saturating_mul(1 << silent.min(31))
            .min(remaining)
            .max(Duration::from_millis(1))
    }
}

/// A failed connection attempt, as returned by the closure passed to [`ControlClient::connect`].
#[derive(Debug)]
pub struct AttemptError {
    source: BoxError,
    retryable: bool,
}

impl AttemptError {
    /// The guest is not reachable yet (still booting); try again after a delay.
    pub fn retry(source: impl Into<BoxError>) -> Self {
        Self {
            source: source.into(),
            retryable: true,
        }
    }

    /// Retrying cannot help (the VM stopped, no vsock device, …); give up at once.
    pub fn fatal(source: impl Into<BoxError>) -> Self {
        Self {
            source: source.into(),
            retryable: false,
        }
    }
}

/// Error code of an `Error` response from the guest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum GuestErrorCode {
    /// The guest does not know the request kind (newer host, older guest).
    Unsupported,
    /// The request is malformed.
    Invalid,
    /// The guest is already shutting down.
    ShuttingDown,
    /// The request collides with the guest's state (e.g. the port is already published).
    Conflict,
    /// The guest could not carry out a valid request.
    Internal,
    /// A code this host does not know (`ERROR_CODE_UNSPECIFIED` or one from a newer guest).
    Other(i32),
}

impl From<i32> for GuestErrorCode {
    fn from(code: i32) -> Self {
        match ErrorCode::try_from(code) {
            Ok(ErrorCode::Unsupported) => Self::Unsupported,
            Ok(ErrorCode::Invalid) => Self::Invalid,
            Ok(ErrorCode::ShuttingDown) => Self::ShuttingDown,
            Ok(ErrorCode::Conflict) => Self::Conflict,
            Ok(ErrorCode::Internal) => Self::Internal,
            Ok(ErrorCode::Unspecified) | Err(_) => Self::Other(code),
        }
    }
}

/// The guest answered a request with `Error`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("guest rejected the request ({code:?}): {message}")]
pub struct GuestError {
    /// What went wrong.
    pub code: GuestErrorCode,
    /// Human-readable details from the guest.
    pub message: String,
}

/// Errors of the control client.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ClientError {
    /// No attempt reached `Hello` within [`RetryPolicy::timeout`].
    #[error("no control connection to the guest within {timeout:?} ({attempts} attempts)")]
    ConnectTimeout {
        /// The configured timeout.
        timeout: Duration,
        /// Number of connection attempts.
        attempts: u32,
        /// Error of the last attempt.
        #[source]
        last: BoxError,
    },
    /// The connect closure reported an error that retrying cannot fix.
    #[error("cannot connect to the guest")]
    Connect(#[source] BoxError),
    /// The guest speaks a different protocol version.
    #[error("guest speaks control protocol version {guest}, host expects {PROTOCOL_VERSION}")]
    ProtocolVersion {
        /// Version from the guest's `Hello`.
        guest: u32,
    },
    /// The guest did not answer in time. The connection stays usable; a late response is
    /// discarded when it arrives.
    #[error("no reply from the guest within {0:?}")]
    Timeout(Duration),
    /// The guest closed the connection, or an earlier error broke it.
    #[error("the control connection is closed")]
    Closed,
    /// Reading or writing the stream failed.
    #[error("control connection I/O failed")]
    Io(#[from] io::Error),
    /// The guest sent a frame that is too large or not valid Protobuf.
    #[error("invalid frame from the guest")]
    Frame(#[from] FrameError),
    /// The guest sent something the protocol does not allow at this point.
    #[error("control protocol violation: {0}")]
    Protocol(String),
    /// The guest answered with an `Error` response.
    #[error(transparent)]
    Guest(#[from] GuestError),
}

impl ClientError {
    /// Whether the connection is unusable after this error.
    fn breaks_connection(&self) -> bool {
        !matches!(self, Self::Timeout(_) | Self::Guest(_))
    }
}

/// Client for one control connection to `hafen-init`.
///
/// Requests run one at a time (`&mut self`); each gets a fresh id, and the response with that id
/// is its answer. After a connection-level error (closed, I/O, framing, protocol) every further
/// call fails with [`ClientError::Closed`]; open a new connection then.
#[derive(Debug)]
pub struct ControlClient<S> {
    stream: S,
    /// Duplicate of the stream's descriptor, only used to set socket timeouts.
    socket: UnixStream,
    decoder: FrameDecoder,
    hello: Hello,
    next_id: u64,
    request_timeout: Duration,
    broken: bool,
}

impl<S: Read + Write + AsFd> ControlClient<S> {
    /// Connects with retries: calls `connect` until it returns a stream on which the guest sends
    /// a compatible `Hello`, sleeping in between as [`RetryPolicy`] says, bounded by
    /// `policy.timeout`.
    ///
    /// Failed attempts and connections that close before `Hello` are retried, and so are
    /// connections that stay silent for the per-attempt `Hello` timeout: such a connection is
    /// dropped instead of waiting out the whole timeout on it. A fatal [`AttemptError`] and a
    /// wrong protocol version end the loop at once.
    pub fn connect<F>(policy: &RetryPolicy, mut connect: F) -> Result<Self, ClientError>
    where
        F: FnMut() -> Result<S, AttemptError>,
    {
        let start = Instant::now();
        let mut attempts = 0;
        let mut silent = 0;
        loop {
            attempts += 1;
            let last: BoxError = match connect() {
                Ok(stream) => {
                    let remaining = policy.timeout.saturating_sub(start.elapsed());
                    match Self::handshake(stream, policy.hello_timeout(silent, remaining)) {
                        Ok(client) => return Ok(client),
                        Err(error @ ClientError::ProtocolVersion { .. }) => return Err(error),
                        Err(error) => {
                            if matches!(error, ClientError::Timeout(_)) {
                                silent += 1;
                            }
                            error.into()
                        }
                    }
                }
                Err(AttemptError {
                    source,
                    retryable: true,
                }) => source,
                Err(AttemptError { source, .. }) => return Err(ClientError::Connect(source)),
            };
            let Some(delay) = policy.next_delay(start.elapsed()) else {
                return Err(ClientError::ConnectTimeout {
                    timeout: policy.timeout,
                    attempts,
                    last,
                });
            };
            thread::sleep(delay);
        }
    }

    /// Takes a connected stream, waits up to `timeout` for the guest's `Hello` and checks the
    /// protocol version. No retries; see [`connect`](Self::connect).
    pub fn handshake(stream: S, timeout: Duration) -> Result<Self, ClientError> {
        let socket = UnixStream::from(stream.as_fd().try_clone_to_owned()?);
        set_timeout(socket.set_write_timeout(Some(DEFAULT_REQUEST_TIMEOUT)))?;
        let mut client = Self {
            stream,
            socket,
            decoder: FrameDecoder::new(),
            hello: Hello::default(),
            next_id: 1,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            broken: false,
        };
        // See `PROBE` for why the host speaks first. If the write fails, the guest has closed
        // its end already; reading still returns what it sent before (possibly `Hello`), then
        // end of file.
        let _ = client.stream.write_all(&PROBE);
        let deadline = Instant::now() + timeout;
        loop {
            match client.receive(deadline, timeout)?.message {
                Some(guest_message::Message::Hello(hello)) => {
                    if hello.protocol_version != PROTOCOL_VERSION {
                        return Err(ClientError::ProtocolVersion {
                            guest: hello.protocol_version,
                        });
                    }
                    client.hello = hello;
                    return Ok(client);
                }
                Some(guest_message::Message::Response(_)) => {
                    return Err(ClientError::Protocol(
                        "guest sent a response before Hello".to_owned(),
                    ));
                }
                // An envelope variant from a newer guest: not for us.
                None => {}
            }
        }
    }

    /// Runs `call` on this connection. If the connection turns out to be closed, connects again
    /// as [`connect`](Self::connect) does, replaces this connection with the new one and runs
    /// `call` once more. Any other result, and the result of the second run, is returned as is.
    ///
    /// `call` must be **idempotent**: [`ping`](Self::ping), [`get_info`](Self::get_info),
    /// [`list_port_mappings`](Self::list_port_mappings). A closed connection does not tell
    /// whether the guest carried out the request before it went away, so never pass
    /// [`shutdown`](Self::shutdown) or the calls that add or remove port mappings.
    ///
    /// This is how to make the first request after a VM was restored from a saved state. The
    /// guest kernel resets its vsock transport then (`VIRTIO_VSOCK_EVENT_TRANSPORT_RESET`) and
    /// handles that event on a per-CPU workqueue, unordered with the receive work that accepts
    /// new connections. A connection made right after the resume can therefore be accepted and
    /// greeted with `Hello` first and reset afterwards, silently (see [`PROBE`]): `connect`
    /// succeeds, and the first request finds the connection closed. The reset happens once per
    /// restore and before the host can see the closed connection, so the next connection is
    /// not affected.
    pub fn call_or_reconnect<T, F, C>(
        &mut self,
        policy: &RetryPolicy,
        connect: F,
        mut call: C,
    ) -> Result<T, ClientError>
    where
        F: FnMut() -> Result<S, AttemptError>,
        C: FnMut(&mut Self) -> Result<T, ClientError>,
    {
        match call(self) {
            Err(ClientError::Closed) => {
                let mut fresh = Self::connect(policy, connect)?;
                fresh.set_request_timeout(self.request_timeout)?;
                *self = fresh;
                call(self)
            }
            other => other,
        }
    }

    /// The guest's `Hello` from the handshake.
    #[must_use]
    pub fn hello(&self) -> &Hello {
        &self.hello
    }

    /// How long a request may wait for its response (default [`DEFAULT_REQUEST_TIMEOUT`]).
    ///
    /// A zero timeout is rejected with an [`io::ErrorKind::InvalidInput`] error.
    pub fn set_request_timeout(&mut self, timeout: Duration) -> Result<(), ClientError> {
        if timeout.is_zero() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "zero request timeout").into());
        }
        set_timeout(self.socket.set_write_timeout(Some(timeout)))?;
        self.request_timeout = timeout;
        Ok(())
    }

    /// Whether another request may go out on this idle connection: no earlier error broke it,
    /// nothing is left over from an earlier response, and the guest has neither closed its end
    /// nor sent anything since. Checked locally, without blocking or a round trip.
    ///
    /// A connection kept for reuse can die while it is idle (the guest dropped it). Checking
    /// before the next request keeps a request that is not idempotent from going out on such a
    /// connection: its failure would not tell whether the guest carried it out.
    #[must_use]
    pub fn is_reusable(&self) -> bool {
        if self.broken || self.decoder.buffered() > 0 {
            return false;
        }
        if self.socket.set_nonblocking(true).is_err() {
            return false;
        }
        let mut byte = [0; 1];
        // `WouldBlock`: open and nothing unread. End of file, an error or unexpected bytes
        // (a late response) all rule the connection out; bytes read here are lost, which does
        // not matter for a connection that is not used again.
        let idle = matches!(
            (&self.socket).read(&mut byte),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock
        );
        // The descriptor shares its flags with `stream`, which expects blocking I/O.
        self.socket.set_nonblocking(false).is_ok() && idle
    }

    /// Checks that the guest answers.
    pub fn ping(&mut self) -> Result<(), ClientError> {
        match self.call(request::Kind::Ping(PingRequest {}))? {
            response::Kind::Ping(_) => Ok(()),
            other => Err(self.unexpected("Ping", &other)),
        }
    }

    /// Asks the guest for its versions and uptime.
    pub fn get_info(&mut self) -> Result<GetInfoResponse, ClientError> {
        match self.call(request::Kind::GetInfo(GetInfoRequest {}))? {
            response::Kind::GetInfo(info) => Ok(info),
            other => Err(self.unexpected("GetInfo", &other)),
        }
    }

    /// Asks the guest to stop all processes and power off or reboot.
    ///
    /// `grace_period` is the time between SIGTERM and SIGKILL (zero: the guest's default). The
    /// guest closes every control connection after answering, so this consumes the client. It
    /// returns once the guest accepted the request, not when the VM has stopped.
    pub fn shutdown(
        mut self,
        action: ShutdownAction,
        grace_period: Duration,
    ) -> Result<(), ClientError> {
        let grace_period_ms = u32::try_from(grace_period.as_millis()).unwrap_or(u32::MAX);
        match self.call(request::Kind::Shutdown(ShutdownRequest {
            action: action.into(),
            grace_period_ms,
        }))? {
            response::Kind::Shutdown(_) => Ok(()),
            other => Err(self.unexpected("Shutdown", &other)),
        }
    }

    /// Publishes ports in the guest (all or nothing) and returns the mappings as applied, with
    /// ports allocated for every `published_port` of 0.
    pub fn add_port_mappings(
        &mut self,
        mappings: Vec<PortMapping>,
    ) -> Result<Vec<PortMapping>, ClientError> {
        match self.call(request::Kind::AddPortMappings(AddPortMappingsRequest {
            mappings,
        }))? {
            response::Kind::AddPortMappings(response) => Ok(response.mappings),
            other => Err(self.unexpected("AddPortMappings", &other)),
        }
    }

    /// Unpublishes every port that matches one of `keys` or belongs to `owner` (if non-empty)
    /// and returns the removed mappings.
    pub fn remove_port_mappings(
        &mut self,
        keys: Vec<PortMappingKey>,
        owner: String,
    ) -> Result<Vec<PortMapping>, ClientError> {
        match self.call(request::Kind::RemovePortMappings(
            RemovePortMappingsRequest { keys, owner },
        ))? {
            response::Kind::RemovePortMappings(response) => Ok(response.removed),
            other => Err(self.unexpected("RemovePortMappings", &other)),
        }
    }

    /// Lists every published port.
    pub fn list_port_mappings(&mut self) -> Result<Vec<PortMapping>, ClientError> {
        match self.call(request::Kind::ListPortMappings(ListPortMappingsRequest {}))? {
            response::Kind::ListPortMappings(response) => Ok(response.mappings),
            other => Err(self.unexpected("ListPortMappings", &other)),
        }
    }

    /// Mounts virtiofs shares in the guest, in order. Shares that are already mounted at the same
    /// place are left alone, so retries are safe.
    pub fn mount_shares(&mut self, shares: Vec<Share>) -> Result<(), ClientError> {
        match self.call(request::Kind::MountShares(MountSharesRequest { shares }))? {
            response::Kind::MountShares(_) => Ok(()),
            other => Err(self.unexpected("MountShares", &other)),
        }
    }

    /// Tells the guest that these guest paths changed on the host, so that inotify watchers in
    /// the guest see an event (`FSEvents` → inotify bridge, see `control.proto`).
    pub fn notify_file_changes(
        &mut self,
        paths: Vec<String>,
    ) -> Result<NotifyFileChangesResponse, ClientError> {
        match self.call(request::Kind::NotifyFileChanges(NotifyFileChangesRequest {
            paths,
        }))? {
            response::Kind::NotifyFileChanges(response) => Ok(response),
            other => Err(self.unexpected("NotifyFileChanges", &other)),
        }
    }

    /// Reads `paths` from a container's root file system (`mounts`, as containerd's snapshotter
    /// returns them). Returns one entry per path, `None` for a path that does not exist.
    pub fn read_rootfs_files(
        &mut self,
        mounts: Vec<RootfsMount>,
        paths: Vec<String>,
    ) -> Result<Vec<Option<Vec<u8>>>, ClientError> {
        let count = paths.len();
        match self.call(request::Kind::ReadRootfsFiles(ReadRootfsFilesRequest {
            mounts,
            paths,
        }))? {
            response::Kind::ReadRootfsFiles(response) if response.files.len() == count => {
                Ok(response
                    .files
                    .into_iter()
                    .map(|file| file.found.then_some(file.content))
                    .collect())
            }
            other => Err(self.unexpected("ReadRootfsFiles", &other)),
        }
    }

    /// Copies the content of directory `path` in a container's root file system (`mounts`) into
    /// the guest directory `target` (a volume) if `target` is empty, as Docker does when it mounts
    /// an empty volume. Returns whether anything was copied.
    pub fn copy_up(
        &mut self,
        mounts: Vec<RootfsMount>,
        path: String,
        target: String,
    ) -> Result<bool, ClientError> {
        match self.call(request::Kind::CopyUp(CopyUpRequest {
            mounts,
            path,
            target,
        }))? {
            response::Kind::CopyUp(response) => Ok(response.copied),
            other => Err(self.unexpected("CopyUp", &other)),
        }
    }

    /// Creates the working directory `path` in a container's root file system (`mounts`, a
    /// writable snapshot) if it is missing, as Docker does before the container starts. Returns
    /// whether it existed, was created, or is not a directory. A guest older than this call
    /// answers [`ErrorCode::Unsupported`].
    pub fn make_workdir(
        &mut self,
        mounts: Vec<RootfsMount>,
        path: String,
    ) -> Result<WorkdirState, ClientError> {
        match self.call(request::Kind::MakeWorkdir(MakeWorkdirRequest {
            mounts,
            path,
        }))? {
            response::Kind::MakeWorkdir(response)
                if response.state() != WorkdirState::Unspecified =>
            {
                Ok(response.state())
            }
            other => Err(self.unexpected("MakeWorkdir", &other)),
        }
    }

    /// What `/proc` reports about the processes `pids` (at most
    /// [`MAX_LIST_PROCESSES`](crate::MAX_LIST_PROCESSES)), for `docker top`. PIDs that no longer
    /// exist are left out. A guest older than this call answers [`ErrorCode::Unsupported`].
    pub fn list_processes(&mut self, pids: Vec<u32>) -> Result<ListProcessesResponse, ClientError> {
        match self.call(request::Kind::ListProcesses(ListProcessesRequest { pids }))? {
            response::Kind::ListProcesses(response) => Ok(response),
            other => Err(self.unexpected("ListProcesses", &other)),
        }
    }

    /// Bind-mounts the volume subpaths `mounts` of container `container_id`, each resolved inside
    /// its volume, at [`subpath_mount_point`](crate::subpath_mount_point) (see
    /// `MountSubpathsRequest`). `Some` failure if a subpath cannot be used; nothing stays mounted
    /// then. A guest older than this call answers [`ErrorCode::Unsupported`].
    pub fn mount_subpaths(
        &mut self,
        container_id: String,
        mounts: Vec<SubpathMount>,
    ) -> Result<Option<SubpathFailure>, ClientError> {
        match self.call(request::Kind::MountSubpaths(MountSubpathsRequest {
            container_id,
            mounts,
        }))? {
            response::Kind::MountSubpaths(response) => Ok(response.failure),
            other => Err(self.unexpected("MountSubpaths", &other)),
        }
    }

    /// Unmounts the volume subpaths of container `container_id` (see `UnmountSubpathsRequest`).
    /// A guest older than this call answers [`ErrorCode::Unsupported`].
    pub fn unmount_subpaths(&mut self, container_id: String) -> Result<(), ClientError> {
        self.unmount_subpaths_request(UnmountSubpathsRequest {
            container_id,
            all: false,
        })
    }

    /// Unmounts the volume subpaths of every container (those a stopped host left behind; see
    /// `UnmountSubpathsRequest.all`). A guest older than this call answers
    /// [`ErrorCode::Unsupported`].
    pub fn unmount_all_subpaths(&mut self) -> Result<(), ClientError> {
        self.unmount_subpaths_request(UnmountSubpathsRequest {
            container_id: String::new(),
            all: true,
        })
    }

    fn unmount_subpaths_request(
        &mut self,
        request: UnmountSubpathsRequest,
    ) -> Result<(), ClientError> {
        match self.call(request::Kind::UnmountSubpaths(request))? {
            response::Kind::UnmountSubpaths(_) => Ok(()),
            other => Err(self.unexpected("UnmountSubpaths", &other)),
        }
    }

    /// The guest's CPU time and the network counters of each target (`docker stats`; see
    /// `ReadStatsRequest`). A guest older than this call answers [`ErrorCode::Unsupported`].
    pub fn read_stats(
        &mut self,
        targets: Vec<StatsTarget>,
    ) -> Result<ReadStatsResponse, ClientError> {
        match self.call(request::Kind::ReadStats(ReadStatsRequest { targets }))? {
            response::Kind::ReadStats(response) => Ok(response),
            other => Err(self.unexpected("ReadStats", &other)),
        }
    }

    /// Sets the guest's bridge networks to exactly `networks` (see `control.proto`).
    pub fn configure_networks(&mut self, networks: Vec<BridgeNetwork>) -> Result<(), ClientError> {
        match self.call(request::Kind::ConfigureNetworks(ConfigureNetworksRequest {
            networks,
        }))? {
            response::Kind::ConfigureNetworks(_) => Ok(()),
            other => Err(self.unexpected("ConfigureNetworks", &other)),
        }
    }

    /// Creates or updates a container's sandbox (network namespace, endpoints, files, embedded
    /// DNS) and returns the path of its network namespace (empty for the host network).
    pub fn configure_sandbox(&mut self, sandbox: Sandbox) -> Result<String, ClientError> {
        match self.call(request::Kind::ConfigureSandbox(ConfigureSandboxRequest {
            sandbox: Some(sandbox),
        }))? {
            response::Kind::ConfigureSandbox(response) => Ok(response.network_namespace),
            other => Err(self.unexpected("ConfigureSandbox", &other)),
        }
    }

    /// Removes a container's sandbox; an unknown one is not an error.
    pub fn remove_sandbox(&mut self, id: String) -> Result<(), ClientError> {
        match self.call(request::Kind::RemoveSandbox(RemoveSandboxRequest { id }))? {
            response::Kind::RemoveSandbox(_) => Ok(()),
            other => Err(self.unexpected("RemoveSandbox", &other)),
        }
    }

    /// Sends one request and returns the matching response; `Error` becomes [`GuestError`].
    fn call(&mut self, kind: request::Kind) -> Result<response::Kind, ClientError> {
        if self.broken {
            return Err(ClientError::Closed);
        }
        let result = self.exchange(kind);
        if let Err(error) = &result
            && error.breaks_connection()
        {
            self.broken = true;
        }
        result
    }

    fn exchange(&mut self, kind: request::Kind) -> Result<response::Kind, ClientError> {
        let id = self.next_id;
        self.next_id += 1;
        let frame = encode_frame(&HostMessage {
            message: Some(host_message::Message::Request(Request {
                id,
                kind: Some(kind),
            })),
        })?;
        self.stream.write_all(&frame).map_err(io_error)?;
        self.stream.flush().map_err(io_error)?;

        let deadline = Instant::now() + self.request_timeout;
        loop {
            let message = self.receive(deadline, self.request_timeout)?;
            match message.message {
                Some(guest_message::Message::Response(Response { id: reply_id, kind }))
                    if reply_id == id =>
                {
                    return match kind {
                        Some(response::Kind::Error(error)) => Err(GuestError {
                            code: error.code.into(),
                            message: error.message,
                        }
                        .into()),
                        Some(kind) => Ok(kind),
                        None => Err(ClientError::Protocol(format!("response {id} has no kind"))),
                    };
                }
                // The late answer to a request that timed out earlier.
                Some(guest_message::Message::Response(Response { id: reply_id, .. }))
                    if reply_id < id => {}
                Some(guest_message::Message::Response(Response { id: reply_id, .. })) => {
                    return Err(ClientError::Protocol(format!(
                        "response for unknown request {reply_id} (waiting for {id})"
                    )));
                }
                Some(guest_message::Message::Hello(_)) => {
                    return Err(ClientError::Protocol("second Hello".to_owned()));
                }
                // An envelope variant from a newer guest: not for us.
                None => {}
            }
        }
    }

    /// Reads until one complete message is buffered or `deadline` passes.
    fn receive(
        &mut self,
        deadline: Instant,
        timeout: Duration,
    ) -> Result<GuestMessage, ClientError> {
        let mut buf = [0; 4096];
        loop {
            if let Some(message) = self.decoder.next_frame()? {
                return Ok(message);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(ClientError::Timeout(timeout));
            }
            set_timeout(self.socket.set_read_timeout(Some(remaining)))?;
            match self.stream.read(&mut buf) {
                Ok(0) => return Err(ClientError::Closed),
                Ok(n) => self.decoder.push(&buf[..n]),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    return Err(ClientError::Timeout(timeout));
                }
                Err(error) => return Err(io_error(error)),
            }
        }
    }

    fn unexpected(&mut self, expected: &str, got: &response::Kind) -> ClientError {
        self.broken = true;
        ClientError::Protocol(format!("expected a {expected} response, got {got:?}"))
    }
}

/// Ignores `EINVAL` from setting a socket timeout.
///
/// macOS rejects `setsockopt` with `EINVAL` once the peer has closed the connection. Such a socket
/// never blocks again (reads return the buffered rest, then EOF; writes fail with `EPIPE`), so
/// the timeout is not needed and the following read or write reports the real state. Zero
/// durations, the other source of `InvalidInput`, never reach this point.
fn set_timeout(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::InvalidInput => Ok(()),
        other => other,
    }
}

/// Maps a peer that went away to [`ClientError::Closed`].
fn io_error(error: io::Error) -> ClientError {
    match error.kind() {
        io::ErrorKind::BrokenPipe
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::ConnectionAborted
        | io::ErrorKind::NotConnected
        | io::ErrorKind::UnexpectedEof => ClientError::Closed,
        _ => ClientError::Io(error),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;
    use crate::v1::{
        AddPortMappingsResponse, ConfigureNetworksResponse, ConfigureSandboxResponse,
        CopyUpResponse, Error as WireError, GuestProcess, ListPortMappingsResponse,
        MakeWorkdirResponse, MountSharesResponse, PingResponse, PortProtocol,
        ReadRootfsFilesResponse, RemovePortMappingsResponse, RemoveSandboxResponse, RootfsFile,
        ShutdownResponse,
    };

    const SHORT: Duration = Duration::from_millis(100);

    /// The fake guest's processes: every even PID exists.
    fn even_processes(pids: Vec<u32>) -> response::Kind {
        response::Kind::ListProcesses(ListProcessesResponse {
            processes: pids
                .into_iter()
                .filter(|pid| pid % 2 == 0)
                .map(|pid| GuestProcess {
                    pid,
                    comm: "top".to_owned(),
                    ..GuestProcess::default()
                })
                .collect(),
            uptime_ms: 5000,
            memory_total_bytes: 1 << 30,
        })
    }

    /// Two CPUs, `eth0` with `rx_bytes` = the pid for each target; pid 0 is gone.
    fn fake_read_stats(read: &ReadStatsRequest) -> response::Kind {
        response::Kind::ReadStats(ReadStatsResponse {
            cpu_ticks: 1234,
            online_cpus: 2,
            processes: read
                .targets
                .iter()
                .map(|target| crate::v1::ProcessNetwork {
                    pid: target.pid,
                    found: target.pid != 0,
                    interfaces: vec![crate::v1::InterfaceStats {
                        name: "eth0".into(),
                        rx_bytes: u64::from(target.pid),
                        ..crate::v1::InterfaceStats::default()
                    }],
                })
                .collect(),
        })
    }

    /// The guest end of a socketpair, speaking the protocol by hand.
    struct FakeGuest {
        stream: UnixStream,
        decoder: FrameDecoder,
    }

    impl FakeGuest {
        fn send(&mut self, message: &GuestMessage) {
            self.stream
                .write_all(&encode_frame(message).expect("encode"))
                .expect("guest write");
        }

        fn hello(&mut self, protocol_version: u32) {
            self.send(&GuestMessage {
                message: Some(guest_message::Message::Hello(Hello {
                    protocol_version,
                    init_version: "0.0.0-test".to_owned(),
                })),
            });
        }

        fn respond(&mut self, id: u64, kind: response::Kind) {
            self.send(&GuestMessage {
                message: Some(guest_message::Message::Response(Response {
                    id,
                    kind: Some(kind),
                })),
            });
        }

        /// Next host message (the probe included), or `None` once the host closed its end.
        fn message(&mut self) -> Option<HostMessage> {
            let mut buf = [0; 1024];
            loop {
                if let Some(message) = self.decoder.next_frame::<HostMessage>().expect("frame") {
                    return Some(message);
                }
                match self.stream.read(&mut buf).expect("guest read") {
                    0 => return None,
                    n => self.decoder.push(&buf[..n]),
                }
            }
        }

        /// Next request, skipping messages without one (the probe) like hafen-init does, or
        /// `None` once the host closed its end.
        fn request(&mut self) -> Option<Request> {
            loop {
                if let Some(host_message::Message::Request(request)) = self.message()?.message {
                    return Some(request);
                }
            }
        }

        /// Answers every request like hafen-init does.
        #[expect(
            clippy::too_many_lines,
            reason = "one arm per request kind of the protocol"
        )]
        fn serve(&mut self) {
            while let Some(request) = self.request() {
                let kind = match request.kind {
                    Some(request::Kind::Ping(_)) => response::Kind::Ping(PingResponse {}),
                    Some(request::Kind::GetInfo(_)) => response::Kind::GetInfo(GetInfoResponse {
                        init_version: "0.0.0-test".to_owned(),
                        kernel_release: "6.18.0-test".to_owned(),
                        uptime_ms: 42,
                        containerd: None,
                        data_disk: None,
                        uplink: None,
                    }),
                    Some(request::Kind::Shutdown(_)) => {
                        self.respond(request.id, response::Kind::Shutdown(ShutdownResponse {}));
                        return;
                    }
                    // Echoes, enough to check the typed calls.
                    Some(request::Kind::AddPortMappings(add)) => {
                        response::Kind::AddPortMappings(AddPortMappingsResponse {
                            mappings: add.mappings,
                        })
                    }
                    Some(request::Kind::RemovePortMappings(remove)) => {
                        response::Kind::RemovePortMappings(RemovePortMappingsResponse {
                            removed: vec![PortMapping {
                                owner: remove.owner,
                                ..PortMapping::default()
                            }],
                        })
                    }
                    Some(request::Kind::ListPortMappings(_)) => {
                        response::Kind::ListPortMappings(ListPortMappingsResponse {
                            mappings: Vec::new(),
                        })
                    }
                    Some(request::Kind::MountShares(mount)) if mount.shares.is_empty() => {
                        error_kind(ErrorCode::Invalid, "no shares")
                    }
                    Some(request::Kind::MountShares(_)) => {
                        response::Kind::MountShares(MountSharesResponse {})
                    }
                    Some(request::Kind::NotifyFileChanges(notify)) => {
                        response::Kind::NotifyFileChanges(NotifyFileChangesResponse {
                            notified: u32::try_from(notify.paths.len()).expect("few paths"),
                            skipped: 0,
                        })
                    }
                    // Every path but `/missing` holds its own name.
                    Some(request::Kind::ReadRootfsFiles(read)) => {
                        response::Kind::ReadRootfsFiles(ReadRootfsFilesResponse {
                            files: read
                                .paths
                                .into_iter()
                                .map(|path| RootfsFile {
                                    found: path != "/missing",
                                    content: if path == "/missing" {
                                        Vec::new()
                                    } else {
                                        path.into_bytes()
                                    },
                                })
                                .collect(),
                        })
                    }
                    // Copies only into `/empty`.
                    Some(request::Kind::CopyUp(copy)) => response::Kind::CopyUp(CopyUpResponse {
                        copied: copy.target == "/empty",
                    }),
                    // `/file` is a file, `/srv` exists, everything else is created.
                    Some(request::Kind::MakeWorkdir(make)) => {
                        response::Kind::MakeWorkdir(MakeWorkdirResponse {
                            state: match make.path.as_str() {
                                "/file" => WorkdirState::NotADirectory,
                                "/srv" => WorkdirState::Exists,
                                _ => WorkdirState::Created,
                            }
                            .into(),
                        })
                    }
                    Some(request::Kind::ListProcesses(list)) => even_processes(list.pids),
                    Some(request::Kind::ReadStats(read)) => fake_read_stats(&read),
                    // Every subpath but `out` mounts.
                    Some(request::Kind::MountSubpaths(mount)) => {
                        response::Kind::MountSubpaths(crate::v1::MountSubpathsResponse {
                            failure: mount.mounts.iter().find(|m| m.subpath == "out").map(|m| {
                                SubpathFailure {
                                    kind: crate::v1::SubpathFailureKind::EscapesBase.into(),
                                    index: m.index,
                                    message: "escapes".to_owned(),
                                }
                            }),
                        })
                    }
                    Some(request::Kind::UnmountSubpaths(_)) => {
                        response::Kind::UnmountSubpaths(crate::v1::UnmountSubpathsResponse {})
                    }
                    Some(request::Kind::ConfigureNetworks(configure)) => {
                        if configure.networks.iter().all(|n| n.bridge.len() <= 15) {
                            response::Kind::ConfigureNetworks(ConfigureNetworksResponse {})
                        } else {
                            error_kind(ErrorCode::Invalid, "bridge name too long")
                        }
                    }
                    Some(request::Kind::ConfigureSandbox(configure)) => {
                        let sandbox = configure.sandbox.unwrap_or_default();
                        response::Kind::ConfigureSandbox(ConfigureSandboxResponse {
                            network_namespace: if sandbox.host_network {
                                String::new()
                            } else {
                                crate::netns_path(&sandbox.id)
                            },
                        })
                    }
                    Some(request::Kind::RemoveSandbox(_)) => {
                        response::Kind::RemoveSandbox(RemoveSandboxResponse {})
                    }
                    None => error_kind(ErrorCode::Unsupported, "unknown"),
                };
                self.respond(request.id, kind);
            }
        }
    }

    fn error_kind(code: ErrorCode, message: &str) -> response::Kind {
        response::Kind::Error(WireError {
            code: code.into(),
            message: message.to_owned(),
        })
    }

    /// Runs `guest` on the far end of a socketpair and returns the host end.
    fn spawn_guest(
        guest: impl FnOnce(&mut FakeGuest) + Send + 'static,
    ) -> (UnixStream, thread::JoinHandle<()>) {
        let (host, stream) = UnixStream::pair().expect("socketpair");
        let handle = thread::spawn(move || {
            guest(&mut FakeGuest {
                stream,
                decoder: FrameDecoder::new(),
            });
        });
        (host, handle)
    }

    fn handshake(stream: UnixStream) -> Result<ControlClient<UnixStream>, ClientError> {
        ControlClient::handshake(stream, Duration::from_secs(5))
    }

    /// A policy for tests: fast retries, short timeouts.
    fn fast(timeout: Duration) -> RetryPolicy {
        RetryPolicy {
            timeout,
            interval: Duration::from_millis(1),
            fast_for: timeout,
            max_interval: Duration::from_millis(5),
            hello_timeout: Duration::from_millis(50),
        }
    }

    #[test]
    fn delay_is_fixed_in_the_fast_phase_then_doubles_up_to_the_maximum() {
        let policy = RetryPolicy::default();
        let ms = Duration::from_millis;
        for elapsed in [0, 1, 150, 1999] {
            assert_eq!(policy.delay(ms(elapsed)), ms(1), "at {elapsed} ms");
        }
        let later: Vec<_> = [2000, 2099, 2100, 2200, 2300, 2500, 2600, 2700, 60_000]
            .map(|e| policy.delay(ms(e)).as_millis())
            .to_vec();
        assert_eq!(later, [2, 2, 4, 8, 16, 64, 100, 100, 100]);
        assert_eq!(policy.delay(Duration::MAX), ms(100));
    }

    #[test]
    fn delay_stays_bounded_by_the_maximum_interval() {
        let policy = RetryPolicy {
            interval: Duration::from_millis(50),
            max_interval: Duration::from_millis(20),
            ..RetryPolicy::default()
        };
        assert_eq!(policy.delay(Duration::ZERO), Duration::from_millis(20));
        assert_eq!(
            policy.delay(Duration::from_secs(5)),
            Duration::from_millis(20)
        );
        // A zero interval polls in the fast phase only, then backs off like a 1 ms one.
        let policy = RetryPolicy {
            interval: Duration::ZERO,
            ..RetryPolicy::default()
        };
        assert_eq!(policy.delay(Duration::ZERO), Duration::ZERO);
        assert_eq!(
            policy.delay(Duration::from_secs(3)),
            Duration::from_millis(100)
        );
    }

    #[test]
    fn next_delay_respects_the_deadline() {
        let policy = RetryPolicy {
            timeout: Duration::from_secs(1),
            interval: Duration::from_millis(100),
            fast_for: Duration::from_secs(1),
            max_interval: Duration::from_millis(400),
            ..RetryPolicy::default()
        };
        assert_eq!(
            policy.next_delay(Duration::ZERO),
            Some(Duration::from_millis(100))
        );
        assert_eq!(
            policy.next_delay(Duration::from_millis(950)),
            Some(Duration::from_millis(50)),
            "cut to the remaining time"
        );
        assert_eq!(policy.next_delay(Duration::from_secs(1)), None);
        assert_eq!(policy.next_delay(Duration::from_secs(2)), None);
    }

    #[test]
    fn hello_timeout_doubles_per_silent_connection_within_the_remaining_time() {
        let policy = RetryPolicy::default();
        let ms = Duration::from_millis;
        let remaining = Duration::from_secs(30);
        let timeouts: Vec<_> = (0..4)
            .map(|silent| policy.hello_timeout(silent, remaining).as_millis())
            .collect();
        assert_eq!(timeouts, [100, 200, 400, 800]);
        assert_eq!(policy.hello_timeout(u32::MAX, remaining), remaining);
        assert_eq!(policy.hello_timeout(1, ms(150)), ms(150));
        assert_eq!(policy.hello_timeout(0, Duration::ZERO), ms(1));
    }

    #[test]
    fn subpath_calls_against_a_fake_guest() {
        let (host, guest) = spawn_guest(|guest| {
            guest.hello(PROTOCOL_VERSION);
            guest.serve();
        });
        let mut client = handshake(host).expect("handshake");
        let subpath = |subpath: &str| SubpathMount {
            index: 3,
            base: "/v".to_owned(),
            subpath: subpath.to_owned(),
        };
        assert_eq!(
            client
                .mount_subpaths("c1".to_owned(), vec![subpath("in")])
                .expect("mount_subpaths"),
            None
        );
        let failure = client
            .mount_subpaths("c1".to_owned(), vec![subpath("out")])
            .expect("mount_subpaths")
            .expect("a failure");
        assert_eq!(
            (failure.kind(), failure.index),
            (crate::v1::SubpathFailureKind::EscapesBase, 3)
        );
        client
            .unmount_subpaths("c1".to_owned())
            .expect("unmount_subpaths");
        client.unmount_all_subpaths().expect("unmount_all_subpaths");
        drop(client);
        guest.join().expect("guest");
    }

    #[test]
    fn typed_calls_against_a_fake_guest() {
        let (host, guest) = spawn_guest(|guest| {
            guest.hello(PROTOCOL_VERSION);
            guest.serve();
        });
        let mut client = handshake(host).expect("handshake");
        assert_eq!(client.hello().init_version, "0.0.0-test");
        client.ping().expect("ping");
        let info = client.get_info().expect("get_info");
        assert_eq!(info.kernel_release, "6.18.0-test");
        assert_eq!(info.uptime_ms, 42);
        let files = client
            .read_rootfs_files(
                vec![RootfsMount::default()],
                vec!["/etc/passwd".to_owned(), "/missing".to_owned()],
            )
            .expect("read_rootfs_files");
        assert_eq!(files, vec![Some(b"/etc/passwd".to_vec()), None]);
        let copy = |client: &mut ControlClient<UnixStream>, target: &str| {
            client.copy_up(
                vec![RootfsMount::default()],
                "/data".to_owned(),
                target.to_owned(),
            )
        };
        assert!(copy(&mut client, "/empty").expect("copy_up"));
        assert!(!copy(&mut client, "/full").expect("copy_up"));
        for (path, expected) in [
            ("/new/dir", WorkdirState::Created),
            ("/srv", WorkdirState::Exists),
            ("/file", WorkdirState::NotADirectory),
        ] {
            let state = client
                .make_workdir(vec![RootfsMount::default()], path.to_owned())
                .expect("make_workdir");
            assert_eq!(state, expected, "{path}");
        }
        let listed = client
            .list_processes(vec![2, 3, 4])
            .expect("list_processes");
        let pids: Vec<u32> = listed.processes.iter().map(|p| p.pid).collect();
        assert_eq!(pids, [2, 4]);
        assert_eq!(listed.uptime_ms, 5000);
        let target = |pid| StatsTarget {
            pid,
            interfaces: vec!["eth0".into()],
        };
        let stats = client
            .read_stats(vec![target(7), target(0)])
            .expect("read_stats");
        assert_eq!((stats.cpu_ticks, stats.online_cpus), (1234, 2));
        assert_eq!(
            stats
                .processes
                .iter()
                .map(|p| (p.pid, p.found, p.interfaces[0].rx_bytes))
                .collect::<Vec<_>>(),
            [(7, true, 7), (0, false, 0)]
        );
        client
            .configure_networks(vec![BridgeNetwork {
                bridge: "docker0".into(),
                ..BridgeNetwork::default()
            }])
            .expect("configure_networks");
        let error = client
            .configure_networks(vec![BridgeNetwork {
                bridge: "a-very-long-bridge-name".into(),
                ..BridgeNetwork::default()
            }])
            .expect_err("invalid");
        assert!(matches!(error, ClientError::Guest(_)), "{error:?}");
        let id = "ab".repeat(32);
        let path = client
            .configure_sandbox(Sandbox {
                id: id.clone(),
                ..Sandbox::default()
            })
            .expect("configure_sandbox");
        assert_eq!(path, format!("/run/hafen/netns/{id}"));
        client.remove_sandbox(id).expect("remove_sandbox");
        client
            .shutdown(ShutdownAction::PowerOff, Duration::from_millis(500))
            .expect("shutdown");
        guest.join().expect("guest thread");
    }

    #[test]
    fn request_ids_increase_and_shutdown_carries_its_arguments() {
        let (tx, rx) = mpsc::channel();
        let (host, guest) = spawn_guest(move |guest| {
            guest.hello(PROTOCOL_VERSION);
            while let Some(request) = guest.request() {
                let kind = match &request.kind {
                    Some(request::Kind::Shutdown(_)) => {
                        response::Kind::Shutdown(ShutdownResponse {})
                    }
                    _ => response::Kind::Ping(PingResponse {}),
                };
                guest.respond(request.id, kind);
                tx.send(request).expect("send");
            }
        });
        let mut client = handshake(host).expect("handshake");
        client.ping().expect("ping 1");
        client.ping().expect("ping 2");
        client
            .shutdown(ShutdownAction::Reboot, Duration::from_secs(3))
            .expect("shutdown");
        guest.join().expect("guest thread");
        let requests: Vec<Request> = rx.iter().collect();
        let ids: Vec<u64> = requests.iter().map(|r| r.id).collect();
        assert_eq!(ids, [1, 2, 3]);
        assert_eq!(
            requests[2].kind,
            Some(request::Kind::Shutdown(ShutdownRequest {
                action: ShutdownAction::Reboot.into(),
                grace_period_ms: 3000,
            }))
        );
    }

    #[test]
    fn handshake_sends_the_probe_before_any_request() {
        let (host, guest) = spawn_guest(|guest| {
            guest.hello(PROTOCOL_VERSION);
            assert_eq!(guest.message(), Some(HostMessage::default()), "the probe");
            let Some(HostMessage {
                message: Some(host_message::Message::Request(request)),
            }) = guest.message()
            else {
                panic!("expected the ping");
            };
            guest.respond(request.id, response::Kind::Ping(PingResponse {}));
        });
        let mut client = handshake(host).expect("handshake");
        client.ping().expect("ping");
        guest.join().expect("guest thread");
    }

    #[test]
    fn probe_turns_a_dead_connection_into_a_closed_one() {
        // A guest end that resets the connection on the first packet it gets, like the guest
        // kernel does for a connection that the transport reset killed: Closed, not Timeout.
        let (host, guest) = spawn_guest(|guest| {
            let _ = guest.message();
        });
        let started = Instant::now();
        let result = ControlClient::handshake(host, Duration::from_secs(5));
        assert!(matches!(result, Err(ClientError::Closed)), "{result:?}");
        assert!(started.elapsed() < Duration::from_secs(1));
        guest.join().expect("guest thread");
    }

    #[test]
    fn wrong_protocol_version_is_rejected() {
        let (host, _guest) = spawn_guest(|guest| guest.hello(PROTOCOL_VERSION + 1));
        assert!(matches!(
            handshake(host),
            Err(ClientError::ProtocolVersion { guest }) if guest == PROTOCOL_VERSION + 1
        ));
    }

    #[test]
    fn wrong_protocol_version_is_not_retried() {
        let policy = RetryPolicy {
            timeout: Duration::from_secs(5),
            ..RetryPolicy::default()
        };
        let mut attempts = 0;
        let result = ControlClient::connect(&policy, || {
            attempts += 1;
            let (host, _guest) = spawn_guest(|guest| guest.hello(0));
            Ok(host)
        });
        assert!(matches!(
            result,
            Err(ClientError::ProtocolVersion { guest: 0 })
        ));
        assert_eq!(attempts, 1);
    }

    #[test]
    fn response_before_hello_is_a_protocol_error() {
        let (host, _guest) = spawn_guest(|guest| {
            guest.respond(1, response::Kind::Ping(PingResponse {}));
        });
        assert!(matches!(handshake(host), Err(ClientError::Protocol(_))));
    }

    #[test]
    fn hello_times_out() {
        let (host, guest) = spawn_guest(|guest| {
            // Stay connected but silent until the host gives up and closes.
            assert!(guest.request().is_none());
        });
        let started = Instant::now();
        assert!(matches!(
            ControlClient::handshake(host, SHORT),
            Err(ClientError::Timeout(t)) if t == SHORT
        ));
        assert!(started.elapsed() >= SHORT);
        guest.join().expect("guest thread");
    }

    #[test]
    fn connect_retries_until_the_guest_listens() {
        let policy = fast(Duration::from_secs(5));
        let mut attempts = 0;
        let mut client = ControlClient::connect(&policy, || {
            attempts += 1;
            if attempts < 4 {
                return Err(AttemptError::retry("guest not listening yet"));
            }
            let (host, _guest) = spawn_guest(|guest| {
                guest.hello(PROTOCOL_VERSION);
                guest.serve();
            });
            Ok(host)
        })
        .expect("connect");
        assert_eq!(attempts, 4);
        client.ping().expect("ping");
    }

    #[test]
    fn connect_retries_a_connection_closed_before_hello() {
        let policy = fast(Duration::from_secs(5));
        let mut attempts = 0;
        let client = ControlClient::connect(&policy, || {
            attempts += 1;
            let first = attempts == 1;
            let (host, guest) = spawn_guest(move |guest| {
                if !first {
                    guest.hello(PROTOCOL_VERSION);
                }
            });
            guest.join().expect("guest thread");
            Ok(host)
        });
        if let Err(error) = client {
            panic!("connect failed: {error:?}");
        }
        assert_eq!(attempts, 2);
    }

    #[test]
    fn connect_drops_a_silent_connection_and_retries() {
        let policy = RetryPolicy {
            hello_timeout: SHORT,
            ..fast(Duration::from_secs(30))
        };
        let mut attempts = 0;
        let mut silent_guests = Vec::new();
        let started = Instant::now();
        let mut client = ControlClient::connect(&policy, || {
            attempts += 1;
            let first = attempts == 1;
            let (host, guest) = spawn_guest(move |guest| {
                if first {
                    // Accepted but never greeted, like the stale connection after a restore:
                    // wait until the host gives up and closes it.
                    assert!(guest.request().is_none());
                } else {
                    guest.hello(PROTOCOL_VERSION);
                    guest.serve();
                }
            });
            if first {
                silent_guests.push(guest);
            }
            Ok(host)
        })
        .expect("connect");
        let elapsed = started.elapsed();
        assert_eq!(attempts, 2);
        assert!(
            elapsed >= SHORT && elapsed < Duration::from_secs(5),
            "gave up on the silent connection after its own timeout, not the total: {elapsed:?}"
        );
        client.ping().expect("ping");
        for guest in silent_guests {
            guest.join().expect("the silent connection was closed");
        }
    }

    #[test]
    fn hello_timeout_grows_for_a_slow_guest() {
        // Hello comes after 150 ms: the first two attempts (50 and 100 ms) give up, the third
        // (200 ms) waits long enough. On a loaded CI runner thread start-up can push Hello past
        // the third window, so a fourth attempt (400 ms) is fine too; what matters is that the
        // growing timeout lets a slow guest connect at all.
        let policy = fast(Duration::from_secs(30));
        let mut attempts = 0;
        let client = ControlClient::connect(&policy, || {
            attempts += 1;
            let (host, _guest) = spawn_guest(|guest| {
                thread::sleep(Duration::from_millis(150));
                guest.hello(PROTOCOL_VERSION);
                guest.serve();
            });
            Ok(host)
        });
        if let Err(error) = client {
            panic!("connect failed: {error:?}");
        }
        assert!((3..=4).contains(&attempts), "attempts: {attempts}");
    }

    #[test]
    fn silent_connections_end_at_the_total_timeout() {
        let policy = RetryPolicy {
            timeout: Duration::from_millis(300),
            ..fast(Duration::from_millis(300))
        };
        let started = Instant::now();
        let mut guests = Vec::new();
        let result = ControlClient::connect(&policy, || {
            let (host, guest) = spawn_guest(|guest| assert!(guest.request().is_none()));
            guests.push(guest);
            Ok(host)
        });
        let elapsed = started.elapsed();
        let Err(ClientError::ConnectTimeout { attempts, last, .. }) = result else {
            panic!("expected ConnectTimeout, got {result:?}");
        };
        // 50 + 100 + 150 (cut to the remaining time) ms.
        assert_eq!(attempts, 3, "{last}");
        assert!(matches!(
            last.downcast_ref::<ClientError>(),
            Some(ClientError::Timeout(_))
        ));
        assert!(elapsed >= Duration::from_millis(300) && elapsed < Duration::from_secs(3));
        for guest in guests {
            guest.join().expect("every silent connection was closed");
        }
    }

    #[test]
    fn connect_gives_up_after_the_timeout() {
        let policy = RetryPolicy {
            timeout: SHORT,
            interval: Duration::from_millis(5),
            fast_for: Duration::ZERO,
            max_interval: Duration::from_millis(20),
            ..RetryPolicy::default()
        };
        let started = Instant::now();
        let result = ControlClient::<UnixStream>::connect(&policy, || {
            Err(AttemptError::retry("connection refused"))
        });
        let elapsed = started.elapsed();
        let Err(ClientError::ConnectTimeout {
            timeout,
            attempts,
            last,
        }) = result
        else {
            panic!("expected ConnectTimeout, got {result:?}");
        };
        assert_eq!(timeout, SHORT);
        assert!(attempts > 2, "retried {attempts} times");
        assert!(attempts < 50, "no busy polling: {attempts} attempts");
        assert_eq!(last.to_string(), "connection refused");
        assert!(elapsed >= SHORT && elapsed < Duration::from_secs(2));
    }

    #[test]
    fn fatal_attempt_error_stops_at_once() {
        let mut attempts = 0;
        let result = ControlClient::<UnixStream>::connect(&RetryPolicy::default(), || {
            attempts += 1;
            Err(AttemptError::fatal("VM stopped"))
        });
        assert!(matches!(result, Err(ClientError::Connect(e)) if e.to_string() == "VM stopped"));
        assert_eq!(attempts, 1);
    }

    #[test]
    fn request_timeout_keeps_the_connection_usable() {
        let (host, guest) = spawn_guest(|guest| {
            guest.hello(PROTOCOL_VERSION);
            // Answer the first request only after the second one arrived (too late).
            let first = guest.request().expect("first request");
            let second = guest.request().expect("second request");
            guest.respond(first.id, response::Kind::Ping(PingResponse {}));
            guest.respond(second.id, response::Kind::Ping(PingResponse {}));
            guest.serve();
        });
        let mut client = handshake(host).expect("handshake");
        client.set_request_timeout(SHORT).expect("timeout");
        assert!(matches!(client.ping(), Err(ClientError::Timeout(t)) if t == SHORT));
        client
            .set_request_timeout(Duration::from_secs(5))
            .expect("timeout");
        // The stale response to request 1 is skipped; request 2 gets its own.
        client.ping().expect("ping after timeout");
        client.get_info().expect("get_info");
        drop(client);
        guest.join().expect("guest thread");
    }

    #[test]
    fn an_idle_open_connection_is_reusable_and_stays_blocking() {
        let (host, guest) = spawn_guest(|guest| {
            guest.hello(PROTOCOL_VERSION);
            guest.serve();
        });
        let mut client = handshake(host).expect("handshake");
        assert!(client.is_reusable(), "fresh connection");
        client.ping().expect("ping");
        assert!(client.is_reusable(), "after a response");
        // The check must not leave the socket non-blocking: a slow answer still arrives.
        client.get_info().expect("get_info");
        drop(client);
        guest.join().expect("guest thread");
    }

    #[test]
    fn a_connection_the_guest_closed_is_not_reusable() {
        let (host, guest) = spawn_guest(|guest| {
            guest.hello(PROTOCOL_VERSION);
            let ping = guest.request().expect("ping");
            guest.respond(ping.id, response::Kind::Ping(PingResponse {}));
            // Then drop the connection while the host keeps it idle.
        });
        let mut client = handshake(host).expect("handshake");
        client.ping().expect("ping");
        guest.join().expect("guest thread");
        assert!(!client.is_reusable());
    }

    #[test]
    fn a_pending_late_response_rules_the_connection_out() {
        let (host, guest) = spawn_guest(|guest| {
            guest.hello(PROTOCOL_VERSION);
            let first = guest.request().expect("first request");
            thread::sleep(SHORT * 2);
            guest.respond(first.id, response::Kind::Ping(PingResponse {}));
            // Keep the connection open until the host drops it (reset or end of file).
            let _ = guest.stream.read(&mut [0; 64]);
        });
        let mut client = handshake(host).expect("handshake");
        client.set_request_timeout(SHORT).expect("timeout");
        assert!(matches!(client.ping(), Err(ClientError::Timeout(_))));
        // Wait until the late response is there.
        thread::sleep(SHORT * 3);
        assert!(!client.is_reusable());
        drop(client);
        guest.join().expect("guest thread");
    }

    #[test]
    fn a_broken_connection_is_not_reusable() {
        let (host, guest) = spawn_guest(|guest| {
            guest.hello(PROTOCOL_VERSION);
            // Something the protocol does not allow: a second Hello.
            let _ = guest.request().expect("request");
            guest.hello(PROTOCOL_VERSION);
            let _ = guest.request();
        });
        let mut client = handshake(host).expect("handshake");
        assert!(matches!(client.ping(), Err(ClientError::Protocol(_))));
        assert!(!client.is_reusable());
        drop(client);
        guest.join().expect("guest thread");
    }

    #[test]
    fn connection_loss_closes_the_client() {
        let (host, guest) = spawn_guest(|guest| {
            guest.hello(PROTOCOL_VERSION);
            let _ = guest.request();
            // Drop the stream without answering.
        });
        let mut client = handshake(host).expect("handshake");
        assert!(matches!(client.ping(), Err(ClientError::Closed)));
        guest.join().expect("guest thread");
        assert!(matches!(client.ping(), Err(ClientError::Closed)));
        assert!(matches!(client.get_info(), Err(ClientError::Closed)));
    }

    /// The restore race: the guest greets the connection, then its kernel resets it, so the
    /// first request finds it closed. The request runs again on a new connection.
    #[test]
    fn call_or_reconnect_retries_on_a_new_connection_after_a_late_reset() {
        let policy = fast(Duration::from_secs(5));
        let mut attempts = 0;
        let mut guests = Vec::new();
        let mut attempt = || {
            attempts += 1;
            let reset = attempts == 1;
            let (host, guest) = spawn_guest(move |guest| {
                guest.hello(PROTOCOL_VERSION);
                if reset {
                    // Drop the connection without answering, like the reset.
                    let _ = guest.request();
                } else {
                    guest.serve();
                }
            });
            guests.push(guest);
            Ok(host)
        };
        let mut client = ControlClient::connect(&policy, &mut attempt).expect("connect");
        client.set_request_timeout(SHORT * 3).expect("timeout");
        let info = client
            .call_or_reconnect(&policy, &mut attempt, ControlClient::get_info)
            .expect("get_info on the second connection");
        assert_eq!(info.uptime_ms, 42);
        assert_eq!(
            client.request_timeout,
            SHORT * 3,
            "the timeout carries over"
        );
        client.ping().expect("the new connection stays in use");
        drop(client);
        assert_eq!(attempts, 2);
        for guest in guests {
            guest.join().expect("guest thread");
        }
    }

    #[test]
    fn call_or_reconnect_reconnects_only_once() {
        let policy = fast(Duration::from_secs(5));
        let mut attempts = 0;
        let mut guests = Vec::new();
        let mut attempt = || {
            attempts += 1;
            let (host, guest) = spawn_guest(|guest| {
                guest.hello(PROTOCOL_VERSION);
                let _ = guest.request();
            });
            guests.push(guest);
            Ok(host)
        };
        let mut client = ControlClient::connect(&policy, &mut attempt).expect("connect");
        let result = client.call_or_reconnect(&policy, &mut attempt, ControlClient::ping);
        assert!(matches!(result, Err(ClientError::Closed)), "{result:?}");
        assert_eq!(attempts, 2);
        for guest in guests {
            guest.join().expect("guest thread");
        }
    }

    #[test]
    fn call_or_reconnect_keeps_the_connection_on_other_errors() {
        let (host, guest) = spawn_guest(|guest| {
            guest.hello(PROTOCOL_VERSION);
            let first = guest.request().expect("first request");
            guest.respond(first.id, error_kind(ErrorCode::Internal, "no"));
            // Answer the second one too late.
            let second = guest.request().expect("second request");
            let third = guest.request().expect("third request");
            guest.respond(second.id, response::Kind::Ping(PingResponse {}));
            guest.respond(third.id, response::Kind::Ping(PingResponse {}));
            guest.serve();
        });
        let mut client = handshake(host).expect("handshake");
        client.set_request_timeout(SHORT).expect("timeout");
        let policy = fast(Duration::from_secs(5));
        let mut attempts = 0;
        let mut attempt = || -> Result<UnixStream, AttemptError> {
            attempts += 1;
            Err(AttemptError::fatal("must not reconnect"))
        };
        let result = client.call_or_reconnect(&policy, &mut attempt, ControlClient::ping);
        assert!(
            matches!(&result, Err(ClientError::Guest(e)) if e.code == GuestErrorCode::Internal),
            "{result:?}"
        );
        let result = client.call_or_reconnect(&policy, &mut attempt, ControlClient::ping);
        assert!(matches!(result, Err(ClientError::Timeout(_))), "{result:?}");
        client
            .set_request_timeout(Duration::from_secs(5))
            .expect("timeout");
        client
            .call_or_reconnect(&policy, &mut attempt, ControlClient::ping)
            .expect("ping on the same connection");
        drop(client);
        assert_eq!(attempts, 0);
        guest.join().expect("guest thread");
    }

    #[test]
    fn writing_to_a_closed_connection_is_closed() {
        let (host, guest) = spawn_guest(|guest| guest.hello(PROTOCOL_VERSION));
        let mut client = handshake(host).expect("handshake");
        guest.join().expect("guest thread");
        // Depending on timing the write fails (EPIPE) or the read sees EOF; both mean Closed.
        assert!(matches!(client.ping(), Err(ClientError::Closed)));
    }

    #[test]
    fn error_responses_become_typed_errors() {
        let (host, _guest) = spawn_guest(|guest| {
            guest.hello(PROTOCOL_VERSION);
            let request = guest.request().expect("request");
            guest.respond(
                request.id,
                error_kind(ErrorCode::ShuttingDown, "going down"),
            );
            let request = guest.request().expect("request");
            guest.respond(
                request.id,
                response::Kind::Error(WireError {
                    code: 99,
                    message: "from the future".to_owned(),
                }),
            );
            guest.serve();
        });
        let mut client = handshake(host).expect("handshake");
        let Err(ClientError::Guest(error)) = client.ping() else {
            panic!("expected a guest error");
        };
        assert_eq!(
            error,
            GuestError {
                code: GuestErrorCode::ShuttingDown,
                message: "going down".to_owned(),
            }
        );
        assert!(matches!(
            client.get_info(),
            Err(ClientError::Guest(GuestError {
                code: GuestErrorCode::Other(99),
                ..
            }))
        ));
        // A guest error does not break the connection.
        client.ping().expect("ping");
    }

    #[test]
    fn response_for_an_unknown_id_is_a_protocol_error() {
        let (host, _guest) = spawn_guest(|guest| {
            guest.hello(PROTOCOL_VERSION);
            let request = guest.request().expect("request");
            guest.respond(request.id + 5, response::Kind::Ping(PingResponse {}));
            let _ = guest.request();
        });
        let mut client = handshake(host).expect("handshake");
        assert!(matches!(client.ping(), Err(ClientError::Protocol(_))));
        assert!(matches!(client.ping(), Err(ClientError::Closed)));
    }

    #[test]
    fn mismatched_response_kind_is_a_protocol_error() {
        let (host, _guest) = spawn_guest(|guest| {
            guest.hello(PROTOCOL_VERSION);
            let request = guest.request().expect("request");
            guest.respond(request.id, response::Kind::Ping(PingResponse {}));
            let _ = guest.request();
        });
        let mut client = handshake(host).expect("handshake");
        assert!(matches!(client.get_info(), Err(ClientError::Protocol(_))));
    }

    #[test]
    fn error_codes_map_from_the_wire() {
        assert_eq!(GuestErrorCode::from(1), GuestErrorCode::Unsupported);
        assert_eq!(GuestErrorCode::from(2), GuestErrorCode::Invalid);
        assert_eq!(GuestErrorCode::from(3), GuestErrorCode::ShuttingDown);
        assert_eq!(GuestErrorCode::from(4), GuestErrorCode::Conflict);
        assert_eq!(GuestErrorCode::from(5), GuestErrorCode::Internal);
        assert_eq!(GuestErrorCode::from(0), GuestErrorCode::Other(0));
        assert_eq!(GuestErrorCode::from(-4), GuestErrorCode::Other(-4));
    }

    #[test]
    fn port_mapping_calls_send_their_requests_and_unwrap_the_responses() {
        let (host, _guest) = spawn_guest(|guest| {
            guest.hello(PROTOCOL_VERSION);
            guest.serve();
        });
        let mut client = handshake(host).expect("handshake");
        let mapping = PortMapping {
            protocol: PortProtocol::Tcp.into(),
            published_port: 8080,
            target_address: "10.88.0.2".to_owned(),
            target_port: 80,
            owner: "web".to_owned(),
        };
        assert_eq!(
            client
                .add_port_mappings(vec![mapping.clone()])
                .expect("add"),
            vec![mapping]
        );
        let removed = client
            .remove_port_mappings(Vec::new(), "web".to_owned())
            .expect("remove");
        assert_eq!(removed[0].owner, "web");
        assert_eq!(client.list_port_mappings().expect("list"), Vec::new());
    }

    #[test]
    fn share_calls_send_their_requests_and_unwrap_the_responses() {
        let (host, _guest) = spawn_guest(|guest| {
            guest.hello(PROTOCOL_VERSION);
            guest.serve();
        });
        let mut client = handshake(host).expect("handshake");
        client
            .mount_shares(vec![Share {
                tag: "hafen-users".to_owned(),
                mount_point: "/Users".to_owned(),
                read_only: false,
                transport: 0,
                read_ahead_kb: 0,
                backing_tag: String::new(),
            }])
            .expect("mount");
        let error = client.mount_shares(Vec::new()).expect_err("no shares");
        assert!(
            matches!(&error, ClientError::Guest(e) if e.code == GuestErrorCode::Invalid),
            "{error:?}"
        );
        let notified = client
            .notify_file_changes(vec!["/Users/a".to_owned(), "/Users/b".to_owned()])
            .expect("notify");
        assert_eq!(notified.notified, 2);
    }
}

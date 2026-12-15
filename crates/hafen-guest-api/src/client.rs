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
//! that makes one attempt and retries it with exponential backoff ([`RetryPolicy`]) until the
//! guest answers with `Hello` or the timeout runs out.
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
    AddPortMappingsRequest, ErrorCode, GetInfoRequest, GetInfoResponse, GuestMessage, Hello,
    HostMessage, ListPortMappingsRequest, PingRequest, PortMapping, PortMappingKey,
    RemovePortMappingsRequest, Request, Response, ShutdownAction, ShutdownRequest, guest_message,
    host_message, request, response,
};
use crate::{FrameDecoder, FrameError, PROTOCOL_VERSION, encode_frame};

/// Boxed error from the caller's connect closure.
pub type BoxError = Box<dyn StdError + Send + Sync + 'static>;

/// Default time a request may take until its response arrives.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// How long and how often [`ControlClient::connect`] retries while the guest boots.
///
/// The delay starts at `initial_delay` and doubles after every failed attempt up to `max_delay`;
/// the last delay is cut so that no attempt starts after `timeout`. Waiting is a plain sleep:
/// the host cannot learn that the guest listens before a connection succeeds, but it does not
/// spin either.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Total time for all attempts, including waiting for `Hello`.
    pub timeout: Duration,
    /// Delay after the first failed attempt.
    pub initial_delay: Duration,
    /// Upper bound for a single delay.
    pub max_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(30),
            initial_delay: Duration::from_millis(10),
            max_delay: Duration::from_millis(500),
        }
    }
}

impl RetryPolicy {
    /// Delay after failed attempt number `attempt` (1 for the first), ignoring the deadline.
    #[must_use]
    pub fn delay(&self, attempt: u32) -> Duration {
        let doublings = attempt.saturating_sub(1).min(31);
        self.initial_delay
            .saturating_mul(1 << doublings)
            .min(self.max_delay)
    }

    /// Delay before the next attempt, or `None` when `elapsed` has used up the timeout.
    #[must_use]
    pub fn next_delay(&self, attempt: u32, elapsed: Duration) -> Option<Duration> {
        let remaining = self
            .timeout
            .checked_sub(elapsed)
            .filter(|remaining| !remaining.is_zero())?;
        Some(self.delay(attempt).min(remaining))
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
    /// a compatible `Hello`, sleeping with backoff in between, bounded by `policy.timeout`.
    ///
    /// Failed attempts and connections that close or stay silent before `Hello` are retried;
    /// a fatal [`AttemptError`] and a wrong protocol version end the loop at once.
    pub fn connect<F>(policy: &RetryPolicy, mut connect: F) -> Result<Self, ClientError>
    where
        F: FnMut() -> Result<S, AttemptError>,
    {
        let start = Instant::now();
        let mut attempts = 0;
        loop {
            attempts += 1;
            let last: BoxError = match connect() {
                Ok(stream) => {
                    let remaining = policy.timeout.saturating_sub(start.elapsed());
                    match Self::handshake(stream, remaining.max(Duration::from_millis(1))) {
                        Ok(client) => return Ok(client),
                        Err(error @ ClientError::ProtocolVersion { .. }) => return Err(error),
                        Err(error) => error.into(),
                    }
                }
                Err(AttemptError {
                    source,
                    retryable: true,
                }) => source,
                Err(AttemptError { source, .. }) => return Err(ClientError::Connect(source)),
            };
            let Some(delay) = policy.next_delay(attempts, start.elapsed()) else {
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
        AddPortMappingsResponse, Error as WireError, ListPortMappingsResponse, PingResponse,
        PortProtocol, RemovePortMappingsResponse, ShutdownResponse,
    };

    const SHORT: Duration = Duration::from_millis(100);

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

        /// Next request, or `None` once the host closed its end.
        fn request(&mut self) -> Option<Request> {
            let mut buf = [0; 1024];
            loop {
                if let Some(message) = self.decoder.next_frame::<HostMessage>().expect("frame") {
                    let Some(host_message::Message::Request(request)) = message.message else {
                        panic!("host sent no request");
                    };
                    return Some(request);
                }
                match self.stream.read(&mut buf).expect("guest read") {
                    0 => return None,
                    n => self.decoder.push(&buf[..n]),
                }
            }
        }

        /// Answers every request like hafen-init does.
        fn serve(&mut self) {
            while let Some(request) = self.request() {
                let kind = match request.kind {
                    Some(request::Kind::Ping(_)) => response::Kind::Ping(PingResponse {}),
                    Some(request::Kind::GetInfo(_)) => response::Kind::GetInfo(GetInfoResponse {
                        init_version: "0.0.0-test".to_owned(),
                        kernel_release: "6.18.0-test".to_owned(),
                        uptime_ms: 42,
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

    #[test]
    fn delay_doubles_up_to_the_maximum() {
        let policy = RetryPolicy {
            timeout: Duration::from_secs(30),
            initial_delay: Duration::from_millis(10),
            max_delay: Duration::from_millis(500),
        };
        let delays: Vec<_> = (1..=8).map(|a| policy.delay(a).as_millis()).collect();
        assert_eq!(delays, [10, 20, 40, 80, 160, 320, 500, 500]);
        assert_eq!(policy.delay(0), Duration::from_millis(10));
        assert_eq!(policy.delay(u32::MAX), Duration::from_millis(500));
    }

    #[test]
    fn next_delay_respects_the_deadline() {
        let policy = RetryPolicy {
            timeout: Duration::from_secs(1),
            initial_delay: Duration::from_millis(100),
            max_delay: Duration::from_millis(400),
        };
        assert_eq!(
            policy.next_delay(1, Duration::ZERO),
            Some(Duration::from_millis(100))
        );
        assert_eq!(
            policy.next_delay(5, Duration::from_millis(900)),
            Some(Duration::from_millis(100)),
            "cut to the remaining time"
        );
        assert_eq!(policy.next_delay(1, Duration::from_secs(1)), None);
        assert_eq!(policy.next_delay(1, Duration::from_secs(2)), None);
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
        let policy = RetryPolicy {
            timeout: Duration::from_secs(5),
            initial_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(5),
        };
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
        let policy = RetryPolicy {
            timeout: Duration::from_secs(5),
            initial_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(5),
        };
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
    fn connect_gives_up_after_the_timeout() {
        let policy = RetryPolicy {
            timeout: SHORT,
            initial_delay: Duration::from_millis(5),
            max_delay: Duration::from_millis(20),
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
}

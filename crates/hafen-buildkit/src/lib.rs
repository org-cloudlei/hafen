//! `BuildKit` in the guest VM (PLAN.md 5.1, 7.3; ADR-005): the daemon's connection to `buildkitd`,
//! the `/grpc` proxy and the session tunnel the Docker API serves to `docker buildx` and Compose.
//!
//! `buildkitd` runs in the guest with its containerd worker in containerd's `moby` namespace, so
//! what it builds lands in the same image store as `docker pull`. `hafen-init` relays the vsock
//! port `hafen_guest_api::BUILDKIT_PORT` to its socket byte for byte (starting `buildkitd` on the
//! first connection), so the host speaks `BuildKit`'s own gRPC API, unchanged.
//!
//! - [`Buildkit`]: a lazily connected tonic channel that dials through a function the daemon
//!   provides (a vsock connect in `hafend`, a Unix socket in tests), and raw connections for the
//!   proxy ([`Buildkit::connect`]).
//! - [`proxy`]: an HTTP/2 proxy for the connection a client takes over with `POST /grpc`
//!   (`buildx`'s `docker` driver dials it). Every gRPC call passes through unchanged, except
//!   `Control.Solve`, whose exporters a [`proxy::SolveHook`] may rewrite (Moby's `moby`
//!   exporter) and whose result it sees.
//! - [`session`]: the tunnel for `POST /session` (a client's session, carried over
//!   `Control.Session`), and sessions of the daemon's own (`POST /build` uploads its context
//!   through one).
//! - [`wire`]: the Protobuf wire format edits the proxy needs, which keep every field they do
//!   not touch byte for byte.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use hyper_util::rt::TokioIo;
use tokio::net::UnixStream;
use tonic::transport::{Channel, Endpoint, Uri};

#[cfg(any(test, feature = "fake"))]
pub mod fake;
pub mod proxy;
pub mod session;
pub mod wire;

/// The generated code; module tree as in `BuildKit`'s Protobuf packages.
#[allow(
    missing_debug_implementations,
    unreachable_pub,
    clippy::pedantic,
    clippy::all,
    reason = "generated code"
)]
mod generated {
    include!(concat!(env!("OUT_DIR"), "/buildkit.rs"));
}

/// `grpc.health.v1`: the health service every session serves (`BuildKit` checks it).
pub use generated::grpc::health::v1 as health;
/// `moby.buildkit.v1`: the `Control` service and its messages.
pub use generated::moby::buildkit::v1 as control;
/// `moby.buildkit.v1.types`: workers and versions (`ListWorkers`, `Info`).
pub use generated::moby::buildkit::v1::types;
/// `moby.upload.v1`: the upload service of a session (a build context from a request body).
pub use generated::moby::upload::v1 as upload;
/// `pb`: `BuildKit`'s LLB (build definitions, platforms), as `control` messages carry it.
pub use generated::pb;

use control::control_client::ControlClient;

/// An error of any kind, as hyper and tonic pass them around.
pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Largest message sent or received, as `BuildKit`'s own client and server set it (16 MiB).
pub const MAX_MESSAGE_SIZE: usize = 16 << 20;

/// How long dialing plus the HTTP/2 handshake may take. `hafen-init` starts `buildkitd` on the
/// first connection and relays it once the socket exists, which takes a few seconds.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(60);

/// Opens a byte stream to `buildkitd`'s gRPC socket.
type DialFn =
    dyn Fn() -> Pin<Box<dyn Future<Output = io::Result<UnixStream>> + Send>> + Send + Sync;

/// Connection to `buildkitd`. Cheap to clone; all clones share one HTTP/2 connection for the
/// daemon's own calls ([`Buildkit::control`]).
#[derive(Clone)]
pub struct Buildkit {
    dial: Arc<DialFn>,
    channel: Channel,
}

impl std::fmt::Debug for Buildkit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Buildkit")
    }
}

impl Buildkit {
    /// A connection that calls `dial` for every (re)connect, the first time on the first
    /// request. `dial` opens a byte stream to `buildkitd`'s socket: in `hafend` a vsock
    /// connection to `hafen_guest_api::BUILDKIT_PORT`. Must be called inside a tokio runtime.
    pub fn lazy<D, F>(dial: D) -> Self
    where
        D: Fn() -> F + Send + Sync + 'static,
        F: Future<Output = io::Result<UnixStream>> + Send + 'static,
    {
        let dial: Arc<DialFn> = Arc::new(move || Box::pin(dial()));
        let connect = Arc::clone(&dial);
        let connector = tower::service_fn(move |_: Uri| {
            let connect = connect();
            async move { Ok::<_, io::Error>(TokioIo::new(connect.await?)) }
        });
        // The URI is unused (the connector ignores it) but must be valid.
        let channel = Endpoint::from_static("http://buildkitd.sock")
            .connect_timeout(CONNECT_TIMEOUT)
            .connect_with_connector_lazy(connector);
        Self { dial, channel }
    }

    /// The `moby.buildkit.v1.Control` client on the shared connection.
    #[must_use]
    pub fn control(&self) -> ControlClient<Channel> {
        ControlClient::new(self.channel.clone())
            .max_decoding_message_size(MAX_MESSAGE_SIZE)
            .max_encoding_message_size(MAX_MESSAGE_SIZE)
    }

    /// A new connection of its own, for a client's HTTP/2 connection ([`proxy`]).
    pub async fn connect(&self) -> io::Result<UnixStream> {
        match tokio::time::timeout(CONNECT_TIMEOUT, (self.dial)()).await {
            Ok(result) => result,
            Err(_) => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out connecting to BuildKit",
            )),
        }
    }
}

#[cfg(test)]
mod tests;

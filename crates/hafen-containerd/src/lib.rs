//! Client for containerd's gRPC API in the guest VM (ADR-005).
//!
//! containerd serves its API on `/run/containerd/containerd.sock` inside the guest. `hafen-init`
//! forwards the vsock port `hafen_guest_api::CONTAINERD_PORT` to that socket byte for byte, so the host speaks
//! containerd's own gRPC API, unchanged, over a vsock connection; no extra guest binary and no
//! translation layer. [`Containerd`] is that connection: a lazily connected tonic channel that
//! dials through a function the daemon provides (a vsock connect on macOS, a Unix socket in
//! tests), with the namespace header on every request.
//!
//! - **Namespace:** every request carries [`NAMESPACE`] (`moby`), the namespace `dockerd` uses
//!   with the containerd image store. Docker's images and containers are where containerd-aware
//!   tools expect them (`ctr -n moby`, `nerdctl --namespace moby`, the containerd worker of
//!   `buildkitd`).
//! - **Connection:** one HTTP/2 connection, opened on the first request and shared by all clones
//!   and concurrent calls. It costs no CPU while idle (no keepalive pings, no timers).
//! - **Reconnects:** when the connection breaks (VM restarted, vsock reset after a restore,
//!   containerd restarted), the call in flight fails with `Unavailable` and the next call dials
//!   again. Idempotent calls go through [`Containerd::retry`], which repeats them on connection
//!   errors; never retry calls that change state unless they are idempotent by design.
//!
//! The generated code covers the services Hafen uses ([`services`]), their types ([`types`],
//! [`v1`]), the events ([`events`]) and the runc shim options ([`runc`]); see `proto/README.md`.
//! Servers are generated too, for test fakes.

use std::future::Future;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use hyper_util::rt::TokioIo;
use tokio::net::UnixStream;
use tonic::metadata::AsciiMetadataValue;
use tonic::service::Interceptor;
use tonic::service::interceptor::InterceptedService;
use tonic::transport::{Channel, Endpoint, Uri};
use tonic::{Code, Request, Status};

/// The generated code; module tree as in containerd's Protobuf packages.
#[allow(
    missing_debug_implementations,
    unreachable_pub,
    clippy::pedantic,
    clippy::all,
    reason = "generated code"
)]
mod generated {
    include!(concat!(env!("OUT_DIR"), "/containerd.rs"));
}

pub use generated::containerd::{events, runc, services, types, v1};
/// The envelope of transfer sources, destinations and stream messages ([`to_any`], [`from_any`]).
pub use prost_types::Any;

use services::containers::v1::containers_client::ContainersClient;
use services::content::v1::content_client::ContentClient;
use services::diff::v1::diff_client::DiffClient;
use services::events::v1::events_client::EventsClient;
use services::images::v1::images_client::ImagesClient;
use services::leases::v1::leases_client::LeasesClient;
use services::namespaces::v1::namespaces_client::NamespacesClient;
use services::snapshots::v1::snapshots_client::SnapshotsClient;
use services::streaming::v1::StreamInit;
use services::streaming::v1::streaming_client::StreamingClient;
use services::tasks::v1::tasks_client::TasksClient;
use services::transfer::v1::transfer_client::TransferClient;
use services::version::v1::VersionResponse;
use services::version::v1::version_client::VersionClient;

/// containerd namespace of everything Hafen creates through the Docker API.
pub const NAMESPACE: &str = "moby";

/// gRPC metadata key that selects the containerd namespace.
pub const NAMESPACE_HEADER: &str = "containerd-namespace";

/// Largest message sent or received, as containerd's own client sets it (16 MiB; tonic's
/// default of 4 MiB is too small for large image lists).
pub const MAX_MESSAGE_SIZE: usize = 16 << 20;

/// How long dialing plus the HTTP/2 handshake may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Attempts of [`Containerd::retry`], and the pause before the first repetition (doubled each
/// time). Three attempts cover a broken connection plus a vsock reset right after a restore.
const RETRY_ATTEMPTS: u32 = 3;
const RETRY_DELAY: Duration = Duration::from_millis(50);

/// Errors of this crate.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The namespace is not a valid gRPC metadata value.
    #[error("invalid containerd namespace {0:?}")]
    InvalidNamespace(String),
}

/// Adds the namespace header to every request.
#[derive(Debug, Clone)]
pub struct Namespace(AsciiMetadataValue);

impl Interceptor for Namespace {
    fn call(&mut self, mut request: Request<()>) -> Result<Request<()>, Status> {
        request
            .metadata_mut()
            .insert(NAMESPACE_HEADER, self.0.clone());
        Ok(request)
    }
}

/// The channel every generated client of a [`Containerd`] uses.
pub type Transport = InterceptedService<Channel, Namespace>;

/// Connection to containerd. Cheap to clone; all clones share one HTTP/2 connection.
#[derive(Debug, Clone)]
pub struct Containerd {
    channel: Channel,
    namespace: Namespace,
    namespace_name: Arc<str>,
}

/// Defines one accessor per generated client.
macro_rules! clients {
    ($($(#[$doc:meta])* $name:ident: $client:ident;)*) => {
        $(
            $(#[$doc])*
            #[must_use]
            pub fn $name(&self) -> $client<Transport> {
                $client::with_interceptor(self.channel.clone(), self.namespace.clone())
                    .max_decoding_message_size(MAX_MESSAGE_SIZE)
                    .max_encoding_message_size(MAX_MESSAGE_SIZE)
            }
        )*
    };
}

impl Containerd {
    /// A connection over `channel` in [`NAMESPACE`].
    #[must_use]
    pub fn new(channel: Channel) -> Self {
        Self {
            channel,
            namespace: Namespace(AsciiMetadataValue::from_static(NAMESPACE)),
            namespace_name: NAMESPACE.into(),
        }
    }

    /// A connection that calls `dial` for every (re)connect, the first time on the first
    /// request. `dial` opens a byte stream to containerd's socket: in `hafend` a vsock
    /// connection to `hafen_guest_api::CONTAINERD_PORT`. An error from `dial` fails the request with
    /// `Unavailable`. Must be called inside a tokio runtime.
    pub fn lazy<D, F>(dial: D) -> Self
    where
        D: Fn() -> F + Send + Sync + 'static,
        F: Future<Output = io::Result<UnixStream>> + Send + 'static,
    {
        let dial = Arc::new(dial);
        let connector = tower::service_fn(move |_: Uri| {
            let connect = dial();
            async move { Ok::<_, io::Error>(TokioIo::new(connect.await?)) }
        });
        // The URI is unused (the connector ignores it) but must be valid.
        let channel = Endpoint::from_static("http://containerd.sock")
            .connect_timeout(CONNECT_TIMEOUT)
            .connect_with_connector_lazy(connector);
        Self::new(channel)
    }

    /// The same connection, for requests in another namespace (e.g. `k8s.io` later).
    pub fn with_namespace(&self, namespace: &str) -> Result<Self, Error> {
        let value = AsciiMetadataValue::try_from(namespace)
            .ok()
            .filter(|_| !namespace.is_empty())
            .ok_or_else(|| Error::InvalidNamespace(namespace.to_owned()))?;
        Ok(Self {
            channel: self.channel.clone(),
            namespace: Namespace(value),
            namespace_name: namespace.into(),
        })
    }

    /// The namespace of this handle's requests.
    #[must_use]
    pub fn namespace(&self) -> &str {
        &self.namespace_name
    }

    clients! {
        /// `containerd.services.containers.v1.Containers`: container metadata.
        containers: ContainersClient;
        /// `containerd.services.content.v1.Content`: the content store (blobs by digest).
        content: ContentClient;
        /// `containerd.services.diff.v1.Diff`: applying and creating layer diffs.
        diff: DiffClient;
        /// `containerd.services.events.v1.Events`: event subscription.
        events: EventsClient;
        /// `containerd.services.images.v1.Images`: image names → manifests.
        images: ImagesClient;
        /// `containerd.services.leases.v1.Leases`: protect content from garbage collection.
        leases: LeasesClient;
        /// `containerd.services.namespaces.v1.Namespaces`.
        namespaces: NamespacesClient;
        /// `containerd.services.snapshots.v1.Snapshots` (the snapshotter is chosen per request).
        snapshots: SnapshotsClient;
        /// `containerd.services.streaming.v1.Streaming`: streams of the transfer service
        /// (progress, credentials).
        streaming: StreamingClient;
        /// `containerd.services.tasks.v1.Tasks`: running processes.
        tasks: TasksClient;
        /// `containerd.services.transfer.v1.Transfer`: pull, push, import, export.
        transfer: TransferClient;
        /// `containerd.services.version.v1.Version`.
        version_service: VersionClient;
    }

    /// containerd's version and revision. Idempotent, so retried on connection errors.
    pub async fn version(&self) -> Result<VersionResponse, Status> {
        self.retry(|containerd| async move {
            containerd
                .version_service()
                .version(())
                .await
                .map(tonic::Response::into_inner)
        })
        .await
    }

    /// Runs the idempotent `call` and repeats it (up to three attempts, short back-off) while it
    /// fails with a connection error ([`is_connection_error`]). Every attempt gets a fresh
    /// clone of this handle.
    pub async fn retry<T, F, Fut>(&self, mut call: F) -> Result<T, Status>
    where
        F: FnMut(Self) -> Fut,
        Fut: Future<Output = Result<T, Status>>,
    {
        let mut delay = RETRY_DELAY;
        let mut attempt = 1;
        loop {
            match call(self.clone()).await {
                Err(status) if attempt < RETRY_ATTEMPTS && is_connection_error(&status) => {
                    tracing::debug!(attempt, %status, "containerd connection error, retrying");
                    tokio::time::sleep(delay).await;
                    delay *= 2;
                    attempt += 1;
                }
                result => return result,
            }
        }
    }
}

/// Packs `message` into an `Any` the way containerd's `typeurl` does: the type URL is the bare
/// Protobuf name (`containerd.types.transfer.OCIRegistry`), which containerd matches exactly.
#[must_use]
pub fn to_any<M: prost::Name>(message: &M) -> prost_types::Any {
    prost_types::Any {
        type_url: M::full_name(),
        value: message.encode_to_vec(),
    }
}

/// Unpacks `any` if it holds an `M` (bare name or `type.googleapis.com/` form); `None` for
/// another type or an undecodable payload.
#[must_use]
pub fn from_any<M: prost::Name + Default>(any: &prost_types::Any) -> Option<M> {
    let name = any.type_url.rsplit('/').next().unwrap_or_default();
    if name != M::full_name() {
        return None;
    }
    M::decode(any.value.as_slice()).ok()
}

/// A stream of containerd's streaming service, as the transfer service uses for progress,
/// credentials and data: what the client sends, and what containerd sends back.
#[derive(Debug)]
pub struct Stream {
    /// Messages to containerd; dropping it closes the client's side.
    pub sender: tokio::sync::mpsc::Sender<prost_types::Any>,
    /// Messages from containerd.
    pub receiver: tonic::Streaming<prost_types::Any>,
}

impl Containerd {
    /// Opens the stream `id` (it is referred to by that id in a transfer request) and waits for
    /// containerd's acknowledgement, after which containerd can use it.
    pub async fn open_stream(&self, id: &str) -> Result<Stream, Status> {
        let (sender, outbound) = tokio::sync::mpsc::channel(16);
        sender
            .send(to_any(&StreamInit { id: id.to_owned() }))
            .await
            .map_err(|_| Status::internal("stream closed before it was opened"))?;
        let mut receiver = self
            .streaming()
            .stream(tokio_stream::wrappers::ReceiverStream::new(outbound))
            .await?
            .into_inner();
        // The acknowledgement carries no payload.
        receiver
            .message()
            .await?
            .ok_or_else(|| Status::unavailable("containerd closed the stream while opening it"))?;
        Ok(Stream { sender, receiver })
    }
}

/// A stream id that is unique within this process (`progress-<pid>-<n>`).
#[must_use]
pub fn stream_id(kind: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    format!("{kind}-{}-{nanos:x}-{n}", std::process::id())
}

/// Did the request fail because the connection to containerd failed or broke (rather than
/// containerd answering with an error)? Only then is repeating an idempotent call useful.
#[must_use]
pub fn is_connection_error(status: &Status) -> bool {
    match status.code() {
        Code::Unavailable => true,
        // A connection that breaks mid-request surfaces as `Unknown` with the transport error
        // as its source.
        Code::Unknown => {
            let mut source = std::error::Error::source(status);
            while let Some(error) = source {
                if error.is::<tonic::transport::Error>() || error.is::<io::Error>() {
                    return true;
                }
                source = error.source();
            }
            false
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests;

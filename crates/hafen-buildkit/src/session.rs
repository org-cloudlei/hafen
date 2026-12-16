//! `BuildKit` sessions: the client side of a build (its files, credentials, secrets, the context
//! of an upload) that `buildkitd` calls back into while it builds.
//!
//! A session is a gRPC server that runs on the client: the client connects, `buildkitd` speaks
//! HTTP/2 as the *client* on that connection and calls the services the client lists. Moby's
//! `POST /session` takes a Docker API connection over for it (`Upgrade: h2c`, session details in
//! `X-Docker-Expose-Session-*` headers). A standalone `buildkitd` gets sessions over its
//! `Control.Session` stream instead, which carries the connection's bytes as `BytesMessage`s
//! with the same details as gRPC metadata (`BuildKit`'s `grpchijack`). [`Tunnel`] joins the two:
//! it opens that stream and copies bytes between it and the client's connection.
//!
//! [`LocalSession`] is a session of the daemon's own, served over a tunnel to an in-memory
//! connection: `POST /build` offers the request body as the build context through its upload
//! service (`http://buildkit-session/<id>`, which `BuildKit`'s HTTP source fetches from the
//! session), and it answers `BuildKit`'s health checks.

use std::collections::HashMap;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher as _, Hasher as _};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use hyper::body::{Bytes, Incoming};
use hyper::header::HeaderMap;
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_stream::wrappers::ReceiverStream;
use tonic::codegen::BoxStream;
use tonic::metadata::{AsciiMetadataValue, MetadataKey};
use tonic::{Request, Response, Status, Streaming};
use tower::ServiceExt as _;

use crate::Buildkit;
use crate::control::BytesMessage;
use crate::health::health_check_response::ServingStatus;
use crate::health::health_server::{Health, HealthServer};
use crate::health::{HealthCheckRequest, HealthCheckResponse};
use crate::upload;
use crate::upload::upload_server::{Upload, UploadServer};

/// Prefix of the headers (and, lower case, the gRPC metadata) that describe a session.
pub const HEADER_PREFIX: &str = "x-docker-expose-session-";

/// Read size of a client connection's bytes.
const READ_LEN: usize = 32 << 10;

/// Messages buffered towards `buildkitd`.
const OUTBOUND_BUFFER: usize = 16;

/// The largest chunk of an upload sent in one message (`BuildKit`'s own uploader uses 3 MiB).
const MAX_UPLOAD_CHUNK: usize = 3 << 20;

/// Buffer of the in-memory connection of a [`LocalSession`].
const LOCAL_BUFFER: usize = 256 << 10;

/// The session metadata of a `POST /session` request: its `X-Docker-Expose-Session-*` headers,
/// with lower-case names as gRPC metadata needs them (`BuildKit`'s own dialer does the same).
#[must_use]
pub fn metadata(headers: &HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .filter_map(|(name, value)| {
            let name = name.as_str().to_ascii_lowercase();
            let value = value.to_str().ok()?;
            name.starts_with(HEADER_PREFIX)
                .then(|| (name, value.to_owned()))
        })
        .collect()
}

/// A session in `buildkitd`: the `Control.Session` stream that carries its connection.
#[derive(Debug)]
pub struct Tunnel {
    outbound: mpsc::Sender<BytesMessage>,
    inbound: Streaming<BytesMessage>,
}

impl Tunnel {
    /// Opens the stream with the session's `metadata` (see [`metadata`]) and waits for
    /// `buildkitd` to accept it.
    pub async fn open(buildkit: &Buildkit, metadata: &[(String, String)]) -> Result<Self, Status> {
        let (outbound, receiver) = mpsc::channel(OUTBOUND_BUFFER);
        let mut request = Request::new(ReceiverStream::new(receiver));
        for (name, value) in metadata {
            let key = MetadataKey::from_bytes(name.as_bytes()).map_err(|_| {
                Status::invalid_argument(format!("invalid session header {name:?}"))
            })?;
            let value = AsciiMetadataValue::try_from(value.as_str()).map_err(|_| {
                Status::invalid_argument(format!("invalid value of session header {name:?}"))
            })?;
            request.metadata_mut().append(key, value);
        }
        let inbound = buildkit.control().session(request).await?.into_inner();
        Ok(Self { outbound, inbound })
    }

    /// Copies bytes between the session's connection `io` and the stream until `buildkitd`
    /// ends the session. When the client's side of `io` ends, the stream's sending side is
    /// closed; when `buildkitd` ends the stream, `io` is shut down.
    pub async fn run<T>(self, io: T)
    where
        T: AsyncRead + AsyncWrite + Send + 'static,
    {
        let Self {
            outbound,
            mut inbound,
        } = self;
        let (mut reader, mut writer) = tokio::io::split(io);
        let mut upload = tokio::spawn(async move {
            let mut buf = vec![0; READ_LEN];
            loop {
                let n = match reader.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                let message = BytesMessage {
                    data: buf[..n].to_vec(),
                };
                if outbound.send(message).await.is_err() {
                    break;
                }
            }
            // Dropping `outbound` closes the stream's sending side.
        });
        let download = async {
            loop {
                match inbound.message().await {
                    Ok(Some(message)) => {
                        if writer.write_all(&message.data).await.is_err()
                            || writer.flush().await.is_err()
                        {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(status) => {
                        tracing::debug!(%status, "BuildKit ended a session");
                        break;
                    }
                }
            }
            let _ = writer.shutdown().await;
        };
        tokio::select! {
            () = download => upload.abort(),
            _ = &mut upload => {
                // The client is done sending; buildkitd may still answer.
                let mut inbound = inbound;
                while let Ok(Some(message)) = inbound.message().await {
                    if writer.write_all(&message.data).await.is_err() {
                        break;
                    }
                }
                let _ = writer.shutdown().await;
            }
        }
    }
}

/// The chunks of an upload; an `Err` means it broke off.
pub type UploadBody = mpsc::Receiver<Result<Bytes, String>>;

/// A session of the daemon's own, open while this value lives (dropping it ends the session).
#[derive(Debug)]
pub struct LocalSession {
    id: String,
    uploads: Arc<Uploads>,
    task: JoinHandle<()>,
}

impl Drop for LocalSession {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl LocalSession {
    /// Opens a session in `buildkitd` that serves uploads ([`Self::add_upload`]) and health
    /// checks, and waits until `buildkitd` accepted it.
    pub async fn open(buildkit: &Buildkit, name: &str) -> Result<Self, Status> {
        let id = identity();
        let metadata = [
            ("x-docker-expose-session-uuid", id.as_str()),
            ("x-docker-expose-session-name", name),
            ("x-docker-expose-session-sharedkey", id.as_str()),
            (
                "x-docker-expose-session-grpc-method",
                "/moby.upload.v1.Upload/Pull",
            ),
            (
                "x-docker-expose-session-grpc-method",
                "/grpc.health.v1.Health/Check",
            ),
        ]
        .map(|(k, v)| (k.to_owned(), v.to_owned()));
        let tunnel = Tunnel::open(buildkit, &metadata).await?;
        let uploads = Arc::new(Uploads::default());
        let (near, far) = tokio::io::duplex(LOCAL_BUFFER);
        let routes = tonic::service::Routes::new(UploadServer::from_arc(Arc::clone(&uploads)))
            .add_service(HealthServer::new(Serving));
        let task = tokio::spawn(async move {
            tokio::join!(tunnel.run(near), serve(far, routes));
        });
        Ok(Self { id, uploads, task })
    }

    /// The session's ID (`SolveRequest.Session`).
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Offers `body` for one download and returns its URL for `BuildKit`
    /// (`http://buildkit-session/<id>`, e.g. a Dockerfile frontend's `context`).
    #[must_use]
    pub fn add_upload(&self, body: UploadBody) -> String {
        let id = identity();
        self.uploads
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id.clone(), body);
        format!("http://buildkit-session/{id}")
    }
}

/// Serves gRPC `routes` on the HTTP/2 connection `io` (prior knowledge) until it ends.
pub(crate) async fn serve<T>(io: T, routes: tonic::service::Routes)
where
    T: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    let service = hyper::service::service_fn(move |request: hyper::Request<Incoming>| {
        routes.clone().oneshot(request.map(tonic::body::Body::new))
    });
    let server = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
        .serve_connection(TokioIo::new(io), service);
    if let Err(error) = server.await {
        tracing::debug!(%error, "a gRPC connection ended");
    }
}

/// The uploads a [`LocalSession`] offers, each taken by the first download.
#[derive(Debug, Default)]
struct Uploads {
    pending: Mutex<HashMap<String, UploadBody>>,
}

#[tonic::async_trait]
impl Upload for Uploads {
    async fn pull(
        &self,
        request: Request<Streaming<upload::BytesMessage>>,
    ) -> Result<Response<BoxStream<upload::BytesMessage>>, Status> {
        let path = request
            .metadata()
            .get("urlpath")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        let id = path.rsplit('/').next().unwrap_or_default();
        let body = self
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(id)
            .ok_or_else(|| Status::not_found(format!("no http response from session for {id}")))?;
        let (sender, receiver) = mpsc::channel(4);
        tokio::spawn(send_upload(body, sender));
        Ok(Response::new(Box::pin(ReceiverStream::new(receiver))))
    }
}

async fn send_upload(
    mut body: UploadBody,
    sender: mpsc::Sender<Result<upload::BytesMessage, Status>>,
) {
    while let Some(chunk) = body.recv().await {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(error) => {
                let _ = sender
                    .send(Err(Status::aborted(format!(
                        "the upload broke off: {error}"
                    ))))
                    .await;
                return;
            }
        };
        for piece in chunk.chunks(MAX_UPLOAD_CHUNK) {
            let message = upload::BytesMessage {
                data: piece.to_vec(),
            };
            if sender.send(Ok(message)).await.is_err() {
                return;
            }
        }
    }
}

/// The health service of a [`LocalSession`]: always serving while the session lives.
#[derive(Debug, Clone, Copy)]
struct Serving;

#[tonic::async_trait]
impl Health for Serving {
    async fn check(
        &self,
        _: Request<HealthCheckRequest>,
    ) -> Result<Response<HealthCheckResponse>, Status> {
        Ok(Response::new(HealthCheckResponse {
            status: ServingStatus::Serving.into(),
        }))
    }
}

/// A random ID in `BuildKit`'s style (25 characters of lower-case base 32).
#[must_use]
pub fn identity() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
    let mut out = String::with_capacity(25);
    let mut bits = 0u128;
    for _ in 0..2 {
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
        bits = bits << 64 | u128::from(hasher.finish());
    }
    for _ in 0..25 {
        out.push(char::from(ALPHABET[(bits & 31) as usize]));
        bits >>= 5;
    }
    out
}

#[cfg(test)]
mod tests {
    use hyper::header::HeaderValue;

    use super::*;

    #[test]
    fn takes_the_session_headers() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "X-Docker-Expose-Session-Uuid",
            HeaderValue::from_static("abc"),
        );
        headers.append(
            "X-Docker-Expose-Session-Grpc-Method",
            HeaderValue::from_static("/a/b"),
        );
        headers.append(
            "X-Docker-Expose-Session-Grpc-Method",
            HeaderValue::from_static("/c/d"),
        );
        headers.insert("Upgrade", HeaderValue::from_static("h2c"));
        let mut found = metadata(&headers);
        found.sort();
        assert_eq!(
            found,
            [
                ("x-docker-expose-session-grpc-method".into(), "/a/b".into()),
                ("x-docker-expose-session-grpc-method".into(), "/c/d".into()),
                ("x-docker-expose-session-uuid".into(), "abc".into()),
            ]
        );
    }

    #[test]
    fn identities_are_distinct() {
        let a = identity();
        let b = identity();
        assert_eq!(a.len(), 25);
        assert_ne!(a, b);
        assert!(
            a.bytes()
                .all(|c| c.is_ascii_lowercase() || (b'2'..=b'7').contains(&c))
        );
    }
}

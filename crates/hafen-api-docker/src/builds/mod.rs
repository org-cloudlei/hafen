//! The build endpoints, all served by `BuildKit` in the guest ([`hafen_buildkit`]):
//!
//! - `POST /grpc`: the client takes the connection over (`Upgrade: h2c`) and speaks `BuildKit`'s
//!   gRPC API on it (`docker buildx` with its `docker` driver, Compose). Each connection is
//!   proxied to `buildkitd` ([`hafen_buildkit::proxy`]); Moby's `moby` exporter becomes
//!   `BuildKit`'s `image` exporter on the way ([`exporter`]).
//! - `POST /session`: a client's session (its files, credentials, secrets and SSH agent),
//!   carried to `buildkitd` over `Control.Session` ([`hafen_buildkit::session::Tunnel`]).
//! - `POST /build`: a build from a context tarball in the request body (or a remote context),
//!   as the legacy `docker build` and the SDKs send it. Moby runs `version=1` requests in its
//!   classic builder; Hafen has none, so both versions run through `BuildKit`'s Dockerfile
//!   frontend, and `version=1` gets plain-text progress instead of `BuildKit`'s trace messages
//!   ([`build`]).
//! - `POST /build/prune` (`docker builder prune`) and `POST /build/cancel`.
//!
//! Images land in containerd's `moby` namespace, where the image endpoints find them; build
//! cache lives with `buildkitd` on the guest's data disk.

mod build;
mod exporter;
mod options;
mod progress;
mod prune;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use hafen_buildkit::Buildkit;
use hafen_buildkit::proxy::{SolveHook, Upstream};
use hafen_buildkit::session::{self, Tunnel};
use hafen_core::events::{Event, EventBus, EventType};
use hyper::body::Bytes;
use hyper::header::{self, HeaderValue};
use hyper::{Method, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::json;
use tokio::sync::oneshot;

use crate::hijack::Upgrade;
use crate::query::Query;
use crate::version::ApiVersion;
use crate::{ApiRequest, ApiResponse, body, error_response, json_response};

/// The build endpoints of one daemon: its `buildkitd` and the builds running now.
#[derive(Debug)]
pub struct Builder {
    buildkit: Buildkit,
    events: EventBus,
    /// Running `POST /build` requests by their `buildid`, for `POST /build/cancel`.
    jobs: Mutex<HashMap<String, Job>>,
    next_job: AtomicU64,
}

#[derive(Debug)]
struct Job {
    serial: u64,
    cancel: oneshot::Sender<()>,
}

impl Builder {
    /// Builds with `buildkit`, publishing image and builder events on `events`.
    #[must_use]
    pub fn new(buildkit: Buildkit, events: EventBus) -> Self {
        Self {
            buildkit,
            events,
            jobs: Mutex::new(HashMap::new()),
            next_job: AtomicU64::new(0),
        }
    }

    /// Registers a build under `id` (none if empty); the receiver fires on `/build/cancel`.
    /// A later build with the same ID replaces it, as in Moby.
    fn register(&self, id: &str) -> Option<(u64, oneshot::Receiver<()>)> {
        if id.is_empty() {
            return None;
        }
        let serial = self.next_job.fetch_add(1, Ordering::Relaxed);
        let (cancel, receiver) = oneshot::channel();
        self.jobs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id.to_owned(), Job { serial, cancel });
        Some((serial, receiver))
    }

    fn unregister(&self, id: &str, serial: u64) {
        let mut jobs = self.jobs.lock().unwrap_or_else(PoisonError::into_inner);
        if jobs.get(id).is_some_and(|job| job.serial == serial) {
            jobs.remove(id);
        }
    }

    /// Cancels the build registered as `id`; nothing if there is none.
    fn cancel(&self, id: &str) {
        let job = self
            .jobs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(id);
        if let Some(job) = job {
            let _ = job.cancel.send(());
        }
    }
}

/// A build endpoint, from method and path (after the version prefix).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Grpc,
    Session,
    Build,
    Prune,
    Cancel,
}

impl Route {
    #[must_use]
    pub fn parse(method: &Method, endpoint: &str) -> Option<Self> {
        if method != Method::POST {
            return None;
        }
        Some(match endpoint {
            "/grpc" => Self::Grpc,
            "/session" => Self::Session,
            "/build" => Self::Build,
            "/build/prune" => Self::Prune,
            "/build/cancel" => Self::Cancel,
            _ => return None,
        })
    }
}

/// Is `method` + `path` (with or without the version prefix) `POST /build`, whose body (the
/// context) is streamed instead of read into memory?
#[must_use]
pub fn is_upload(method: &Method, path: &str) -> bool {
    let (_, endpoint) = crate::version::split_path(path);
    Route::parse(method, endpoint) == Some(Route::Build)
}

/// Answers one build request at API `version`.
pub(crate) async fn handle(
    builder: &Arc<Builder>,
    route: Route,
    request: &ApiRequest,
    version: ApiVersion,
) -> ApiResponse {
    let query = Query::parse(request.query.as_deref());
    match route {
        Route::Grpc => grpc(builder, request).await,
        Route::Session => open_session(builder, request).await,
        Route::Build => build::handle(Arc::clone(builder), request, &query, version).await,
        Route::Prune => prune(builder, &query, version).await,
        Route::Cancel => match query.get("id").filter(|id| !id.is_empty()) {
            None => error_response(StatusCode::BAD_REQUEST, "build ID not provided".to_owned()),
            Some(id) => {
                builder.cancel(id);
                let mut response = Response::new(body::full(Bytes::new()));
                response.headers_mut().insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/json"),
                );
                response
            }
        },
    }
}

/// The protocol a `/grpc` or `/session` request upgrades to, which must be `h2c`.
fn upgrade_protocol(request: &ApiRequest) -> Result<(), String> {
    let protocol = request
        .headers
        .get(header::UPGRADE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    match protocol {
        "" => Err("no upgrade proto in request".to_owned()),
        "h2c" => Ok(()),
        other => Err(format!("protocol {other} not supported")),
    }
}

/// `101 Switching Protocols` to `h2c`, as Moby answers `/grpc` and `/session`.
fn switching_protocols() -> ApiResponse {
    let mut response = Response::new(body::full(Bytes::new()));
    *response.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
    let headers = response.headers_mut();
    headers.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
    headers.insert(header::UPGRADE, HeaderValue::from_static("h2c"));
    response
}

/// `POST /grpc`: connects to `buildkitd` first (so a failure is an HTTP error), then proxies the
/// client's HTTP/2 connection to it.
async fn grpc(builder: &Builder, request: &ApiRequest) -> ApiResponse {
    if let Err(message) = upgrade_protocol(request) {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, message);
    }
    let Some(on_upgrade) = request.upgrade.as_ref().and_then(Upgrade::take) else {
        return error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "handler does not support hijack".to_owned(),
        );
    };
    let upstream = match builder.buildkit.connect().await {
        Ok(io) => Upstream::handshake(io).await.map_err(|e| e.to_string()),
        Err(error) => Err(error.to_string()),
    };
    let upstream = match upstream {
        Ok(upstream) => upstream,
        Err(error) => {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("cannot reach BuildKit: {error}"),
            );
        }
    };
    let hook: Arc<dyn SolveHook> = Arc::new(exporter::MobyHook {
        events: builder.events.clone(),
    });
    tokio::spawn(async move {
        match on_upgrade.await {
            Ok(upgraded) => {
                if let Err(error) = upstream.serve(TokioIo::new(upgraded), hook).await {
                    tracing::debug!(%error, "a /grpc connection ended with an error");
                }
            }
            Err(error) => tracing::debug!(%error, "the /grpc connection upgrade failed"),
        }
    });
    switching_protocols()
}

/// `POST /session`: opens the session in `buildkitd` with the request's
/// `X-Docker-Expose-Session-*` headers, then carries the client's connection over it.
async fn open_session(builder: &Builder, request: &ApiRequest) -> ApiResponse {
    if let Err(message) = upgrade_protocol(request) {
        return error_response(StatusCode::BAD_REQUEST, message);
    }
    let Some(on_upgrade) = request.upgrade.as_ref().and_then(Upgrade::take) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "handler does not support hijack".to_owned(),
        );
    };
    let metadata = session::metadata(&request.headers);
    let tunnel = match Tunnel::open(&builder.buildkit, &metadata).await {
        Ok(tunnel) => tunnel,
        Err(status) => {
            let code = match status.code() {
                tonic::Code::InvalidArgument | tonic::Code::AlreadyExists => {
                    StatusCode::BAD_REQUEST
                }
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            };
            return error_response(code, status.message().to_owned());
        }
    };
    tokio::spawn(async move {
        match on_upgrade.await {
            Ok(upgraded) => tunnel.run(TokioIo::new(upgraded)).await,
            Err(error) => tracing::debug!(%error, "the /session connection upgrade failed"),
        }
    });
    switching_protocols()
}

/// `POST /build/prune`: `BuildKit`'s prune, then Moby's `builder` `prune` event.
async fn prune(builder: &Builder, query: &Query, version: ApiVersion) -> ApiResponse {
    let request = match prune::request(query, version, SystemTime::now()) {
        Ok(request) => request,
        Err(message) => return error_response(StatusCode::BAD_REQUEST, message),
    };
    let failed = |message: &str| {
        error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed to prune build cache: {message}"),
        )
    };
    let mut stream = match builder.buildkit.control().prune(request).await {
        Ok(response) => response.into_inner(),
        Err(status) => return failed(status.message()),
    };
    let mut reclaimed: i64 = 0;
    let mut deleted = Vec::new();
    loop {
        match stream.message().await {
            Ok(Some(record)) => {
                reclaimed = reclaimed.saturating_add(record.size);
                deleted.push(record.id);
            }
            Ok(None) => break,
            Err(status) => return failed(status.message()),
        }
    }
    builder.events.publish(Event::now(
        EventType::Builder,
        "prune",
        "",
        BTreeMap::from([("reclaimed".to_owned(), reclaimed.to_string())]),
    ));
    json_response(
        StatusCode::OK,
        &json!({
            // `null` when nothing was deleted, as Go encodes a nil slice.
            "CachesDeleted": (!deleted.is_empty()).then_some(&deleted),
            "SpaceReclaimed": u64::try_from(reclaimed).unwrap_or_default(),
        }),
    )
}

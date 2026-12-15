//! Serves an [`Api`] on a Unix socket: HTTP/1.1 with hyper, one task per connection.

use std::convert::Infallible;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use http_body_util::{BodyExt as _, Limited};
use hyper::body::Incoming;
use hyper::header;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::net::UnixListener;

use crate::{Api, ApiRequest, ApiResponse, ContainerRuntime, Engine};

/// Largest request body read into memory (container configs are a few KiB).
pub const MAX_BODY_BYTES: usize = 8 << 20;

/// How long to back off after a failed `accept` (e.g. out of file descriptors), so the loop does
/// not spin.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);

/// Accepts connections on `listener` until `shutdown` completes. Connections still open then are
/// not waited for; they end with the runtime.
pub async fn serve<E: Engine, R: ContainerRuntime>(
    listener: UnixListener,
    api: Arc<Api<E, R>>,
    shutdown: impl Future<Output = ()>,
) {
    let mut shutdown = std::pin::pin!(shutdown);
    loop {
        let stream = tokio::select! {
            () = &mut shutdown => return,
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => stream,
                Err(error) => {
                    tracing::warn!(%error, "cannot accept a Docker API connection");
                    tokio::time::sleep(ACCEPT_BACKOFF).await;
                    continue;
                }
            },
        };
        let api = Arc::clone(&api);
        tokio::spawn(async move {
            let service = service_fn(move |request| {
                let api = Arc::clone(&api);
                async move { Ok::<_, Infallible>(handle(&api, request).await) }
            });
            let connection = http1::Builder::new()
                // Header names as Moby writes them (`Api-Version`), for clients that care.
                .title_case_headers(true)
                .serve_connection(TokioIo::new(stream), service);
            if let Err(error) = connection.await {
                tracing::debug!(%error, "Docker API connection ended with an error");
            }
        });
    }
}

async fn handle<E: Engine, R: ContainerRuntime>(
    api: &Api<E, R>,
    request: Request<Incoming>,
) -> ApiResponse {
    let (parts, body) = request.into_parts();
    let body = match Limited::new(body, MAX_BODY_BYTES).collect().await {
        Ok(body) => body.to_bytes(),
        Err(error) => {
            let too_large = error.is::<http_body_util::LengthLimitError>();
            let (status, message) = if too_large {
                (
                    StatusCode::PAYLOAD_TOO_LARGE,
                    format!("request body is larger than {MAX_BODY_BYTES} bytes"),
                )
            } else {
                (
                    StatusCode::BAD_REQUEST,
                    format!("cannot read the request body: {error}"),
                )
            };
            return crate::error_response(status, message);
        }
    };
    let request = ApiRequest {
        method: parts.method,
        path: parts.uri.path().to_owned(),
        query: parts.uri.query().map(str::to_owned),
        content_type: parts
            .headers
            .get(header::CONTENT_TYPE)
            .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned()),
        body,
    };
    let method = request.method.clone();
    let path = request.path.clone();
    let response = api.handle(request).await;
    tracing::debug!(
        %method,
        path,
        status = response.status().as_u16(),
        "docker api"
    );
    response
}

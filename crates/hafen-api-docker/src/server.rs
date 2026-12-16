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

use crate::{
    Api, ApiRequest, ApiResponse, ContainerRuntime, Engine, ImageStore, NetworkDriver, Upload,
    hijack,
};

/// Largest request body read into memory (container configs are a few KiB).
pub const MAX_BODY_BYTES: usize = 8 << 20;

/// How long to back off after a failed `accept` (e.g. out of file descriptors), so the loop does
/// not spin.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);

/// Accepts connections on `listener` until `shutdown` completes. Connections still open then are
/// not waited for; they end with the runtime.
pub async fn serve<E: Engine, R: ContainerRuntime, I: ImageStore, N: NetworkDriver>(
    listener: UnixListener,
    api: Arc<Api<E, R, I, N>>,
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
        spawn_connection(stream, Arc::clone(&api));
    }
}

/// Serve one Docker connection from the Mac listener or the guest socket relay.
pub fn spawn_connection<E: Engine, R: ContainerRuntime, I: ImageStore, N: NetworkDriver>(
    stream: tokio::net::UnixStream,
    api: Arc<Api<E, R, I, N>>,
) {
    tokio::spawn(async move {
        let service = service_fn(move |request| {
            let api = Arc::clone(&api);
            async move { Ok::<_, Infallible>(handle(&api, request).await) }
        });
        let connection = http1::Builder::new()
            // Header names as Moby writes them (`Api-Version`), for clients that care.
            .title_case_headers(true)
            .serve_connection(TokioIo::new(stream), service)
            // Attach and exec take the connection over (`hijack`).
            .with_upgrades();
        if let Err(error) = connection.await {
            tracing::debug!(%error, "Docker API connection ended with an error");
        }
    });
}

async fn handle<E: Engine, R: ContainerRuntime, I: ImageStore, N: NetworkDriver>(
    api: &Api<E, R, I, N>,
    mut request: Request<Incoming>,
) -> ApiResponse {
    let upgrade = hijack::requested(request.headers())
        .then(|| hijack::Upgrade::new(hyper::upgrade::on(&mut request)));
    let (parts, body) = request.into_parts();
    let (path, query) = (
        parts.uri.path().to_owned(),
        parts.uri.query().map(str::to_owned),
    );
    if crate::images::is_upload(&parts.method, &path)
        || crate::archive::is_upload(&parts.method, &path)
        || crate::builds::is_upload(&parts.method, &path)
    {
        let request = ApiRequest {
            method: parts.method,
            path,
            query,
            content_type: content_type(&parts.headers),
            headers: parts.headers,
            body: hyper::body::Bytes::new(),
            upload: Some(Upload::from_body(body)),
            upgrade,
        };
        return api.handle(request).await;
    }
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
        path,
        query,
        content_type: content_type(&parts.headers),
        headers: parts.headers,
        body,
        upload: None,
        upgrade,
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

fn content_type(headers: &header::HeaderMap) -> Option<String> {
    headers
        .get(header::CONTENT_TYPE)
        .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
}

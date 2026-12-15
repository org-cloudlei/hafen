//! Serves an [`Api`] on a Unix socket: HTTP/1.1 with hyper, one task per connection.

use std::convert::Infallible;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::net::UnixListener;

use crate::{Api, Engine};

/// How long to back off after a failed `accept` (e.g. out of file descriptors), so the loop does
/// not spin.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);

/// Accepts connections on `listener` until `shutdown` completes. Connections still open then are
/// not waited for; they end with the runtime.
pub async fn serve<E: Engine>(
    listener: UnixListener,
    api: Arc<Api<E>>,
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
                let response = api.handle(request.method(), request.uri().path());
                tracing::debug!(
                    method = %request.method(),
                    path = request.uri().path(),
                    status = response.status().as_u16(),
                    "docker api"
                );
                std::future::ready(Ok::<_, Infallible>(response))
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

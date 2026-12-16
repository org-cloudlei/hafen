//! The HTTP/2 proxy behind `POST /grpc`: `docker buildx` (the `docker` driver) and Compose take
//! the Docker API connection over (`Upgrade: h2c`) and speak `BuildKit`'s gRPC API on it, as they
//! do with Moby's embedded `BuildKit`.
//!
//! Each client connection gets a connection of its own to `buildkitd` ([`Upstream`]); every
//! request (unary or streaming, any service: `Control`, the frontend gateway's `LLBBridge`, …) is
//! forwarded as it comes, with its body, response and trailers streamed in both directions.
//! Closing the client's connection closes the upstream one, which cancels what runs on it, as
//! a disconnecting client cancels its build in Moby.
//!
//! The one exception is `Control.Solve`: its request is read whole (it is unary), its exporters
//! are handed to a [`SolveHook`], which may change them (Moby's `moby` exporter becomes
//! `BuildKit`'s `image` exporter with Moby's attributes) or refuse the call, and the request is
//! forwarded with every other field unchanged ([`crate::wire`]). The hook also sees the
//! exporter response of a successful solve (to publish image events).

use std::collections::HashMap;
use std::convert::Infallible;
use std::fmt::Write as _;
use std::sync::Arc;

use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt as _, Full, Limited, StreamBody};
use hyper::body::{Bytes, Frame, Incoming};
use hyper::client::conn::http2::SendRequest;
use hyper::header::{self, HeaderMap, HeaderValue};
use hyper::{Request, Response, StatusCode, Uri};
use hyper_util::rt::{TokioExecutor, TokioIo};
use prost::Message as _;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::task::JoinHandle;
use tonic::Code;

use crate::BoxError;
use crate::control::SolveResponse;
use crate::wire::{self, Exporter};

/// The gRPC method whose exporters the hook sees.
pub const SOLVE_PATH: &str = "/moby.buildkit.v1.Control/Solve";

/// Largest `Solve` request or response read into memory: twice `BuildKit`'s message limit.
const MAX_SOLVE_BYTES: usize = 2 * crate::MAX_MESSAGE_SIZE;

/// Body of the proxy's requests and responses.
pub type ProxyBody = BoxBody<Bytes, BoxError>;

/// Called with the exporter response of a successful solve.
pub type SolveDone = Box<dyn FnOnce(&HashMap<String, String>) + Send>;

/// Sees, and may change, the exporters of every `Control.Solve` that passes the proxy.
pub trait SolveHook: Send + Sync + 'static {
    /// Called with the exporters of a solve before it is forwarded; what it leaves in
    /// `exporters` is what `buildkitd` gets. An `Err` fails the call with that status without
    /// forwarding it. The returned callback, if any, runs once the solve succeeded.
    fn exporters(&self, exporters: &mut Vec<Exporter>) -> Result<Option<SolveDone>, tonic::Status>;
}

/// A hook that changes nothing.
#[derive(Debug, Clone, Copy, Default)]
pub struct PassThrough;

impl SolveHook for PassThrough {
    fn exporters(&self, _: &mut Vec<Exporter>) -> Result<Option<SolveDone>, tonic::Status> {
        Ok(None)
    }
}

/// An HTTP/2 connection to `buildkitd`, ready to serve one client connection.
#[derive(Debug)]
pub struct Upstream {
    sender: SendRequest<ProxyBody>,
    connection: JoinHandle<()>,
}

impl Upstream {
    /// Performs the HTTP/2 handshake with `buildkitd` over `io` (from
    /// [`crate::Buildkit::connect`]).
    pub async fn handshake<U>(io: U) -> Result<Self, hyper::Error>
    where
        U: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        let (sender, connection) = hyper::client::conn::http2::Builder::new(TokioExecutor::new())
            .adaptive_window(true)
            .handshake(TokioIo::new(io))
            .await?;
        let connection = tokio::spawn(async move {
            if let Err(error) = connection.await {
                tracing::debug!(%error, "BuildKit connection of a /grpc client ended");
            }
        });
        Ok(Self { sender, connection })
    }

    /// Serves the client's HTTP/2 connection `client` (prior knowledge, as `Upgrade: h2c`
    /// leaves it) until it ends, forwarding every request. Then the upstream connection is
    /// closed.
    pub async fn serve<C>(self, client: C, hook: Arc<dyn SolveHook>) -> Result<(), hyper::Error>
    where
        C: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        let Self { sender, connection } = self;
        let service = hyper::service::service_fn(move |request| {
            forward(sender.clone(), Arc::clone(&hook), request)
        });
        let result = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
            .adaptive_window(true)
            .serve_connection(TokioIo::new(client), service)
            .await;
        connection.abort();
        result
    }
}

async fn forward(
    mut sender: SendRequest<ProxyBody>,
    hook: Arc<dyn SolveHook>,
    request: Request<Incoming>,
) -> Result<Response<ProxyBody>, Infallible> {
    let (mut parts, body) = request.into_parts();
    parts.uri = with_authority(parts.uri);
    if parts.uri.path() == SOLVE_PATH {
        return Ok(solve(sender, hook.as_ref(), parts, body).await);
    }
    let request = Request::from_parts(parts, body.map_err(BoxError::from).boxed());
    if let Err(error) = sender.ready().await {
        return Ok(unavailable(&error));
    }
    Ok(match sender.send_request(request).await {
        Ok(response) => response.map(|body| body.map_err(BoxError::from).boxed()),
        Err(error) => unavailable(&error),
    })
}

/// `Control.Solve`: the exporters go through the hook, the response is read whole so the
/// hook can see it.
async fn solve(
    mut sender: SendRequest<ProxyBody>,
    hook: &dyn SolveHook,
    mut parts: hyper::http::request::Parts,
    body: Incoming,
) -> Response<ProxyBody> {
    let bytes = match Limited::new(body, MAX_SOLVE_BYTES).collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(error) => {
            return grpc_error(
                Code::InvalidArgument,
                &format!("cannot read the solve request: {error}"),
            );
        }
    };
    let message = match single_frame(&bytes) {
        Ok(message) => message,
        Err(status) => return grpc_error(status.code(), status.message()),
    };
    let (message, done) = match rewrite(hook, message) {
        Ok(rewritten) => rewritten,
        Err(status) => return grpc_error(status.code(), status.message()),
    };
    parts.headers.remove(header::CONTENT_LENGTH);
    let request = Request::from_parts(
        parts,
        Full::new(frame(&message))
            .map_err(|never| match never {})
            .boxed(),
    );
    if let Err(error) = sender.ready().await {
        return unavailable(&error);
    }
    let response = match sender.send_request(request).await {
        Ok(response) => response,
        Err(error) => return unavailable(&error),
    };
    let Some(done) = done else {
        return response.map(|body| body.map_err(BoxError::from).boxed());
    };
    let (parts, body) = response.into_parts();
    let collected = match Limited::new(body, MAX_SOLVE_BYTES).collect().await {
        Ok(collected) => collected,
        Err(error) => {
            return grpc_error(
                Code::Unavailable,
                &format!("cannot read BuildKit's solve response: {error}"),
            );
        }
    };
    let trailers = collected.trailers().cloned();
    let data = collected.to_bytes();
    let succeeded = grpc_status(&parts.headers)
        .or_else(|| trailers.as_ref().and_then(grpc_status))
        .is_some_and(|status| status == "0");
    if succeeded
        && let Ok(message) = single_frame(&data)
        && let Ok(response) = SolveResponse::decode(message.as_ref())
    {
        done(&response.exporter_response);
    }
    let mut frames = vec![Ok::<_, BoxError>(Frame::data(data))];
    if let Some(trailers) = trailers {
        frames.push(Ok(Frame::trailers(trailers)));
    }
    Response::from_parts(parts, StreamBody::new(tokio_stream::iter(frames)).boxed())
}

/// Applies the hook to an encoded `SolveRequest`; the request stays as it came if the hook
/// leaves the exporters alone.
fn rewrite(
    hook: &dyn SolveHook,
    message: Bytes,
) -> Result<(Bytes, Option<SolveDone>), tonic::Status> {
    let invalid = |error: wire::WireError| {
        tonic::Status::invalid_argument(format!("invalid solve request: {error}"))
    };
    let original = wire::solve_exporters(&message).map_err(invalid)?;
    let mut exporters = original.clone();
    let done = hook.exporters(&mut exporters)?;
    if exporters == original {
        return Ok((message, done));
    }
    let edited = wire::with_exporters(&message, &exporters).map_err(invalid)?;
    Ok((Bytes::from(edited), done))
}

/// The one message of a unary gRPC body (`[compressed: u8][length: u32 BE][message]`).
fn single_frame(body: &Bytes) -> Result<Bytes, tonic::Status> {
    if body.len() < 5 {
        return Err(tonic::Status::invalid_argument(
            "the gRPC message is truncated",
        ));
    }
    if body[0] != 0 {
        return Err(tonic::Status::unimplemented(
            "compressed solve requests are not supported",
        ));
    }
    let len = u32::from_be_bytes([body[1], body[2], body[3], body[4]]) as usize;
    if body.len() != 5 + len {
        return Err(tonic::Status::invalid_argument(
            "a unary gRPC body must hold exactly one message",
        ));
    }
    Ok(body.slice(5..))
}

/// `message` as one uncompressed gRPC frame.
fn frame(message: &[u8]) -> Bytes {
    let mut out = Vec::with_capacity(message.len() + 5);
    out.push(0);
    out.extend_from_slice(
        &u32::try_from(message.len())
            .unwrap_or(u32::MAX)
            .to_be_bytes(),
    );
    out.extend_from_slice(message);
    Bytes::from(out)
}

fn grpc_status(headers: &HeaderMap) -> Option<&str> {
    headers.get("grpc-status").and_then(|v| v.to_str().ok())
}

/// The request's URI with a scheme and authority, which the HTTP/2 client needs (gRPC clients
/// send both; a client that does not gets `http://buildkitd`).
fn with_authority(uri: Uri) -> Uri {
    if uri.scheme().is_some() && uri.authority().is_some() {
        return uri;
    }
    let path = uri
        .path_and_query()
        .map_or("/", hyper::http::uri::PathAndQuery::as_str);
    Uri::builder()
        .scheme("http")
        .authority("buildkitd")
        .path_and_query(path)
        .build()
        .unwrap_or(uri)
}

fn unavailable(error: &hyper::Error) -> Response<ProxyBody> {
    grpc_error(
        Code::Unavailable,
        &format!("the connection to BuildKit in the Hafen VM failed: {error}"),
    )
}

/// A gRPC error as a trailers-only response: status and message in the headers.
#[must_use]
pub fn grpc_error(code: Code, message: &str) -> Response<ProxyBody> {
    let mut response = Response::new(
        Full::new(Bytes::new())
            .map_err(|never| match never {})
            .boxed(),
    );
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/grpc"),
    );
    headers.insert("grpc-status", HeaderValue::from(code as i32));
    if let Ok(value) = HeaderValue::from_str(&percent_encode(message)) {
        headers.insert("grpc-message", value);
    }
    response
}

/// `grpc-message` encoding: printable ASCII except `%` as is, everything else as `%XX`.
fn percent_encode(message: &str) -> String {
    let mut out = String::with_capacity(message.len());
    for byte in message.bytes() {
        if (0x20..=0x7e).contains(&byte) && byte != b'%' {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_and_unframes_messages() {
        let framed = frame(b"abc");
        assert_eq!(&framed[..], &[0, 0, 0, 0, 3, b'a', b'b', b'c']);
        assert_eq!(single_frame(&framed).unwrap(), Bytes::from_static(b"abc"));
        assert_eq!(
            single_frame(&Bytes::from_static(&[0, 0, 0]))
                .unwrap_err()
                .code(),
            Code::InvalidArgument
        );
        assert_eq!(
            single_frame(&Bytes::from_static(&[1, 0, 0, 0, 0]))
                .unwrap_err()
                .code(),
            Code::Unimplemented
        );
        let two = [frame(b"a"), frame(b"b")].concat();
        assert_eq!(
            single_frame(&Bytes::from(two)).unwrap_err().code(),
            Code::InvalidArgument
        );
    }

    #[test]
    fn encodes_grpc_messages() {
        assert_eq!(
            percent_encode("no such image: a%b\n"),
            "no such image: a%25b%0A"
        );
        assert_eq!(percent_encode("ä"), "%C3%A4");
        let response = grpc_error(Code::InvalidArgument, "bad tag");
        assert_eq!(response.headers()["grpc-status"], "3");
        assert_eq!(response.headers()["grpc-message"], "bad tag");
    }

    #[test]
    fn fills_in_the_authority() {
        let uri: Uri = "/moby.buildkit.v1.Control/Info".parse().unwrap();
        assert_eq!(
            with_authority(uri).to_string(),
            "http://buildkitd/moby.buildkit.v1.Control/Info"
        );
        let full: Uri = "http://localhost/x".parse().unwrap();
        assert_eq!(with_authority(full).to_string(), "http://localhost/x");
    }
}

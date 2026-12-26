//! Hijacked connections for attach and exec: after the response the connection carries the
//! process's raw streams in both directions.
//!
//! Docker clients ask for it with `Connection: Upgrade` and `Upgrade: tcp`; Moby answers
//! `HTTP/1.1 101 UPGRADED` with the stream's content type, and from then on the client's bytes
//! are the process's stdin and the process's output comes back (multiplexed without a terminal,
//! [`crate::stdcopy`]). Moby looks only at the `Upgrade` header, and so does [`requested`]: Go's
//! HTTP client sends no `Connection: Upgrade` unless told to. A client that does not ask for an
//! upgrade gets `200 OK` with the output as the response body and no way to send input.
//!
//! `GET /containers/{id}/attach/ws` carries the same session in WebSocket frames
//! ([`crate::websocket`]): output as binary frames without multiplexing, the payload of the
//! client's frames as stdin.
//!
//! [`Session::run`] moves the bytes. The output side ends when the process's output ends; the
//! input side follows Moby's rules (`container/stream/attach.go`): when the client's input ends,
//! the process's stdin is closed if the session closes it (`StdinOnce`, exec) and there is no
//! terminal; otherwise the session ends, which is also what the detach keys do (terminal only).

use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use hyper::body::Bytes;
use hyper::header::{self, HeaderMap, HeaderValue};
use hyper::upgrade::{OnUpgrade, Upgraded};
use hyper::{Response, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, ReadHalf, WriteHalf};
use tokio::sync::{mpsc, watch};

use crate::websocket::{self, Decoder, Message};

use crate::ApiResponse;
use crate::body;
use crate::containers::detach::Scanner;
use crate::containers::runtime::{Output, OutputStream};
use crate::containers::stdio::Streams;
use crate::stdcopy::Encoder;

/// Read size for a client's input.
const INPUT_READ_LEN: usize = 32 << 10;

/// Chunks of a non-upgraded response buffered before the session waits for the client.
const BODY_BUFFER: usize = 16;

/// The client's connection, taken over after the response. Cheap to clone; taken once.
#[derive(Clone)]
pub struct Upgrade(Arc<Mutex<Option<OnUpgrade>>>);

impl std::fmt::Debug for Upgrade {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Upgrade")
    }
}

impl Upgrade {
    #[must_use]
    pub fn new(on_upgrade: OnUpgrade) -> Self {
        Self(Arc::new(Mutex::new(Some(on_upgrade))))
    }

    pub(crate) fn take(&self) -> Option<OnUpgrade> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

/// Whether a request asks to take the connection over: it has an `Upgrade` header, which is
/// all Moby's attach and exec handlers look at (`_, upgrade := r.Header["Upgrade"]`).
#[must_use]
pub fn requested(headers: &HeaderMap) -> bool {
    headers.contains_key(header::UPGRADE)
}

type Connection = TokioIo<Upgraded>;

/// The writing half of a WebSocket connection, shared by the output and the pongs that answer
/// the client's pings.
type SharedWriter = Arc<tokio::sync::Mutex<WriteHalf<Connection>>>;

async fn write_shared(writer: &SharedWriter, bytes: &[u8]) -> bool {
    let mut writer = writer.lock().await;
    writer.write_all(bytes).await.is_ok() && writer.flush().await.is_ok()
}

/// Where a session's output goes.
pub(crate) enum Sink {
    Upgraded(WriteHalf<Connection>),
    Body(mpsc::Sender<Bytes>),
    /// Binary frames on a WebSocket connection.
    WebSocket(SharedWriter),
}

impl Sink {
    /// Sends `bytes`; `false` once the client is gone.
    pub(crate) async fn send(&mut self, bytes: Bytes) -> bool {
        match self {
            Self::Upgraded(writer) => {
                writer.write_all(&bytes).await.is_ok() && writer.flush().await.is_ok()
            }
            Self::Body(sender) => sender.send(bytes).await.is_ok(),
            // An empty frame would be noise: the raw stream has no empty writes either.
            Self::WebSocket(_) if bytes.is_empty() => true,
            Self::WebSocket(writer) => write_shared(writer, &websocket::binary(&bytes)).await,
        }
    }

    pub(crate) async fn close(self) {
        match self {
            Self::Upgraded(mut writer) => {
                let _ = writer.shutdown().await;
            }
            Self::Body(_) => {}
            Self::WebSocket(writer) => {
                write_shared(&writer, &websocket::close()).await;
                let _ = writer.lock().await.shutdown().await;
            }
        }
    }
}

/// Where a session's input comes from.
pub(crate) enum Source {
    Upgraded(ReadHalf<Connection>),
    /// The payload of the client's WebSocket frames.
    WebSocket {
        reader: ReadHalf<Connection>,
        decoder: Decoder,
        writer: SharedWriter,
        /// Decoded but not handed out yet.
        pending: std::collections::VecDeque<Message>,
    },
}

impl Source {
    /// The next input bytes; `None` when the client's input ended (or broke the protocol).
    async fn read(&mut self, buf: &mut [u8]) -> Option<Vec<u8>> {
        match self {
            Self::Upgraded(reader) => match reader.read(buf).await {
                Ok(0) | Err(_) => None,
                Ok(n) => Some(buf[..n].to_vec()),
            },
            Self::WebSocket {
                reader,
                decoder,
                writer,
                pending,
            } => loop {
                match pending.pop_front() {
                    Some(Message::Data(data)) if data.is_empty() => {}
                    Some(Message::Data(data)) => return Some(data),
                    Some(Message::Ping(payload)) => {
                        if !write_shared(writer, &websocket::pong(&payload)).await {
                            return None;
                        }
                    }
                    Some(Message::Close) => return None,
                    None => {
                        let n = match reader.read(buf).await {
                            Ok(0) | Err(_) => return None,
                            Ok(n) => n,
                        };
                        match decoder.feed(&buf[..n]) {
                            Ok(messages) => pending.extend(messages),
                            Err(error) => {
                                tracing::debug!(%error, "the WebSocket client broke the protocol");
                                return None;
                            }
                        }
                    }
                }
            },
        }
    }
}

/// The response that hands the connection to `run`, as Moby answers attach and exec start.
/// `run` gets the client's input (upgraded connections only) and the output sink.
pub(crate) fn respond<F, Fut>(
    upgrade: Option<&Upgrade>,
    content_type: &'static str,
    run: F,
) -> ApiResponse
where
    F: FnOnce(Option<Source>, Sink) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let content_type = HeaderValue::from_static(content_type);
    if let Some(on_upgrade) = upgrade.and_then(Upgrade::take) {
        tokio::spawn(async move {
            match on_upgrade.await {
                Ok(upgraded) => {
                    let (reader, writer) = tokio::io::split(TokioIo::new(upgraded));
                    run(Some(Source::Upgraded(reader)), Sink::Upgraded(writer)).await;
                }
                Err(error) => tracing::debug!(%error, "the connection upgrade failed"),
            }
        });
        let mut response = Response::new(body::full(Bytes::new()));
        *response.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
        response
            .extensions_mut()
            .insert(hyper::ext::ReasonPhrase::from_static(b"UPGRADED"));
        let headers = response.headers_mut();
        headers.insert(header::CONTENT_TYPE, content_type);
        headers.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
        headers.insert(header::UPGRADE, HeaderValue::from_static("tcp"));
        return response;
    }
    let (sender, response_body) = body::stream(BODY_BUFFER);
    tokio::spawn(run(None, Sink::Body(sender)));
    let mut response = Response::new(response_body);
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, content_type);
    response
}

/// The response that makes the connection a WebSocket (`accept`: the handshake's
/// `Sec-WebSocket-Accept`, [`websocket::accept`]) and hands it to `run`. `None` if the
/// connection cannot be taken over.
pub(crate) fn respond_websocket<F, Fut>(
    upgrade: Option<&Upgrade>,
    accept: &str,
    run: F,
) -> Option<ApiResponse>
where
    F: FnOnce(Option<Source>, Sink) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let accept = HeaderValue::from_str(accept).ok()?;
    let on_upgrade = upgrade.and_then(Upgrade::take)?;
    tokio::spawn(async move {
        match on_upgrade.await {
            Ok(upgraded) => {
                let (reader, writer) = tokio::io::split(TokioIo::new(upgraded));
                let writer: SharedWriter = Arc::new(tokio::sync::Mutex::new(writer));
                let source = Source::WebSocket {
                    reader,
                    decoder: Decoder::default(),
                    writer: Arc::clone(&writer),
                    pending: std::collections::VecDeque::new(),
                };
                run(Some(source), Sink::WebSocket(writer)).await;
            }
            Err(error) => tracing::debug!(%error, "the WebSocket upgrade failed"),
        }
    });
    let mut response = Response::new(body::full(Bytes::new()));
    *response.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
    let headers = response.headers_mut();
    headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    headers.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
    headers.insert(header::SEC_WEBSOCKET_ACCEPT, accept);
    Some(response)
}

/// An attach that failed before any stream was set up, as Moby writes it onto the hijacked
/// connection: the status, the raw stream's content type, the message as plain text ending in
/// `\r\n`, and then the connection is closed.
pub(crate) fn refuse(status: StatusCode, message: &str) -> ApiResponse {
    let mut response = Response::new(body::full(format!("{message}\r\n")));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(crate::stdcopy::RAW_STREAM),
    );
    headers.insert(header::CONNECTION, HeaderValue::from_static("close"));
    response
}

/// Where a session's input goes.
pub(crate) enum StdinTarget {
    /// The stdin of the container's current (or next) run.
    Container(Arc<Streams>),
    /// An exec'd process's stdin; dropping it closes the stdin.
    Process(mpsc::Sender<Bytes>),
}

impl StdinTarget {
    /// Sends `data`; `false` if the stdin is gone.
    async fn send(&self, data: Bytes) -> bool {
        match self {
            Self::Container(streams) => {
                let mut stdin = streams.stdin();
                let Ok(sender) = stdin.wait_for(Option::is_some).await.map(|s| s.clone()) else {
                    return false;
                };
                match sender {
                    Some(sender) => sender.send(data).await.is_ok(),
                    None => false,
                }
            }
            Self::Process(sender) => sender.send(data).await.is_ok(),
        }
    }

    fn close(self) {
        match self {
            Self::Container(streams) => streams.close_stdin(),
            Self::Process(sender) => drop(sender),
        }
    }
}

/// A client's input in a session.
pub(crate) struct Input {
    pub target: StdinTarget,
    /// Close the process's stdin when the client's input ends (instead of ending the session).
    pub close_on_eof: bool,
    /// Detach keys to look for (terminal sessions only).
    pub detach: Option<Scanner>,
}

/// One attach or exec session.
pub(crate) struct Session {
    pub encoder: Encoder,
    pub stdout: bool,
    pub stderr: bool,
    /// Already encoded output to send first (attach with `logs=1`).
    pub prelude: Vec<Bytes>,
    /// Live output; `None` ends the session after the prelude.
    pub output: Option<mpsc::Receiver<Output>>,
    pub input: Option<Input>,
}

impl Session {
    /// Moves the bytes until the output ends (then awaits `after_output` before closing, e.g.
    /// the exit of an exec'd process), the input side ends the session, or the client leaves.
    pub(crate) async fn run(
        self,
        reader: Option<Source>,
        mut sink: Sink,
        after_output: impl Future<Output = ()>,
    ) {
        let (end, mut ended) = watch::channel(false);
        let input = if let (Some(input), Some(reader)) = (self.input, reader) {
            Some(tokio::spawn(forward_input(reader, input, end)))
        } else {
            drop(end);
            None
        };
        let mut open = true;
        for bytes in self.prelude {
            if !sink.send(bytes).await {
                open = false;
                break;
            }
        }
        if open && let Some(mut output) = self.output {
            let mut after_output = std::pin::pin!(after_output);
            loop {
                tokio::select! {
                    chunk = output.recv() => {
                        let Some(chunk) = chunk else {
                            after_output.as_mut().await;
                            break;
                        };
                        let wanted = match chunk.stream {
                            OutputStream::Stdout => self.stdout,
                            OutputStream::Stderr => self.stderr,
                        };
                        if wanted && !sink.send(self.encoder.encode(chunk.stream, &chunk.data)).await {
                            break;
                        }
                    }
                    () = session_ended(&mut ended) => break,
                }
            }
        }
        if let Some(input) = input {
            input.abort();
        }
        sink.close().await;
    }
}

/// Completes once the input side asks to end the session; never if it finished without asking.
async fn session_ended(ended: &mut watch::Receiver<bool>) {
    if ended.wait_for(|ended| *ended).await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Copies the client's input to the process until it ends or the detach keys arrive.
async fn forward_input(mut reader: Source, mut input: Input, end: watch::Sender<bool>) {
    let mut buf = vec![0; INPUT_READ_LEN];
    while let Some(read) = reader.read(&mut buf).await {
        let (data, detach) = match &mut input.detach {
            Some(keys) => {
                let scanned = keys.feed(&read);
                (scanned.forward, scanned.detach)
            }
            None => (read, false),
        };
        if !data.is_empty() {
            // A stdin that is gone swallows the input, as Moby's closed pipe does.
            let _ = input.target.send(Bytes::from(data)).await;
        }
        if detach {
            tracing::debug!("detached by the client's detach keys");
            end.send_replace(true);
            return;
        }
    }
    if input.close_on_eof {
        input.target.close();
    } else {
        end.send_replace(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_upgrade_requests() {
        let mut headers = HeaderMap::new();
        assert!(!requested(&headers));
        // `Connection: Upgrade` alone names no protocol to switch to.
        headers.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
        assert!(!requested(&headers));
        // What the docker CLI sends.
        headers.insert(header::UPGRADE, HeaderValue::from_static("tcp"));
        assert!(requested(&headers));
        // What Go's HTTP client sends when only `Upgrade` was set (Moby's `requestHijack`).
        headers.remove(header::CONNECTION);
        assert!(requested(&headers));
    }

    #[test]
    fn a_refused_attach_is_plain_text_on_a_closing_connection() {
        let response = refuse(StatusCode::NOT_FOUND, "No such container: doesnotexist");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "application/vnd.docker.raw-stream"
        );
        assert_eq!(response.headers()[header::CONNECTION], "close");
    }
}

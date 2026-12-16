//! Hijacked connections for attach and exec: after the response the connection carries the
//! process's raw streams in both directions.
//!
//! Docker clients ask for it with `Connection: Upgrade` and `Upgrade: tcp`; Moby answers
//! `HTTP/1.1 101 UPGRADED` with the stream's content type, and from then on the client's bytes
//! are the process's stdin and the process's output comes back (multiplexed without a terminal,
//! [`crate::stdcopy`]). A client that does not ask for an upgrade gets `200 OK` with the output as
//! the response body and no way to send input.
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

/// Whether a request asks to take the connection over (`Connection: Upgrade`).
#[must_use]
pub fn requested(headers: &HeaderMap) -> bool {
    headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
}

type Connection = TokioIo<Upgraded>;

/// Where a session's output goes.
pub(crate) enum Sink {
    Upgraded(WriteHalf<Connection>),
    Body(mpsc::Sender<Bytes>),
}

impl Sink {
    /// Sends `bytes`; `false` once the client is gone.
    pub(crate) async fn send(&mut self, bytes: Bytes) -> bool {
        match self {
            Self::Upgraded(writer) => {
                writer.write_all(&bytes).await.is_ok() && writer.flush().await.is_ok()
            }
            Self::Body(sender) => sender.send(bytes).await.is_ok(),
        }
    }

    pub(crate) async fn close(self) {
        if let Self::Upgraded(mut writer) = self {
            let _ = writer.shutdown().await;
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
    F: FnOnce(Option<ReadHalf<Connection>>, Sink) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let content_type = HeaderValue::from_static(content_type);
    if let Some(on_upgrade) = upgrade.and_then(Upgrade::take) {
        tokio::spawn(async move {
            match on_upgrade.await {
                Ok(upgraded) => {
                    let (reader, writer) = tokio::io::split(TokioIo::new(upgraded));
                    run(Some(reader), Sink::Upgraded(writer)).await;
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
        reader: Option<ReadHalf<Connection>>,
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
async fn forward_input(
    mut reader: ReadHalf<Connection>,
    mut input: Input,
    end: watch::Sender<bool>,
) {
    let mut buf = vec![0; INPUT_READ_LEN];
    loop {
        let n = match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        let (data, detach) = match &mut input.detach {
            Some(keys) => {
                let scanned = keys.feed(&buf[..n]);
                (scanned.forward, scanned.detach)
            }
            None => (buf[..n].to_vec(), false),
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
        headers.insert(
            header::CONNECTION,
            HeaderValue::from_static("keep-alive, Upgrade"),
        );
        assert!(requested(&headers));
        headers.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
        assert!(requested(&headers));
        headers.insert(header::CONNECTION, HeaderValue::from_static("close"));
        assert!(!requested(&headers));
    }
}

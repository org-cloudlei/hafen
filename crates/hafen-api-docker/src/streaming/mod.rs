//! The endpoints that stream a process's standard streams: attach, logs, exec, and terminal
//! resizes.

use std::sync::Arc;
use std::time::SystemTime;

use hyper::body::Bytes;
use hyper::header::{self, HeaderValue};
use hyper::{Response, StatusCode};
use serde_json::json;
use tokio::sync::mpsc;

use crate::containers::detach::{self, Scanner};
use crate::containers::exec::{ExecConfig, ExecStart};
use crate::containers::logs::{Cursor, Entry, LOG_CHUNK_MAX, LogChunk, LogOptions};
use crate::containers::runtime::OutputStream;
use crate::containers::{self, Containers, LogSource};
use crate::hijack::{self, Input, Session, StdinTarget};
use crate::query::Query;
use crate::stdcopy::Encoder;
use crate::{
    Api, ApiRequest, ApiResponse, ContainerRuntime, Engine, ImageStore, NetworkDriver, body,
    is_json, json_response, no_content,
};

/// Log messages buffered for a client before the reader waits for it.
const LOG_BUFFER: usize = 64;

type Result<T> = std::result::Result<T, containers::Error>;

fn invalid(message: impl Into<String>) -> containers::Error {
    containers::Error::InvalidParameter(message.into())
}

/// A JSON request body; empty means the default.
fn json_body<T: serde::de::DeserializeOwned + Default>(request: &ApiRequest) -> Result<T> {
    if let Some(content_type) = &request.content_type
        && !request.body.is_empty()
        && !is_json(content_type)
    {
        return Err(invalid(format!(
            "unsupported Content-Type header ({content_type}): must be 'application/json'"
        )));
    }
    if request.body.is_empty() {
        return Ok(T::default());
    }
    serde_json::from_slice(&request.body).map_err(|error| invalid(format!("invalid JSON: {error}")))
}

/// `h` and `w` of a resize request.
fn terminal_size(query: &Query) -> Result<(u32, u32)> {
    let dimension = |name: &str| -> Result<u32> {
        let value = query.int(name).map_err(invalid)?.unwrap_or(0);
        u32::try_from(value).map_err(|_| invalid(format!("invalid {name}: {value}")))
    };
    Ok((dimension("h")?, dimension("w")?))
}

impl<E: Engine, R: ContainerRuntime, I: ImageStore, N: NetworkDriver> Api<E, R, I, N> {
    /// `POST /containers/{id}/attach`.
    pub(crate) fn attach(
        &self,
        request: &ApiRequest,
        id: &str,
        query: &Query,
    ) -> Result<ApiResponse> {
        let keys = detach::parse(query.get("detachKeys").unwrap_or_default()).map_err(invalid)?;
        let attachment = self.containers.attach(
            id,
            query.bool("stream"),
            query.bool("logs"),
            query.bool("stdin"),
        )?;
        let tty = attachment.tty;
        let encoder = Encoder::new(tty);
        let (stdout, stderr) = (query.bool("stdout"), query.bool("stderr"));
        let prelude = attachment
            .replay
            .iter()
            .filter(|entry| match entry.stream {
                OutputStream::Stdout => stdout,
                OutputStream::Stderr => stderr,
            })
            .map(|entry| entry.encode(encoder, false))
            .collect();
        let input = attachment.stdin.map(|streams| Input {
            target: StdinTarget::Container(streams),
            close_on_eof: attachment.stdin_once && !tty,
            detach: tty.then(|| Scanner::new(keys)),
        });
        let session = Session {
            encoder,
            stdout,
            stderr,
            prelude,
            output: attachment.output,
            input,
        };
        Ok(hijack::respond(
            request.upgrade.as_ref(),
            encoder.content_type(),
            move |reader, sink| session.run(reader, sink, std::future::ready(())),
        ))
    }

    /// `GET /containers/{id}/logs`.
    pub(crate) fn logs(&self, id: &str, query: &Query) -> Result<ApiResponse> {
        let options = LogOptions::parse(query).map_err(invalid)?;
        let source = self.containers.logs(id)?;
        let encoder = Encoder::new(source.tty);
        let (sender, response_body) = body::stream(LOG_BUFFER);
        let frames = DockerFrames {
            encoder,
            timestamps: options.timestamps,
        };
        tokio::spawn(stream_logs(source, options, frames, sender));
        let mut response = Response::new(response_body);
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static(encoder.content_type()),
        );
        Ok(response)
    }

    /// A container's log for Hafen's own API: raw output in the order it was logged, as
    /// [`LogChunk`]s of at most [`LOG_CHUNK_MAX`] bytes. First the last `tail` log entries (lines;
    /// all with `None`), then, with `follow` and while the container runs, what it logs until it
    /// stops. Fails at once for an unknown container or one without a readable log; a read that
    /// fails later is the stream's last item. Reading stops when the receiver is dropped.
    pub fn container_log_chunks(
        &self,
        id: &str,
        tail: Option<usize>,
        follow: bool,
    ) -> Result<mpsc::Receiver<Result<LogChunk>>> {
        let source = self.containers.logs(id)?;
        let options = LogOptions {
            stdout: true,
            stderr: true,
            follow,
            tail,
            ..LogOptions::default()
        };
        let (sender, receiver) = mpsc::channel(LOG_BUFFER);
        tokio::spawn(stream_logs(source, options, Chunks, sender));
        Ok(receiver)
    }

    /// `POST /containers/{id}/resize`.
    pub(crate) async fn resize(&self, id: &str, query: &Query) -> Result<ApiResponse> {
        let (height, width) = terminal_size(query)?;
        self.containers.resize(id, height, width).await?;
        Ok(ok())
    }

    /// `POST /containers/{id}/exec`.
    pub(crate) fn exec_create(&self, request: &ApiRequest, id: &str) -> Result<ApiResponse> {
        if request.body.is_empty() {
            return Err(invalid("invalid JSON: got EOF while reading request body"));
        }
        let config: ExecConfig = json_body(request)?;
        let exec_id = self.containers.exec_create(id, config)?;
        Ok(json_response(StatusCode::CREATED, &json!({"Id": exec_id})))
    }

    /// `POST /exec/{id}/start`, `POST /exec/{id}/resize`, `GET /exec/{id}/json`.
    pub(crate) async fn exec_action(
        &self,
        request: &ApiRequest,
        id: &str,
        action: &str,
        query: &Query,
    ) -> Result<ApiResponse> {
        match action {
            "json" => Ok(json_response(
                StatusCode::OK,
                &self.containers.exec(id)?.inspect(),
            )),
            "resize" => {
                let (height, width) = terminal_size(query)?;
                self.containers.exec_resize(id, height, width).await?;
                Ok(ok())
            }
            _ => self.exec_start(request, id).await,
        }
    }

    async fn exec_start(&self, request: &ApiRequest, id: &str) -> Result<ApiResponse> {
        let start: ExecStart = json_body(request)?;
        let exec = self.containers.exec(id)?;
        exec.claim().map_err(containers::Error::Conflict)?;
        if start.detach {
            return match self
                .containers
                .exec_run(&exec, false, start.console_size)
                .await
            {
                Ok(started) => {
                    // Nobody reads it: the output is discarded.
                    drop(started);
                    Ok(ok())
                }
                Err(message) => Err(containers::Error::Internal(message)),
            };
        }
        let tty = exec.config.tty;
        let encoder = Encoder::new(tty);
        let containers: Arc<Containers<R, N>> = Arc::clone(&self.containers);
        Ok(hijack::respond(
            request.upgrade.as_ref(),
            encoder.content_type(),
            move |reader, mut sink| async move {
                let config = &exec.config;
                let started = containers
                    .exec_run(&exec, config.attach_stdin, start.console_size)
                    .await;
                match started {
                    Ok(started) => {
                        let input = started.io.stdin.map(|sender| Input {
                            target: StdinTarget::Process(sender),
                            close_on_eof: !tty,
                            detach: tty.then(|| Scanner::new(exec.detach_keys.clone())),
                        });
                        let session = Session {
                            encoder,
                            stdout: config.attach_stdout,
                            stderr: config.attach_stderr,
                            prelude: Vec::new(),
                            output: Some(started.io.output),
                            input,
                        };
                        // The client asks for the exit code once the stream ends.
                        let exited = async {
                            exec.exited().await;
                        };
                        session.run(reader, sink, exited).await;
                    }
                    Err(message) => {
                        let line = format!("{message}\r\n");
                        sink.send(encoder.encode(OutputStream::Stdout, line.as_bytes()))
                            .await;
                        sink.close().await;
                    }
                }
            },
        ))
    }
}

/// `200 OK` without a body, as Moby answers resizes.
fn ok() -> ApiResponse {
    let mut response = no_content();
    *response.status_mut() = StatusCode::OK;
    response
}

/// How [`stream_logs`] turns log entries into the items its client receives.
trait LogEncoding: Copy + Send + 'static {
    type Item: Send + 'static;

    /// Passes `entry` to `push` as one or more items; `false` once `push` returned `false`.
    fn encode(self, entry: Entry, push: &mut dyn FnMut(Self::Item) -> bool) -> bool;

    /// The item that reports a failed read, if the client can receive one.
    fn error(self, message: String) -> Option<Self::Item>;
}

/// Docker's logs body: stdcopy frames (raw with a terminal), with optional timestamps.
#[derive(Debug, Clone, Copy)]
struct DockerFrames {
    encoder: Encoder,
    timestamps: bool,
}

impl LogEncoding for DockerFrames {
    type Item = Bytes;

    fn encode(self, entry: Entry, push: &mut dyn FnMut(Bytes) -> bool) -> bool {
        push(entry.encode(self.encoder, self.timestamps))
    }

    fn error(self, _: String) -> Option<Bytes> {
        // The status line is sent already; the body just ends.
        None
    }
}

/// Hafen's own log chunks: raw bytes of one stream, at most [`LOG_CHUNK_MAX`] each.
#[derive(Debug, Clone, Copy)]
struct Chunks;

impl LogEncoding for Chunks {
    type Item = Result<LogChunk>;

    fn encode(self, entry: Entry, push: &mut dyn FnMut(Self::Item) -> bool) -> bool {
        let data = Bytes::from(entry.log);
        let mut start = 0;
        while start < data.len() {
            let end = data.len().min(start + LOG_CHUNK_MAX);
            let chunk = LogChunk {
                data: data.slice(start..end),
                stream: entry.stream,
            };
            if !push(Ok(chunk)) {
                return false;
            }
            start = end;
        }
        true
    }

    fn error(self, message: String) -> Option<Self::Item> {
        Some(Err(containers::Error::Internal(message)))
    }
}

/// Reports a failed read to the client if it can receive it, and logs it.
async fn report<L: LogEncoding>(encoding: L, sender: &mpsc::Sender<L::Item>, message: String) {
    tracing::warn!(error = %message, "cannot read the container's log");
    if let Some(item) = encoding.error(message) {
        let _ = sender.send(item).await;
    }
}

/// Sends the log as `options` ask, then (`follow`) what is logged until the run ends. Every read
/// runs on tokio's blocking pool and waits for the client whenever `sender`'s buffer is full, so
/// a slow client holds at most that buffer in memory; a client that goes away ends the reads and
/// the task, also while it waits for new output.
async fn stream_logs<L: LogEncoding>(
    source: LogSource,
    options: LogOptions,
    encoding: L,
    sender: mpsc::Sender<L::Item>,
) {
    let LogSource {
        path,
        max_file,
        mut state,
        ..
    } = source;
    let start = *state.borrow_and_update();
    // Moby only follows a container that is running.
    let follow = options.follow && start.open;
    let blocking_sender = sender.clone();
    let opened = tokio::task::spawn_blocking(move || {
        Cursor::open(path, max_file, start.rotations, options, &mut |entry| {
            encoding.encode(entry, &mut |item| {
                blocking_sender.blocking_send(item).is_ok()
            })
        })
    })
    .await;
    let mut cursor = match opened {
        Ok(Ok(cursor)) => cursor,
        Ok(Err(error)) => return report(encoding, &sender, error.to_string()).await,
        Err(error) => {
            return report(encoding, &sender, format!("the log reader failed: {error}")).await;
        }
    };
    if !follow || cursor.done() {
        return;
    }
    let until = options.until;
    loop {
        let changed = tokio::select! {
            changed = state.changed() => changed.is_ok(),
            () = sender.closed() => return,
            () = sleep_until(until) => false,
        };
        let now = *state.borrow_and_update();
        let blocking_sender = sender.clone();
        let read = tokio::task::spawn_blocking(move || {
            let result = cursor.read_new(now.rotations, &mut |entry| {
                encoding.encode(entry, &mut |item| {
                    blocking_sender.blocking_send(item).is_ok()
                })
            });
            (cursor, result)
        })
        .await;
        cursor = match read {
            Ok((cursor, Ok(()))) => cursor,
            Ok((_, Err(error))) => return report(encoding, &sender, error.to_string()).await,
            Err(error) => {
                return report(encoding, &sender, format!("the log reader failed: {error}")).await;
            }
        };
        if !changed || !now.open || cursor.done() {
            return;
        }
    }
}

/// Completes at `until` (never without one).
async fn sleep_until(until: Option<SystemTime>) {
    match until {
        Some(until) => {
            let left = until.duration_since(SystemTime::now()).unwrap_or_default();
            tokio::time::sleep(left).await;
        }
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests;

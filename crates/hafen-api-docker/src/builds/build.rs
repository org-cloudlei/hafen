//! `POST /build`: one Dockerfile build in `BuildKit`, its progress streamed as Docker's JSON
//! messages.
//!
//! The context comes from the request body (a tarball, offered to `buildkitd` through a session
//! of the daemon's own, [`LocalSession`]), from a remote URL `buildkitd` fetches itself
//! (`remote`, Git or HTTP), or from the client's session (`remote=client-session`). The solve
//! is the one Moby's `builder-next` makes ([`BuildOptions::solve`]).
//!
//! Output follows Moby's `postBuild`: `version=2` sends `BuildKit`'s status as
//! `{"id":"moby.buildkit.trace","aux":"<base64 StatusResponse>"}` and the image as
//! `{"id":"moby.image.id","aux":{"ID":"sha256:…"}}`; `version=1` sends text (`stream`,
//! [`PlainProgress`]), `{"aux":{"ID":…}}`, `Successfully built …` and `Successfully tagged …`.
//! With `q`, all of that is held back and only the image ID is sent, or, on failure, what was
//! held back and the error. A failure before the first message is an HTTP error status;
//! after it, an `errorDetail` message. A client that goes away, or `/build/cancel` with the
//! request's `buildid`, cancels the solve in `buildkitd`.

use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use hafen_buildkit::control::{StatusRequest, StatusResponse};
use hafen_buildkit::session::{LocalSession, identity};
use hyper::body::Bytes;
use hyper::header::{self, HeaderValue};
use hyper::{Response, StatusCode};
use prost::Message as _;
use serde_json::json;
use tokio::sync::mpsc;

use super::Builder;
use super::exporter;
use super::options::{BuildOptions, OptionsError, Output};
use super::progress::PlainProgress;
use crate::images::{JsonMessage, Upload};
use crate::query::Query;
use crate::version::ApiVersion;
use crate::{ApiRequest, ApiResponse, body, error_response};

/// Messages buffered for a client that reads slowly.
const BUFFER: usize = 64;

/// Status updates buffered between the status stream and the output.
const STATUS_BUFFER: usize = 64;

/// How long the last status updates may take to arrive after the solve ended.
const STATUS_DRAIN: Duration = Duration::from_secs(5);

/// Name of the daemon's own sessions in `buildkitd`.
const SESSION_NAME: &str = "hafen-build";

/// `remote` value for a context that the client's session serves.
const CLIENT_SESSION: &str = "client-session";

/// What the build task hands to the response.
#[derive(Debug)]
enum Item {
    Line(Bytes),
    /// A failure before anything was sent: an HTTP error status.
    Fail(StatusCode, String),
}

/// Why a build failed.
#[derive(Debug)]
struct Failure {
    status: StatusCode,
    message: String,
}

impl Failure {
    fn internal(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: message.into(),
        }
    }
}

impl From<OptionsError> for Failure {
    fn from(error: OptionsError) -> Self {
        match error {
            OptionsError::Invalid(message) => Self {
                status: StatusCode::BAD_REQUEST,
                message,
            },
            OptionsError::Other(message) => Self::internal(message),
        }
    }
}

pub(super) async fn handle(
    builder: Arc<Builder>,
    request: &ApiRequest,
    query: &Query,
    version: ApiVersion,
) -> ApiResponse {
    let options = match BuildOptions::parse(query, version) {
        Ok(options) => options,
        Err(error) => {
            let failure = Failure::from(error);
            return error_response(failure.status, failure.message);
        }
    };
    let upload = request.upload.as_ref().and_then(Upload::take);
    let (sender, mut receiver) = mpsc::channel(BUFFER);
    tokio::spawn(run(builder, options, upload, sender));
    let first = match receiver.recv().await {
        Some(Item::Fail(status, message)) => return error_response(status, message),
        Some(Item::Line(line)) => Some(line),
        None => None,
    };
    let (body_sender, response_body) = body::stream(BUFFER);
    tokio::spawn(async move {
        if let Some(first) = first
            && body_sender.send(first).await.is_err()
        {
            return;
        }
        loop {
            let line = tokio::select! {
                item = receiver.recv() => match item {
                    Some(Item::Line(line)) => line,
                    Some(Item::Fail(_, message)) => {
                        Bytes::from(JsonMessage::error(message).to_line())
                    }
                    None => return,
                },
                // The client is gone: dropping the receiver cancels the build.
                () = body_sender.closed() => return,
            };
            if body_sender.send(line).await.is_err() {
                return;
            }
        }
    });
    let mut response = Response::new(response_body);
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}

/// Runs the build and writes its messages until it ends, the client goes away or the build is
/// cancelled.
async fn run(
    builder: Arc<Builder>,
    options: BuildOptions,
    upload: Option<crate::images::Archive>,
    sender: mpsc::Sender<Item>,
) {
    let gone = sender.clone();
    let mut out = Writer::new(sender, &options);
    let job = builder.register(&options.build_id);
    let (serial, cancelled) = match job {
        Some((serial, receiver)) => (Some(serial), Some(receiver)),
        None => (None, None),
    };
    let cancelled = async move {
        // A dropped sender (a later build took the ID over) is no cancellation.
        let fired = match cancelled {
            Some(receiver) => receiver.await.is_ok(),
            None => false,
        };
        if !fired {
            std::future::pending::<()>().await;
        }
    };
    let result = tokio::select! {
        result = solve(&builder, &options, upload, &mut out) => result,
        () = gone.closed() => {
            tracing::debug!("build cancelled: the client went away");
            if let Some(serial) = serial {
                builder.unregister(&options.build_id, serial);
            }
            return;
        }
        () = cancelled => {
            tracing::debug!(build = %options.build_id, "build cancelled");
            Err(Failure::internal("context canceled"))
        }
    };
    if let Some(serial) = serial {
        builder.unregister(&options.build_id, serial);
    }
    match result {
        Ok(image) => out.finish(image.as_deref(), &options).await,
        Err(failure) => out.fail(failure).await,
    }
}

/// The solve and its status stream; returns the image ID, if the build exported an image.
async fn solve(
    builder: &Builder,
    options: &BuildOptions,
    upload: Option<crate::images::Archive>,
    out: &mut Writer,
) -> Result<Option<String>, Failure> {
    // Kept until the solve ends: dropping it ends the session.
    let local;
    let (session, context) = if options.remote == CLIENT_SESSION {
        (options.session.clone(), None)
    } else if options.remote == "upload-request" {
        return Err(Failure::internal(
            "remote context \"upload-request\" is not supported: send the context with the \
             build request",
        ));
    } else {
        local = LocalSession::open(&builder.buildkit, SESSION_NAME)
            .await
            .map_err(|status| {
                Failure::internal(format!("cannot reach BuildKit: {}", status.message()))
            })?;
        if !options.session.is_empty() {
            tracing::debug!(
                session = %options.session,
                "the build's context comes with the request; its session is not used"
            );
        }
        let context = if options.remote.is_empty() {
            let body = upload.ok_or_else(|| Failure::internal("the build has no context"))?;
            local.add_upload(body)
        } else {
            options.remote.clone()
        };
        (local.id().to_owned(), Some(context))
    };
    let reference = identity();
    let mut request = options.solve(reference.clone(), session, context)?;
    options.classic_created(&mut request, std::time::SystemTime::now());

    let mut control = builder.buildkit.control();
    let mut status_client = control.clone();
    let (status_sender, mut statuses) = mpsc::channel::<StatusResponse>(STATUS_BUFFER);
    let status_task = tokio::spawn(async move {
        let request = StatusRequest { r#ref: reference };
        let Ok(response) = status_client.status(request).await else {
            return;
        };
        let mut stream = response.into_inner();
        while let Ok(Some(update)) = stream.message().await {
            if status_sender.send(update).await.is_err() {
                return;
            }
        }
    });
    let _status_task = AbortOnDrop(status_task);

    let solve = control.solve(request);
    let mut solve = std::pin::pin!(solve);
    let result = loop {
        tokio::select! {
            result = &mut solve => break result,
            Some(update) = statuses.recv() => out.status(&update).await,
        }
    };
    let _ = tokio::time::timeout(STATUS_DRAIN, async {
        while let Some(update) = statuses.recv().await {
            out.status(&update).await;
        }
    })
    .await;

    let response = result
        .map_err(|status| Failure::internal(status.message()))?
        .into_inner();
    if !options.exports_image() {
        return Ok(None);
    }
    let Some(id) = exporter::image_id(&response.exporter_response) else {
        return Err(Failure::internal("missing image id"));
    };
    exporter::publish(&builder.events, &response.exporter_response);
    Ok(Some(id.to_owned()))
}

/// Aborts a task when dropped (the status stream must not outlive a cancelled build).
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The messages of one build, in the shape its client asked for.
struct Writer {
    sender: mpsc::Sender<Item>,
    output: Output,
    quiet: bool,
    /// What `q` holds back.
    held: Vec<Bytes>,
    sent: bool,
    plain: PlainProgress,
}

impl Writer {
    fn new(sender: mpsc::Sender<Item>, options: &BuildOptions) -> Self {
        Self {
            sender,
            output: options.output(),
            quiet: options.quiet,
            held: Vec::new(),
            sent: false,
            plain: PlainProgress::default(),
        }
    }

    /// A message of the build's output (held back with `q`).
    async fn write(&mut self, line: Vec<u8>) {
        let line = Bytes::from(line);
        if self.quiet {
            self.held.push(line);
        } else {
            self.send(line).await;
        }
    }

    async fn send(&mut self, line: Bytes) {
        self.sent = true;
        let _ = self.sender.send(Item::Line(line)).await;
    }

    async fn status(&mut self, update: &StatusResponse) {
        match self.output {
            Output::Buildkit => {
                let trace = STANDARD.encode(update.encode_to_vec());
                self.write(aux_line(Some("moby.buildkit.trace"), &json!(trace)))
                    .await;
            }
            Output::Classic => {
                let text = self.plain.render(update);
                if !text.is_empty() {
                    self.write(stream_line(text)).await;
                }
            }
        }
    }

    async fn finish(mut self, image: Option<&str>, options: &BuildOptions) {
        if let Some(id) = image {
            match self.output {
                Output::Buildkit => {
                    self.write(aux_line(Some("moby.image.id"), &json!({"ID": id})))
                        .await;
                }
                Output::Classic => {
                    self.write(aux_line(None, &json!({"ID": id}))).await;
                    let short: String = id
                        .strip_prefix("sha256:")
                        .unwrap_or(id)
                        .chars()
                        .take(12)
                        .collect();
                    self.write(stream_line(format!("Successfully built {short}\n")))
                        .await;
                    for tag in &options.tags {
                        let line = format!("Successfully tagged {}\n", tag.familiar());
                        self.write(stream_line(line)).await;
                    }
                }
            }
        }
        if self.quiet {
            let line = stream_line(format!("{}\n", image.unwrap_or_default()));
            self.send(Bytes::from(line)).await;
        }
    }

    async fn fail(mut self, failure: Failure) {
        if self.quiet {
            for line in std::mem::take(&mut self.held) {
                self.send(line).await;
            }
        }
        if self.sent {
            let line = JsonMessage::error(failure.message).to_line();
            self.send(Bytes::from(line)).await;
        } else {
            let _ = self
                .sender
                .send(Item::Fail(failure.status, failure.message))
                .await;
        }
    }
}

/// `{"stream": text}` with Moby's line ending.
fn stream_line(text: String) -> Vec<u8> {
    JsonMessage {
        stream: text,
        ..JsonMessage::default()
    }
    .to_line()
}

/// An auxiliary message (`streamformatter.AuxFormatter`): `{"id": id, "aux": aux}`.
fn aux_line(id: Option<&str>, aux: &serde_json::Value) -> Vec<u8> {
    let message = match id {
        Some(id) => json!({"id": id, "aux": aux}),
        None => json!({"aux": aux}),
    };
    let mut line = message.to_string().into_bytes();
    line.extend_from_slice(b"\r\n");
    line
}

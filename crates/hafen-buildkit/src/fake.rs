//! A fake `buildkitd` for tests (feature `fake`): the `Control` service on in-memory
//! connections, with sessions that work like `BuildKit`'s (the fake calls back into them over the
//! session's connection) and solves that download an uploaded context through the session, as
//! `BuildKit`'s HTTP source does for `http://buildkit-session/<id>`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use hyper_util::rt::TokioIo;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::UnixStream;
use tokio::sync::{Notify, mpsc};
use tokio_stream::wrappers::ReceiverStream;
use tonic::codegen::BoxStream;
use tonic::transport::{Channel, Endpoint, Uri};
use tonic::{Request, Response, Status, Streaming};

use crate::Buildkit;
use crate::control::control_server::{Control, ControlServer};
use crate::control::{
    BytesMessage, InfoRequest, InfoResponse, ListWorkersRequest, ListWorkersResponse, PruneRequest,
    SolveRequest, SolveResponse, StatusRequest, StatusResponse, UsageRecord,
};
use crate::health::HealthCheckRequest;
use crate::health::health_client::HealthClient;
use crate::types::BuildkitVersion;
use crate::upload;
use crate::upload::upload_client::UploadClient;

/// How long a solve waits for its session to appear.
const SESSION_WAIT: Duration = Duration::from_secs(5);

/// What one solve the fake received, and what it did with it.
#[derive(Debug, Clone, Default)]
pub struct RecordedSolve {
    pub request: SolveRequest,
    /// The context it downloaded through the session, if the request named an upload.
    pub context: Option<Vec<u8>>,
    /// The session's health check answered `SERVING`.
    pub session_healthy: bool,
}

/// How solves end.
#[derive(Debug, Clone)]
pub enum Outcome {
    /// Success with this exporter response.
    Succeed(HashMap<String, String>),
    /// Failure with this message (`Unknown`, as `BuildKit` reports build errors).
    Fail(String),
    /// Never: the solve runs until the client cancels it.
    Hang,
}

#[derive(Debug)]
struct State {
    solves: Mutex<Vec<RecordedSolve>>,
    outcome: Mutex<Outcome>,
    statuses: Mutex<Vec<StatusResponse>>,
    prune: Mutex<Vec<UsageRecord>>,
    prunes: Mutex<Vec<PruneRequest>>,
    sessions: Mutex<HashMap<String, Session>>,
    session_added: Notify,
    finished: Mutex<Vec<String>>,
    finished_changed: Notify,
    cancelled: Mutex<usize>,
    connections: Mutex<usize>,
}

/// A session the fake knows: its metadata and a channel to call into it.
#[derive(Debug, Clone)]
struct Session {
    metadata: HashMap<String, Vec<String>>,
    channel: Channel,
}

/// The fake. Cheap to clone; clones share the state.
#[derive(Debug, Clone)]
pub struct FakeBuildkit {
    state: Arc<State>,
}

impl Default for FakeBuildkit {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeBuildkit {
    /// A fake whose solves succeed with an empty exporter response.
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Arc::new(State {
                solves: Mutex::default(),
                outcome: Mutex::new(Outcome::Succeed(HashMap::new())),
                statuses: Mutex::default(),
                prune: Mutex::default(),
                prunes: Mutex::default(),
                sessions: Mutex::default(),
                session_added: Notify::new(),
                finished: Mutex::default(),
                finished_changed: Notify::new(),
                cancelled: Mutex::new(0),
                connections: Mutex::new(0),
            }),
        }
    }

    /// A [`Buildkit`] connected to this fake: each dial is a new in-memory connection.
    #[must_use]
    pub fn buildkit(&self) -> Buildkit {
        let fake = self.clone();
        Buildkit::lazy(move || {
            let fake = fake.clone();
            async move { fake.connection() }
        })
    }

    /// One connection to the fake, served on a task of its own.
    pub fn connection(&self) -> std::io::Result<UnixStream> {
        let (near, far) = UnixStream::pair()?;
        *lock(&self.state.connections) += 1;
        let routes = tonic::service::Routes::new(ControlServer::new(self.clone()));
        tokio::spawn(crate::session::serve(far, routes));
        Ok(near)
    }

    /// How solves end from now on.
    pub fn set_outcome(&self, outcome: Outcome) {
        *lock(&self.state.outcome) = outcome;
    }

    /// What `Status` sends for every build.
    pub fn set_statuses(&self, statuses: Vec<StatusResponse>) {
        *lock(&self.state.statuses) = statuses;
    }

    /// What `Prune` reports as removed.
    pub fn set_prune(&self, records: Vec<UsageRecord>) {
        *lock(&self.state.prune) = records;
    }

    /// The solves received so far.
    #[must_use]
    pub fn solves(&self) -> Vec<RecordedSolve> {
        lock(&self.state.solves).clone()
    }

    /// The prune requests received so far.
    #[must_use]
    pub fn prunes(&self) -> Vec<PruneRequest> {
        lock(&self.state.prunes).clone()
    }

    /// Solves whose client went away before they ended.
    #[must_use]
    pub fn cancelled(&self) -> usize {
        *lock(&self.state.cancelled)
    }

    /// Connections opened to the fake.
    #[must_use]
    pub fn connections(&self) -> usize {
        *lock(&self.state.connections)
    }

    /// The metadata of the session `id`, once it is open.
    pub async fn session_metadata(&self, id: &str) -> Option<HashMap<String, Vec<String>>> {
        self.session(id).await.map(|session| session.metadata)
    }

    /// Calls the health service of session `id` (as `BuildKit`'s health monitor does).
    pub async fn check_session(&self, id: &str) -> bool {
        let Some(session) = self.session(id).await else {
            return false;
        };
        health(&session.channel).await
    }

    async fn session(&self, id: &str) -> Option<Session> {
        let wait = async {
            loop {
                let added = self.state.session_added.notified();
                if let Some(session) = lock(&self.state.sessions).get(id) {
                    return session.clone();
                }
                added.await;
            }
        };
        tokio::time::timeout(SESSION_WAIT, wait).await.ok()
    }

    fn finish(&self, reference: &str) {
        lock(&self.state.finished).push(reference.to_owned());
        self.state.finished_changed.notify_waiters();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

async fn health(channel: &Channel) -> bool {
    HealthClient::new(channel.clone())
        .check(HealthCheckRequest::default())
        .await
        .is_ok_and(|response| response.into_inner().status == 1)
}

/// Counts a solve as cancelled unless it was disarmed (it ended on its own).
struct CancelGuard {
    state: Arc<State>,
    armed: bool,
}

impl Drop for CancelGuard {
    fn drop(&mut self) {
        if self.armed {
            *lock(&self.state.cancelled) += 1;
        }
    }
}

#[tonic::async_trait]
impl Control for FakeBuildkit {
    async fn info(&self, _: Request<InfoRequest>) -> Result<Response<InfoResponse>, Status> {
        Ok(Response::new(InfoResponse {
            buildkit_version: Some(BuildkitVersion {
                package: "github.com/moby/buildkit".into(),
                version: "v0.35.2-fake".into(),
                ..BuildkitVersion::default()
            }),
        }))
    }

    async fn list_workers(
        &self,
        _: Request<ListWorkersRequest>,
    ) -> Result<Response<ListWorkersResponse>, Status> {
        Ok(Response::new(ListWorkersResponse::default()))
    }

    async fn solve(
        &self,
        request: Request<SolveRequest>,
    ) -> Result<Response<SolveResponse>, Status> {
        let mut guard = CancelGuard {
            state: Arc::clone(&self.state),
            armed: true,
        };
        let request = request.into_inner();
        let mut recorded = RecordedSolve {
            request: request.clone(),
            ..RecordedSolve::default()
        };
        if !request.session.is_empty() {
            let session = self
                .session(&request.session)
                .await
                .ok_or_else(|| Status::unavailable("no active session"))?;
            recorded.session_healthy = health(&session.channel).await;
            if let Some(url) = request.frontend_attrs.get("context")
                && let Some(path) = url.strip_prefix("http://buildkit-session")
            {
                recorded.context = Some(download(&session.channel, path).await?);
            }
        }
        lock(&self.state.solves).push(recorded);
        let outcome = lock(&self.state.outcome).clone();
        let result = match outcome {
            Outcome::Succeed(response) => Ok(Response::new(SolveResponse {
                exporter_response: response,
            })),
            Outcome::Fail(message) => Err(Status::unknown(message)),
            Outcome::Hang => std::future::pending().await,
        };
        guard.armed = false;
        self.finish(&request.r#ref);
        result
    }

    async fn status(
        &self,
        request: Request<StatusRequest>,
    ) -> Result<Response<BoxStream<StatusResponse>>, Status> {
        let reference = request.into_inner().r#ref;
        let statuses = lock(&self.state.statuses).clone();
        let (sender, receiver) = mpsc::channel(statuses.len().max(1));
        let fake = self.clone();
        tokio::spawn(async move {
            for status in statuses {
                if sender.send(Ok(status)).await.is_err() {
                    return;
                }
            }
            // The stream ends with the build, as BuildKit's does.
            loop {
                let changed = fake.state.finished_changed.notified();
                if lock(&fake.state.finished).contains(&reference) {
                    return;
                }
                tokio::select! {
                    () = changed => {}
                    () = sender.closed() => return,
                }
            }
        });
        Ok(Response::new(Box::pin(ReceiverStream::new(receiver))))
    }

    async fn prune(
        &self,
        request: Request<PruneRequest>,
    ) -> Result<Response<BoxStream<UsageRecord>>, Status> {
        lock(&self.state.prunes).push(request.into_inner());
        let records: Vec<_> = lock(&self.state.prune).iter().cloned().map(Ok).collect();
        Ok(Response::new(Box::pin(tokio_stream::iter(records))))
    }

    async fn session(
        &self,
        request: Request<Streaming<BytesMessage>>,
    ) -> Result<Response<BoxStream<BytesMessage>>, Status> {
        let mut metadata: HashMap<String, Vec<String>> = HashMap::new();
        for entry in request.metadata().iter() {
            if let tonic::metadata::KeyAndValueRef::Ascii(key, value) = entry
                && let Ok(value) = value.to_str()
            {
                metadata
                    .entry(key.as_str().to_owned())
                    .or_default()
                    .push(value.to_owned());
            }
        }
        let id = metadata
            .get("x-docker-expose-session-uuid")
            .and_then(|ids| ids.first())
            .cloned()
            .ok_or_else(|| Status::invalid_argument("no session id"))?;
        let mut inbound = request.into_inner();
        let (near, far) = tokio::io::duplex(64 << 10);
        let (outbound, receiver) = mpsc::channel(16);
        // Copy the stream's bytes into the connection and back, as BuildKit's `grpchijack`.
        let (mut reader, mut writer) = tokio::io::split(near);
        tokio::spawn(async move {
            while let Ok(Some(message)) = inbound.message().await {
                if writer.write_all(&message.data).await.is_err() {
                    break;
                }
            }
            let _ = writer.shutdown().await;
        });
        tokio::spawn(async move {
            let mut buf = vec![0; 32 << 10];
            loop {
                match reader.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let message = BytesMessage {
                            data: buf[..n].to_vec(),
                        };
                        if outbound.send(Ok(message)).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });
        // BuildKit is the HTTP/2 client on a session's connection.
        let far = Arc::new(Mutex::new(Some(far)));
        let channel = Endpoint::from_static("http://session")
            .connect_with_connector(tower::service_fn(move |_: Uri| {
                let far = lock(&far).take();
                async move {
                    far.map(TokioIo::new)
                        .ok_or_else(|| std::io::Error::other("only one connection"))
                }
            }))
            .await
            .map_err(|error| Status::unavailable(format!("session connection: {error}")))?;
        lock(&self.state.sessions).insert(id, Session { metadata, channel });
        self.state.session_added.notify_waiters();
        Ok(Response::new(Box::pin(ReceiverStream::new(receiver))))
    }
}

/// Downloads an upload of the session, as `BuildKit`'s HTTP source does.
async fn download(channel: &Channel, path: &str) -> Result<Vec<u8>, Status> {
    let mut request = Request::new(tokio_stream::empty::<upload::BytesMessage>());
    let value = path
        .parse()
        .map_err(|_| Status::invalid_argument("invalid upload path"))?;
    request.metadata_mut().insert("urlpath", value);
    request.metadata_mut().insert(
        "urlhost",
        "buildkit-session".parse().expect("valid metadata"),
    );
    let mut stream = UploadClient::new(channel.clone())
        .pull(request)
        .await?
        .into_inner();
    let mut data = Vec::new();
    while let Some(message) = stream.message().await? {
        data.extend_from_slice(&message.data);
    }
    Ok(data)
}

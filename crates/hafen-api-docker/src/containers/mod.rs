//! Containers with Docker's semantics: IDs and names, the state machine, stop timeouts, waiting,
//! conflicts and their error messages. The processes themselves run in a
//! [`ContainerRuntime`](runtime::ContainerRuntime).
//!
//! State is kept in memory (persistence: #45). Every lifecycle operation on one container holds
//! its operation lock, so `start`, `stop`, `restart` and `rm` never interleave; `kill` and the
//! exit monitor do not take it, so a stop waiting for an exit can be cut short and still sees the
//! exit.
//!
//! Standard streams ([`stdio`]): every run's output goes to the container's log ([`logs`],
//! Docker's `json-file` on the host) and to attached clients; `docker exec` instances ([`exec`])
//! live here too, until their container is removed.

pub mod config;
pub mod detach;
pub mod exec;
#[cfg(test)]
pub(crate) mod fake;
pub mod logs;
pub mod names;
pub mod runtime;
pub mod seccomp;
pub mod security;
pub mod signal;
pub mod spec;
pub mod stdio;
pub mod user;
mod views;

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use serde_json::Value;
use tokio::sync::{mpsc, watch};

use self::config::{Command, Config, CreateBody, HostConfig};
use self::exec::{Exec, ExecConfig, ExecState};
use self::logs::{Driver, LogConfig};
use self::runtime::{
    ContainerRuntime, CreateRequest, ExecProcess, Output, ProcessIo, RuntimeError, Stdio,
};
use self::stdio::{LogState, Streams};
use crate::query::{Filters, Query};

/// Stop timeout when neither the request nor the container sets one (Moby's default).
const DEFAULT_STOP_TIMEOUT: i64 = 10;

/// How long to wait for an exit after `SIGKILL` before giving up.
const KILL_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the exit monitor waits for the output of an exited process to end (Moby waits as
/// long). Output normally ends with the process; a process that passed its stdout on to one that
/// outlives the container's init would hold up the exit forever otherwise.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// A failed container operation, with the HTTP status Moby answers it with.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("No such container: {0}")]
    NoSuchContainer(String),
    #[error("No such image: {0}")]
    NoSuchImage(String),
    #[error("No such exec instance: {0}")]
    NoSuchExec(String),
    /// `409 Conflict`.
    #[error("{0}")]
    Conflict(String),
    /// `400 Bad Request`.
    #[error("{0}")]
    InvalidParameter(String),
    /// `304 Not Modified`: already in the requested state.
    #[error("container already in the requested state")]
    NotModified,
    /// `501 Not Implemented`.
    #[error("{0}")]
    NotImplemented(String),
    /// `500 Internal Server Error`.
    #[error("{0}")]
    Internal(String),
}

impl From<RuntimeError> for Error {
    fn from(error: RuntimeError) -> Self {
        Self::Internal(error.to_string())
    }
}

fn internal(error: &std::io::Error) -> Error {
    Error::Internal(error.to_string())
}

/// Lifecycle state, as `State.Status` names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Created,
    Running,
    Removing,
    Exited,
    Dead,
}

impl Status {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Running => "running",
            Self::Removing => "removing",
            Self::Exited => "exited",
            Self::Dead => "dead",
        }
    }
}

/// The changing part of a container, published to waiters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct State {
    status: Status,
    pid: u32,
    exit_code: i64,
    /// Why the last start failed or the process was lost; empty otherwise.
    error: String,
    oom_killed: bool,
    started_at: Option<SystemTime>,
    finished_at: Option<SystemTime>,
    /// Number of exits so far, for `condition=next-exit`.
    exits: u64,
    /// Removed from the daemon, for `condition=removed`.
    removed: bool,
}

impl State {
    fn new() -> Self {
        Self {
            status: Status::Created,
            pid: 0,
            exit_code: 0,
            error: String::new(),
            oom_killed: false,
            started_at: None,
            finished_at: None,
            exits: 0,
            removed: false,
        }
    }

    fn running(&self) -> bool {
        self.status == Status::Running
    }
}

/// The fixed part of a container (its configuration can change only through `rename`/`update`,
/// which are not served yet).
#[derive(Debug, Clone)]
pub(crate) struct Record {
    id: String,
    /// With the leading `/`, as Docker reports names.
    name: String,
    created: SystemTime,
    command: Command,
    config: Config,
    host_config: HostConfig,
    image_id: String,
    log_config: LogConfig,
    /// The `json-file` log; `None` with the `none` driver.
    log_path: Option<PathBuf>,
}

#[derive(Debug)]
pub(crate) struct Container {
    record: Record,
    state: watch::Sender<State>,
    /// Serializes lifecycle operations.
    ops: tokio::sync::Mutex<()>,
    pub(crate) streams: Arc<Streams>,
}

impl Container {
    fn id(&self) -> &str {
        &self.record.id
    }

    fn state(&self) -> State {
        self.state.borrow().clone()
    }

    /// Waits until `done` holds for the state, at most `timeout` (`None`: no limit). Returns
    /// whether it held.
    async fn wait_until(&self, timeout: Option<Duration>, done: impl Fn(&State) -> bool) -> bool {
        let mut receiver = self.state.subscribe();
        let wait = receiver.wait_for(|state| done(state));
        match timeout {
            // The sender lives as long as `self`, so the wait cannot fail.
            None => wait.await.is_ok(),
            Some(timeout) => matches!(tokio::time::timeout(timeout, wait).await, Ok(Ok(_))),
        }
    }
}

/// Wait conditions of `POST /containers/{id}/wait`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitCondition {
    NotRunning,
    NextExit,
    Removed,
}

impl WaitCondition {
    /// Parses the `condition` parameter; empty means `not-running`.
    pub fn parse(raw: Option<&str>) -> Result<Self, Error> {
        match raw.unwrap_or_default() {
            "" | "not-running" => Ok(Self::NotRunning),
            "next-exit" => Ok(Self::NextExit),
            "removed" => Ok(Self::Removed),
            other => Err(Error::InvalidParameter(format!(
                "invalid condition: \"{other}\""
            ))),
        }
    }
}

/// What a wait returns: the exit code and, if the container failed, why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitResult {
    pub status_code: i64,
    pub error: Option<String>,
}

/// Counts for `GET /info`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub total: u64,
    pub running: u64,
    pub stopped: u64,
}

#[derive(Debug, Default)]
struct Index {
    by_id: HashMap<String, Arc<Container>>,
    /// Name (with `/`) → ID; a name is reserved here before its container exists.
    names: HashMap<String, String>,
}

/// All containers of the daemon.
#[derive(Debug)]
pub struct Containers<R> {
    runtime: Arc<R>,
    index: Mutex<Index>,
    /// Exec instances by ID.
    execs: Mutex<HashMap<String, Arc<Exec>>>,
    /// Per-container directories (logs) live in here.
    dir: PathBuf,
}

/// What [`Containers::attach`] connects.
#[derive(Debug)]
pub struct Attachment {
    pub tty: bool,
    /// The log so far (`logs=1`), oldest first.
    pub replay: Vec<logs::Entry>,
    /// Live output (`stream=1`).
    pub output: Option<mpsc::Receiver<Output>>,
    /// Where the client's input goes (`stdin=1` on a container with `OpenStdin`).
    pub stdin: Option<Arc<Streams>>,
    /// Close the container's stdin when the client's input ends (`StdinOnce`).
    pub stdin_once: bool,
}

/// What [`Containers::logs`] reads.
#[derive(Debug)]
pub struct LogSource {
    pub tty: bool,
    pub path: PathBuf,
    pub max_file: usize,
    /// Subscribed before anything is read, so nothing logged later is missed.
    pub state: watch::Receiver<LogState>,
}

/// A started exec instance's streams.
#[derive(Debug)]
pub struct ExecStarted {
    pub io: ProcessIo,
}

impl<R: ContainerRuntime> Containers<R> {
    /// Containers whose directories (logs) live in `dir`.
    #[must_use]
    pub fn new(runtime: R, dir: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            runtime: Arc::new(runtime),
            index: Mutex::new(Index::default()),
            execs: Mutex::new(HashMap::new()),
            dir,
        })
    }

    /// Puts the per-container directories into `dir` from now on.
    pub(crate) fn set_dir(&mut self, dir: PathBuf) {
        self.dir = dir;
    }

    fn execs(&self) -> MutexGuard<'_, HashMap<String, Arc<Exec>>> {
        self.execs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn index(&self) -> MutexGuard<'_, Index> {
        // A panic while holding the lock leaves the maps consistent (single inserts/removes).
        self.index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Finds a container as Moby does: full ID, then name (with or without `/`), then a unique
    /// ID prefix.
    pub(crate) fn get(&self, reference: &str) -> Result<Arc<Container>, Error> {
        let not_found = || Error::NoSuchContainer(reference.to_owned());
        if reference.is_empty() {
            return Err(not_found());
        }
        let index = self.index();
        if let Some(container) = index.by_id.get(reference) {
            return Ok(Arc::clone(container));
        }
        let name = if reference.starts_with('/') {
            reference.to_owned()
        } else {
            format!("/{reference}")
        };
        if let Some(container) = index.names.get(&name).and_then(|id| index.by_id.get(id)) {
            return Ok(Arc::clone(container));
        }
        let mut matches = index
            .by_id
            .iter()
            .filter(|(id, _)| id.starts_with(reference));
        match (matches.next(), matches.next()) {
            (Some((_, container)), None) => Ok(Arc::clone(container)),
            (Some(_), Some(_)) => Err(Error::InvalidParameter(format!(
                "multiple IDs found with provided prefix: {reference}"
            ))),
            (None, _) => Err(not_found()),
        }
    }

    fn all(&self) -> Vec<Arc<Container>> {
        self.index().by_id.values().cloned().collect()
    }

    /// Container counts by state.
    #[must_use]
    pub fn counts(&self) -> Counts {
        let all = self.all();
        let running = all.iter().filter(|c| c.state.borrow().running()).count();
        let count = |n: usize| u64::try_from(n).unwrap_or(u64::MAX);
        Counts {
            total: count(all.len()),
            running: count(running),
            stopped: count(all.len() - running),
        }
    }

    /// Reserves `name` (or a generated one) for `id`.
    fn reserve_name(&self, name: Option<String>, id: &str) -> Result<String, Error> {
        let mut index = self.index();
        if let Some(name) = name {
            if let Some(owner) = index.names.get(&name) {
                return Err(Error::Conflict(format!(
                    "Conflict. The container name \"{name}\" is already in use by container \
                     \"{owner}\". You have to remove (or rename) that container to be able to \
                     reuse that name."
                )));
            }
            index.names.insert(name.clone(), id.to_owned());
            return Ok(name);
        }
        for retry in 0.. {
            let name = format!("/{}", names::random_name(retry).map_err(|e| internal(&e))?);
            if !index.names.contains_key(&name) {
                index.names.insert(name.clone(), id.to_owned());
                return Ok(name);
            }
        }
        unreachable!("the retry loop only ends with a free name")
    }

    /// `POST /containers/create`: returns the new ID and warnings for the client. `kernel` is
    /// the guest kernel's release, if known (seccomp rules can depend on it).
    pub async fn create(
        &self,
        name: Option<&str>,
        body: CreateBody,
        kernel: Option<&str>,
    ) -> Result<(String, Vec<String>), Error> {
        let CreateBody {
            mut config,
            mut host_config,
            networking_config: _,
        } = body;
        let invalid = |error: config::ConfigError| Error::InvalidParameter(error.to_string());
        host_config.validate_and_default().map_err(invalid)?;
        let (log_config, log_warning) =
            LogConfig::resolve(&mut host_config.extra).map_err(Error::InvalidParameter)?;
        let name = match name.filter(|name| !name.is_empty()) {
            None => None,
            Some(raw) => {
                let bare = raw.strip_prefix('/').unwrap_or(raw);
                if !names::is_valid_name(bare) {
                    return Err(Error::InvalidParameter(format!(
                        "Invalid container name ({raw}), only [a-zA-Z0-9][a-zA-Z0-9_.-] are allowed"
                    )));
                }
                Some(format!("/{bare}"))
            }
        };
        if !host_config.binds.is_empty() || !host_config.mounts.is_empty() {
            return Err(Error::InvalidParameter(
                "bind mounts and volumes are not supported by Hafen yet".to_owned(),
            ));
        }
        if config.image.is_empty() {
            return Err(Error::InvalidParameter(
                "config.Image cannot be empty".to_owned(),
            ));
        }

        let image = self
            .runtime
            .image(&config.image)
            .await?
            .ok_or_else(|| Error::NoSuchImage(familiar_reference(&config.image)))?;
        let command = config.merge_image(&image.config).map_err(invalid)?;
        let id = names::random_id().map_err(|e| internal(&e))?;
        if config.hostname.is_empty() {
            config.hostname = id[..names::SHORT_ID_LEN].to_owned();
        }
        let mut warnings = warnings(&host_config);
        warnings.extend(log_warning);
        let spec = spec::build(&spec::SpecInput {
            id: &id,
            config: &config,
            host_config: &host_config,
            path: &command.path,
            args: &command.args,
            kernel,
        })
        .map_err(|error| Error::InvalidParameter(error.to_string()))?;
        let name = self.reserve_name(name, &id)?;
        let log_path = match self.prepare_logs(&id, log_config) {
            Ok(path) => path,
            Err(error) => {
                self.index().names.remove(&name);
                return Err(Error::Internal(format!(
                    "cannot create the container's log: {error}"
                )));
            }
        };

        let request = CreateRequest {
            id: id.clone(),
            image_reference: config.image.clone(),
            image: image.clone(),
            spec,
            labels: config.labels.clone(),
        };
        if let Err(error) = self.runtime.create(request).await {
            self.index().names.remove(&name);
            logs::remove(&self.dir.join(&id));
            return Err(error.into());
        }
        let streams = Streams::new(log_path.clone().map(|path| (path, log_config)));

        let container = Arc::new(Container {
            record: Record {
                id: id.clone(),
                name,
                created: SystemTime::now(),
                command,
                config,
                host_config,
                image_id: image.id,
                log_config,
                log_path,
            },
            state: watch::Sender::new(State::new()),
            ops: tokio::sync::Mutex::new(()),
            streams,
        });
        self.index().by_id.insert(id.clone(), container);
        tracing::info!(container = %id, "created");
        Ok((id, warnings))
    }

    /// `POST /containers/{id}/start`.
    pub async fn start(self: &Arc<Self>, reference: &str) -> Result<(), Error> {
        let container = self.get(reference)?;
        let _ops = container.ops.lock().await;
        let state = container.state();
        if state.removed {
            return Err(Error::NoSuchContainer(reference.to_owned()));
        }
        match state.status {
            Status::Running => Err(Error::NotModified),
            Status::Removing | Status::Dead => Err(Error::Conflict(
                "container is marked for removal and cannot be started".to_owned(),
            )),
            Status::Created | Status::Exited => self.start_locked(&container).await,
        }
    }

    /// Creates the container's directory and an empty log, so `docker logs` works before it
    /// starts. `None` with the `none` driver.
    fn prepare_logs(&self, id: &str, config: LogConfig) -> std::io::Result<Option<PathBuf>> {
        if config.driver == Driver::None {
            return Ok(None);
        }
        let dir = self.dir.join(id);
        std::fs::create_dir_all(&dir)?;
        let path = logs::log_path(&dir, id);
        std::fs::File::create(&path)?;
        Ok(Some(path))
    }

    /// The process user (`user`, or the container's), resolved from the container's own
    /// `/etc/passwd` and `/etc/group` at every start, as Docker does.
    async fn process_user(
        &self,
        container: &Container,
        user: Option<&str>,
    ) -> Result<user::ProcessUser, String> {
        let files = self
            .runtime
            .read_files(container.id(), &["/etc/passwd", "/etc/group"])
            .await
            .map_err(|error| format!("cannot read the container's users: {error}"))?;
        let text = |index: usize| {
            files
                .get(index)
                .and_then(Option::as_deref)
                .map(String::from_utf8_lossy)
        };
        let group_add: Vec<String> = container
            .record
            .host_config
            .extra
            .get("GroupAdd")
            .and_then(Value::as_array)
            .map_or_else(Vec::new, |groups| {
                groups
                    .iter()
                    .filter_map(|group| group.as_str().map(str::to_owned))
                    .collect()
            });
        user::resolve(
            user.unwrap_or(&container.record.config.user),
            &group_add,
            text(0).as_deref(),
            text(1).as_deref(),
        )
        .map_err(|error| error.to_string())
    }

    /// Starts the task and the exit monitor. The caller holds the operation lock.
    async fn start_locked(self: &Arc<Self>, container: &Arc<Container>) -> Result<(), Error> {
        let config = &container.record.config;
        let stdio = Stdio {
            stdin: config.open_stdin,
            terminal: config.tty,
        };
        let started = match self.process_user(container, None).await {
            Ok(user) => self
                .runtime
                .start(container.id(), &user, stdio)
                .await
                .map_err(|error| error.to_string()),
            Err(message) => Err(message),
        };
        match started {
            Ok(runtime::Started { pid, io }) => {
                let drained = container.streams.begin(io);
                container.state.send_modify(|state| {
                    state.status = Status::Running;
                    state.pid = pid;
                    state.exit_code = 0;
                    state.error.clear();
                    state.oom_killed = false;
                    state.started_at = Some(SystemTime::now());
                });
                tracing::info!(container = %container.id(), pid, "started");
                tokio::spawn(Arc::clone(self).monitor(Arc::clone(container), drained));
                if config.tty
                    && let Some([height, width]) = spec::console_size(&container.record.host_config)
                    && let Err(error) = self
                        .runtime
                        .resize(container.id(), None, width, height)
                        .await
                {
                    tracing::debug!(container = %container.id(), %error, "initial resize failed");
                }
                Ok(())
            }
            Err(message) => {
                // Moby's exit codes for a process that could not be started.
                let code = start_failure_code(&message, 128);
                container.state.send_modify(|state| {
                    state.exit_code = code;
                    state.error.clone_from(&message);
                });
                tracing::warn!(container = %container.id(), %message, "start failed");
                Err(if code == 128 {
                    Error::Internal(message)
                } else {
                    Error::InvalidParameter(message)
                })
            }
        }
    }

    /// Waits for the task started last to exit and its output to be logged, then records the
    /// exit.
    async fn monitor(
        self: Arc<Self>,
        container: Arc<Container>,
        drained: tokio::sync::oneshot::Receiver<()>,
    ) {
        let id = container.id().to_owned();
        let exit = self.runtime.wait(&id).await;
        if tokio::time::timeout(DRAIN_TIMEOUT, drained).await.is_err() {
            tracing::debug!(container = %id, "output still open after the exit");
        }
        if let Err(error) = self.runtime.delete_task(&id).await
            && !matches!(error, RuntimeError::NotFound(_))
        {
            tracing::warn!(container = %id, %error, "could not delete the exited task");
        }
        container.state.send_modify(|state| {
            state.status = Status::Exited;
            state.pid = 0;
            state.exits += 1;
            match &exit {
                Ok(exit) => {
                    state.exit_code = exit.code;
                    state.oom_killed = exit.oom_killed;
                    state.finished_at = Some(exit.at);
                }
                Err(error) => {
                    // The task is gone without an exit status (e.g. the VM stopped).
                    state.exit_code = 255;
                    state.error = error.to_string();
                    state.finished_at = Some(SystemTime::now());
                }
            }
        });
        let code = container.state.borrow().exit_code;
        tracing::info!(container = %id, code, "exited");
        if container.record.host_config.auto_remove {
            let _ops = container.ops.lock().await;
            // A restart may have started it again meanwhile; `rm -f` may have removed it.
            let state = container.state();
            if !state.running()
                && !state.removed
                && let Err(error) = self.remove_locked(&container).await
            {
                tracing::warn!(container = %id, %error, "auto-remove failed");
            }
        }
    }

    /// `POST /containers/{id}/stop`: the stop signal, then `SIGKILL` after `timeout` seconds
    /// (`-1`: wait forever). Defaults come from the container's config.
    pub async fn stop(
        &self,
        reference: &str,
        timeout: Option<i64>,
        signal: Option<&str>,
    ) -> Result<(), Error> {
        let signal = signal.map(parse_signal).transpose()?;
        let container = self.get(reference)?;
        let _ops = container.ops.lock().await;
        if !container.state().running() {
            return Err(Error::NotModified);
        }
        self.stop_locked(&container, timeout, signal).await
    }

    async fn stop_locked(
        &self,
        container: &Container,
        timeout: Option<i64>,
        signal: Option<i32>,
    ) -> Result<(), Error> {
        let config = &container.record.config;
        let signal = match signal {
            Some(signal) => signal,
            None => config
                .stop_signal
                .as_deref()
                .map(parse_signal)
                .transpose()?
                .unwrap_or(signal::SIGTERM),
        };
        let timeout = timeout
            .or(config.stop_timeout)
            .unwrap_or(DEFAULT_STOP_TIMEOUT);
        let grace = u64::try_from(timeout).ok().map(Duration::from_secs);
        let exited = |state: &State| !state.running();

        if signal != signal::SIGKILL {
            self.signal(container, signal).await?;
            if container.wait_until(grace, exited).await {
                return Ok(());
            }
            tracing::info!(container = %container.id(), timeout, "did not stop in time; killing");
        }
        self.signal(container, signal::SIGKILL).await?;
        if container.wait_until(Some(KILL_TIMEOUT), exited).await {
            Ok(())
        } else {
            Err(Error::Internal(format!(
                "cannot stop container: {}: tried to kill container, but did not receive an exit \
                 event",
                container.id()
            )))
        }
    }

    /// Sends `signal`; a task that is gone already is no error (its exit is on the way).
    async fn signal(&self, container: &Container, signal: i32) -> Result<(), Error> {
        match self.runtime.kill(container.id(), signal).await {
            Ok(()) | Err(RuntimeError::NotFound(_)) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    /// `POST /containers/{id}/kill`. For `SIGKILL`, returns once the container has exited.
    pub async fn kill(&self, reference: &str, signal: Option<&str>) -> Result<(), Error> {
        let signal = signal
            .filter(|s| !s.is_empty())
            .map_or(Ok(signal::SIGKILL), parse_signal)?;
        let container = self.get(reference)?;
        let not_running = || {
            Error::Conflict(format!(
                "Cannot kill container: {reference}: Container {} is not running",
                container.id()
            ))
        };
        if !container.state().running() {
            return Err(not_running());
        }
        match self.runtime.kill(container.id(), signal).await {
            Ok(()) => {}
            Err(RuntimeError::NotFound(_)) => return Err(not_running()),
            Err(error) => return Err(error.into()),
        }
        if signal == signal::SIGKILL {
            container
                .wait_until(Some(KILL_TIMEOUT), |state| !state.running())
                .await;
        }
        Ok(())
    }

    /// `POST /containers/{id}/restart`: stop (if running), then start.
    pub async fn restart(
        self: &Arc<Self>,
        reference: &str,
        timeout: Option<i64>,
        signal: Option<&str>,
    ) -> Result<(), Error> {
        let signal = signal.map(parse_signal).transpose()?;
        let container = self.get(reference)?;
        let _ops = container.ops.lock().await;
        let state = container.state();
        if state.removed {
            return Err(Error::NoSuchContainer(reference.to_owned()));
        }
        if matches!(state.status, Status::Removing | Status::Dead) {
            return Err(Error::Conflict(
                "container is marked for removal and cannot be started".to_owned(),
            ));
        }
        if state.running() {
            self.stop_locked(&container, timeout, signal).await?;
        }
        self.start_locked(&container).await
    }

    /// `DELETE /containers/{id}`; `force` kills a running container first.
    pub async fn remove(&self, reference: &str, force: bool) -> Result<(), Error> {
        let container = self.get(reference)?;
        let _ops = container.ops.lock().await;
        let state = container.state();
        if state.removed {
            return Err(Error::NoSuchContainer(reference.to_owned()));
        }
        if state.running() {
            if !force {
                return Err(Error::Conflict(format!(
                    "cannot remove container \"{}\": container is running: stop the container \
                     before removing or force remove",
                    container.record.name
                )));
            }
            self.signal(&container, signal::SIGKILL).await?;
            if !container
                .wait_until(Some(KILL_TIMEOUT), |state| !state.running())
                .await
            {
                return Err(Error::Internal(format!(
                    "could not kill running container {}, cannot remove",
                    container.id()
                )));
            }
        }
        self.remove_locked(&container).await
    }

    async fn remove_locked(&self, container: &Container) -> Result<(), Error> {
        container
            .state
            .send_modify(|state| state.status = Status::Removing);
        match self.runtime.remove(container.id()).await {
            Ok(()) | Err(RuntimeError::NotFound(_)) => {}
            Err(error) => {
                container.state.send_modify(|state| {
                    state.status = Status::Dead;
                    state.error = error.to_string();
                });
                return Err(Error::Internal(format!(
                    "unable to remove filesystem for {}: {error}",
                    container.id()
                )));
            }
        }
        {
            let mut index = self.index();
            index.by_id.remove(container.id());
            index.names.remove(&container.record.name);
        }
        self.execs()
            .retain(|_, exec| exec.container_id != container.id());
        logs::remove(&self.dir.join(container.id()));
        container.state.send_modify(|state| state.removed = true);
        tracing::info!(container = %container.id(), "removed");
        Ok(())
    }

    /// `POST /containers/{id}/wait`: finds the container now and returns a future that resolves
    /// once `condition` holds.
    pub fn wait(
        &self,
        reference: &str,
        condition: WaitCondition,
    ) -> Result<impl Future<Output = WaitResult> + Send + 'static, Error> {
        let container = self.get(reference)?;
        let mut receiver = container.state.subscribe();
        drop(container);
        let exits = receiver.borrow().exits;
        Ok(async move {
            let done = |state: &State| match condition {
                WaitCondition::NotRunning => !state.running() || state.removed,
                WaitCondition::NextExit => state.exits > exits || state.removed,
                WaitCondition::Removed => state.removed,
            };
            let waited = receiver.wait_for(done).await.map(|state| state.clone());
            // On an error the container is gone; its last state is final.
            let state = waited.unwrap_or_else(|_| receiver.borrow().clone());
            WaitResult {
                status_code: state.exit_code,
                error: (!state.error.is_empty()).then_some(state.error),
            }
        })
    }

    /// `GET /containers/{id}/json`.
    pub fn inspect(&self, reference: &str, size: bool) -> Result<Value, Error> {
        let container = self.get(reference)?;
        let mut exec_ids: Vec<String> = self
            .execs()
            .values()
            .filter(|exec| exec.container_id == container.id() && exec.state.borrow().running)
            .map(|exec| exec.id.clone())
            .collect();
        exec_ids.sort();
        Ok(views::inspect(
            &container.record,
            &container.state(),
            &exec_ids,
            size,
            SystemTime::now(),
        ))
    }

    /// `GET /containers/json`.
    pub fn list(&self, query: &Query) -> Result<Vec<Value>, Error> {
        let filters = query.filters().map_err(Error::InvalidParameter)?;
        let limit = query
            .int("limit")
            .map_err(Error::InvalidParameter)?
            .unwrap_or(-1);
        let mut options = views::ListOptions {
            all: query.bool("all"),
            limit,
            size: query.bool("size"),
            filters,
            before: None,
            since: None,
        };
        options.before = self.filter_container(&options.filters, "before")?;
        options.since = self.filter_container(&options.filters, "since")?;
        let mut containers: Vec<(Record, State)> = self
            .all()
            .iter()
            .map(|c| (c.record.clone(), c.state()))
            .collect();
        // Newest first, as Moby lists them.
        containers.sort_by_key(|(record, _)| std::cmp::Reverse(record.created));
        views::list(&containers, options, SystemTime::now())
    }

    /// `POST /containers/{id}/attach`: connects to the current run (or the next one). Must be
    /// called before the client may start the container, so no output is missed.
    pub fn attach(
        &self,
        reference: &str,
        stream: bool,
        logs: bool,
        stdin: bool,
    ) -> Result<Attachment, Error> {
        let container = self.get(reference)?;
        let config = &container.record.config;
        let replay = if logs {
            Self::read_log(&container)?
        } else {
            Vec::new()
        };
        Ok(Attachment {
            tty: config.tty,
            replay,
            output: stream.then(|| container.streams.attach()),
            stdin: (stream && stdin && config.open_stdin).then(|| Arc::clone(&container.streams)),
            stdin_once: config.stdin_once,
        })
    }

    /// The whole log (`attach` with `logs=1`). Blocking, but rarely asked for.
    fn read_log(container: &Container) -> Result<Vec<logs::Entry>, Error> {
        let Some(path) = &container.record.log_path else {
            return Ok(Vec::new());
        };
        let options = logs::LogOptions {
            stdout: true,
            stderr: true,
            ..logs::LogOptions::default()
        };
        let mut entries = Vec::new();
        logs::Cursor::open(
            path.clone(),
            container.record.log_config.max_file,
            0,
            options,
            &mut |entry| {
                entries.push(entry);
                true
            },
        )
        .map_err(|error| internal(&error))?;
        Ok(entries)
    }

    /// `GET /containers/{id}/logs`: where to read.
    pub fn logs(&self, reference: &str) -> Result<LogSource, Error> {
        let container = self.get(reference)?;
        let record = &container.record;
        let Some(path) = record.log_path.clone() else {
            return Err(Error::NotImplemented(
                "configured logging driver does not support reading".to_owned(),
            ));
        };
        Ok(LogSource {
            tty: record.config.tty,
            path,
            max_file: record.log_config.max_file,
            state: container.streams.log_state(),
        })
    }

    /// `POST /containers/{id}/resize`.
    pub async fn resize(&self, reference: &str, height: u32, width: u32) -> Result<(), Error> {
        let container = self.get(reference)?;
        if !container.state().running() {
            return Err(Error::Conflict(format!(
                "container {} is not running",
                container.id()
            )));
        }
        self.runtime
            .resize(container.id(), None, width, height)
            .await
            .map_err(Error::from)
    }

    /// `POST /containers/{id}/exec`: returns the new exec instance's ID.
    pub fn exec_create(&self, reference: &str, config: ExecConfig) -> Result<String, Error> {
        let container = self.get(reference)?;
        if !container.state().running() {
            return Err(Error::Conflict(format!(
                "container {} is not running",
                container.id()
            )));
        }
        if config.cmd.as_ref().is_none_or(Vec::is_empty) {
            return Err(Error::InvalidParameter(
                "No exec command specified".to_owned(),
            ));
        }
        if let Some(bad) = config
            .env
            .iter()
            .find(|var| var.starts_with('=') || var.is_empty())
        {
            return Err(Error::InvalidParameter(format!(
                "invalid environment variable: {bad}"
            )));
        }
        let detach_keys = detach::parse(&config.detach_keys).map_err(Error::InvalidParameter)?;
        let id = names::random_id().map_err(|e| internal(&e))?;
        let exec = Arc::new(Exec {
            id: id.clone(),
            container_id: container.id().to_owned(),
            config,
            detach_keys,
            state: watch::Sender::new(ExecState::default()),
        });
        self.execs().insert(id.clone(), exec);
        Ok(id)
    }

    /// An exec instance by ID.
    pub fn exec(&self, id: &str) -> Result<Arc<Exec>, Error> {
        self.execs()
            .get(id)
            .cloned()
            .ok_or_else(|| Error::NoSuchExec(id.to_owned()))
    }

    /// Starts a claimed exec instance (see [`Exec::claim`]) and watches it until it exits.
    /// `attach_stdin` connects the client's input. On failure, the error text is for the client
    /// and the instance has an exit code (127 or 126, as Moby reports them).
    pub async fn exec_run(
        self: &Arc<Self>,
        exec: &Arc<Exec>,
        attach_stdin: bool,
        console_size: Option<[u32; 2]>,
    ) -> Result<ExecStarted, String> {
        let console_size = console_size
            .or(exec.config.console_size)
            .filter(|size| *size != [0, 0]);
        let result = self
            .exec_start_process(exec, attach_stdin, console_size)
            .await;
        match result {
            Ok(started) => {
                exec.state.send_modify(|state| {
                    state.running = true;
                    state.pid = started.pid;
                });
                tracing::info!(container = %exec.container_id, exec = %exec.id, pid = started.pid, "exec started");
                tokio::spawn(Arc::clone(self).exec_monitor(Arc::clone(exec)));
                if exec.config.tty
                    && let Some([height, width]) = console_size
                    && let Err(error) = self
                        .runtime
                        .resize(&exec.container_id, Some(&exec.id), width, height)
                        .await
                {
                    tracing::debug!(exec = %exec.id, %error, "initial resize failed");
                }
                Ok(ExecStarted { io: started.io })
            }
            Err(message) => {
                let code = start_failure_code(&message, 126);
                exec.state.send_modify(|state| state.exit_code = Some(code));
                tracing::info!(exec = %exec.id, %message, "exec failed to start");
                Err(message)
            }
        }
    }

    async fn exec_start_process(
        &self,
        exec: &Exec,
        attach_stdin: bool,
        console_size: Option<[u32; 2]>,
    ) -> Result<runtime::Started, String> {
        let container = self.get(&exec.container_id).map_err(|e| e.to_string())?;
        if !container.state().running() {
            return Err(format!("container {} is not running", container.id()));
        }
        let record = &container.record;
        let config = &exec.config;
        let user = (!config.user.is_empty()).then_some(config.user.as_str());
        let user = self.process_user(&container, user).await?;
        let cwd = [&config.working_dir, &record.config.working_dir]
            .into_iter()
            .find(|dir| !dir.is_empty())
            .map_or_else(|| "/".to_owned(), Clone::clone);
        let process = ExecProcess {
            args: config.cmd.clone().unwrap_or_default(),
            env: spec::process_env(&record.config, config.tty, &config.env),
            cwd,
            user,
            terminal: config.tty,
            console_size: console_size.filter(|_| config.tty),
            privileged: config.privileged,
        };
        let stdio = Stdio {
            stdin: attach_stdin,
            terminal: config.tty,
        };
        self.runtime
            .exec(container.id(), &exec.id, process, stdio)
            .await
            .map_err(|error| error.to_string())
    }

    async fn exec_monitor(self: Arc<Self>, exec: Arc<Exec>) {
        let code = match self.runtime.wait_exec(&exec.container_id, &exec.id).await {
            Ok(exit) => exit.code,
            Err(error) => {
                tracing::debug!(exec = %exec.id, %error, "exec lost");
                // The process is gone without an exit status (e.g. the VM stopped).
                255
            }
        };
        exec.state.send_modify(|state| {
            state.running = false;
            state.exit_code = Some(code);
        });
        tracing::info!(exec = %exec.id, code, "exec exited");
    }

    /// `POST /exec/{id}/resize`.
    pub async fn exec_resize(&self, id: &str, height: u32, width: u32) -> Result<(), Error> {
        let exec = self.exec(id)?;
        if !exec.state.borrow().running {
            return Err(Error::Conflict(format!("exec {id} is not running")));
        }
        self.runtime
            .resize(&exec.container_id, Some(&exec.id), width, height)
            .await
            .map_err(Error::from)
    }

    /// The container a `before`/`since` filter names.
    fn filter_container(&self, filters: &Filters, key: &str) -> Result<Option<String>, Error> {
        match filters.values(key).last() {
            None => Ok(None),
            Some(reference) => Ok(Some(self.get(reference)?.id().to_owned())),
        }
    }
}

/// Moby's exit code for a process that could not be started.
fn start_failure_code(message: &str, default: i64) -> i64 {
    let lower = message.to_ascii_lowercase();
    if lower.contains("not found") || lower.contains("no such file") {
        127
    } else if lower.contains("permission denied") {
        126
    } else {
        default
    }
}

fn parse_signal(raw: &str) -> Result<i32, Error> {
    signal::parse(raw).map_err(|error| Error::InvalidParameter(error.to_string()))
}

/// What Hafen accepts but does not act on yet, as create warnings the CLI prints.
fn warnings(host: &HostConfig) -> Vec<String> {
    let mut warnings = Vec::new();
    if !host.port_bindings.is_empty() || host.publish_all_ports {
        warnings.push("Published ports are not supported by Hafen yet; ignoring them.".to_owned());
    }
    if host.restart_policy.name != "no" {
        warnings.push(format!(
            "Restart policy '{}' is stored but not applied by Hafen yet.",
            host.restart_policy.name
        ));
    }
    if host.init == Some(true) {
        warnings.push("--init is not supported by Hafen yet; ignoring it.".to_owned());
    }
    warnings
}

/// An image reference as Docker prints it in "No such image": with `:latest` when it has neither
/// tag nor digest.
fn familiar_reference(reference: &str) -> String {
    let last = reference.rsplit('/').next().unwrap_or(reference);
    if last.contains(':') || last.contains('@') || reference.starts_with("sha256:") {
        reference.to_owned()
    } else {
        format!("{reference}:latest")
    }
}

#[cfg(test)]
mod tests;

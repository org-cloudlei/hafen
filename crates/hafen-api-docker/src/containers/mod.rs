//! Containers with Docker's semantics: IDs and names, the state machine, stop timeouts, waiting,
//! conflicts and their error messages. The processes themselves run in a
//! [`ContainerRuntime`](runtime::ContainerRuntime).
//!
//! The index is kept in memory and every change is written through to a [`ContainerStore`]
//! (`hafend`: SQLite), from which the next daemon start loads it again ([`Containers::load`]).
//! Every lifecycle change is also published as a Docker event on the [`EventBus`]. Every
//! lifecycle operation on one container holds its operation lock, so `start`, `stop`, `restart`
//! and `rm` never interleave; `kill` and the exit monitor do not take it, so a stop waiting for
//! an exit can be cut short and still sees the exit.
//!
//! Standard streams ([`stdio`]): every run's output goes to the container's log ([`logs`],
//! Docker's `json-file` on the host) and to attached clients; `docker exec` instances ([`exec`])
//! live here too, until their container is removed.
//!
//! Restart policies ([`restart`]): the exit monitor decides after every exit, marks the container
//! `restarting` and sleeps for the back-off; it takes the operation lock only to start it again.
//! A stop, kill or rm cancels a pending restart by changing the state, which ends the sleep.
//!
//! Health checks ([`health`]): a container whose check runs probes gets a monitor task per run,
//! started after the start and ended by the run's end; the exit monitor marks the check stopped.
//!
//! Pause ([`pause`]): a paused container stays `running` with `State.Paused` (Moby's model), its
//! task frozen in the guest; probes are suspended, and `kill`, `stop` and `rm -f` thaw it after
//! the signal, as Moby's `killWithSignal` does.

mod archive;
mod commit;
pub mod config;
pub mod detach;
pub mod exec;
mod export;
#[cfg(test)]
pub(crate) mod fake;
pub mod health;
mod links;
pub mod logs;
pub mod names;
mod network;
mod network_events;
mod pause;
mod phase;
pub mod platform;
mod prune;
pub mod restart;
pub mod runtime;
pub mod seccomp;
pub mod security;
pub mod signal;
pub mod spec;
pub mod stats;
pub mod stdio;
pub mod store;
pub mod top;
pub mod user;
mod validate;
mod views;

pub use commit::CommitError;
pub use views::Summary;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use hafen_core::events::{Event, EventBus, EventType};
use serde_json::Value;
use tokio::sync::{mpsc, watch};

use self::config::{Command, Config, CreateBody, HostConfig, RestartPolicy, UpdateBody};
use self::exec::{Exec, ExecConfig, ExecState};
use self::logs::{Driver, LogConfig};
use self::network::NetState;
use self::platform::Platform;
use self::restart::{ExitInfo, Pending, Policy, RestartManager};
use self::runtime::{
    ContainerRuntime, CreateRequest, ExecProcess, Image, Output, ProcessIo, RuntimeError, Stdio,
    TaskState,
};
use self::stdio::{LogState, Streams};
use self::store::{ContainerStore, MemoryStore, Stores};
use crate::networks::Networks;
use crate::networks::driver::{NetworkDriver, NoNetwork};
use crate::query::{Filters, Query};
use crate::version::ApiVersion;
use crate::volumes::host::Shares;
use crate::volumes::mounts::{self, MountPoint, MountType};
use crate::volumes::runtime::SubpathError;
use crate::volumes::{self, Volumes};

/// Stop timeout when neither the request nor the container sets one (Moby's default).
const DEFAULT_STOP_TIMEOUT: i64 = 10;

/// How long to wait for an exit after `SIGKILL` before giving up.
const KILL_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the exit monitor waits for the output of an exited process to end (Moby waits as
/// long). Output normally ends with the process; a process that passed its stdout on to one that
/// outlives the container's init would hold up the exit forever otherwise.
pub(crate) const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// A failed container operation, with the HTTP status Moby answers it with.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("No such container: {0}")]
    NoSuchContainer(String),
    #[error("No such image: {0}")]
    NoSuchImage(String),
    #[error("No such exec instance: {0}")]
    NoSuchExec(String),
    #[error("network {0} not found")]
    NoSuchNetwork(String),
    /// `404 Not Found` with its own message.
    #[error("{0}")]
    NotFound(String),
    /// `403 Forbidden`.
    #[error("{0}")]
    Forbidden(String),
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

impl From<volumes::Error> for Error {
    fn from(error: volumes::Error) -> Self {
        match error {
            volumes::Error::Conflict(message) => Self::Conflict(message),
            volumes::Error::Internal(message) => Self::Internal(message),
            volumes::Error::NotFound(message) | volumes::Error::InvalidParameter(message) => {
                Self::InvalidParameter(message)
            }
        }
    }
}

impl From<RuntimeError> for Error {
    fn from(error: RuntimeError) -> Self {
        Self::Internal(error.to_string())
    }
}

/// The name a client asked for in `POST /containers/create`, with its leading `/`.
fn requested_name(name: Option<&str>) -> Result<Option<String>, Error> {
    let Some(raw) = name.filter(|name| !name.is_empty()) else {
        return Ok(None);
    };
    let bare = raw.strip_prefix('/').unwrap_or(raw);
    if !names::is_valid_name(bare) {
        return Err(Error::InvalidParameter(format!(
            "Invalid container name ({raw}), only [a-zA-Z0-9][a-zA-Z0-9_.-] are allowed"
        )));
    }
    Ok(Some(format!("/{bare}")))
}

/// Moby's `nameConflictError`.
fn name_conflict(name: &str, owner: &str) -> Error {
    Error::Conflict(format!(
        "Conflict. The container name \"{name}\" is already in use by container \"{owner}\". \
         You have to remove (or rename) that container to be able to reuse that name."
    ))
}

fn internal(error: &std::io::Error) -> Error {
    Error::Internal(error.to_string())
}

/// Lifecycle state, as `State.Status` names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Created,
    Running,
    /// Exited; waiting for the restart policy's back-off to start it again.
    Restarting,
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
            Self::Restarting => "restarting",
            Self::Removing => "removing",
            Self::Exited => "exited",
            Self::Dead => "dead",
        }
    }

    /// The status [`as_str`](Self::as_str) names.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        [
            Self::Created,
            Self::Running,
            Self::Restarting,
            Self::Removing,
            Self::Exited,
            Self::Dead,
        ]
        .into_iter()
        .find(|status| status.as_str() == s)
    }
}

/// Exit code of a container whose task was lost without an exit status (Moby's).
const LOST_EXIT_CODE: i64 = 255;

/// Exit code of a container whose start failed for another reason than its executable (Moby's
/// `exitUnknown`).
const EXIT_UNKNOWN: i64 = 128;

/// The changing part of a container, published to waiters.
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent flags of Moby's container state (`OOMKilled`, `Paused`, ...)"
)]
pub(crate) struct State {
    status: Status,
    pid: u32,
    exit_code: i64,
    /// Why the last start failed or the process was lost; empty otherwise.
    error: String,
    oom_killed: bool,
    started_at: Option<SystemTime>,
    finished_at: Option<SystemTime>,
    /// Monotonic start time while the task is live. Cleared as soon as the runtime reports
    /// its exit, before the monitor drains output and publishes the final state.
    live_since: Option<tokio::time::Instant>,
    /// Number of exits so far, for `condition=next-exit`.
    exits: u64,
    /// Removed from the daemon, for `condition=removed`.
    removed: bool,
    /// The current restart policy (`docker update --restart` changes it).
    restart_policy: RestartPolicy,
    /// Restarts by the policy since the last manual start (`RestartCount`).
    restart_count: u64,
    /// Stopped or killed by hand since the last manual start (Moby's `HasBeenManuallyStopped`).
    manually_stopped: bool,
    restart: RestartManager,
    /// The health check's state; only containers whose check runs probes have one, once started.
    health: Option<health::Health>,
    /// The running task is frozen (`docker pause`); only while `status` is `Running`.
    paused: bool,
    /// Pauses so far, so a health check monitor notices a pause it did not see happen.
    pauses: u64,
}

impl State {
    fn new(restart_policy: RestartPolicy) -> Self {
        Self {
            status: Status::Created,
            pid: 0,
            exit_code: 0,
            error: String::new(),
            oom_killed: false,
            started_at: None,
            finished_at: None,
            live_since: None,
            exits: 0,
            removed: false,
            restart_policy,
            restart_count: 0,
            manually_stopped: false,
            restart: RestartManager::default(),
            health: None,
            paused: false,
            pauses: 0,
        }
    }

    /// A process is running.
    fn running(&self) -> bool {
        self.status == Status::Running
    }

    /// Running or about to run again (Moby's `IsRunning`, `State.Running` in inspect).
    fn active(&self) -> bool {
        matches!(self.status, Status::Running | Status::Restarting)
    }

    /// What the restart policy decides on, as of the last exit.
    fn exit_info(&self, ran_for: Duration) -> ExitInfo {
        ExitInfo {
            code: self.exit_code,
            manually_stopped: self.manually_stopped,
            restart_count: self.restart_count,
            ran_for,
        }
    }
}

/// A container's name, with the leading `/` as Docker reports names. `rename` changes it while
/// the container lives; clones of a [`Record`] share it.
#[derive(Debug, Clone)]
pub(crate) struct Name(Arc<Mutex<String>>);

impl Name {
    pub(crate) fn new(name: String) -> Self {
        Self(Arc::new(Mutex::new(name)))
    }

    fn lock(&self) -> MutexGuard<'_, String> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The current name, with the leading `/`.
    pub(crate) fn get(&self) -> String {
        self.lock().clone()
    }

    /// The current name without the leading `/` (event attributes, DNS, network endpoints).
    pub(crate) fn bare(&self) -> String {
        self.lock().trim_start_matches('/').to_owned()
    }

    /// Changes the name; only under the index lock, so lookups by name stay consistent.
    fn set(&self, name: String) {
        *self.lock() = name;
    }
}

/// The fixed part of a container: only its name changes (`rename`; the restart policy that
/// `update` changes lives in [`State`]).
#[derive(Debug, Clone)]
pub(crate) struct Record {
    id: String,
    name: Name,
    created: SystemTime,
    command: Command,
    config: Config,
    host_config: HostConfig,
    image_id: String,
    log_config: LogConfig,
    /// The `json-file` log; `None` with the `none` driver.
    log_path: Option<PathBuf>,
    /// Binds, volumes and tmpfs mounts, resolved at create.
    mounts: Vec<MountPoint>,
}

#[derive(Debug)]
pub(crate) struct Container {
    record: Record,
    state: watch::Sender<State>,
    /// Serializes lifecycle operations.
    ops: tokio::sync::Mutex<()>,
    /// Serializes freezing and thawing the task with signals to it, which do not take `ops`
    /// (`kill`): a signal never races a pause ([`pause`]).
    freeze: tokio::sync::Mutex<()>,
    pub(crate) streams: Arc<Streams>,
    /// Networks and, while running, the sandbox. Changed under `ops`.
    net: Mutex<NetState>,
    /// Exports streaming right now ([`export`]); a removal waits for them.
    exports: watch::Sender<usize>,
}

impl Container {
    fn id(&self) -> &str {
        &self.record.id
    }

    fn net_state(&self) -> NetState {
        self.net_mut().clone()
    }

    fn net_mut(&self) -> MutexGuard<'_, NetState> {
        self.net
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn state(&self) -> State {
        self.state.borrow().clone()
    }

    /// A manual stop or kill: no `unless-stopped` restart until the next start; with `cancel`, no
    /// restart at all, and a pending one becomes a plain exit.
    fn stopped_by_hand(&self, cancel: bool) {
        self.state.send_modify(|state| {
            state.manually_stopped = true;
            if cancel {
                state.restart.cancel();
                if state.status == Status::Restarting {
                    state.status = Status::Exited;
                }
            }
        });
    }

    /// A manual start (or one at boot): the restart count, back-off and manual stop are forgotten.
    fn reset_restarts(&self) {
        self.state.send_modify(|state| {
            state.restart.reset();
            state.restart_count = 0;
            state.manually_stopped = false;
        });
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
    /// Running (or restarting), not paused.
    pub running: u64,
    pub paused: u64,
    pub stopped: u64,
}

#[derive(Debug, Default)]
struct Index {
    by_id: HashMap<String, Arc<Container>>,
    /// Name (with `/`) → ID; a name is reserved here before its container exists. A legacy
    /// link adds the name `/parent/alias` for the linked container.
    names: HashMap<String, String>,
    /// Legacy links by parent.
    links: links::LinkIndex,
}

impl Index {
    /// Finds a container as Moby does: full ID, then name (with or without `/`, a link's name
    /// included), then a unique ID prefix.
    fn find(&self, reference: &str) -> Result<Arc<Container>, Error> {
        let not_found = || Error::NoSuchContainer(reference.to_owned());
        if reference.is_empty() {
            return Err(not_found());
        }
        if let Some(container) = self.by_id.get(reference) {
            return Ok(Arc::clone(container));
        }
        let name = if reference.starts_with('/') {
            reference.to_owned()
        } else {
            format!("/{reference}")
        };
        if let Some(container) = self.names.get(&name).and_then(|id| self.by_id.get(id)) {
            return Ok(Arc::clone(container));
        }
        let mut matches = self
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

    /// Moby's `registerLinks` checks: every link of a container on a predefined network names an
    /// existing container (an invalid parameter otherwise) that does not use the host network.
    /// Returns each link's alias and child. Containers on user-defined networks have no legacy
    /// links: their links are names in the embedded DNS.
    fn resolve_links(&self, host: &HostConfig) -> Result<Vec<(String, Arc<Container>)>, Error> {
        if !validate::legacy_links(host) {
            return Ok(Vec::new());
        }
        let mut resolved = Vec::new();
        for link in validate::links(host) {
            let target = validate::link_target(link).map_err(Error::InvalidParameter)?;
            let (_, alias) = links::parse(link).map_err(Error::InvalidParameter)?;
            let mut child = self.find(target).map_err(|error| {
                Error::InvalidParameter(format!("could not get container for {target}: {error}"))
            })?;
            // Through `container:` network modes to the container that owns the namespace.
            for _ in 0..16 {
                let Some(owner) = child
                    .record
                    .host_config
                    .network_mode
                    .strip_prefix("container:")
                else {
                    break;
                };
                child = self.find(owner).map_err(|error| {
                    Error::InvalidParameter(format!("could not get container for {owner}: {error}"))
                })?;
            }
            if child.record.host_config.network_mode == "host" {
                return Err(Error::InvalidParameter(
                    "conflicting options: host type networking can't be used with links. This \
                     would result in undefined behavior"
                        .to_owned(),
                ));
            }
            resolved.push((alias.to_owned(), child));
        }
        Ok(resolved)
    }

    /// Moby's `registerLink` for each of `links` of the container `parent` named `parent_name`:
    /// reserves `/parent/alias` for the child and records the link. An alias whose name another
    /// container has is skipped, as Moby ignores that conflict (the first of two links with one
    /// alias wins).
    fn register_links(
        &mut self,
        parent: &str,
        parent_name: &str,
        links: &[(String, Arc<Container>)],
    ) {
        for (alias, child) in links {
            let name = links::full_name(parent_name, alias);
            if let Some(owner) = self.names.get(&name)
                && owner != child.id()
            {
                tracing::warn!(container = %parent, child = %child.id(), %alias, "ignoring a link whose name is in use");
                continue;
            }
            self.names.insert(name, child.id().to_owned());
            self.links.link(
                parent,
                alias,
                links::Link {
                    child: child.id().to_owned(),
                    child_name: child.record.name.get(),
                },
            );
        }
    }

    /// Every name of container `id`, sorted: its own and those links gave it (Moby's
    /// `getNames`).
    fn names_of(&self, id: &str) -> Vec<String> {
        let mut names: Vec<String> = self
            .names
            .iter()
            .filter(|(_, owner)| owner.as_str() == id)
            .map(|(name, _)| name.clone())
            .collect();
        names.sort();
        names
    }
}

/// What [`Containers::reconcile`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reconciled {
    /// Exited tasks of stopped containers that were deleted, so they can start again.
    pub tasks_deleted: Vec<String>,
    /// Containers the runtime does not have (its state was reset, e.g. a VM without a data
    /// disk); they are created again on their next start.
    pub missing: Vec<String>,
    /// Containers the runtime has but the daemon does not know (left alone).
    pub unknown: Vec<String>,
    /// Containers whose task is alive although the daemon has them stopped (left alone).
    pub stray_tasks: Vec<String>,
    /// `AutoRemove` containers that had run and exited, but whose removal did not happen (the
    /// daemon or the VM stopped first), now removed as `docker run --rm` promised.
    pub auto_removed: Vec<String>,
}

/// All containers of the daemon, and the networks they use.
pub struct Containers<R, N = NoNetwork> {
    runtime: Arc<R>,
    driver: Arc<N>,
    networks: Networks,
    /// Serializes the driver's network and sandbox calls, so the guest sees them in order.
    net_ops: tokio::sync::Mutex<()>,
    index: Mutex<Index>,
    store: Arc<dyn ContainerStore>,
    events: EventBus,
    /// Exec instances by ID.
    execs: Mutex<HashMap<String, Arc<Exec>>>,
    /// Per-container directories (logs) live in here.
    dir: PathBuf,
    volumes: Volumes<R>,
    /// The Mac directories bind mounts may use.
    shares: Mutex<Arc<Shares>>,
    /// Subscribers of `docker stats` samples.
    stats: Arc<stats::Collector>,
}

impl<R: std::fmt::Debug, N> std::fmt::Debug for Containers<R, N> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Containers")
            .field("runtime", &self.runtime)
            .field("index", &self.index)
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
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
    /// Containers without networking (an empty network namespace each), kept only in memory,
    /// with their own event bus, whose directories (logs) live in `dir`.
    #[must_use]
    pub fn new(runtime: R, dir: PathBuf) -> Arc<Self> {
        Containers::with_network(runtime, NoNetwork, dir)
    }
}

impl<R: ContainerRuntime, N: NetworkDriver> Containers<R, N> {
    /// Containers on networks that `driver` builds, kept only in memory, with their own event
    /// bus, whose directories (logs) live in `dir`.
    #[must_use]
    pub fn with_network(runtime: R, driver: N, dir: PathBuf) -> Arc<Self> {
        Arc::new(Self::with_index(
            runtime,
            driver,
            dir,
            (Index::default(), Networks::new()),
            Arc::new(MemoryStore::default()),
            EventBus::new(),
        ))
    }

    fn with_index(
        runtime: R,
        driver: N,
        dir: PathBuf,
        (index, networks): (Index, Networks),
        store: Arc<dyn ContainerStore>,
        events: EventBus,
    ) -> Self {
        let runtime = Arc::new(runtime);
        let volumes = Volumes::new(Arc::clone(&runtime), events.clone());
        for container in index.by_id.values() {
            volumes.adopt(container.id(), &container.record.mounts);
        }
        Self {
            volumes,
            runtime,
            driver: Arc::new(driver),
            networks,
            net_ops: tokio::sync::Mutex::new(()),
            index: Mutex::new(index),
            store,
            events,
            execs: Mutex::new(HashMap::new()),
            dir,
            shares: Mutex::new(Arc::new(Shares::default())),
            stats: Arc::default(),
        }
    }

    /// The containers and networks in `stores`, kept there, with events published on `events`;
    /// new containers' directories (logs) go to `dir`, their networks are built by `driver`.
    ///
    /// The runtime cannot have kept a task across a restart of the daemon (the VM stops with
    /// it), so containers stored as running (or waiting to restart) are loaded as exited (`255`,
    /// as Moby reports a lost task), and those stored while being removed as dead. Rows that
    /// cannot be read are logged and skipped. [`Self::start_at_boot`] starts the ones whose
    /// restart policy asks for it once the runtime is up.
    pub fn load(
        runtime: R,
        driver: N,
        dir: PathBuf,
        stores: Stores,
        events: EventBus,
    ) -> Result<Arc<Self>, String> {
        let networks = Networks::load(stores.networks)?;
        let store = stores.containers;
        let mut index = Index::default();
        let now = SystemTime::now();
        for row in store.load()? {
            let (record, mut state, net) = match store::from_row(&row) {
                Ok(loaded) => loaded,
                Err(error) => {
                    tracing::error!(container = %row.id, %error, "skipping a stored container");
                    continue;
                }
            };
            let lost = match state.status {
                Status::Running | Status::Restarting => {
                    state.status = Status::Exited;
                    state.exit_code = LOST_EXIT_CODE;
                    state.finished_at = Some(now);
                    health::monitor::on_stop(&mut state);
                    true
                }
                Status::Removing => {
                    state.status = Status::Dead;
                    "the daemon stopped while removing the container".clone_into(&mut state.error);
                    true
                }
                Status::Created | Status::Exited | Status::Dead => false,
            };
            state.pid = 0;
            // A frozen task is lost like any other.
            state.paused = false;
            if lost {
                tracing::info!(container = %record.id, status = state.status.as_str(), "the container's task was lost with the daemon");
                if let Err(error) = store::state_document(&state, &net)
                    .and_then(|document| store.put_state(&record.id, &document))
                {
                    tracing::warn!(container = %record.id, %error, "could not store the state");
                }
            }
            let streams = Streams::new(
                record
                    .log_path
                    .clone()
                    .map(|path| (path, record.log_config)),
                log_attributes(&record.config, &record.host_config),
            );
            index.names.insert(record.name.get(), record.id.clone());
            index.by_id.insert(
                record.id.clone(),
                Arc::new(Container {
                    record,
                    state: watch::Sender::new(state),
                    ops: tokio::sync::Mutex::new(()),
                    freeze: tokio::sync::Mutex::new(()),
                    streams,
                    net: Mutex::new(net),
                    exports: watch::Sender::new(0),
                }),
            );
        }
        // As Moby's `restore`: links are registered again once every container is known.
        let mut parents: Vec<Arc<Container>> = index.by_id.values().cloned().collect();
        parents.sort_by_key(|container| container.record.created);
        for parent in parents {
            match index.resolve_links(&parent.record.host_config) {
                Ok(links) => {
                    index.register_links(parent.id(), &parent.record.name.get(), &links);
                }
                Err(error) => {
                    tracing::warn!(container = %parent.id(), %error, "cannot restore the links");
                }
            }
        }
        tracing::info!(
            containers = index.by_id.len(),
            "loaded the stored containers"
        );
        Ok(Arc::new(Self::with_index(
            runtime,
            driver,
            dir,
            (index, networks),
            store,
            events,
        )))
    }

    /// The event bus the containers publish on.
    #[must_use]
    pub fn events(&self) -> &EventBus {
        &self.events
    }

    /// Writes a container's current state to the store.
    fn persist(&self, container: &Container) {
        let state = container.state();
        if state.removed {
            return;
        }
        if let Err(error) = store::state_document(&state, &container.net_state())
            .and_then(|document| self.store.put_state(container.id(), &document))
        {
            tracing::warn!(container = %container.id(), %error, "could not store the state");
        }
    }

    /// Changes a container's state, tells waiters and stores it.
    fn update_state(&self, container: &Container, change: impl FnOnce(&mut State)) {
        container.state.send_modify(change);
        self.persist(container);
    }

    /// Publishes a container event: `name`, `image` and the container's labels as attributes
    /// (as Moby does), plus `extra`.
    fn emit(&self, record: &Record, action: &str, extra: &[(&str, String)]) {
        let mut attributes: BTreeMap<String, String> = record.config.labels.clone();
        attributes.insert("image".to_owned(), record.config.image.clone());
        attributes.insert("name".to_owned(), record.name.bare());
        for (key, value) in extra {
            attributes.insert((*key).to_owned(), value.clone());
        }
        self.events.publish(Event::now(
            EventType::Container,
            action,
            record.id.clone(),
            attributes,
        ));
    }

    /// Brings the runtime in line with the containers after it (re)started, e.g. once the VM
    /// is up: deletes exited tasks of stopped containers (so they can start again) and reports
    /// what does not match. Unknown containers in the runtime are only logged.
    ///
    /// The one container it removes is an `AutoRemove` one whose removal was due but did not
    /// happen, as Moby's restore removes them ([`Self::auto_remove_due`]): it ran and exited
    /// (or its removal failed), and the runtime has it without a live task. A container the
    /// runtime does not list is kept (its file system may be on another data disk), and so is
    /// one whose exited task could not be deleted. A failed removal leaves it `dead` and is
    /// tried again at the next reconcile.
    pub async fn reconcile(&self) -> Result<Reconciled, Error> {
        // Volume subpaths a daemon left mounted in the guest when it stopped while the VM kept
        // running; it waits for the creates and starts that use some.
        self.volumes.unmount_stale_subpaths().await;
        let listed = self.runtime.list().await?;
        let mut report = Reconciled::default();
        let in_runtime: HashSet<&str> = listed.iter().map(|c| c.id.as_str()).collect();
        for container in self.all() {
            if !in_runtime.contains(container.id()) {
                report.missing.push(container.id().to_owned());
            }
        }
        for listed in &listed {
            let Ok(container) = self.get_by_id(&listed.id) else {
                tracing::warn!(container = %listed.id, "the runtime has a container the daemon does not know; leaving it");
                report.unknown.push(listed.id.clone());
                continue;
            };
            let _ops = container.ops.lock().await;
            if container.state().running() {
                // Its monitor owns the task.
                continue;
            }
            let no_task = match listed.task {
                None => true,
                Some(TaskState::Alive) => {
                    tracing::warn!(container = %listed.id, "a stopped container has a live task; leaving it");
                    report.stray_tasks.push(listed.id.clone());
                    false
                }
                Some(TaskState::Exited { .. }) => {
                    match self.runtime.delete_task(&listed.id).await {
                        Ok(()) | Err(RuntimeError::NotFound(_)) => {
                            report.tasks_deleted.push(listed.id.clone());
                            true
                        }
                        Err(error) => {
                            tracing::warn!(container = %listed.id, %error, "could not delete an exited task");
                            false
                        }
                    }
                }
            };
            if no_task && Self::auto_remove_due(&container) {
                // Under the operation lock: a start, stop or rm waits, and finds it removed.
                match self.remove_locked(&container, true).await {
                    Ok(()) => {
                        tracing::info!(container = %listed.id, "completed pending auto-removal");
                        report.auto_removed.push(listed.id.clone());
                    }
                    Err(error) => {
                        tracing::warn!(container = %listed.id, %error, "auto-remove failed; trying again at the next reconcile");
                    }
                }
            }
        }
        for id in &report.missing {
            tracing::info!(container = %id, "not in the runtime; it is created again on its next start");
            if let Ok(container) = self.get_by_id(id)
                && Self::auto_remove_due(&container)
            {
                tracing::info!(container = %id, "an AutoRemove container the runtime does not list is kept");
            }
        }
        report.missing.sort();
        report.unknown.sort();
        Ok(report)
    }

    /// Whether `container` is an `AutoRemove` container whose removal is due: it has run
    /// (`StartedAt` is set, unlike a container that was only created or failed to start), it
    /// is exited, or dead after a failed removal, and nothing restarts it. Before removing it,
    /// the caller must check this under the operation lock and confirm the runtime state.
    fn auto_remove_due(container: &Container) -> bool {
        let state = container.state();
        container.record.host_config.auto_remove
            && !state.removed
            && !state.paused
            && matches!(state.status, Status::Exited | Status::Dead)
            && state.started_at.is_some()
            && Policy::from_config(&state.restart_policy) == Policy::No
    }

    /// Puts the per-container directories into `dir` from now on.
    pub(crate) fn set_dir(&mut self, dir: PathBuf) {
        self.dir = dir;
    }

    /// The volumes the containers use.
    pub fn volumes(&self) -> &Volumes<R> {
        &self.volumes
    }

    /// Bind mounts may use the Mac paths in `shares` from now on.
    pub fn set_shares(&self, shares: Shares) {
        *self
            .shares
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(shares);
    }

    fn shares(&self) -> Arc<Shares> {
        Arc::clone(
            &self
                .shares
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// Resolves the mounts of new container `id`: `--volumes-from`, its own mounts and anonymous
    /// volumes for `Config.Volumes` ([`Volumes::attach`]).
    async fn attach_mounts(
        &self,
        id: &str,
        config: &Config,
        host_config: &HostConfig,
        requested: Vec<MountPoint>,
    ) -> Result<Vec<MountPoint>, Error> {
        let inherited = self.volumes_from(host_config)?;
        let config_volumes: Vec<String> = config
            .volumes
            .iter()
            .flat_map(|volumes| volumes.keys().cloned())
            .collect();
        let volume_driver = host_config
            .extra
            .get("VolumeDriver")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let mounts = self
            .volumes
            .attach(
                id,
                inherited,
                requested,
                &config_volumes,
                volume_driver,
                &self.shares(),
            )
            .await?;
        Ok(mounts)
    }

    /// The mounts `--volumes-from` copies from other containers (not their tmpfs mounts), each
    /// read-only if asked or if it was.
    fn volumes_from(&self, host: &HostConfig) -> Result<Vec<MountPoint>, Error> {
        let specs: Vec<String> = match host.extra.get("VolumesFrom") {
            None | Some(Value::Null) => Vec::new(),
            Some(value) => serde_json::from_value(value.clone()).map_err(|error| {
                Error::InvalidParameter(format!("invalid VolumesFrom: {error}"))
            })?,
        };
        let mut inherited = Vec::new();
        for spec in &specs {
            let (reference, writable) =
                mounts::parse_volumes_from(spec).map_err(Error::InvalidParameter)?;
            // Moby's `registerMountPoints` turns every lookup error into an invalid parameter
            // (400), a missing source included.
            let source = self.get(reference).map_err(|error| match error {
                Error::NoSuchContainer(_) => Error::InvalidParameter(error.to_string()),
                other => other,
            })?;
            for point in &source.record.mounts {
                if point.kind == MountType::Tmpfs {
                    continue;
                }
                let mut point = point.clone();
                point.rw = point.rw && writable;
                point.copy_data = false;
                point.create_source = true;
                inherited.retain(|p: &MountPoint| p.destination != point.destination);
                inherited.push(point);
            }
        }
        Ok(inherited)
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

    fn get_by_id(&self, id: &str) -> Result<Arc<Container>, Error> {
        self.index()
            .by_id
            .get(id)
            .cloned()
            .ok_or_else(|| Error::NoSuchContainer(id.to_owned()))
    }

    /// Finds a container as Moby does ([`Index::find`]).
    pub(crate) fn get(&self, reference: &str) -> Result<Arc<Container>, Error> {
        self.index().find(reference)
    }

    fn all(&self) -> Vec<Arc<Container>> {
        self.index().by_id.values().cloned().collect()
    }

    /// Container counts by state.
    #[must_use]
    pub fn counts(&self) -> Counts {
        let all = self.all();
        let (mut running, mut paused) = (0, 0);
        for container in &all {
            let state = container.state.borrow();
            if state.paused {
                paused += 1;
            } else if state.active() {
                running += 1;
            }
        }
        let count = |n: usize| u64::try_from(n).unwrap_or(u64::MAX);
        Counts {
            total: count(all.len()),
            running: count(running),
            paused: count(paused),
            stopped: count(all.len() - running - paused),
        }
    }

    /// Reserves `name` (or a generated one) for `id`.
    fn reserve_name(&self, name: Option<String>, id: &str) -> Result<String, Error> {
        let mut index = self.index();
        if let Some(name) = name {
            if let Some(owner) = index.names.get(&name) {
                return Err(name_conflict(&name, owner));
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

    /// The OCI spec of a new container, without its mounts.
    fn spec(
        &self,
        id: &str,
        config: &Config,
        host_config: &HostConfig,
        command: &Command,
        kernel: Option<&str>,
        net: &NetState,
    ) -> Result<Value, Error> {
        let paths = self.sandbox_paths(id, net);
        spec::build(&spec::SpecInput {
            id,
            config,
            host_config,
            path: &command.path,
            args: &command.args,
            kernel,
            network: network::spec_network(paths.as_ref(), net),
        })
        .map_err(|error| Error::InvalidParameter(error.to_string()))
    }

    /// `POST /containers/create`: returns the new ID and warnings for the client. `kernel` is
    /// the guest kernel's release, if known (seccomp rules can depend on it).
    pub async fn create(
        &self,
        name: Option<&str>,
        body: CreateBody,
        kernel: Option<&str>,
        platform: Option<&Platform>,
    ) -> Result<(String, Vec<String>), Error> {
        let CreateBody {
            mut config,
            mut host_config,
            networking_config,
        } = body;
        let invalid = |error: config::ConfigError| Error::InvalidParameter(error.to_string());
        health::validate(&config).map_err(Error::InvalidParameter)?;
        host_config.validate_and_default().map_err(invalid)?;
        validate::create(&config, &host_config).map_err(Error::InvalidParameter)?;
        validate::adapt(&mut host_config);
        self.pin_shared_namespaces(&mut host_config)?;
        let (log_config, log_warning) =
            LogConfig::resolve(&mut host_config.extra).map_err(Error::InvalidParameter)?;
        let requested = mounts::parse(&host_config).map_err(Error::InvalidParameter)?;
        let name = requested_name(name)?;
        let linked = self.index().resolve_links(&host_config)?;
        if config.image.is_empty() && config.cmd.is_none() && config.entrypoint.is_none() {
            return Err(invalid(config::ConfigError::NoCommand));
        }
        if config.image.is_empty() {
            return Err(Error::InvalidParameter(
                "config.Image cannot be empty".to_owned(),
            ));
        }

        let (image, platform_warning) = self.image_for_create(&config.image, platform).await?;
        let command = config.merge_image(&image.config).map_err(invalid)?;
        health::merge_image(&mut config, &image.config).map_err(Error::InvalidParameter)?;
        let id = names::random_id().map_err(|e| internal(&e))?;
        let mut warnings: Vec<String> = platform_warning
            .into_iter()
            .chain(warnings(&host_config, self.driver.paths(&id).is_some()))
            .collect();
        let net = self.prepare_network(
            &id,
            &mut config,
            &mut host_config,
            networking_config.as_ref(),
            &mut warnings,
        )?;
        warnings.extend(log_warning);

        let mut spec = self.spec(&id, &config, &host_config, &command, kernel, &net)?;
        let name = self.reserve_name(name, &id)?;
        let (log_path, mounts) = match self
            .prepare_storage(&id, log_config, &config, &host_config, requested)
            .await
        {
            Ok(prepared) => prepared,
            Err(error) => {
                self.index().names.remove(&name);
                return Err(error);
            }
        };

        mounts::apply(&mut spec, &id, &mounts);
        let request = CreateRequest {
            id: id.clone(),
            image_reference: config.image.clone(),
            image: image.clone(),
            spec,
            labels: config.labels.clone(),
        };
        let created = match self.runtime.create(request).await {
            Ok(()) => self
                .volumes
                .copy_up(&id, &mounts)
                .await
                .map_err(Error::from),
            Err(error) => Err(error.into()),
        };
        if let Err(error) = created {
            if let Err(error) = self.runtime.remove(&id).await
                && !matches!(error, RuntimeError::NotFound(_))
            {
                tracing::warn!(container = %id, %error, "cannot remove the failed container");
            }
            self.volumes.detach(&id, &mounts, true).await;
            self.index().names.remove(&name);
            logs::remove(&self.dir.join(&id));
            return Err(error);
        }
        let streams = Streams::new(
            log_path.clone().map(|path| (path, log_config)),
            log_attributes(&config, &host_config),
        );

        let state = State::new(host_config.restart_policy.clone());
        let record = Record {
            id: id.clone(),
            name: Name::new(name),
            created: SystemTime::now(),
            command,
            config,
            host_config,
            image_id: image.id,
            log_config,
            log_path,
            mounts,
        };
        self.register(record, state, net, streams, &linked);
        Ok((id, warnings))
    }

    /// The image a new container is made from, as Moby's create looks it up: the reference
    /// checked against Docker's grammar, then the image for `platform` (strictly) or, without
    /// one, any platform it has, with a warning if the host cannot run that one.
    async fn image_for_create(
        &self,
        reference: &str,
        platform: Option<&Platform>,
    ) -> Result<(Image, Option<String>), Error> {
        // `reference.ParseAnyReference`: an ID (prefix) or a valid name.
        if crate::containerd::reference::id_prefix(reference).is_none()
            && let Err(error) = crate::images::Reference::parse(reference)
        {
            return Err(Error::InvalidParameter(error.to_string()));
        }
        let image = match self.runtime.image_for_platform(reference, platform).await {
            Ok(Some(image)) => image,
            Ok(None) => return Err(Error::NoSuchImage(familiar_reference(reference))),
            Err(RuntimeError::NotFound(message)) => return Err(Error::NotFound(message)),
            Err(error) => return Err(error.into()),
        };
        let Some(wanted) = platform else {
            let warning = platform::mismatch_warning(&image.platform);
            return Ok((image, warning));
        };
        if !wanted.matches_strictly(&image.platform) {
            return Err(Error::NotFound(format!(
                "image with reference {} was found but does not provide the specified platform \
                 ({wanted})",
                familiar_reference(reference)
            )));
        }
        Ok((image, None))
    }

    /// Adds a new container: stores it, publishes `create` and indexes it (its name is
    /// reserved already) with its legacy links `linked`.
    fn register(
        &self,
        record: Record,
        state: State,
        net: NetState,
        streams: Arc<Streams>,
        linked: &[(String, Arc<Container>)],
    ) {
        let id = record.id.clone();
        let name = record.name.get();
        if let Err(error) = store::row(&record, &state, &net).and_then(|row| self.store.put(&row)) {
            tracing::warn!(container = %id, %error, "could not store the container");
        }
        self.emit(&record, "create", &[]);
        let container = Arc::new(Container {
            record,
            state: watch::Sender::new(state),
            ops: tokio::sync::Mutex::new(()),
            freeze: tokio::sync::Mutex::new(()),
            streams,
            net: Mutex::new(net),
            exports: watch::Sender::new(0),
        });
        {
            let mut index = self.index();
            index.by_id.insert(id.clone(), container);
            index.register_links(&id, &name, linked);
        }
        tracing::info!(container = %id, "created");
    }

    /// Creates the container in the runtime again from its record, after the runtime lost it
    /// (e.g. the VM's containerd state was reset). Needs its image. Seccomp rules are checked
    /// against the pinned guest kernel.
    async fn recreate(&self, container: &Container) -> Result<(), Error> {
        let record = &container.record;
        let mut image = self
            .runtime
            .image(&record.image_id)
            .await?
            .ok_or_else(|| Error::NoSuchImage(familiar_reference(&record.config.image)))?;
        // Resolved by ID for the host: the runtime resolves the container's own reference and
        // platform again, as it always did here.
        image.source = None;
        tracing::info!(container = %record.id, "creating the container in the runtime again");
        let mut spec = self.spec(
            &record.id,
            &record.config,
            &record.host_config,
            &record.command,
            None,
            &container.net_state(),
        )?;
        mounts::apply(&mut spec, &record.id, &record.mounts);
        self.runtime
            .create(CreateRequest {
                id: record.id.clone(),
                image_reference: record.config.image.clone(),
                image,
                spec,
                labels: record.config.labels.clone(),
            })
            .await?;
        Ok(())
    }

    /// `POST /containers/{id}/start`.
    pub async fn start(self: &Arc<Self>, reference: &str) -> Result<(), Error> {
        let container = self.get(reference)?;
        let _ops = container.ops.lock().await;
        let state = container.state();
        if state.removed {
            return Err(Error::NoSuchContainer(reference.to_owned()));
        }
        // Paused first: a paused container is running, too (Moby's `validateState`).
        if state.paused {
            return Err(Error::Conflict(
                "cannot start a paused container, try unpause instead".to_owned(),
            ));
        }
        match state.status {
            Status::Running | Status::Restarting => Err(Error::NotModified),
            Status::Removing | Status::Dead => Err(Error::Conflict(
                "container is marked for removal and cannot be started".to_owned(),
            )),
            Status::Created | Status::Exited => {
                container.reset_restarts();
                self.start_locked(&container).await
            }
        }
    }

    /// Creates new container `id`'s log and resolves its mounts ([`Self::attach_mounts`]); on
    /// failure nothing is left behind.
    async fn prepare_storage(
        &self,
        id: &str,
        log_config: LogConfig,
        config: &Config,
        host_config: &HostConfig,
        requested: Vec<MountPoint>,
    ) -> Result<(Option<PathBuf>, Vec<MountPoint>), Error> {
        let log_path = self.prepare_logs(id, log_config).map_err(|error| {
            Error::Internal(format!("cannot create the container's log: {error}"))
        })?;
        match self.attach_mounts(id, config, host_config, requested).await {
            Ok(mounts) => Ok((log_path, mounts)),
            Err(error) => {
                logs::remove(&self.dir.join(id));
                Err(error)
            }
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
        const USER_FILES: &[&str] = &["/etc/passwd", "/etc/group"];
        let files = match self.runtime.read_files(container.id(), USER_FILES).await {
            // The runtime lost the container: create it again from the record.
            Err(RuntimeError::NotFound(_)) => {
                self.recreate(container)
                    .await
                    .map_err(|error| error.to_string())?;
                self.runtime.read_files(container.id(), USER_FILES).await
            }
            other => other,
        }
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

    /// At create, an IPC or PID mode `container:<name>` must name an existing container and is
    /// stored with its ID (Moby's `adaptContainerSettings`).
    fn pin_shared_namespaces(&self, host_config: &mut HostConfig) -> Result<(), Error> {
        for field in ["IpcMode", "PidMode"] {
            let Some(reference) = host_config
                .extra
                .get(field)
                .and_then(Value::as_str)
                .and_then(|mode| mode.strip_prefix("container:"))
            else {
                continue;
            };
            // Moby's `generateSecurityOpt` looks the container up; a missing one is the
            // request's fault (and not a missing image for the CLI to pull).
            let other = self.get(reference).map_err(|error| match error {
                Error::NoSuchContainer(_) => Error::InvalidParameter(error.to_string()),
                other => other,
            })?;
            // `adaptSharedNamespaceContainer`: by ID, so a rename keeps the link.
            let pinned = format!("container:{}", other.id());
            host_config
                .extra
                .insert(field.to_owned(), Value::String(pinned));
        }
        Ok(())
    }

    /// Moby's `getIPCContainer` and `getPIDContainer` when the spec is created at start: any
    /// failure is a system error (`500`), as it depends on the other container's state.
    fn check_shared_namespaces(&self, container: &Container) -> Result<(), Error> {
        for (field, kind) in [("IpcMode", "IPC"), ("PidMode", "PID")] {
            let Some(reference) = container
                .record
                .host_config
                .extra
                .get(field)
                .and_then(Value::as_str)
                .and_then(|mode| mode.strip_prefix("container:"))
            else {
                continue;
            };
            let failed = |cause: String| format!("failed to join {kind} namespace: {cause}");
            let other = self
                .get(reference)
                .map_err(|error| Error::Internal(failed(error.to_string())))?;
            let status = other.state().status;
            if status == Status::Restarting {
                return Err(Error::Internal(failed(format!(
                    "Container {reference} is restarting, wait until the container is running"
                ))));
            }
            if status != Status::Running {
                return Err(Error::Internal(failed(format!(
                    "container {reference} is not running"
                ))));
            }
        }
        Ok(())
    }

    /// Starts the task and the exit monitor. The caller holds the operation lock.
    ///
    /// A failed start is handled as Moby's `containerStart` does: the error and an exit code are
    /// recorded, the network is torn down, clients attached for this run are let go, and an
    /// `AutoRemove` container is removed, so `docker run --rm` ends.
    async fn start_locked(self: &Arc<Self>, container: &Arc<Container>) -> Result<(), Error> {
        let config = &container.record.config;
        let stdio = Stdio {
            stdin: config.open_stdin,
            terminal: config.tty,
        };
        // The network and the process user are independent: the guest sets up the sandbox
        // while the user is read from the root file system (which only reads it). Errors keep
        // Moby's order: the network's first, then the user's.
        let mut timer = phase::Timer::new(container.id(), "start");
        let (network, user) = tokio::join!(
            self.setup_network(container),
            self.process_user(container, None)
        );
        timer.mark("network and user");
        // Moby's `setupLinkedContainers` when the spec is created: the variables of legacy links,
        // with the addresses the children have now.
        let network = network
            .and_then(|()| self.check_shared_namespaces(container))
            .and_then(|()| self.link_env(container));
        let started = match (network, user) {
            (Err(error), _) => Err(error),
            (Ok(_), Err(message)) => Err(Self::process_failed(container, &message)),
            (Ok(links), Ok(user)) => {
                // Only a container with links has an environment that depends on the start.
                // Also after `rm --link` took the last one: the spec holds the previous start's.
                let has_links = validate::legacy_links(&container.record.host_config);
                let env = has_links.then(|| spec::process_env(config, config.tty, &links, &[]));
                self.start_task(container, &user, env.as_deref(), stdio)
                    .await
            }
        };
        timer.mark("task");
        match started {
            Ok(runtime::Started { pid, io }) => {
                let drained = container.streams.begin(io);
                let check = health::Check::of(config);
                let mut run = 0;
                let now = tokio::time::Instant::now();
                self.update_state(container, |state| {
                    state.status = Status::Running;
                    state.pid = pid;
                    state.exit_code = 0;
                    state.error.clear();
                    state.oom_killed = false;
                    state.started_at = Some(SystemTime::now());
                    state.live_since = Some(now);
                    run = state.exits;
                    if check.is_some() {
                        health::monitor::on_start(state);
                    }
                });
                tracing::info!(container = %container.id(), pid, "started");
                self.volumes
                    .mounted(container.id(), &container.record.mounts);
                self.emit(&container.record, "start", &[]);
                tokio::spawn(Arc::clone(self).monitor(Arc::clone(container), drained));
                if let Some(check) = check {
                    self.start_health(container, check, run, now);
                }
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
            Err(error) => {
                self.start_failed(container, &error).await;
                Err(error)
            }
        }
    }

    /// Creates and starts the container's task. Its own mounts are checked as runc checks them,
    /// and its volume subpaths are mounted in the guest for the time it takes to create the task
    /// (Moby's `safepath` mounts), so the runtime never resolves a subpath itself.
    async fn start_task(
        &self,
        container: &Container,
        user: &user::ProcessUser,
        env: Option<&[String]>,
        stdio: Stdio,
    ) -> Result<runtime::Started, Error> {
        let points = &container.record.mounts;
        mounts::check_proc(points).map_err(Error::InvalidParameter)?;
        let subpaths = self
            .volumes
            .mount_subpaths(container.id(), points, 0)
            .await
            .map_err(|error| match error {
                SubpathError::NotAccessible(message) => Error::NotFound(message),
                SubpathError::EscapesBase(message) => Error::InvalidParameter(message),
                SubpathError::Failed(message) => Error::Internal(message),
            })?;
        let started = self
            .runtime
            .start(container.id(), user, env, stdio)
            .await
            .map_err(|error| Self::process_failed(container, &error.to_string()));
        subpaths.release().await;
        started
    }

    /// The error for a process that could not be started, with Moby's exit code for it (`127`:
    /// not found, `126`: not executable) set on the container, which then is a client error.
    fn process_failed(container: &Container, message: &str) -> Error {
        match start_failure_code(message) {
            Some(code) => {
                container.state.send_modify(|state| state.exit_code = code);
                Error::InvalidParameter(message.to_owned())
            }
            None => Error::Internal(message.to_owned()),
        }
    }

    /// Cleans up after a failed start (Moby's deferred cleanup in `containerStart`). The caller
    /// holds the operation lock.
    async fn start_failed(&self, container: &Container, error: &Error) {
        let message = error.to_string();
        tracing::warn!(container = %container.id(), %message, "start failed");
        self.teardown_network(container).await;
        self.update_state(container, |state| {
            // Moby keeps an earlier nonzero exit code; a container never leaves it at zero.
            if state.exit_code == 0 {
                state.exit_code = EXIT_UNKNOWN;
            }
            state.error = message;
        });
        container.streams.abort();
        if container.record.host_config.auto_remove
            && let Err(error) = self.remove_locked(container, true).await
        {
            tracing::warn!(container = %container.id(), %error, "auto-remove failed");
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
        let mut timer = phase::Timer::new(&id, "exit");
        // The task cannot be signalled after wait succeeds. Its shim can close during
        // delete_task, while stop, restart and rm still need to wait for this cleanup.
        // Count only the running time towards the restart back-off reset.
        let mut ran_for = Duration::ZERO;
        if exit.is_ok() {
            container.state.send_modify(|state| {
                ran_for = state
                    .live_since
                    .take()
                    .map_or(Duration::ZERO, |at| at.elapsed());
            });
        }
        if tokio::time::timeout(DRAIN_TIMEOUT, drained).await.is_err() {
            tracing::debug!(container = %id, "output still open after the exit");
        }
        timer.mark("drain");
        // Independent: the shim deletes the task (cgroup, runtime state), the guest removes the
        // sandbox (its namespace outlives the exited process). Both end before the state
        // changes, as before.
        let (deleted, ()) = tokio::join!(
            self.runtime.delete_task(&id),
            self.teardown_network(&container)
        );
        if let Err(error) = deleted
            && !matches!(error, RuntimeError::NotFound(_))
        {
            tracing::warn!(container = %id, %error, "could not delete the exited task");
        }
        timer.mark("task and network");
        self.volumes.unmounted(&id, &container.record.mounts);
        // As Moby's cleanup after an exit: the container's exec instances are gone (a later
        // start or inspect of one answers 404), even if the container starts again.
        self.execs().retain(|_, exec| exec.container_id != id);
        let mut pending = None;
        self.update_state(&container, |state| {
            state.pid = 0;
            state.exits += 1;
            state.paused = false;
            health::monitor::on_stop(state);
            match &exit {
                Ok(exit) => {
                    state.exit_code = exit.code;
                    state.oom_killed = exit.oom_killed;
                    state.finished_at = Some(exit.at);
                    let policy = Policy::from_config(&state.restart_policy);
                    let exit = state.exit_info(ran_for);
                    pending = state.restart.should_restart(policy, &exit);
                }
                Err(error) => {
                    // The task is gone without an exit status (e.g. the VM stopped). No restart
                    // now: the runtime is likely gone too; `start_at_boot` brings it back.
                    state.live_since = None;
                    state.exit_code = LOST_EXIT_CODE;
                    state.error = error.to_string();
                    state.finished_at = Some(SystemTime::now());
                }
            }
            if pending.is_some() {
                state.status = Status::Restarting;
                state.restart_count += 1;
            } else {
                state.status = Status::Exited;
            }
        });
        let (code, oom_killed, started_at, finished_at) = {
            let state = container.state.borrow();
            (
                state.exit_code,
                state.oom_killed,
                state.started_at,
                state.finished_at,
            )
        };
        timer.mark("state");
        tracing::info!(container = %id, code, "exited");
        if oom_killed {
            self.emit(&container.record, "oom", &[]);
        }
        let ran = finished_at
            .zip(started_at)
            .and_then(|(finished, started)| finished.duration_since(started).ok())
            .unwrap_or_default();
        self.emit(
            &container.record,
            "die",
            &[
                ("exitCode", code.to_string()),
                ("execDuration", ran.as_secs().to_string()),
            ],
        );
        if let Some(pending) = pending {
            Arc::clone(&self).restart_after(container, pending).await;
            return;
        }
        if container.record.host_config.auto_remove {
            let _ops = container.ops.lock().await;
            // A restart may have started it again meanwhile; `rm -f` may have removed it.
            let state = container.state();
            if !state.running()
                && !state.removed
                && let Err(error) = self.remove_locked(&container, true).await
            {
                tracing::warn!(container = %id, %error, "auto-remove failed");
            }
        }
    }

    /// Starts the container again once the policy's delay is over, unless the restart is
    /// cancelled meanwhile. Sleeps only while the restart is pending.
    ///
    /// Boxed with an explicit `Send`: it starts a task whose monitor calls it again, and the
    /// compiler cannot prove a recursive future `Send` on its own.
    fn restart_after(
        self: Arc<Self>,
        container: Arc<Container>,
        pending: Pending,
    ) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(async move { self.restart_after_inner(&container, pending).await })
    }

    async fn restart_after_inner(self: &Arc<Self>, container: &Arc<Container>, pending: Pending) {
        let id = container.id();
        let count = container.state.borrow().restart_count;
        tracing::info!(
            container = %id,
            count,
            delay_ms = u64::try_from(pending.delay.as_millis()).unwrap_or(u64::MAX),
            "restarting per policy"
        );
        let mut receiver = container.state.subscribe();
        tokio::select! {
            () = tokio::time::sleep(pending.delay) => {}
            _ = receiver.wait_for(|state| !state.restart.is_pending(pending.ticket)) => {
                tracing::info!(container = %id, "restart cancelled");
                return;
            }
        }
        let _ops = container.ops.lock().await;
        let mut claimed = false;
        container
            .state
            .send_modify(|state| claimed = state.restart.take(pending.ticket));
        if !claimed {
            tracing::info!(container = %id, "restart cancelled");
            return;
        }
        if let Err(error) = self.start_locked(container).await {
            // As in Moby, a failed restart ends the restarts.
            tracing::warn!(container = %id, %error, "restart failed");
            self.update_state(container, |state| {
                if state.status == Status::Restarting {
                    state.status = Status::Exited;
                }
            });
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
        if !container.state().active() {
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
        let exited = |state: &State| !state.active();

        // No restart after this stop; a pending one is cancelled, which ends the stop already.
        container.stopped_by_hand(true);
        self.persist(container);
        if exited(&container.state()) {
            self.emit(&container.record, "stop", &[]);
            return Ok(());
        }

        if signal != signal::SIGKILL {
            self.signal(container, signal).await?;
            if container.wait_until(grace, exited).await {
                self.emit(&container.record, "stop", &[]);
                return Ok(());
            }
            tracing::info!(container = %container.id(), timeout, "did not stop in time; killing");
        }
        self.signal(container, signal::SIGKILL).await?;
        if container.wait_until(Some(KILL_TIMEOUT), exited).await {
            self.emit(&container.record, "stop", &[]);
            Ok(())
        } else {
            Err(Error::Internal(format!(
                "cannot stop container: {}: tried to kill container, but did not receive an exit \
                 event",
                container.id()
            )))
        }
    }

    /// An exit can arrive before or during the signal RPC. In either case the monitor
    /// already has the outcome. Never emit a kill event for an undelivered signal.
    /// A paused container is thawed after a signal that ends it, so the signal arrives
    /// ([`Self::thaw_after_signal`]).
    async fn signal_task(&self, container: &Container, signal: i32) -> Result<(), RuntimeError> {
        if container.state.borrow().live_since.is_none() {
            return Ok(());
        }
        let _freeze = container.freeze.lock().await;
        match self.runtime.kill(container.id(), signal).await {
            Ok(()) => {
                let thawed = self.thaw_after_signal(container, signal).await;
                self.emit_kill(&container.record, signal);
                if thawed {
                    self.resumed(container);
                }
                Ok(())
            }
            Err(_) if container.state.borrow().live_since.is_none() => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// For stop and forced removal a missing task is no error. Both wait for cleanup.
    async fn signal(&self, container: &Container, signal: i32) -> Result<(), Error> {
        match self.signal_task(container, signal).await {
            Ok(()) | Err(RuntimeError::NotFound(_)) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    fn emit_kill(&self, record: &Record, signal: i32) {
        self.emit(record, "kill", &[("signal", signal.to_string())]);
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
        let state = container.state();
        if !state.active() {
            return Err(not_running());
        }
        // As Moby: `SIGKILL` or the stop signal cancels restarts (any signal if the container has
        // no stop signal of its own); every kill counts as a manual stop for `unless-stopped`.
        container.stopped_by_hand(container.record.exits_on(signal));
        self.persist(&container);
        if state.status == Status::Restarting {
            // No process to signal.
            return Ok(());
        }
        match self.signal_task(&container, signal).await {
            Ok(()) => {}
            Err(RuntimeError::NotFound(_)) => return Err(not_running()),
            Err(error) => return Err(error.into()),
        }
        if signal == signal::SIGKILL {
            container
                .wait_until(Some(KILL_TIMEOUT), |state| !state.active())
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
        if state.active() {
            self.stop_locked(&container, timeout, signal).await?;
        }
        container.reset_restarts();
        self.start_locked(&container).await?;
        self.emit(&container.record, "restart", &[]);
        Ok(())
    }

    /// `DELETE /containers/{id}`; `force` kills a running container first, `remove_volumes`
    /// removes its anonymous volumes (`docker rm -v`).
    pub async fn remove(
        &self,
        reference: &str,
        force: bool,
        remove_volumes: bool,
    ) -> Result<(), Error> {
        let container = self.get(reference)?;
        let _ops = container.ops.lock().await;
        let state = container.state();
        if state.removed {
            return Err(Error::NoSuchContainer(reference.to_owned()));
        }
        if state.active() {
            if !force && state.paused {
                return Err(Error::Conflict(format!(
                    "cannot remove container \"{}\": container is paused and must be unpaused \
                     first",
                    container.record.name.get()
                )));
            }
            if !force {
                let what = if state.running() {
                    "running"
                } else {
                    "restarting"
                };
                return Err(Error::Conflict(format!(
                    "cannot remove container \"{}\": container is {what}: stop the container \
                     before removing or force remove",
                    container.record.name.get()
                )));
            }
            container.stopped_by_hand(true);
            self.persist(&container);
            if container.state().running() {
                self.signal(&container, signal::SIGKILL).await?;
            }
            if !container
                .wait_until(Some(KILL_TIMEOUT), |state| !state.active())
                .await
            {
                return Err(Error::Internal(format!(
                    "could not kill running container {}, cannot remove",
                    container.id()
                )));
            }
        }
        self.remove_locked(&container, remove_volumes).await
    }

    async fn remove_locked(
        &self,
        container: &Container,
        remove_volumes: bool,
    ) -> Result<(), Error> {
        self.update_state(container, |state| state.status = Status::Removing);
        container.exports_ended().await;
        match self.runtime.remove(container.id()).await {
            Ok(()) | Err(RuntimeError::NotFound(_)) => {}
            Err(error) => {
                self.update_state(container, |state| {
                    state.status = Status::Dead;
                    state.error = error.to_string();
                });
                return Err(Error::Internal(format!(
                    "unable to remove filesystem for {}: {error}",
                    container.id()
                )));
            }
        }
        if container
            .record
            .mounts
            .iter()
            .any(|point| point.subpath_base().is_some())
        {
            // Left over if a daemon stopped while it started the container.
            self.volumes.unmount_subpaths(container.id()).await;
        }
        {
            // Moby's `cleanupContainer`: every name of the container goes, and so do the names
            // its own links gave to others.
            let mut index = self.index();
            let name = container.record.name.get();
            index.by_id.remove(container.id());
            index.names.retain(|_, owner| owner != container.id());
            for alias in index.links.delete(container.id(), &name) {
                index.names.remove(&links::full_name(&name, &alias));
            }
        }
        self.execs()
            .retain(|_, exec| exec.container_id != container.id());
        logs::remove(&self.dir.join(container.id()));
        self.volumes
            .detach(container.id(), &container.record.mounts, remove_volumes)
            .await;
        if let Err(error) = self.store.remove(container.id()) {
            tracing::warn!(container = %container.id(), %error, "could not delete the stored container");
        }
        container.state.send_modify(|state| state.removed = true);
        self.emit(&container.record, "destroy", &[]);
        tracing::info!(container = %container.id(), "removed");
        Ok(())
    }

    /// `POST /containers/{id}/update`: only the restart policy can change; resource limits are
    /// refused unless they are all unset. Returns warnings for the client.
    pub async fn update(&self, reference: &str, body: UpdateBody) -> Result<Vec<String>, Error> {
        if let Some(field) = body.resource_change() {
            return Err(Error::InvalidParameter(format!(
                "updating {field} is not supported by Hafen yet; only the restart policy can be \
                 updated"
            )));
        }
        let mut policy = body.restart_policy;
        let keep = policy.name.is_empty();
        policy
            .validate_and_default()
            .map_err(|error| Error::InvalidParameter(error.to_string()))?;
        let container = self.get(reference)?;
        let _ops = container.ops.lock().await;
        if container.state().removed {
            return Err(Error::NoSuchContainer(reference.to_owned()));
        }
        if keep {
            return Ok(Vec::new());
        }
        if container.record.host_config.auto_remove && policy.name != "no" {
            return Err(Error::Conflict(
                "Restart policy cannot be updated because AutoRemove is enabled for the container"
                    .to_owned(),
            ));
        }
        tracing::info!(container = %container.id(), policy = %policy.name, "restart policy updated");
        self.update_state(&container, |state| state.restart_policy = policy);
        self.emit(&container.record, "update", &[]);
        Ok(Vec::new())
    }

    /// `POST /containers/{id}/rename` (Moby's `ContainerRename`): gives the container `new_name`
    /// and frees its old name. The ID, state, process, logs, exec instances, mounts and
    /// addresses stay; a running container's interfaces answer to the new name at once. Any
    /// failure leaves the old name in place.
    pub async fn rename(&self, reference: &str, new_name: &str) -> Result<(), Error> {
        if reference.is_empty() || new_name.is_empty() {
            return Err(Error::InvalidParameter(
                "Neither old nor new names may be empty".to_owned(),
            ));
        }
        let container = self.get(reference)?;
        let _ops = container.ops.lock().await;
        if container.state().removed {
            return Err(Error::NoSuchContainer(reference.to_owned()));
        }
        let new_name = if new_name.starts_with('/') {
            new_name.to_owned()
        } else {
            format!("/{new_name}")
        };
        let old_name = container.record.name.get();
        if new_name == old_name {
            return Err(Error::InvalidParameter(
                "Renaming a container with the same name as its current name".to_owned(),
            ));
        }
        if !names::is_valid_name(&new_name[1..]) {
            return Err(Error::InvalidParameter(format!(
                "Invalid container name ({new_name}), only [a-zA-Z0-9][a-zA-Z0-9_.-] are allowed"
            )));
        }
        self.reserve_rename(&container, &new_name)
            .map_err(|error| match error {
                Error::Conflict(message) => {
                    Error::Conflict(format!("Error when allocating new name: {message}"))
                }
                other => other,
            })?;
        if let Err(error) = self.store.rename(container.id(), &new_name) {
            self.end_rename(&container, &new_name, &old_name);
            return Err(Error::Internal(format!(
                "cannot store the new name of container {}: {error}",
                container.id()
            )));
        }
        if let Err(error) = self.rename_network(&container).await {
            self.end_rename(&container, &new_name, &old_name);
            if let Err(error) = self.store.rename(container.id(), &old_name) {
                tracing::error!(container = %container.id(), %error, "cannot store the old name again");
            }
            self.reapply_network(&container).await;
            return Err(error);
        }
        self.end_rename(&container, &old_name, &new_name);
        tracing::info!(container = %container.id(), old = %old_name, new = %new_name, "renamed");
        self.emit(&container.record, "rename", &[("oldName", old_name)]);
        Ok(())
    }

    /// Reserves `name` for `container` and makes it the container's name, in one step under the
    /// index lock; its old name stays reserved for it until [`Self::end_rename`]. Fails with a
    /// conflict if another container has `name`.
    fn reserve_rename(&self, container: &Container, name: &str) -> Result<(), Error> {
        let mut index = self.index();
        if let Some(owner) = index.names.get(name) {
            return Err(name_conflict(name, owner));
        }
        index
            .names
            .insert(name.to_owned(), container.id().to_owned());
        container.record.name.set(name.to_owned());
        Ok(())
    }

    /// Ends a rename that [`Self::reserve_rename`] began: frees `release` and leaves the
    /// container named `keep` (the new name on success, the old one to roll back).
    fn end_rename(&self, container: &Container, release: &str, keep: &str) {
        let mut index = self.index();
        if index
            .names
            .get(release)
            .is_some_and(|owner| owner == container.id())
        {
            index.names.remove(release);
        }
        // Moby's `ContainerRename`: the names of the container's links follow its name.
        for (alias, link) in index.links.children(container.id()) {
            if index
                .names
                .remove(&links::full_name(release, &alias))
                .is_some()
            {
                index
                    .names
                    .insert(links::full_name(keep, &alias), link.child);
            }
        }
        container.record.name.set(keep.to_owned());
    }

    /// `DELETE /containers/{parent}/{alias}?link=1` (Moby's `rmLink`): removes the link `name`
    /// and leaves both containers. The parent's `/etc/hosts` loses the child's line.
    pub async fn remove_link(&self, name: &str) -> Result<(), Error> {
        let name = if name.starts_with('/') {
            name.to_owned()
        } else {
            format!("/{name}")
        };
        self.get(&name)?;
        let (parent_name, alias) = name.rsplit_once('/').unwrap_or_default();
        if parent_name.is_empty() {
            return Err(Error::Internal(
                "Conflict, cannot remove the default link name of the container".to_owned(),
            ));
        }
        let parent = {
            let mut index = self.index();
            let parent = index
                .names
                .get(parent_name)
                .and_then(|id| index.by_id.get(id))
                .cloned()
                .ok_or_else(|| {
                    Error::Internal(format!(
                        "Cannot get parent {parent_name} for link name {name}"
                    ))
                })?;
            index.names.remove(&name);
            index.links.unlink(parent.id(), alias);
            parent
        };
        self.unlink_network(&parent, alias).await;
        tracing::info!(container = %parent.id(), link = %name, "link removed");
        Ok(())
    }

    /// Starts the containers that their restart policy brings back once the runtime is up again
    /// after a daemon or VM start (Moby's `daemon.restore`): see [`restart::start_at_boot`].
    /// Call it after the containers' state is restored and the runtime answers. Returns the IDs
    /// it started; failures are logged.
    pub async fn start_at_boot(self: &Arc<Self>) -> Vec<String> {
        let mut started = Vec::new();
        for container in self.all() {
            let _ops = container.ops.lock().await;
            let state = container.state();
            if state.removed || state.status != Status::Exited {
                continue;
            }
            let policy = Policy::from_config(&state.restart_policy);
            let exit = state.exit_info(Duration::ZERO);
            if !restart::start_at_boot(policy, &exit, state.started_at.is_some()) {
                continue;
            }
            container.reset_restarts();
            match self.start_locked(&container).await {
                Ok(()) => started.push(container.id().to_owned()),
                Err(error) => {
                    tracing::warn!(container = %container.id(), %error, "start at boot failed");
                }
            }
        }
        started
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
                // An exit ends it even if the policy restarts the container, as in Moby.
                WaitCondition::NotRunning => {
                    !state.active() || state.exits > exits || state.removed
                }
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

    /// `GET /containers/{id}/changes` (`docker diff`): `[{"Path", "Kind"}]`, or `null` if
    /// nothing changed, as Moby encodes an empty list.
    pub async fn changes(&self, reference: &str) -> Result<Value, Error> {
        let container = self.get(reference)?;
        let started = container.state().started_at.is_some();
        let changes = self.runtime.changes(container.id(), started).await?;
        if changes.is_empty() {
            return Ok(Value::Null);
        }
        Ok(Value::Array(
            changes
                .into_iter()
                .map(|change| serde_json::json!({"Path": change.path, "Kind": change.kind as u8}))
                .collect(),
        ))
    }

    /// `GET /containers/{id}/json`; `size` adds `SizeRw` and `SizeRootFs` from the runtime.
    pub async fn inspect(&self, reference: &str, size: bool) -> Result<Value, Error> {
        let mut body = self.inspect_now(reference, size)?;
        if size && let Some(id) = body["Id"].as_str().map(str::to_owned) {
            self.add_layer_size(&id, &mut body).await;
        }
        Ok(body)
    }

    /// Writes the container's sizes into its inspect or list entry; zero if the runtime cannot
    /// tell (a container it lost), as an entry must not fail the whole list.
    async fn add_layer_size(&self, id: &str, body: &mut Value) {
        let size = match self.runtime.layer_size(id).await {
            Ok(size) => size.unwrap_or_default(),
            Err(error) => {
                tracing::warn!(container = %id, %error, "cannot measure the container's size");
                runtime::LayerSize::default()
            }
        };
        body["SizeRw"] = size.rw.into();
        body["SizeRootFs"] = size.root_fs.into();
    }

    fn inspect_now(&self, reference: &str, size: bool) -> Result<Value, Error> {
        let container = self.get(reference)?;
        let mut exec_ids: Vec<String> = self
            .execs()
            .values()
            .filter(|exec| exec.container_id == container.id() && exec.state.borrow().running)
            .map(|exec| exec.id.clone())
            .collect();
        exec_ids.sort();
        let net = container.net_state();
        let paths = self.sandbox_paths(container.id(), &net);
        let mut body = views::inspect(
            &container.record,
            &container.state(),
            &net,
            paths.as_ref(),
            &exec_ids,
            size,
            SystemTime::now(),
        );
        // Moby's `getInspectData`: the legacy links as they are now (`/child:/parent/alias`),
        // not the request's; `null` without any, also on user-defined networks.
        let parent_name = container.record.name.get();
        let children = {
            let index = self.index();
            index
                .links
                .children(container.id())
                .into_iter()
                .map(|(alias, link)| {
                    let child = index
                        .by_id
                        .get(&link.child)
                        .map_or(link.child_name, |child| child.record.name.get());
                    format!("{child}:{}", links::full_name(&parent_name, &alias))
                })
                .collect::<Vec<String>>()
        };
        body["HostConfig"]["Links"] = if children.is_empty() {
            Value::Null
        } else {
            serde_json::json!(children)
        };
        Ok(body)
    }

    /// `GET /containers/json`, shaped for the request's API `version`.
    pub async fn list(&self, query: &Query, version: ApiVersion) -> Result<Vec<Value>, Error> {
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
            version,
            names: HashMap::new(),
        };
        {
            let index = self.index();
            options.names = index
                .by_id
                .keys()
                .map(|id| (id.clone(), index.names_of(id)))
                .collect();
        }
        options.before = self.filter_container(&options.filters, "before")?;
        options.since = self.filter_container(&options.filters, "since")?;
        let size = options.size;
        let mut list = views::list(&self.snapshot(), options, SystemTime::now())?;
        if size {
            for entry in &mut list {
                if let Some(id) = entry["Id"].as_str().map(str::to_owned) {
                    self.add_layer_size(&id, entry).await;
                }
            }
        }
        Ok(list)
    }

    /// The container list of Hafen's own API: what `GET /containers/json` (with `all`, without
    /// filters) lists, typed.
    #[must_use]
    pub fn summaries(&self, all: bool) -> Vec<Summary> {
        views::summaries(&self.snapshot(), all, SystemTime::now())
    }

    /// Every container's record and current state, newest first, as Moby lists them.
    fn snapshot(&self) -> Vec<(Record, State, NetState)> {
        let mut containers: Vec<(Record, State, NetState)> = self
            .all()
            .iter()
            .map(|c| (c.record.clone(), c.state(), c.net_state()))
            .collect();
        containers.sort_by_key(|(record, _, _)| std::cmp::Reverse(record.created));
        containers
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
        if container.state.borrow().paused {
            return Err(Error::Conflict(format!(
                "container {reference} is paused, unpause the container before attach"
            )));
        }
        let config = &container.record.config;
        let replay = if logs {
            Self::read_log(&container)?
        } else {
            Vec::new()
        };
        // Moby publishes it once the log is replayed, before streaming.
        self.emit(&container.record, "attach", &[]);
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
            .map_err(Error::from)?;
        self.emit(
            &container.record,
            "resize",
            &[("height", height.to_string()), ("width", width.to_string())],
        );
        Ok(())
    }

    /// `POST /containers/{id}/exec`: returns the new exec instance's ID.
    pub fn exec_create(&self, reference: &str, config: ExecConfig) -> Result<String, Error> {
        let container = self.get(reference)?;
        if container.state().status == Status::Restarting {
            return Err(Error::Conflict(format!(
                "Container {} is restarting, wait until the container is running",
                container.id()
            )));
        }
        if !container.state().running() {
            return Err(Error::Conflict(format!(
                "container {} is not running",
                container.id()
            )));
        }
        if container.state.borrow().paused {
            return Err(Error::Conflict(pause::exec_paused(reference)));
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
        self.emit_exec(&exec, "exec_create", &[]);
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

    /// Whether the container of `exec` can run it now (Moby's `getExecConfig`): it must exist,
    /// run and be neither paused nor restarting. Checked before the instance is claimed, so a
    /// refused start can be repeated.
    pub fn exec_ready(&self, exec: &Exec) -> Result<(), Error> {
        let container = self.get_by_id(&exec.container_id)?;
        let state = container.state.borrow();
        if state.status == Status::Restarting {
            return Err(Error::Conflict(format!(
                "Container {} is restarting, wait until the container is running",
                container.id()
            )));
        }
        if !state.running() {
            return Err(Error::Conflict(format!(
                "container {} is not running",
                container.id()
            )));
        }
        if state.paused {
            return Err(Error::Conflict(pause::exec_paused(container.id())));
        }
        Ok(())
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
                self.emit_exec(exec, "exec_start", &[]);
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
                let code = start_failure_code(&message).unwrap_or(126);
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
        if container.state.borrow().paused {
            return Err(pause::exec_paused(container.id()));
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
            env: spec::process_env(
                &record.config,
                config.tty,
                &self.link_env(&container).map_err(|e| e.to_string())?,
                &config.env,
            ),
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
        self.emit_exec(&exec, "exec_die", &[("exitCode", code.to_string())]);
    }

    /// Publishes an exec event of the container as Moby does: `exec_create` and `exec_start`
    /// carry the command in the action (`exec_start: sh -c date`), all carry `execID`.
    fn emit_exec(&self, exec: &Exec, action: &str, extra: &[(&str, String)]) {
        let Ok(container) = self.get_by_id(&exec.container_id) else {
            return;
        };
        let action = if action == "exec_die" {
            action.to_owned()
        } else {
            let command = exec.config.cmd.as_deref().unwrap_or_default().join(" ");
            format!("{action}: {command}")
        };
        let mut attributes = vec![("execID", exec.id.clone())];
        attributes.extend(extra.iter().cloned());
        self.emit(&container.record, &action, &attributes);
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

/// The attributes the container's log entries carry ([`logs::extra_attributes`]).
fn log_attributes(config: &Config, host_config: &HostConfig) -> logs::Attributes {
    logs::extra_attributes(
        host_config.extra.get("LogConfig"),
        &config.labels,
        &config.env,
    )
}

/// Moby's exit code for a process that could not be started (`setExitCodeFromError`): `127` if
/// it was not found, `126` if it cannot be run; `None` for other failures.
pub(crate) fn start_failure_code(message: &str) -> Option<i64> {
    let lower = message.to_ascii_lowercase();
    if lower.contains("not found") || lower.contains("no such file") {
        Some(127)
    } else if lower.contains("permission denied") {
        Some(126)
    } else {
        None
    }
}

fn parse_signal(raw: &str) -> Result<i32, Error> {
    signal::parse(raw).map_err(|error| Error::InvalidParameter(error.to_string()))
}

/// What Hafen accepts but does not act on yet, as create warnings the CLI prints.
fn warnings(host: &HostConfig, networking: bool) -> Vec<String> {
    let mut warnings = Vec::new();
    if !networking && (!host.port_bindings.is_empty() || host.publish_all_ports) {
        warnings.push("Published ports are not supported by Hafen yet; ignoring them.".to_owned());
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
mod event_tests;
#[cfg(test)]
mod health_tests;
#[cfg(test)]
mod lifecycle_tests;
#[cfg(test)]
mod pause_tests;
#[cfg(test)]
mod state_tests;
#[cfg(test)]
mod tests;

//! The app's link to `hafend`: one gRPC connection through `hafen-client` (ADR-003).
//!
//! A dedicated thread runs a small tokio runtime. It connects to the daemon's socket, reads
//! `GetInfo` and the container list, then waits on the daemon's event stream: every event triggers
//! a refresh (bursts are coalesced). Nothing is polled while the engine is idle; only while the VM
//! is starting or stopping (states without events) does it refresh once a second. When the daemon
//! goes away, the link retries with exponential back-off (1 s up to 15 s), or at once when the user
//! asks. The UI reads [`Snapshot`]s from a `watch` channel and sends [`Command`]s.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use hafen_client::Client;
use hafen_client::v1::{
    ContainerLogsRequest, DataDiskState, GetInfoRequest, GetInfoResponse, ListContainersRequest,
    RestartContainerRequest, StartContainerRequest, StopContainerRequest, SubscribeEventsRequest,
    VmState,
};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;

/// How the app is connected to the daemon.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Link {
    /// Dialing the socket.
    Connecting,
    /// Connected; `info` and `containers` are live.
    Connected,
    /// Not reachable; the next attempt is in `retry_in`.
    Disconnected { reason: String, retry_in: Duration },
}

/// The VM's lifecycle state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Vm {
    Unknown,
    Disabled,
    Starting,
    Running,
    Stopping,
    Stopped,
    Failed,
}

impl Vm {
    fn from_info(info: &GetInfoResponse) -> Self {
        match VmState::try_from(info.vm_state).unwrap_or(VmState::Unspecified) {
            VmState::Disabled => Self::Disabled,
            VmState::Starting => Self::Starting,
            VmState::Running => Self::Running,
            VmState::Stopping => Self::Stopping,
            VmState::Stopped => Self::Stopped,
            VmState::Failed => Self::Failed,
            VmState::Unspecified if info.vm_running => Self::Running,
            VmState::Unspecified => Self::Unknown,
        }
    }

    /// States that change without a daemon event, so the link refreshes while in them.
    #[must_use]
    pub(crate) fn is_transitional(self) -> bool {
        matches!(self, Self::Starting | Self::Stopping)
    }

    #[must_use]
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Unknown => "Unknown",
            Self::Disabled => "Disabled (--no-vm)",
            Self::Starting => "Starting",
            Self::Running => "Running",
            Self::Stopping => "Stopping",
            Self::Stopped => "Stopped",
            Self::Failed => "Failed",
        }
    }
}

/// What `GetInfo` reports, reduced to what the app shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Engine {
    pub(crate) version: String,
    pub(crate) vm: Vm,
    pub(crate) vm_error: String,
    pub(crate) containerd_version: String,
    pub(crate) containerd_error: String,
    /// "Mounted, 3.1 GB of 64 GB used" or why there is none.
    pub(crate) data_disk: String,
}

impl Engine {
    #[must_use]
    pub(crate) fn from_info(info: &GetInfoResponse) -> Self {
        let data_disk = info.data_disk.as_ref().map_or_else(
            || "Not reported".to_owned(),
            |disk| match DataDiskState::try_from(disk.state).unwrap_or(DataDiskState::Unspecified) {
                DataDiskState::Mounted => format!(
                    "Mounted, {} of {} used",
                    bytes(disk.fs_used_bytes),
                    bytes(disk.fs_size_bytes)
                ),
                DataDiskState::Attached => format!("Attached ({})", bytes(disk.image_size_bytes)),
                DataDiskState::Disabled => "Disabled: container data is kept in memory".to_owned(),
                DataDiskState::Failed => format!("Failed: {}", disk.error),
                DataDiskState::Unspecified => "Unknown".to_owned(),
            },
        );
        Self {
            version: info.version.clone(),
            vm: Vm::from_info(info),
            vm_error: info.vm_error.clone(),
            containerd_version: info.containerd_version.clone(),
            containerd_error: info.containerd_error.clone(),
            data_disk,
        }
    }
}

/// Human-readable size (decimal units, as Finder shows them).
#[must_use]
pub(crate) fn bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    #[allow(clippy::cast_precision_loss, reason = "display only")]
    let mut value = n as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{n} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// One container, as `hafen.v1.ContainerService.List` reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Container {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) image: String,
    /// Docker's state token: "running", "exited", "created", "paused", "restarting", "dead".
    pub(crate) state: String,
    /// Docker's status text: "Up 3 minutes", "Exited (0) 2 hours ago".
    pub(crate) status: String,
    pub(crate) ports: Vec<String>,
}

impl Container {
    #[must_use]
    pub(crate) fn short_id(&self) -> &str {
        self.id.get(..12).unwrap_or(&self.id)
    }

    #[must_use]
    pub(crate) fn is_running(&self) -> bool {
        matches!(self.state.as_str(), "running" | "restarting")
    }
}

/// The latest known daemon state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Snapshot {
    pub(crate) socket: PathBuf,
    pub(crate) link: Link,
    /// Last `GetInfo` while connected; kept (stale) while reconnecting.
    pub(crate) engine: Option<Engine>,
    /// Last container list; `None` until the first successful list.
    pub(crate) containers: Option<Vec<Container>>,
    /// Why the last container list failed, if it did.
    pub(crate) containers_error: Option<String>,
    /// The last daemon event ("container start web"), for the activity line.
    pub(crate) last_event: Option<String>,
    pub(crate) updated: Option<SystemTime>,
    /// `hafend`'s Docker API socket, if known and present (for `DOCKER_HOST` examples).
    pub(crate) docker_socket: Option<PathBuf>,
    /// Operations in flight, by container ID.
    pub(crate) busy: BTreeMap<String, Op>,
    /// The last failed operation: container ID and Docker's message.
    pub(crate) action_error: Option<(String, String)>,
}

impl Snapshot {
    pub(crate) fn new(socket: PathBuf) -> Self {
        Self {
            socket,
            link: Link::Connecting,
            engine: None,
            containers: None,
            containers_error: None,
            last_event: None,
            updated: None,
            docker_socket: None,
            busy: BTreeMap::new(),
            action_error: None,
        }
    }

    /// Running containers (0 if unknown).
    #[must_use]
    pub(crate) fn running(&self) -> usize {
        self.containers
            .as_ref()
            .map_or(0, |c| c.iter().filter(|c| c.is_running()).count())
    }
}

/// A lifecycle operation on one container.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Op {
    Start,
    Stop,
    Restart,
}

impl Op {
    /// "Starting…" while it runs.
    #[must_use]
    pub(crate) fn progress(self) -> &'static str {
        match self {
            Self::Start => "Starting…",
            Self::Stop => "Stopping…",
            Self::Restart => "Restarting…",
        }
    }

    #[must_use]
    pub(crate) fn verb(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Restart => "restart",
        }
    }
}

/// What a log subscription delivers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LogEvent {
    /// Raw bytes of one stream (may end mid-line).
    Chunk { data: Vec<u8>, stderr: bool },
    /// The stream ended: `None` normally (the container stopped or was not running), or why not.
    End(Option<String>),
}

/// Requests from the UI.
#[derive(Debug)]
pub(crate) enum Command {
    /// Read `GetInfo` and the list again now.
    Refresh,
    /// Retry the connection now (while disconnected).
    Reconnect,
    /// Start, stop or restart a container (by full ID).
    Container { id: String, op: Op },
    /// Stream a container's log: the last `tail` entries (0: all), then new output while it runs.
    /// Dropping the receiver cancels the stream.
    Logs {
        id: String,
        tail: u32,
        events: mpsc::UnboundedSender<LogEvent>,
    },
}

/// Retry delays: 1, 2, 4, 8, 15, 15, … seconds.
#[derive(Debug, Default)]
pub(crate) struct Backoff {
    attempt: u32,
}

impl Backoff {
    pub(crate) fn next_delay(&mut self) -> Duration {
        let secs = 1u64.checked_shl(self.attempt).unwrap_or(u64::MAX).min(15);
        self.attempt = self.attempt.saturating_add(1);
        Duration::from_secs(secs)
    }

    pub(crate) fn reset(&mut self) {
        self.attempt = 0;
    }
}

/// The UI's handle on the link thread.
#[derive(Debug, Clone)]
pub(crate) struct DaemonLink {
    commands: mpsc::UnboundedSender<Command>,
    snapshots: watch::Receiver<Snapshot>,
}

impl DaemonLink {
    /// An isolated command channel for GPUI tests and offscreen fixtures.
    #[cfg(any(test, feature = "snapshots"))]
    pub(crate) fn isolated(snapshot: Snapshot) -> (Self, mpsc::UnboundedReceiver<Command>) {
        let (commands, receiver) = mpsc::unbounded_channel();
        let (_, snapshots) = watch::channel(snapshot);
        (
            Self {
                commands,
                snapshots,
            },
            receiver,
        )
    }

    /// Starts the link thread for the daemon at `socket`.
    pub(crate) fn spawn(socket: PathBuf, docker_socket: Option<PathBuf>) -> std::io::Result<Self> {
        let (commands, command_rx) = mpsc::unbounded_channel();
        let (snapshot_tx, snapshots) = watch::channel(Snapshot::new(socket.clone()));
        std::thread::Builder::new()
            .name("hafend-link".into())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build();
                match runtime {
                    Ok(runtime) => {
                        runtime.block_on(run(socket, docker_socket, command_rx, snapshot_tx));
                    }
                    Err(error) => {
                        tracing::error!(%error, "could not start the daemon link runtime");
                    }
                }
            })?;
        Ok(Self {
            commands,
            snapshots,
        })
    }

    /// Subscribes to a container's log; drop the receiver to stop.
    pub(crate) fn logs(&self, id: String, tail: u32) -> mpsc::UnboundedReceiver<LogEvent> {
        let (events, receiver) = mpsc::unbounded_channel();
        self.send(Command::Logs { id, tail, events });
        receiver
    }

    pub(crate) fn send(&self, command: Command) {
        // The thread only ends with the app.
        self.commands.send(command).ok();
    }

    /// A receiver of snapshots (`changed().await` wakes on every update).
    #[must_use]
    pub(crate) fn subscribe(&self) -> watch::Receiver<Snapshot> {
        self.snapshots.clone()
    }

    #[must_use]
    pub(crate) fn current(&self) -> Snapshot {
        self.snapshots.borrow().clone()
    }
}

enum Flow {
    Reconnect(String),
    Quit,
}

async fn run(
    socket: PathBuf,
    docker_socket: Option<PathBuf>,
    mut commands: mpsc::UnboundedReceiver<Command>,
    snapshots: watch::Sender<Snapshot>,
) {
    let mut backoff = Backoff::default();
    loop {
        snapshots.send_modify(|s| s.link = Link::Connecting);
        let reason = match Client::connect(&socket).await {
            Ok(client) => {
                tracing::info!(socket = %socket.display(), "connected to hafend");
                backoff.reset();
                match session(&client, docker_socket.as_deref(), &mut commands, &snapshots).await {
                    Flow::Quit => return,
                    Flow::Reconnect(reason) => reason,
                }
            }
            Err(error) => connect_reason(&error),
        };
        let retry_in = backoff.next_delay();
        tracing::debug!(%reason, ?retry_in, "hafend not reachable");
        snapshots.send_modify(|s| {
            s.link = Link::Disconnected {
                reason: reason.clone(),
                retry_in,
            };
        });
        tokio::select! {
            () = tokio::time::sleep(retry_in) => {}
            command = commands.recv() => {
                if command.is_none() {
                    return;
                }
                backoff.reset();
            }
        }
    }
}

fn connect_reason(error: &hafen_client::Error) -> String {
    // tonic hides the cause in its message; walk the chain to the I/O error.
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(current) = source {
        if let Some(io) = current.downcast_ref::<std::io::Error>() {
            match io.kind() {
                std::io::ErrorKind::NotFound => return "hafend is not running (no socket)".into(),
                std::io::ErrorKind::ConnectionRefused => {
                    return "hafend is not running (connection refused)".into();
                }
                std::io::ErrorKind::PermissionDenied => {
                    return "no permission to open the hafend socket".into();
                }
                _ => return format!("could not connect to hafend: {io}"),
            }
        }
        source = current.source();
    }
    error.to_string()
}

/// The Docker socket for examples: the one the daemon reports (`GetInfo.docker_socket`), or, from
/// daemons that do not report it, the app's own guess. A reported path that is not a usable
/// socket yields none, never the guess, which could belong to another Docker daemon.
fn docker_socket_for(reported: &str, fallback: Option<&Path>) -> Option<PathBuf> {
    if reported.is_empty() {
        usable_socket(fallback)
    } else {
        usable_socket(Some(Path::new(reported)))
    }
}

/// The socket, if it exists and is a socket (hafend may have been started with another one).
fn usable_socket(path: Option<&Path>) -> Option<PathBuf> {
    use std::os::unix::fs::FileTypeExt as _;
    let path = path?;
    std::fs::metadata(path)
        .ok()
        .filter(|m| m.file_type().is_socket())
        .map(|_| path.to_owned())
}

async fn refresh(
    client: &Client,
    docker_socket: Option<&Path>,
    snapshots: &watch::Sender<Snapshot>,
) -> Result<Vm, String> {
    let info = client
        .system()
        .get_info(GetInfoRequest {})
        .await
        .map_err(|status| format!("GetInfo failed: {}", status.message()))?
        .into_inner();
    let engine = Engine::from_info(&info);
    let vm = engine.vm;
    let list = client
        .containers()
        .list(ListContainersRequest { all: true })
        .await;
    let docker_socket = docker_socket_for(&info.docker_socket, docker_socket);
    snapshots.send_modify(|s| {
        s.link = Link::Connected;
        s.engine = Some(engine);
        s.docker_socket = docker_socket;
        match list {
            Ok(response) => {
                let mut containers: Vec<Container> = response
                    .into_inner()
                    .containers
                    .into_iter()
                    .map(|c| Container {
                        id: c.id,
                        name: c.name,
                        image: c.image,
                        state: c.state,
                        status: c.status,
                        ports: c.ports,
                    })
                    .collect();
                // Running first, then by name: what a user looks for first.
                containers.sort_by(|a, b| {
                    b.is_running()
                        .cmp(&a.is_running())
                        .then(a.name.cmp(&b.name))
                });
                tracing::debug!(vm = vm.label(), containers = containers.len(), "refreshed");
                s.containers = Some(containers);
                s.containers_error = None;
            }
            Err(status) => s.containers_error = Some(status.message().to_owned()),
        }
        s.updated = Some(SystemTime::now());
    });
    Ok(vm)
}

async fn session(
    client: &Client,
    docker_socket: Option<&Path>,
    commands: &mut mpsc::UnboundedReceiver<Command>,
    snapshots: &watch::Sender<Snapshot>,
) -> Flow {
    let mut vm = match refresh(client, docker_socket, snapshots).await {
        Ok(vm) => vm,
        Err(reason) => return Flow::Reconnect(reason),
    };
    let mut events = match client
        .events()
        .subscribe(SubscribeEventsRequest::default())
        .await
    {
        Ok(response) => response.into_inner(),
        Err(status) => return Flow::Reconnect(format!("event stream: {}", status.message())),
    };
    // Operations run beside the event loop (a stop may take the container's stop timeout); they
    // end with the session, as their results would describe a daemon that went away.
    let mut actions: JoinSet<(String, Op, Result<(), String>)> = JoinSet::new();
    let _clear_busy = ClearBusy(snapshots);
    loop {
        let transitional = vm.is_transitional();
        tokio::select! {
            message = events.message() => match message {
                Ok(Some(event)) => {
                    let actor = event
                        .attributes
                        .get("name")
                        .cloned()
                        .unwrap_or_else(|| event.actor_id.chars().take(12).collect());
                    let line = format!("{} {} {}", event.r#type, event.action, actor);
                    snapshots.send_modify(|s| s.last_event = Some(line));
                    // Coalesce a burst (e.g. create, attach, start) into one refresh.
                    tokio::time::sleep(Duration::from_millis(60)).await;
                }
                Ok(None) => return Flow::Reconnect("hafend closed the event stream".to_owned()),
                Err(status) => return Flow::Reconnect(format!("hafend went away: {}", status.message())),
            },
            command = commands.recv() => match command {
                None => return Flow::Quit,
                Some(Command::Refresh | Command::Reconnect) => {}
                Some(Command::Container { id, op }) => {
                    let started = snapshots.send_if_modified(|s| {
                        if s.busy.contains_key(&id) {
                            return false;
                        }
                        s.busy.insert(id.clone(), op);
                        s.action_error = None;
                        true
                    });
                    if started {
                        let client = client.clone();
                        actions.spawn(async move {
                            let result = container_op(&client, &id, op).await;
                            (id, op, result)
                        });
                    }
                    continue;
                }
                Some(Command::Logs { id, tail, events }) => {
                    tokio::spawn(stream_logs(client.clone(), id, tail, events));
                    continue;
                }
            },
            Some(done) = actions.join_next(), if !actions.is_empty() => {
                if let Ok((id, op, result)) = done {
                    if let Err(message) = &result {
                        tracing::info!(container = %id, op = op.verb(), %message, "operation failed");
                    }
                    snapshots.send_modify(|s| {
                        s.busy.remove(&id);
                        if let Err(message) = result {
                            s.action_error = Some((id, message));
                        }
                    });
                }
            },
            () = tokio::time::sleep(Duration::from_secs(1)), if transitional => {}
        }
        vm = match refresh(client, docker_socket, snapshots).await {
            Ok(vm) => vm,
            Err(reason) => return Flow::Reconnect(reason),
        };
    }
}

/// Clears the busy markers when a session ends, so no button stays disabled after a reconnect.
struct ClearBusy<'a>(&'a watch::Sender<Snapshot>);

impl Drop for ClearBusy<'_> {
    fn drop(&mut self) {
        self.0.send_if_modified(|s| {
            let had = !s.busy.is_empty();
            s.busy.clear();
            had
        });
    }
}

async fn container_op(client: &Client, id: &str, op: Op) -> Result<(), String> {
    let mut containers = client.containers();
    let id = id.to_owned();
    let result = match op {
        Op::Start => containers
            .start(StartContainerRequest { id })
            .await
            .map(|_| ()),
        Op::Stop => containers
            .stop(StopContainerRequest { id })
            .await
            .map(|_| ()),
        Op::Restart => containers
            .restart(RestartContainerRequest { id })
            .await
            .map(|_| ()),
    };
    result.map_err(|status| status.message().to_owned())
}

/// Forwards a container's log to `events` until it ends or the receiver goes away.
async fn stream_logs(
    client: Client,
    id: String,
    tail: u32,
    events: mpsc::UnboundedSender<LogEvent>,
) {
    let request = ContainerLogsRequest {
        id,
        tail,
        follow: true,
    };
    let call = async {
        let mut stream = client
            .containers()
            .logs(request)
            .await
            .map_err(|status| status.message().to_owned())?
            .into_inner();
        loop {
            match stream.message().await {
                Ok(Some(chunk)) => {
                    let event = LogEvent::Chunk {
                        data: chunk.data,
                        stderr: chunk.stderr,
                    };
                    if events.send(event).is_err() {
                        return Ok(());
                    }
                }
                Ok(None) => return Ok(()),
                Err(status) => return Err(status.message().to_owned()),
            }
        }
    };
    tokio::select! {
        result = call => {
            events.send(LogEvent::End(result.err())).ok();
        }
        // The view went away (another container, another tab): cancel the call.
        () = events.closed() => {}
    }
}

#[cfg(test)]
mod tests {
    use hafen_client::v1::DataDisk;

    use super::*;

    #[test]
    fn backoff_doubles_up_to_15_seconds_and_resets() {
        let mut b = Backoff::default();
        let delays: Vec<u64> = (0..7).map(|_| b.next_delay().as_secs()).collect();
        assert_eq!(delays, [1, 2, 4, 8, 15, 15, 15]);
        b.reset();
        assert_eq!(b.next_delay(), Duration::from_secs(1));
    }

    #[test]
    fn engine_summarizes_get_info() {
        let info = GetInfoResponse {
            version: "0.0.0".into(),
            vm_running: true,
            vm_state: VmState::Running.into(),
            containerd_version: "v2.4.3".into(),
            data_disk: Some(DataDisk {
                state: DataDiskState::Mounted.into(),
                fs_used_bytes: 3_100_000_000,
                fs_size_bytes: 64_000_000_000,
                ..DataDisk::default()
            }),
            ..GetInfoResponse::default()
        };
        let engine = Engine::from_info(&info);
        assert_eq!(engine.vm, Vm::Running);
        assert_eq!(engine.data_disk, "Mounted, 3.1 GB of 64.0 GB used");
    }

    #[test]
    fn old_daemons_without_vm_state_still_report_running() {
        let info = GetInfoResponse {
            vm_running: true,
            ..GetInfoResponse::default()
        };
        assert_eq!(Vm::from_info(&info), Vm::Running);
        assert_eq!(Vm::from_info(&GetInfoResponse::default()), Vm::Unknown);
        assert!(Vm::Starting.is_transitional());
        assert!(!Vm::Running.is_transitional());
    }

    #[test]
    fn the_daemons_docker_socket_wins_over_the_guess() {
        let dir = std::env::temp_dir().join(format!("hafen-app-ds-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let served = dir.join("served.sock");
        let guessed = dir.join("guessed.sock");
        let _a = std::os::unix::net::UnixListener::bind(&served).expect("bind");
        let _b = std::os::unix::net::UnixListener::bind(&guessed).expect("bind");
        let file = dir.join("file");
        std::fs::write(&file, b"").expect("file");
        let reported = served.to_str().expect("utf-8");
        assert_eq!(
            docker_socket_for(reported, Some(&guessed)),
            Some(served.clone())
        );
        // Older daemons report nothing: the guess, if it is a socket.
        assert_eq!(docker_socket_for("", Some(&guessed)), Some(guessed.clone()));
        assert_eq!(docker_socket_for("", Some(&file)), None);
        assert_eq!(docker_socket_for("", None), None);
        // A reported path that is not a socket never falls back to the guess.
        let missing = dir.join("missing.sock");
        assert_eq!(
            docker_socket_for(missing.to_str().expect("utf-8"), Some(&guessed)),
            None
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn sizes_use_decimal_units() {
        assert_eq!(bytes(999), "999 B");
        assert_eq!(bytes(1_500), "1.5 KB");
        assert_eq!(bytes(64_000_000_000), "64.0 GB");
    }

    /// Without a daemon the link reports a disconnect with a retry time, never a fake state.
    #[test]
    fn missing_daemon_is_reported_as_disconnected() {
        let dir = std::env::temp_dir().join(format!("hafen-app-link-{}", std::process::id()));
        let link = DaemonLink::spawn(dir.join("missing.sock"), None).expect("spawn link");
        let mut rx = link.subscribe();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("runtime");
        let snapshot = runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if matches!(rx.borrow().link, Link::Disconnected { .. }) {
                        return rx.borrow().clone();
                    }
                    rx.changed().await.expect("link alive");
                }
            })
            .await
            .expect("disconnect reported in time")
        });
        match snapshot.link {
            Link::Disconnected { reason, retry_in } => {
                assert!(reason.contains("not running"), "{reason}");
                assert_eq!(retry_in, Duration::from_secs(1));
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(snapshot.engine.is_none() && snapshot.containers.is_none());
    }
}

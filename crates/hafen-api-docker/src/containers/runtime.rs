//! What the container endpoints need from the container runtime in the guest (containerd with
//! youki, ADR-005/006).
//!
//! The operations map one-to-one onto containerd's API, so an implementation stays thin:
//!
//! | Operation | containerd |
//! |---|---|
//! | [`image`](ContainerRuntime::image) | `images.Get` + the image config from the content store |
//! | [`layer_size`](ContainerRuntime::layer_size) | `snapshots.Usage` of the container's snapshot and its parents |
//! | [`create`](ContainerRuntime::create) | `snapshots.Prepare` (from the image's chain ID) + `containers.Create` |
//! | [`read_files`](ContainerRuntime::read_files) | `snapshots.Mounts` + the guest reads the files (`ReadRootfsFiles`) |
//! | [`start`](ContainerRuntime::start) | the user into the spec (`containers.Update`), stdio FIFOs in the guest, `tasks.Create` (rootfs mounts of the snapshot) + `tasks.Start` |
//! | [`kill`](ContainerRuntime::kill) | `tasks.Kill` (the init process only) |
//! | [`kill_exec`](ContainerRuntime::kill_exec) | `tasks.Kill` of an exec'd process (health check timeouts) |
//! | [`pause`](ContainerRuntime::pause) | `tasks.Pause` (the shim freezes the task's cgroup) |
//! | [`resume`](ContainerRuntime::resume) | `tasks.Resume` |
//! | [`wait`](ContainerRuntime::wait) | `tasks.Wait`, then `tasks.Metrics` for the cgroup's OOM kills |
//! | [`delete_task`](ContainerRuntime::delete_task) | `tasks.Delete` |
//! | [`remove`](ContainerRuntime::remove) | `containers.Delete` + `snapshots.Remove` |
//! | [`exec`](ContainerRuntime::exec) | stdio FIFOs in the guest, `tasks.Exec` (the container's process spec, changed) + `tasks.Start` |
//! | [`wait_exec`](ContainerRuntime::wait_exec) | `tasks.Wait` + `tasks.DeleteProcess` |
//! | [`resize`](ContainerRuntime::resize) | `tasks.ResizePty` |
//! | [`list`](ContainerRuntime::list) | `containers.List` + `tasks.List` (reconciling after a restart) |
//! | [`processes`](ContainerRuntime::processes) | `tasks.ListPids` + the guest reads those PIDs' `/proc` entries (`ListProcesses`) |
//! | [`task_stats`](ContainerRuntime::task_stats) | `tasks.Metrics` (cgroup v2 statistics, `docker stats`) |
//! | [`guest_stats`](ContainerRuntime::guest_stats) | the guest's `ReadStats` (CPU time, network counters) |
//! | [`export`](ContainerRuntime::export) | `snapshots.Mounts` + the guest streams the snapshot as a tar (`EXPORT_PORT`) |
//! | [`stat_path`](ContainerRuntime::stat_path), [`archive_path`](ContainerRuntime::archive_path), [`extract_to_dir`](ContainerRuntime::extract_to_dir) | `snapshots.Mounts` + the guest's archive port (`docker cp`) |
//!
//! Docker's semantics (names, state, conflicts, stop timeouts) live above it, in
//! [`Containers`](super::Containers); the runtime keeps no Docker state.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::time::SystemTime;

use hyper::body::Bytes;
use serde::Deserialize;
use tokio::sync::mpsc;

use super::platform::Platform;
use super::stats::{GuestStats, NetworkTarget, TaskStats};
use super::top::ProcessTable;
use super::user::ProcessUser;
use crate::archive::{CopyError, PathStat, PutOptions, Target};
use crate::images::Archive;
use crate::volumes::runtime::VolumeRuntime;

/// What a runtime without `docker cp` answers.
const UNSUPPORTED_COPY: &str = "this runtime cannot copy files from or into containers";

/// The container runtime in the guest.
///
/// Every method may be called concurrently for different containers. Errors are reported to the
/// Docker client as they are, so their text should say what failed.
///
/// Volumes live in the guest, too ([`VolumeRuntime`]).
pub trait ContainerRuntime: VolumeRuntime + Send + Sync + 'static {
    /// Looks up a local image by reference (`alpine`, `alpine:3.21`, `docker.io/library/alpine`,
    /// `sha256:…` or an ID prefix, as Docker resolves them). `None` if there is no such image.
    fn image(
        &self,
        reference: &str,
    ) -> impl Future<Output = Result<Option<Image>, RuntimeError>> + Send;

    /// [`image`](Self::image) for a container of `platform`: the image's manifest for that
    /// platform if it has one, else the one [`image`](Self::image) picks (the caller compares
    /// [`Image::platform`]). Without a platform, any platform the image has locally, the
    /// host's preferred. The default ignores the platform.
    fn image_for_platform(
        &self,
        reference: &str,
        platform: Option<&Platform>,
    ) -> impl Future<Output = Result<Option<Image>, RuntimeError>> + Send {
        let _ = platform;
        self.image(reference)
    }

    /// The disk usage of the container's writable layer and of its whole root file system
    /// (Moby's `GetContainerLayerSize`). `None` if the runtime cannot tell; the default.
    fn layer_size(
        &self,
        id: &str,
    ) -> impl Future<Output = Result<Option<LayerSize>, RuntimeError>> + Send {
        let _ = id;
        std::future::ready(Ok(None))
    }

    /// `GET /containers/{id}/changes`: what the container changed in its root file system
    /// against its image, by path (Moby's `ChangesDirs`). Only started containers have
    /// mount points created by the OCI runtime.
    fn changes(
        &self,
        id: &str,
        _started: bool,
    ) -> impl Future<Output = Result<Vec<Change>, RuntimeError>> + Send {
        std::future::ready(Err(RuntimeError::Failed(format!(
            "this runtime cannot list the changes of container {id}"
        ))))
    }

    /// Creates the container: its root file system from the image and its OCI spec. Starts
    /// nothing.
    fn create(
        &self,
        request: CreateRequest,
    ) -> impl Future<Output = Result<(), RuntimeError>> + Send;

    /// Reads files from the container's root file system (absolute paths, symbolic links
    /// resolved inside it). One entry per path, `None` for a missing one.
    fn read_files(
        &self,
        id: &str,
        paths: &[&str],
    ) -> impl Future<Output = Result<Vec<Option<Vec<u8>>>, RuntimeError>> + Send;

    /// Starts the container's init process as `user` with its standard streams connected as
    /// `stdio` asks, and returns its PID (in the guest) and streams. `env` replaces the
    /// environment of the spec the container was created with, for containers whose
    /// environment depends on the start (legacy links). Sets `HOME` to the user's home unless
    /// the environment has it. On failure, no task is left behind, so `start` can be called
    /// again.
    fn start(
        &self,
        id: &str,
        user: &ProcessUser,
        env: Option<&[String]>,
        stdio: Stdio,
    ) -> impl Future<Output = Result<Started, RuntimeError>> + Send;

    /// Starts `process` in the running container `id` under the ID `exec_id` (`docker exec`).
    /// The process inherits the rest of the container's process spec (capabilities, limits).
    fn exec(
        &self,
        id: &str,
        exec_id: &str,
        process: ExecProcess,
        stdio: Stdio,
    ) -> impl Future<Output = Result<Started, RuntimeError>> + Send;

    /// Waits until the exec'd process `exec_id` exits, then removes it.
    fn wait_exec(
        &self,
        id: &str,
        exec_id: &str,
    ) -> impl Future<Output = Result<Exit, RuntimeError>> + Send;

    /// Resizes the terminal of the init process (`exec_id` `None`) or of an exec'd process.
    fn resize(
        &self,
        id: &str,
        exec_id: Option<&str>,
        width: u32,
        height: u32,
    ) -> impl Future<Output = Result<(), RuntimeError>> + Send;

    /// Sends `signal` to the init process. [`RuntimeError::NotFound`] if the container has no
    /// running task.
    fn kill(&self, id: &str, signal: i32) -> impl Future<Output = Result<(), RuntimeError>> + Send;

    /// Sends `signal` to the exec'd process `exec_id` of container `id` (a health check probe
    /// past its timeout). [`RuntimeError::NotFound`] if it is gone.
    fn kill_exec(
        &self,
        id: &str,
        exec_id: &str,
        signal: i32,
    ) -> impl Future<Output = Result<(), RuntimeError>> + Send {
        let _ = (id, signal);
        std::future::ready(Err(RuntimeError::Failed(format!(
            "this runtime cannot signal exec'd process {exec_id}"
        ))))
    }

    /// Freezes every process of the container's running task (`docker pause`).
    /// [`RuntimeError::NotFound`] if the container has no task.
    fn pause(&self, id: &str) -> impl Future<Output = Result<(), RuntimeError>> + Send {
        std::future::ready(Err(RuntimeError::Failed(format!(
            "this runtime cannot pause container {id}"
        ))))
    }

    /// Thaws the processes [`pause`](Self::pause) froze (`docker unpause`).
    /// [`RuntimeError::NotFound`] if the container has no task.
    fn resume(&self, id: &str) -> impl Future<Output = Result<(), RuntimeError>> + Send {
        std::future::ready(Err(RuntimeError::Failed(format!(
            "this runtime cannot resume container {id}"
        ))))
    }

    /// Waits until the task started last exits; returns at once if it has exited already but was
    /// not deleted yet. Reports whether the kernel's OOM killer killed a process of the
    /// container while it ran.
    fn wait(&self, id: &str) -> impl Future<Output = Result<Exit, RuntimeError>> + Send;

    /// Deletes the exited task, so the container can be started again.
    fn delete_task(&self, id: &str) -> impl Future<Output = Result<(), RuntimeError>> + Send;

    /// Removes the container and its root file system. Only called without a task.
    fn remove(&self, id: &str) -> impl Future<Output = Result<(), RuntimeError>> + Send;

    /// The processes of the container's running task (`docker top`): the init process and every
    /// exec'd one, nothing else. [`RuntimeError::NotFound`] if it has no task.
    fn processes(
        &self,
        id: &str,
    ) -> impl Future<Output = Result<ProcessTable, RuntimeError>> + Send {
        std::future::ready(Err(RuntimeError::Failed(format!(
            "this runtime cannot list the processes of {id}"
        ))))
    }

    /// The cgroup statistics of the running tasks of containers `ids`, in Docker's terms. A
    /// container without a task is left out.
    fn task_stats(
        &self,
        ids: &[String],
    ) -> impl Future<Output = Result<HashMap<String, TaskStats>, RuntimeError>> + Send {
        let _ = ids;
        std::future::ready(Err(RuntimeError::Failed(
            "this runtime cannot report container statistics".to_owned(),
        )))
    }

    /// The guest's CPU time and the counters of each target's interfaces, read together.
    /// `None` if the guest cannot report them (older than `ReadStats`).
    fn guest_stats(
        &self,
        targets: Vec<NetworkTarget>,
    ) -> impl Future<Output = Result<Option<GuestStats>, RuntimeError>> + Send {
        let _ = targets;
        std::future::ready(Ok(None))
    }

    /// The container's root file system as a tar archive (`docker export`): only its snapshot,
    /// never volumes or bind mounts, whether or not it runs. Fails before the first chunk if the
    /// archive cannot be started; once it streams, an `Err` chunk means it broke off. Dropping
    /// the receiver stops the export and releases what it holds in the guest.
    fn export(&self, id: &str) -> impl Future<Output = Result<Export, RuntimeError>> + Send {
        std::future::ready(Err(RuntimeError::Failed(format!(
            "this runtime cannot export container {id}"
        ))))
    }

    /// `HEAD /containers/{id}/archive`: the metadata of `target.path` in the container's view
    /// (root file system, volumes, bind mounts, network files).
    fn stat_path(
        &self,
        target: Target,
    ) -> impl Future<Output = Result<PathStat, CopyError>> + Send {
        let _ = target;
        std::future::ready(Err(CopyError::Failed(UNSUPPORTED_COPY.to_owned())))
    }

    /// `GET /containers/{id}/archive`: the metadata of `target.path` and the path as a tar,
    /// streamed as it is read; an `Err` chunk means the archive broke off. Dropping the
    /// receiver stops it.
    fn archive_path(
        &self,
        target: Target,
    ) -> impl Future<Output = Result<(PathStat, Archive), CopyError>> + Send {
        let _ = target;
        std::future::ready(Err(CopyError::Failed(UNSUPPORTED_COPY.to_owned())))
    }

    /// `PUT /containers/{id}/archive`: extracts the (uncompressed) tar in `archive` into the
    /// directory `target.path`. Returns once the guest has extracted it (or failed).
    fn extract_to_dir(
        &self,
        target: Target,
        options: PutOptions,
        archive: Archive,
    ) -> impl Future<Output = Result<(), CopyError>> + Send {
        let _ = (target, options, archive);
        std::future::ready(Err(CopyError::Failed(UNSUPPORTED_COPY.to_owned())))
    }

    /// Every container the runtime has, with its task, to reconcile the stored containers with
    /// it ([`Containers::reconcile`](super::Containers::reconcile)).
    fn list(&self) -> impl Future<Output = Result<Vec<RuntimeContainer>, RuntimeError>> + Send {
        std::future::ready(Err(RuntimeError::Failed(
            "this runtime cannot list its containers".to_owned(),
        )))
    }
}

/// A tar archive coming from the runtime ([`ContainerRuntime::export`]): its chunks in order,
/// as fast as the receiver takes them; the channel closes after the last one.
pub type Export = mpsc::Receiver<Result<Bytes, RuntimeError>>;

/// A container as the runtime has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeContainer {
    pub id: String,
    /// Its task, if it has one.
    pub task: Option<TaskState>,
}

/// The state of a container's task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskState {
    /// Created, running or paused: not exited.
    Alive,
    /// Exited with this code, not deleted yet.
    Exited { code: i64, at: SystemTime },
}

/// A local image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    /// Image ID: the digest of its config (`sha256:…`).
    pub id: String,
    /// The image's config (the `config` object of the OCI image config).
    pub config: ImageConfig,
    /// The platform of the image config (`os`, `architecture`, `variant`).
    pub platform: Platform,
    /// Where the runtime found the image, so that creating a container from it in the same
    /// request does not resolve the reference again. `None`: the runtime resolves it itself.
    pub source: Option<ImageSource>,
}

/// The runtime's record of a resolved [`Image`]: its stored name and the digest of the config
/// of the chosen platform manifest. Content-addressed, so it names exactly the resolved image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageSource {
    /// The name the image is stored under (`docker.io/library/alpine:latest`).
    pub name: String,
    /// Digest of the image config of the platform the image was resolved for.
    pub config_digest: String,
}

/// What happened to a path of a container's root file system (Moby's `archive.ChangeType`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Modify = 0,
    Add = 1,
    Delete = 2,
}

/// One change of `docker diff`: an absolute path in the container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub path: String,
    pub kind: ChangeKind,
}

/// The disk usage of a container's root file system, in bytes (`SizeRw`, `SizeRootFs`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LayerSize {
    /// The writable layer: what the container changed.
    pub rw: i64,
    /// The writable layer and the image's unpacked layers below it.
    pub root_fs: i64,
}

/// The runtime defaults an image sets (`config` in the OCI image config, plus Docker's
/// extensions). Deserializes from that JSON object directly.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct ImageConfig {
    #[serde(deserialize_with = "crate::serde_util::null_default")]
    pub user: String,
    #[serde(deserialize_with = "crate::serde_util::null_default")]
    pub env: Vec<String>,
    pub entrypoint: Option<Vec<String>>,
    pub cmd: Option<Vec<String>>,
    #[serde(deserialize_with = "crate::serde_util::null_default")]
    pub working_dir: String,
    #[serde(deserialize_with = "crate::serde_util::null_default")]
    pub labels: BTreeMap<String, String>,
    pub stop_signal: Option<String>,
    #[serde(deserialize_with = "crate::serde_util::null_default")]
    pub exposed_ports: BTreeMap<String, serde_json::Value>,
    #[serde(deserialize_with = "crate::serde_util::null_default")]
    pub volumes: BTreeMap<String, serde_json::Value>,
    /// The image's `HEALTHCHECK` (`container.HealthConfig`), as stored; read by
    /// [`health`](super::health).
    pub healthcheck: Option<serde_json::Value>,
}

/// Everything [`ContainerRuntime::create`] needs.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateRequest {
    /// The container ID (64 hex digits), also its ID in containerd.
    pub id: String,
    /// The image the root file system is made from.
    pub image: Image,
    /// The image reference as the client gave it (containerd's `Container.Image`).
    pub image_reference: String,
    /// The OCI runtime spec, complete except for the process user, which
    /// [`start`](ContainerRuntime::start) sets.
    pub spec: serde_json::Value,
    /// Labels of the container, for containerd's container record.
    pub labels: BTreeMap<String, String>,
}

/// Which standard streams of a process to connect. Output is always connected.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stdio {
    /// Connect stdin (`OpenStdin`); without it the process reads `/dev/null`.
    pub stdin: bool,
    /// Give the process a terminal: stdout and stderr arrive merged as [`OutputStream::Stdout`].
    pub terminal: bool,
}

/// One of a process's output streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OutputStream {
    Stdout,
    Stderr,
}

impl OutputStream {
    /// The name in Docker's `json-file` logs.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
        }
    }
}

/// A piece of a process's output, as it was read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    pub stream: OutputStream,
    pub data: Bytes,
}

/// The connected standard streams of a started process.
#[derive(Debug)]
pub struct ProcessIo {
    /// The process's stdin, if connected. Its end (`EOF`) reaches the process once every clone of
    /// the sender is dropped.
    pub stdin: Option<mpsc::Sender<Bytes>>,
    /// The output until the process side has closed it (normally: the process exited). Dropping
    /// the receiver discards further output; the process never notices.
    pub output: mpsc::Receiver<Output>,
}

/// A started process.
#[derive(Debug)]
pub struct Started {
    /// Its PID in the guest.
    pub pid: u32,
    pub io: ProcessIo,
}

/// What [`ContainerRuntime::exec`] runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecProcess {
    pub args: Vec<String>,
    /// The complete environment; `HOME` is added from `user` unless it is set.
    pub env: Vec<String>,
    pub cwd: String,
    pub user: ProcessUser,
    pub terminal: bool,
    /// The terminal's initial `[height, width]`.
    pub console_size: Option<[u32; 2]>,
    /// Every capability instead of the container's (`docker exec --privileged`).
    pub privileged: bool,
}

/// How a task ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Exit {
    /// Exit code; `128 + n` for a process killed by signal `n`, as Docker reports it.
    pub code: i64,
    pub at: SystemTime,
    /// Whether the kernel's OOM killer killed a process of the container while it ran (Docker's
    /// `State.OOMKilled`).
    pub oom_killed: bool,
}

/// A failed runtime operation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RuntimeError {
    /// The container or its task does not exist (anymore).
    #[error("{0}")]
    NotFound(String),
    /// Anything else; the text is shown to the client.
    #[error("{0}")]
    Failed(String),
}

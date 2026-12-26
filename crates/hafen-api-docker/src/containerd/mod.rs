//! [`ContainerRuntime`] on containerd in the guest ([`hafen_containerd::Containerd`]), as
//! `dockerd` uses containerd: containers in the `moby` namespace, root file systems as
//! `overlayfs` snapshots of the unpacked image, tasks through the runc v2 shim (with youki as
//! `runc`, ADR-006).
//!
//! The root file system lives only in the guest: the process user is resolved from its
//! `/etc/passwd` and `/etc/group`, which [`Guest`] reads there (`hafen-init`'s
//! `ReadRootfsFiles`). OOM kills come from the task's cgroup (`memory.events`, through
//! `tasks.Metrics`) after it exited and before it is deleted.
//!
//! Standard streams: containerd's shim connects a process to FIFOs, which only the guest can
//! create. Every started process (init or exec) gets its own connection to `hafen-init`'s
//! `STDIO_PORT` ([`Guest::connect_stdio`], [`stdio`]), which creates the FIFOs and relays them;
//! their paths go into `tasks.Create`/`tasks.Exec`. containerd's streaming service is not
//! involved: the shim only speaks FIFOs (or log binaries) to its clients.
//!
//! `docker top` lists the PIDs containerd reports for the task and lets the guest read exactly
//! those from `/proc` (`ListProcesses`, [`top`]).
//!
//! Volumes are snapshots without a parent ([`volumes`]); `hafen-init` copies image content into
//! new ones (`CopyUp`).
//!
//! `docker export` streams the container's snapshot as a tar archive from `hafen-init`'s
//! `EXPORT_PORT` ([`Guest::connect_export`], [`export`]).
//!
//! `docker cp` ([`archive`]): the guest builds the container's view and streams tars over a
//! connection to its archive port ([`Guest::connect_archive`]).

mod archive;
mod changes;
#[cfg(fuzzing)]
pub(crate) use changes::TarHeaders;
pub mod export;
pub mod image;
pub mod images;
mod metrics;
pub mod reference;
mod size;
pub mod stdio;
mod top;
mod volumes;

use std::collections::HashMap;
use std::future::Future;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hafen_containerd::Containerd;
use hafen_containerd::services::containers::v1::container::Runtime;
use hafen_containerd::services::containers::v1::{
    Container, CreateContainerRequest, DeleteContainerRequest, GetContainerRequest,
    ListContainersRequest, UpdateContainerRequest,
};
use hafen_containerd::services::leases::v1::{
    CreateRequest as CreateLease, DeleteRequest as DeleteLease,
};
use hafen_containerd::services::snapshots::v1::{
    MountsRequest, PrepareSnapshotRequest, RemoveSnapshotRequest,
};
use hafen_containerd::services::tasks::v1::{
    CloseIoRequest, CreateTaskRequest, DeleteProcessRequest, DeleteTaskRequest, ExecProcessRequest,
    KillRequest, ListTasksRequest, MetricsRequest, PauseTaskRequest, ResizePtyRequest,
    ResumeTaskRequest, StartRequest, WaitRequest,
};
use hafen_containerd::types::Mount;
use hafen_guest_api::v1::{ReadStatsResponse, StatsTarget};
use prost::Message as _;
use serde_json::{Value, json};
use tonic::{Code, Request, Status};

use self::image::SNAPSHOTTER;
use crate::archive::{CopyError, PathStat, PutOptions, Target};
use crate::containers::platform::Platform;
use crate::containers::runtime::{
    Change, ContainerRuntime, CreateRequest, ExecProcess, Exit, Export, Image, ImageSource,
    LayerSize, RuntimeContainer, RuntimeError, Started, Stdio, TaskState,
};
use crate::containers::spec;
use crate::containers::stats::{GuestStats, NetworkStats, NetworkTarget, TaskStats};
use crate::containers::top::ProcessTable;
use crate::containers::user::ProcessUser;
use crate::images::Archive;
use crate::volumes::runtime::SubpathError;

/// The shim every container runs under.
pub const RUNTIME: &str = "io.containerd.runc.v2";

/// Type URL of an OCI runtime spec in containerd's `Container.spec`.
const SPEC_TYPE_URL: &str = "types.containerd.io/opencontainers/runtime-spec/1/Spec";

/// Type URL of an OCI process spec in `tasks.Exec`.
const PROCESS_TYPE_URL: &str = "types.containerd.io/opencontainers/runtime-spec/1/Process";

/// Metadata header that puts a request under a lease.
const LEASE_HEADER: &str = "containerd-lease";

/// What the runtime needs from the guest besides containerd.
pub trait Guest: Send + Sync + 'static {
    /// Reads `paths` from the root file system that `mounts` (from `snapshots.Mounts`) make up.
    /// One entry per path, `None` for a missing one. The error text is shown to the client.
    fn read_rootfs_files(
        &self,
        mounts: Vec<Mount>,
        paths: Vec<String>,
    ) -> impl Future<Output = Result<Vec<Option<Vec<u8>>>, String>> + Send;

    /// A new connection to `hafen-init`'s `STDIO_PORT`, for one process's standard streams. The
    /// error text is shown to the client.
    fn connect_stdio(&self) -> impl Future<Output = Result<tokio::net::UnixStream, String>> + Send;

    /// A new connection to `hafen-init`'s `EXPORT_PORT`, for one container export ([`export`]).
    /// The error text is shown to the client.
    fn connect_export(
        &self,
    ) -> impl Future<Output = Result<tokio::net::UnixStream, String>> + Send {
        std::future::ready(Err("this guest cannot export root file systems".to_owned()))
    }

    /// Copies directory `path` of the root file system that `mounts` make up into the guest
    /// directory `target` if that is empty (`hafen-init`'s `CopyUp`). Returns whether it copied.
    fn copy_up(
        &self,
        mounts: Vec<Mount>,
        path: String,
        target: String,
    ) -> impl Future<Output = Result<bool, String>> + Send;

    /// Creates the working directory `path` in the writable root file system that `mounts` make
    /// up if it is missing (`hafen-init`'s `MakeWorkdir`): every missing directory owned by root
    /// with mode 0755, symbolic links resolved inside the root file system. Only called while
    /// the container has no task. The error text is shown to the client.
    fn make_workdir(
        &self,
        mounts: Vec<Mount>,
        path: String,
    ) -> impl Future<Output = Result<Workdir, String>> + Send;

    /// What the guest's `/proc` says about the processes `pids` (at most
    /// [`MAX_LIST_PROCESSES`](hafen_guest_api::MAX_LIST_PROCESSES); `hafen-init`'s
    /// `ListProcesses`). PIDs that exited are left out. The error text is shown to the client.
    fn list_processes(
        &self,
        pids: Vec<u32>,
    ) -> impl Future<Output = Result<hafen_guest_api::v1::ListProcessesResponse, String>> + Send
    {
        let _ = pids;
        std::future::ready(Err("this guest link cannot list processes".to_owned()))
    }

    /// The guest's CPU time and the named interfaces' counters of each target's network
    /// namespace (`hafen-init`'s `ReadStats`, `docker stats`); `None` from a guest older than
    /// that request. The error text is logged.
    fn read_stats(
        &self,
        targets: Vec<StatsTarget>,
    ) -> impl Future<Output = Result<Option<ReadStatsResponse>, String>> + Send {
        let _ = targets;
        std::future::ready(Ok(None))
    }

    /// Mounts volume subpaths of container `container_id` in the guest (`hafen-init`'s
    /// `MountSubpaths`; see [`VolumeRuntime::mount_subpaths`]). A guest that cannot refuses.
    ///
    /// [`VolumeRuntime::mount_subpaths`]: crate::volumes::runtime::VolumeRuntime::mount_subpaths
    fn mount_subpaths(
        &self,
        container_id: String,
        mounts: Vec<hafen_guest_api::v1::SubpathMount>,
    ) -> impl Future<Output = Result<(), SubpathError>> + Send {
        let _ = (container_id, mounts);
        std::future::ready(Err(SubpathError::Failed(
            "this guest cannot mount volume subpaths".to_owned(),
        )))
    }

    /// Unmounts the volume subpaths of container `container_id` (`hafen-init`'s
    /// `UnmountSubpaths`). The error text is logged.
    fn unmount_subpaths(
        &self,
        container_id: String,
    ) -> impl Future<Output = Result<(), String>> + Send {
        let _ = container_id;
        std::future::ready(Ok(()))
    }

    /// Unmounts the volume subpaths of every container (`UnmountSubpaths` with `all`). The
    /// error text is logged.
    fn unmount_all_subpaths(&self) -> impl Future<Output = Result<(), String>> + Send {
        std::future::ready(Ok(()))
    }

    /// Whether the guest resolves volume subpaths itself (`MountSubpaths`, and
    /// `ArchiveMount.subpath` for `docker cp`, which an older guest ignores). The error text is
    /// shown to the client; a guest that cannot tell refuses.
    fn check_subpaths(&self) -> impl Future<Output = Result<(), String>> + Send {
        std::future::ready(Err("this guest cannot resolve volume subpaths".to_owned()))
    }

    /// A new connection to `hafen-init`'s `ARCHIVE_PORT`, for one `docker cp` operation
    /// ([`archive`]). The error text is shown to the client.
    fn connect_archive(
        &self,
    ) -> impl Future<Output = Result<tokio::net::UnixStream, String>> + Send {
        std::future::ready(Err(
            "this guest cannot copy files from or into containers".to_owned()
        ))
    }
}

/// What [`Guest::make_workdir`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Workdir {
    /// The directory existed already.
    Exists,
    /// Missing directories were created.
    Created,
    /// The path or one of its parents exists but is not a directory.
    NotADirectory,
    /// The guest is older than `MakeWorkdir` and changed nothing; the runtime then reports a
    /// missing directory as it did before.
    Unsupported,
}

/// Containers on containerd.
#[derive(Debug, Clone)]
pub struct ContainerdRuntime<G> {
    containerd: Containerd,
    guest: G,
}

impl<G: Guest> ContainerdRuntime<G> {
    #[must_use]
    pub fn new(containerd: Containerd, guest: G) -> Self {
        Self { containerd, guest }
    }

    /// The image for `platform` (see [`ContainerRuntime::image_for_platform`]): its manifest if
    /// it has one, else any present one, which the caller then compares.
    async fn resolve_platform(
        &self,
        reference: &str,
        platform: Option<&Platform>,
    ) -> Result<Option<image::ResolvedImage>, Status> {
        let selection = platform.map_or(image::Selection::HostOrPresent, selection);
        match image::resolve_for(&self.containerd, reference, selection).await {
            Err(status)
                if matches!(selection, image::Selection::Exactly(_))
                    && status.code() == Code::NotFound =>
            {
                image::resolve_for(&self.containerd, reference, image::Selection::HostOrPresent)
                    .await
            }
            other => other,
        }
    }

    async fn create_container(&self, request: CreateRequest) -> Result<(), RuntimeError> {
        let CreateRequest {
            id,
            image,
            image_reference,
            spec,
            labels,
        } = request;
        let source = match image.source {
            // Resolved for this request already ([`ContainerRuntime::image_for_platform`]): the
            // name and config digest pin the image the caller merged its config from.
            Some(source) => source,
            // The manifest of the platform `image` was chosen for.
            None => self
                .resolve_platform(&image_reference, Some(&image.platform))
                .await
                .map_err(|status| failed(&status))?
                .filter(|resolved| resolved.target_digest == image.id)
                .map(|resolved| ImageSource {
                    name: resolved.name,
                    config_digest: resolved.config_digest,
                })
                .ok_or_else(|| {
                    RuntimeError::NotFound(format!("No such image: {image_reference}"))
                })?,
        };
        let parent = image::snapshot(&self.containerd, &source.config_digest)
            .await
            .map_err(|status| failed(&status))?
            .ok_or_else(|| {
                RuntimeError::Failed(format!(
                    "image {} is not unpacked for the {SNAPSHOTTER} snapshotter",
                    source.name
                ))
            })?;
        let spec = serde_json::to_vec(&spec)
            .map_err(|error| RuntimeError::Failed(format!("cannot encode the spec: {error}")))?;

        // The lease keeps the new snapshot from garbage collection until the container
        // references it.
        let lease = self
            .containerd
            .leases()
            .create(CreateLease::default())
            .await
            .map_err(|status| failed(&status))?
            .into_inner()
            .lease
            .map_or_else(String::new, |lease| lease.id);
        let mut labels: HashMap<String, String> = labels.into_iter().collect();
        labels.insert(image::IMAGE_ID_LABEL.to_owned(), image.id.clone());
        let container = Container {
            id: id.clone(),
            labels,
            image: source.name,
            runtime: Some(Runtime {
                name: RUNTIME.to_owned(),
                options: None,
            }),
            spec: Some(prost_types::Any {
                type_url: SPEC_TYPE_URL.to_owned(),
                value: spec,
            }),
            snapshotter: SNAPSHOTTER.to_owned(),
            snapshot_key: id.clone(),
            ..Container::default()
        };
        let result = self.prepare_and_create(&lease, parent, container).await;
        if let Err(status) = self
            .containerd
            .leases()
            .delete(DeleteLease {
                id: lease.clone(),
                sync: false,
            })
            .await
        {
            tracing::warn!(lease, %status, "could not delete the lease");
        }
        result.map_err(|status| failed(&status))
    }

    /// Prepares the container's snapshot on `parent` and creates the container, both under
    /// `lease`. Removes the snapshot again if the container cannot be created.
    async fn prepare_and_create(
        &self,
        lease: &str,
        parent: String,
        container: Container,
    ) -> Result<(), Status> {
        let key = container.snapshot_key.clone();
        self.containerd
            .snapshots()
            .prepare(leased(
                lease,
                PrepareSnapshotRequest {
                    snapshotter: SNAPSHOTTER.to_owned(),
                    key: key.clone(),
                    parent,
                    labels: HashMap::default(),
                },
            ))
            .await?;
        let created = self
            .containerd
            .containers()
            .create(leased(
                lease,
                CreateContainerRequest {
                    container: Some(container),
                },
            ))
            .await;
        if created.is_err() {
            let _ = self
                .containerd
                .snapshots()
                .remove(RemoveSnapshotRequest {
                    snapshotter: SNAPSHOTTER.to_owned(),
                    key,
                })
                .await;
        }
        created.map(drop)
    }

    async fn mounts(&self, id: &str) -> Result<Vec<Mount>, RuntimeError> {
        self.containerd
            .retry(|c| async move {
                c.snapshots()
                    .mounts(MountsRequest {
                        snapshotter: SNAPSHOTTER.to_owned(),
                        key: id.to_owned(),
                    })
                    .await
            })
            .await
            .map(|response| response.into_inner().mounts)
            .map_err(|status| convert(&status))
    }

    /// Creates the container's working directory `cwd` (the spec's `process.cwd`) in its root
    /// file system if it is missing, as Moby's `SetupWorkingDirectory` does before every start.
    /// Without a working directory, or with `/`, the guest is not asked.
    async fn make_workdir(
        &self,
        id: &str,
        cwd: &str,
        mounts: &[Mount],
    ) -> Result<(), RuntimeError> {
        if is_root_dir(cwd) {
            return Ok(());
        }
        let workdir = self
            .guest
            .make_workdir(mounts.to_vec(), cwd.to_owned())
            .await
            .map_err(|error| {
                RuntimeError::Failed(format!(
                    "cannot create the working directory {cwd}: {error}"
                ))
            })?;
        match workdir {
            Workdir::Exists => Ok(()),
            Workdir::Created => {
                tracing::debug!(container = %id, cwd, "created the working directory");
                Ok(())
            }
            Workdir::NotADirectory => Err(RuntimeError::Failed(format!(
                "Cannot mkdir: {cwd} is not a directory"
            ))),
            Workdir::Unsupported => {
                tracing::warn!(
                    container = %id,
                    cwd,
                    "the guest cannot create working directories; update it (cargo xtask install-vm)"
                );
                Ok(())
            }
        }
    }

    /// Puts `user` into the container's spec (and `HOME`, unless the environment has it) and
    /// returns the spec's working directory (`process.cwd`).
    async fn apply_user(
        &self,
        id: &str,
        user: &ProcessUser,
        env: Option<&[String]>,
    ) -> Result<String, RuntimeError> {
        let container = self
            .containerd
            .retry(|c| async move {
                c.containers()
                    .get(GetContainerRequest { id: id.to_owned() })
                    .await
            })
            .await
            .map_err(|status| convert(&status))?
            .into_inner()
            .container
            .ok_or_else(|| RuntimeError::NotFound(format!("container {id} not found")))?;
        let any = container
            .spec
            .ok_or_else(|| RuntimeError::Failed(format!("container {id} has no spec")))?;
        let original: Value = serde_json::from_slice(&any.value)
            .map_err(|error| RuntimeError::Failed(format!("invalid spec of {id}: {error}")))?;
        let cwd = original["process"]["cwd"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let spec = with_start(original.clone(), user, env);
        if spec == original {
            return Ok(cwd);
        }
        let value = serde_json::to_vec(&spec)
            .map_err(|error| RuntimeError::Failed(format!("cannot encode the spec: {error}")))?;
        self.containerd
            .containers()
            .update(UpdateContainerRequest {
                container: Some(Container {
                    id: id.to_owned(),
                    spec: Some(prost_types::Any {
                        type_url: any.type_url,
                        value,
                    }),
                    ..Container::default()
                }),
                update_mask: Some(prost_types::FieldMask {
                    paths: vec!["spec".to_owned()],
                }),
            })
            .await
            .map(|_| cwd)
            .map_err(|status| convert(&status))
    }

    /// Whether the OOM killer killed a process in the exited task's cgroup, which lives until
    /// the task is deleted. `false` if that cannot be told.
    async fn oom_killed(&self, id: &str) -> bool {
        let metrics = match self
            .containerd
            .tasks()
            .metrics(MetricsRequest {
                filters: vec![format!("id=={id}")],
            })
            .await
        {
            Ok(response) => response.into_inner().metrics,
            Err(status) => {
                tracing::debug!(container = %id, %status, "no metrics for the exited task");
                return false;
            }
        };
        metrics
            .iter()
            .filter(|metric| metric.id == id)
            .filter_map(|metric| metric.data.as_ref())
            .filter(|data| metrics::is_cgroup_v2(&data.type_url))
            .filter_map(|data| metrics::Metrics::decode(data.value.as_slice()).ok())
            .any(|metrics| {
                metrics
                    .memory_events
                    .is_some_and(|events| events.oom_kill > 0)
            })
    }

    /// What closes a process's stdin once the client's input ended: `tasks.CloseIO`, since the
    /// shim keeps the FIFO open for writing itself.
    fn close_stdin(&self, id: &str, exec_id: &str) -> impl Future<Output = ()> + Send + 'static {
        let containerd = self.containerd.clone();
        let request = CloseIoRequest {
            container_id: id.to_owned(),
            exec_id: exec_id.to_owned(),
            stdin: true,
        };
        async move {
            if let Err(status) = containerd.tasks().close_io(request).await {
                tracing::debug!(error = %status.message(), "cannot close the process's stdin");
            }
        }
    }

    /// FIFOs in the guest for one process, and the relay that serves them.
    async fn open_stdio(&self, stdio: Stdio) -> Result<(stdio::Paths, stdio::Relay), RuntimeError> {
        let connection = self
            .guest
            .connect_stdio()
            .await
            .map_err(RuntimeError::Failed)?;
        stdio::open(connection, stdio)
            .await
            .map_err(RuntimeError::Failed)
    }

    async fn start_task(
        &self,
        id: &str,
        user: &ProcessUser,
        env: Option<&[String]>,
        stdio: Stdio,
    ) -> Result<Started, RuntimeError> {
        // The FIFOs are set up in the guest while containerd updates the spec. Errors keep the
        // order of before: the root file system's first.
        let prepare = async {
            let cwd = self.apply_user(id, user, env).await?;
            let mounts = self.mounts(id).await?;
            self.make_workdir(id, &cwd, &mounts).await?;
            Ok::<_, RuntimeError>(mounts)
        };
        let (mounts, stdio_result) = tokio::join!(prepare, self.open_stdio(stdio));
        // Dropping the relay on an error closes the connection, which removes the FIFOs.
        let (mounts, (paths, relay)) = (mounts?, stdio_result?);
        self.containerd
            .tasks()
            .create(CreateTaskRequest {
                container_id: id.to_owned(),
                rootfs: mounts,
                stdin: paths.stdin,
                stdout: paths.stdout,
                stderr: paths.stderr,
                terminal: stdio.terminal,
                ..CreateTaskRequest::default()
            })
            .await
            .map_err(|status| process_error(&status))?;
        match self
            .containerd
            .tasks()
            .start(StartRequest {
                container_id: id.to_owned(),
                exec_id: String::new(),
            })
            .await
        {
            Ok(started) => Ok(Started {
                pid: started.into_inner().pid,
                io: relay.start(self.close_stdin(id, "")),
            }),
            Err(status) => {
                // Leave no task behind, so the container can be started again.
                let _ = self.delete_task_inner(id).await;
                Err(process_error(&status))
            }
        }
    }

    /// The container's OCI spec, as stored in containerd.
    async fn spec(&self, id: &str) -> Result<Value, RuntimeError> {
        let container = self
            .containerd
            .retry(|c| async move {
                c.containers()
                    .get(GetContainerRequest { id: id.to_owned() })
                    .await
            })
            .await
            .map_err(|status| convert(&status))?
            .into_inner()
            .container
            .ok_or_else(|| RuntimeError::NotFound(format!("container {id} not found")))?;
        let any = container
            .spec
            .ok_or_else(|| RuntimeError::Failed(format!("container {id} has no spec")))?;
        serde_json::from_slice(&any.value)
            .map_err(|error| RuntimeError::Failed(format!("invalid spec of {id}: {error}")))
    }

    async fn exec_process(
        &self,
        id: &str,
        exec_id: &str,
        process: ExecProcess,
        stdio: Stdio,
    ) -> Result<Started, RuntimeError> {
        let spec = self.spec(id).await?;
        let process = exec_spec(spec, &process);
        let value = serde_json::to_vec(&process).map_err(|error| {
            RuntimeError::Failed(format!("cannot encode the process spec: {error}"))
        })?;
        let (paths, relay) = self.open_stdio(stdio).await?;
        self.containerd
            .tasks()
            .exec(ExecProcessRequest {
                container_id: id.to_owned(),
                stdin: paths.stdin,
                stdout: paths.stdout,
                stderr: paths.stderr,
                terminal: stdio.terminal,
                spec: Some(prost_types::Any {
                    type_url: PROCESS_TYPE_URL.to_owned(),
                    value,
                }),
                exec_id: exec_id.to_owned(),
            })
            .await
            .map_err(|status| process_error(&status))?;
        match self
            .containerd
            .tasks()
            .start(StartRequest {
                container_id: id.to_owned(),
                exec_id: exec_id.to_owned(),
            })
            .await
        {
            Ok(started) => Ok(Started {
                pid: started.into_inner().pid,
                io: relay.start(self.close_stdin(id, exec_id)),
            }),
            Err(status) => {
                let _ = self.delete_process(id, exec_id).await;
                Err(process_error(&status))
            }
        }
    }

    async fn delete_process(&self, id: &str, exec_id: &str) -> Result<(), RuntimeError> {
        self.containerd
            .tasks()
            .delete_process(DeleteProcessRequest {
                container_id: id.to_owned(),
                exec_id: exec_id.to_owned(),
            })
            .await
            .map(drop)
            .map_err(|status| convert(&status))
    }

    async fn delete_task_inner(&self, id: &str) -> Result<(), RuntimeError> {
        self.containerd
            .tasks()
            .delete(DeleteTaskRequest {
                container_id: id.to_owned(),
            })
            .await
            .map(drop)
            .map_err(|status| convert(&status))
    }
}

/// Whether `cwd` names the root directory, or nothing: `/`, `//`, `/./..` or empty.
fn is_root_dir(cwd: &str) -> bool {
    cwd.split('/').all(|part| matches!(part, "" | "." | ".."))
}

/// `spec` for a start as `user`: with `env`, the environment of this start replaces the one
/// of the last (a container with legacy links); then as [`with_user`].
fn with_start(mut spec: Value, user: &ProcessUser, env: Option<&[String]>) -> Value {
    if let Some(env) = env {
        spec["process"]["env"] = json!(env);
    }
    with_user(spec, user)
}

/// `spec` with `process.user` set to `user` and `HOME` added unless the environment has it.
fn with_user(mut spec: Value, user: &ProcessUser) -> Value {
    let process = spec["process"].take();
    spec["process"] = process_with_user(process, user);
    spec
}

/// The process spec of an exec: the container's `process`, with the exec's command,
/// environment, directory, user and terminal (and every capability for `--privileged`).
fn exec_spec(mut spec: Value, exec: &ExecProcess) -> Value {
    let mut process = spec["process"].take();
    if !process.is_object() {
        process = json!({});
    }
    process["args"] = json!(exec.args);
    process["env"] = json!(exec.env);
    process["cwd"] = json!(exec.cwd);
    process["terminal"] = json!(exec.terminal);
    match exec.console_size {
        Some(size) if exec.terminal => process["consoleSize"] = spec::console_size_spec(size),
        _ => {
            if let Some(process) = process.as_object_mut() {
                process.remove("consoleSize");
            }
        }
    }
    if exec.privileged {
        let all = spec::all_capabilities();
        process["capabilities"] = json!({"bounding": all, "effective": all, "permitted": all});
    }
    process_with_user(process, &exec.user)
}

/// `process` with `user` set to `user` and `HOME` added unless the environment has it.
fn process_with_user(mut process: Value, user: &ProcessUser) -> Value {
    let mut process_user = json!({"uid": user.uid, "gid": user.gid});
    if !user.additional_gids.is_empty() {
        process_user["additionalGids"] = json!(user.additional_gids);
    }
    process["user"] = process_user;
    let env = &mut process["env"];
    if !env.is_array() {
        *env = json!([]);
    }
    if let Some(env) = env.as_array_mut()
        && !env
            .iter()
            .any(|var| var.as_str().is_some_and(|var| var.starts_with("HOME=")))
    {
        env.push(json!(format!("HOME={}", user.home)));
    }
    process
}

/// `message` as a request under `lease`.
fn leased<T>(lease: &str, message: T) -> Request<T> {
    let mut request = Request::new(message);
    if let Ok(value) = lease.parse() {
        request.metadata_mut().insert(LEASE_HEADER, value);
    }
    request
}

/// A containerd error for the client: `NotFound` stays recognizable, everything else is text.
fn convert(status: &Status) -> RuntimeError {
    let message = status.message().to_owned();
    if status.code() == Code::NotFound {
        RuntimeError::NotFound(message)
    } else {
        RuntimeError::Failed(message)
    }
}

/// [`convert`] for creating or starting a process: youki's texts for an executable it cannot
/// run are replaced with runc's, which clients match to pick the exit code (the Docker CLI's
/// `docker run` exits with 127 for "executable file not found" or "no such file or directory",
/// 126 for "permission denied").
fn process_error(status: &Status) -> RuntimeError {
    match convert(status) {
        RuntimeError::NotFound(message) => RuntimeError::NotFound(runc_wording(&message)),
        RuntimeError::Failed(message) => RuntimeError::Failed(runc_wording(&message)),
    }
}

/// Replaces youki's validation error for the process's executable (`executable 'x' not found
/// in $PATH`, `executable 'x' at path '"/p"' does not have correct permissions`) with runc's.
fn runc_wording(message: &str) -> String {
    const START: &str = "executable '";
    const NOT_FOUND: &str = "' not found in $PATH";
    const AT_PATH: &str = "' at path '";
    const NO_PERMISSION: &str = "' does not have correct permissions";
    let Some(start) = message.find(START) else {
        return message.to_owned();
    };
    let rest = &message[start + START.len()..];
    let (end, runc) = if let Some(at) = rest.find(NOT_FOUND) {
        let name = &rest[..at];
        let runc = if name.contains('/') {
            format!("exec: \"{name}\": stat {name}: no such file or directory")
        } else {
            format!("exec: \"{name}\": executable file not found in $PATH")
        };
        (at + NOT_FOUND.len(), runc)
    } else if let Some(at) = rest.find(AT_PATH)
        && let Some(end) = rest[at..].find(NO_PERMISSION)
    {
        let name = &rest[..at];
        let runc = format!("exec: \"{name}\": permission denied");
        (at + end + NO_PERMISSION.len(), runc)
    } else {
        return message.to_owned();
    };
    format!("{}{runc}{}", &message[..start], &rest[end..])
}

/// The manifest selection for an image chosen for `platform` (none known: any present).
fn selection(platform: &Platform) -> image::Selection<'_> {
    if platform.os.is_empty() {
        image::Selection::HostOrPresent
    } else {
        image::Selection::Exactly(platform)
    }
}

fn failed(status: &Status) -> RuntimeError {
    RuntimeError::Failed(status.message().to_owned())
}

/// The guest's answer to `ReadStats` in Docker's terms: CPU time in nanoseconds, as Moby
/// converts `/proc/stat`'s clock ticks (100 per second), and each target's interfaces.
fn guest_stats(response: ReadStatsResponse) -> GuestStats {
    const NANOS_PER_TICK: u64 = 1_000_000_000 / 100;
    GuestStats {
        system_usage: response.cpu_ticks.saturating_mul(NANOS_PER_TICK),
        online_cpus: response.online_cpus,
        networks: response
            .processes
            .into_iter()
            .map(|process| {
                process
                    .interfaces
                    .into_iter()
                    .map(|i| {
                        let stats = NetworkStats {
                            rx_bytes: i.rx_bytes,
                            rx_packets: i.rx_packets,
                            rx_errors: i.rx_errors,
                            rx_dropped: i.rx_dropped,
                            tx_bytes: i.tx_bytes,
                            tx_packets: i.tx_packets,
                            tx_errors: i.tx_errors,
                            tx_dropped: i.tx_dropped,
                            ..NetworkStats::default()
                        };
                        (i.name, stats)
                    })
                    .collect()
            })
            .collect(),
    }
}

fn system_time(timestamp: Option<&prost_types::Timestamp>) -> SystemTime {
    timestamp
        .and_then(|t| {
            let secs = u64::try_from(t.seconds).ok()?;
            let nanos = u32::try_from(t.nanos).ok()?;
            UNIX_EPOCH.checked_add(Duration::new(secs, nanos))
        })
        .unwrap_or_else(SystemTime::now)
}

impl<G: Guest> ContainerRuntime for ContainerdRuntime<G> {
    async fn stat_path(&self, target: Target) -> Result<PathStat, CopyError> {
        self.archive_stat(target).await
    }

    async fn archive_path(&self, target: Target) -> Result<(PathStat, Archive), CopyError> {
        self.archive_get(target).await
    }

    async fn extract_to_dir(
        &self,
        target: Target,
        options: PutOptions,
        archive: Archive,
    ) -> Result<(), CopyError> {
        self.archive_put(target, options, archive).await
    }

    async fn image(&self, reference: &str) -> Result<Option<Image>, RuntimeError> {
        match image::resolve(&self.containerd, reference).await {
            Ok(Some(resolved)) => resolved.to_image().map(Some).map_err(RuntimeError::Failed),
            Ok(None) => Ok(None),
            Err(status) => Err(failed(&status)),
        }
    }

    async fn image_for_platform(
        &self,
        reference: &str,
        platform: Option<&Platform>,
    ) -> Result<Option<Image>, RuntimeError> {
        match self.resolve_platform(reference, platform).await {
            Ok(Some(resolved)) => resolved.to_image().map(Some).map_err(RuntimeError::Failed),
            Ok(None) => Ok(None),
            Err(status) if status.code() == Code::NotFound => {
                Err(RuntimeError::NotFound(status.message().to_owned()))
            }
            Err(status) => Err(failed(&status)),
        }
    }

    async fn create(&self, request: CreateRequest) -> Result<(), RuntimeError> {
        self.create_container(request).await
    }

    async fn layer_size(&self, id: &str) -> Result<Option<LayerSize>, RuntimeError> {
        size::layer_size(&self.containerd, id)
            .await
            .map_err(|status| failed(&status))
    }

    async fn changes(&self, id: &str, started: bool) -> Result<Vec<Change>, RuntimeError> {
        changes::changes(&self.containerd, id, started)
            .await
            .map_err(|status| convert(&status))
    }

    async fn read_files(
        &self,
        id: &str,
        paths: &[&str],
    ) -> Result<Vec<Option<Vec<u8>>>, RuntimeError> {
        let mounts = self.mounts(id).await?;
        self.guest
            .read_rootfs_files(mounts, paths.iter().map(|&p| p.to_owned()).collect())
            .await
            .map_err(RuntimeError::Failed)
    }

    async fn start(
        &self,
        id: &str,
        user: &ProcessUser,
        env: Option<&[String]>,
        stdio: Stdio,
    ) -> Result<Started, RuntimeError> {
        self.start_task(id, user, env, stdio).await
    }

    async fn export(&self, id: &str) -> Result<Export, RuntimeError> {
        let mounts = self.mounts(id).await?;
        let stream = self
            .guest
            .connect_export()
            .await
            .map_err(RuntimeError::Failed)?;
        export::open(stream, export::rootfs_mounts(mounts)).await
    }

    async fn exec(
        &self,
        id: &str,
        exec_id: &str,
        process: ExecProcess,
        stdio: Stdio,
    ) -> Result<Started, RuntimeError> {
        self.exec_process(id, exec_id, process, stdio).await
    }

    async fn wait_exec(&self, id: &str, exec_id: &str) -> Result<Exit, RuntimeError> {
        let exit = self
            .containerd
            .retry(|c| async move {
                c.tasks()
                    .wait(WaitRequest {
                        container_id: id.to_owned(),
                        exec_id: exec_id.to_owned(),
                    })
                    .await
            })
            .await
            .map_err(|status| convert(&status))?
            .into_inner();
        match self.delete_process(id, exec_id).await {
            Ok(()) | Err(RuntimeError::NotFound(_)) => {}
            Err(error) => tracing::debug!(exec = exec_id, %error, "cannot delete the exec"),
        }
        Ok(Exit {
            code: i64::from(exit.exit_status),
            at: system_time(exit.exited_at.as_ref()),
            oom_killed: false,
        })
    }

    async fn resize(
        &self,
        id: &str,
        exec_id: Option<&str>,
        width: u32,
        height: u32,
    ) -> Result<(), RuntimeError> {
        self.containerd
            .tasks()
            .resize_pty(ResizePtyRequest {
                container_id: id.to_owned(),
                exec_id: exec_id.unwrap_or_default().to_owned(),
                width,
                height,
            })
            .await
            .map(drop)
            .map_err(|status| convert(&status))
    }

    async fn kill(&self, id: &str, signal: i32) -> Result<(), RuntimeError> {
        let signal = u32::try_from(signal)
            .map_err(|_| RuntimeError::Failed(format!("invalid signal {signal}")))?;
        self.containerd
            .tasks()
            .kill(KillRequest {
                container_id: id.to_owned(),
                exec_id: String::new(),
                signal,
                all: false,
            })
            .await
            .map(drop)
            .map_err(|status| convert(&status))
    }

    async fn kill_exec(&self, id: &str, exec_id: &str, signal: i32) -> Result<(), RuntimeError> {
        let signal = u32::try_from(signal)
            .map_err(|_| RuntimeError::Failed(format!("invalid signal {signal}")))?;
        self.containerd
            .tasks()
            .kill(KillRequest {
                container_id: id.to_owned(),
                exec_id: exec_id.to_owned(),
                signal,
                all: false,
            })
            .await
            .map(drop)
            .map_err(|status| convert(&status))
    }

    async fn pause(&self, id: &str) -> Result<(), RuntimeError> {
        // Not retried: a pause that reached the shim before the connection broke must not be
        // mistaken for one that failed.
        self.containerd
            .tasks()
            .pause(PauseTaskRequest {
                container_id: id.to_owned(),
            })
            .await
            .map(drop)
            .map_err(|status| convert(&status))
    }

    async fn resume(&self, id: &str) -> Result<(), RuntimeError> {
        self.containerd
            .tasks()
            .resume(ResumeTaskRequest {
                container_id: id.to_owned(),
            })
            .await
            .map(drop)
            .map_err(|status| convert(&status))
    }

    async fn wait(&self, id: &str) -> Result<Exit, RuntimeError> {
        // Waiting is idempotent: after a broken connection, wait again.
        let exit = self
            .containerd
            .retry(|c| async move {
                c.tasks()
                    .wait(WaitRequest {
                        container_id: id.to_owned(),
                        exec_id: String::new(),
                    })
                    .await
            })
            .await
            .map_err(|status| convert(&status))?
            .into_inner();
        Ok(Exit {
            code: i64::from(exit.exit_status),
            at: system_time(exit.exited_at.as_ref()),
            oom_killed: self.oom_killed(id).await,
        })
    }

    async fn delete_task(&self, id: &str) -> Result<(), RuntimeError> {
        self.delete_task_inner(id).await
    }

    async fn remove(&self, id: &str) -> Result<(), RuntimeError> {
        // Independent records in containerd's metadata: both are deleted, at the same time.
        let mut containers = self.containerd.containers();
        let mut snapshots = self.containerd.snapshots();
        let (container, snapshot) = tokio::join!(
            containers.delete(DeleteContainerRequest { id: id.to_owned() }),
            snapshots.remove(RemoveSnapshotRequest {
                snapshotter: SNAPSHOTTER.to_owned(),
                key: id.to_owned(),
            })
        );
        for result in [container.map(drop), snapshot.map(drop)] {
            match result.map_err(|status| convert(&status)) {
                Ok(()) | Err(RuntimeError::NotFound(_)) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    async fn processes(&self, id: &str) -> Result<ProcessTable, RuntimeError> {
        top::processes(&self.containerd, &self.guest, id).await
    }

    async fn task_stats(&self, ids: &[String]) -> Result<HashMap<String, TaskStats>, RuntimeError> {
        if ids.is_empty() {
            // No filter would match every task.
            return Ok(HashMap::new());
        }
        // containerd ORs the filters: one call for every container of the round. A read, so
        // it is retried across a reconnect.
        let filters: Vec<String> = ids.iter().map(|id| format!("id=={id}")).collect();
        let metrics = self
            .containerd
            .retry(|c| {
                let filters = filters.clone();
                async move { c.tasks().metrics(MetricsRequest { filters }).await }
            })
            .await
            .map_err(|status| failed(&status))?
            .into_inner()
            .metrics;
        Ok(metrics
            .into_iter()
            .filter(|metric| ids.contains(&metric.id))
            .filter_map(|metric| {
                let data = metric.data.as_ref()?;
                if !metrics::is_cgroup_v2(&data.type_url) {
                    tracing::debug!(container = %metric.id, type_url = %data.type_url, "unexpected type of metrics");
                    return None;
                }
                let decoded = metrics::Metrics::decode(data.value.as_slice()).ok()?;
                let read = system_time(metric.timestamp.as_ref());
                Some((metric.id, metrics::task_stats(&decoded, read)))
            })
            .collect())
    }

    async fn guest_stats(
        &self,
        targets: Vec<NetworkTarget>,
    ) -> Result<Option<GuestStats>, RuntimeError> {
        let wire = targets
            .into_iter()
            .map(|target| StatsTarget {
                pid: target.pid,
                interfaces: target.interfaces,
            })
            .collect();
        let Some(response) = self
            .guest
            .read_stats(wire)
            .await
            .map_err(RuntimeError::Failed)?
        else {
            return Ok(None);
        };
        Ok(Some(guest_stats(response)))
    }

    async fn list(&self) -> Result<Vec<RuntimeContainer>, RuntimeError> {
        // Both are reads: retry across a reconnect.
        let containers = self
            .containerd
            .retry(|c| async move { c.containers().list(ListContainersRequest::default()).await })
            .await
            .map_err(|status| failed(&status))?
            .into_inner()
            .containers;
        let tasks = self
            .containerd
            .retry(|c| async move { c.tasks().list(ListTasksRequest::default()).await })
            .await
            .map_err(|status| failed(&status))?
            .into_inner()
            .tasks;
        let mut tasks: HashMap<String, TaskState> = tasks
            .into_iter()
            // A task's ID is its container's (`container_id` may be empty).
            .map(|task| {
                let id = if task.container_id.is_empty() {
                    task.id.clone()
                } else {
                    task.container_id.clone()
                };
                (id, task_state(&task))
            })
            .collect();
        Ok(containers
            .into_iter()
            .map(|container| RuntimeContainer {
                task: tasks.remove(&container.id),
                id: container.id,
            })
            .collect())
    }
}

/// A task as [`TaskState`]: stopped ones with their exit, everything else alive.
fn task_state(task: &hafen_containerd::v1::types::Process) -> TaskState {
    use hafen_containerd::v1::types::Status;

    if task.status == Status::Stopped as i32 {
        TaskState::Exited {
            code: i64::from(task.exit_status),
            at: system_time(task.exited_at.as_ref()),
        }
    } else {
        TaskState::Alive
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(additional_gids: &[u32]) -> ProcessUser {
        ProcessUser {
            uid: 1000,
            gid: 100,
            additional_gids: additional_gids.to_vec(),
            home: "/home/node".to_owned(),
        }
    }

    #[test]
    fn only_the_root_directory_skips_the_guest() {
        for cwd in ["", "/", "//", "/.", "/..", "/./../"] {
            assert!(is_root_dir(cwd), "{cwd:?}");
        }
        for cwd in ["/new/subfolder", "/srv", "/../srv", "srv"] {
            assert!(!is_root_dir(cwd), "{cwd:?}");
        }
    }

    #[test]
    fn user_and_home_go_into_the_spec() {
        let spec = json!({"process": {"user": {"uid": 0, "gid": 0}, "env": ["PATH=/bin"]}});
        let spec = with_user(spec, &user(&[100, 999]));
        assert_eq!(
            spec["process"]["user"],
            json!({"uid": 1000, "gid": 100, "additionalGids": [100, 999]})
        );
        assert_eq!(
            spec["process"]["env"],
            json!(["PATH=/bin", "HOME=/home/node"])
        );
        // A second start changes nothing.
        assert_eq!(with_user(spec.clone(), &user(&[100, 999])), spec);
    }

    #[test]
    fn a_start_with_links_replaces_the_environment_of_the_last() {
        let spec = json!({"process": {
            "env": ["PATH=/bin", "DB_NAME=/web/db", "DB_PORT=tcp://172.17.0.2:80", "HOME=/root"],
        }});
        let env = ["PATH=/bin".to_owned(), "DB_NAME=/web/db".to_owned()];
        let started = with_start(spec.clone(), &user(&[]), Some(&env));
        assert_eq!(
            started["process"]["env"],
            json!(["PATH=/bin", "DB_NAME=/web/db", "HOME=/home/node"])
        );
        // Without links the spec's environment stays.
        let plain = with_start(spec.clone(), &user(&[]), None);
        assert_eq!(plain["process"]["env"], spec["process"]["env"]);
    }

    #[test]
    fn home_from_the_environment_wins() {
        let spec = json!({"process": {"env": ["HOME=/data"]}});
        let spec = with_user(spec, &user(&[]));
        assert_eq!(spec["process"]["user"], json!({"uid": 1000, "gid": 100}));
        assert_eq!(spec["process"]["env"], json!(["HOME=/data"]));
    }

    #[test]
    fn youki_executable_errors_read_like_runc() {
        let prefix = "failed to create shim task: OCI runtime create failed: error in executing \
                      command: failed to create container: exec process failed with error ";
        let cases = [
            (
                "executable 'commandNotFound' not found in $PATH",
                "exec: \"commandNotFound\": executable file not found in $PATH",
            ),
            (
                "executable '/bin/foo' not found in $PATH",
                "exec: \"/bin/foo\": stat /bin/foo: no such file or directory",
            ),
            (
                "executable '/etc' at path '\"/etc\"' does not have correct permissions",
                "exec: \"/etc\": permission denied",
            ),
        ];
        for (youki, runc) in cases {
            assert_eq!(
                runc_wording(&format!("{prefix}{youki}: unknown")),
                format!("{prefix}{runc}: unknown")
            );
        }
        for other in [
            "failed to check permissions for executable 'x' at path '\"/x\"' : I/O error",
            "PATH environment variable is not set",
            "exec: \"x\": executable file not found in $PATH",
        ] {
            assert_eq!(runc_wording(other), other);
        }
    }

    #[test]
    fn converts_the_guests_stats_like_moby() {
        use hafen_guest_api::v1::{InterfaceStats, ProcessNetwork};
        let stats = guest_stats(ReadStatsResponse {
            // Moby: ticks * 1e9 / 100 (USER_HZ).
            cpu_ticks: 22_637_015,
            online_cpus: 4,
            processes: vec![
                ProcessNetwork {
                    pid: 9,
                    found: true,
                    interfaces: vec![InterfaceStats {
                        name: "eth0".to_owned(),
                        rx_bytes: 1,
                        rx_packets: 2,
                        rx_errors: 3,
                        rx_dropped: 4,
                        tx_bytes: 5,
                        tx_packets: 6,
                        tx_errors: 7,
                        tx_dropped: 8,
                    }],
                },
                ProcessNetwork::default(),
            ],
        });
        assert_eq!(stats.system_usage, 226_370_150_000_000);
        assert_eq!(stats.online_cpus, 4);
        assert_eq!(stats.networks.len(), 2);
        assert_eq!(
            serde_json::to_value(&stats.networks[0]).expect("JSON"),
            json!({"eth0": {
                "rx_bytes": 1, "rx_packets": 2, "rx_errors": 3, "rx_dropped": 4,
                "tx_bytes": 5, "tx_packets": 6, "tx_errors": 7, "tx_dropped": 8
            }})
        );
        assert_eq!(stats.networks[1], std::collections::BTreeMap::new());
        let saturated = guest_stats(ReadStatsResponse {
            cpu_ticks: u64::MAX,
            ..ReadStatsResponse::default()
        });
        assert_eq!(saturated.system_usage, u64::MAX);
    }

    #[test]
    fn decodes_oom_kills_from_cgroup_metrics() {
        // Field 8 (memory_events), length 2: field 5 (oom_kill) = 3.
        let encoded = [0x42, 0x02, 0x28, 0x03];
        let decoded = metrics::Metrics::decode(encoded.as_slice()).expect("decode");
        assert_eq!(
            decoded.memory_events,
            Some(metrics::MemoryEvents {
                oom: 0,
                oom_kill: 3
            })
        );
        assert_eq!(
            metrics::Metrics::decode([].as_slice())
                .expect("decode")
                .memory_events,
            None
        );
    }
}

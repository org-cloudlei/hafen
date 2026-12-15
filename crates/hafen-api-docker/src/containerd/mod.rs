//! [`ContainerRuntime`] on containerd in the guest ([`hafen_containerd::Containerd`]), as
//! `dockerd` uses containerd: containers in the `moby` namespace, root file systems as
//! `overlayfs` snapshots of the unpacked image, tasks through the runc v2 shim (with youki as
//! `runc`, ADR-006).
//!
//! The root file system lives only in the guest: the process user is resolved from its
//! `/etc/passwd` and `/etc/group`, which [`GuestFiles`] reads there (`hafen-init`'s
//! `ReadRootfsFiles`). OOM kills come from the task's cgroup (`memory.events`, through
//! `tasks.Metrics`) after it exited and before it is deleted.
//!
//! Standard streams are not connected yet (logs and attach: #39); the shim gives the process
//! `/dev/null`.

pub mod image;
pub mod images;
pub mod reference;

use std::collections::HashMap;
use std::future::Future;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hafen_containerd::Containerd;
use hafen_containerd::services::containers::v1::container::Runtime;
use hafen_containerd::services::containers::v1::{
    Container, CreateContainerRequest, DeleteContainerRequest, GetContainerRequest,
    UpdateContainerRequest,
};
use hafen_containerd::services::leases::v1::{
    CreateRequest as CreateLease, DeleteRequest as DeleteLease,
};
use hafen_containerd::services::snapshots::v1::{
    MountsRequest, PrepareSnapshotRequest, RemoveSnapshotRequest,
};
use hafen_containerd::services::tasks::v1::{
    CreateTaskRequest, DeleteTaskRequest, KillRequest, MetricsRequest, StartRequest, WaitRequest,
};
use hafen_containerd::types::Mount;
use prost::Message as _;
use serde_json::{Value, json};
use tonic::{Code, Request, Status};

use self::image::SNAPSHOTTER;
use crate::containers::runtime::{ContainerRuntime, CreateRequest, Exit, Image, RuntimeError};
use crate::containers::user::ProcessUser;

/// The shim every container runs under.
pub const RUNTIME: &str = "io.containerd.runc.v2";

/// Type URL of an OCI runtime spec in containerd's `Container.spec`.
const SPEC_TYPE_URL: &str = "types.containerd.io/opencontainers/runtime-spec/1/Spec";

/// Metadata header that puts a request under a lease.
const LEASE_HEADER: &str = "containerd-lease";

/// Type URL of cgroup v2 statistics in `tasks.Metrics`.
const CGROUP_V2_METRICS: &str = "io.containerd.cgroups.v2.Metrics";

/// Reads files from a container's root file system in the guest.
pub trait GuestFiles: Send + Sync + 'static {
    /// Reads `paths` from the root file system that `mounts` (from `snapshots.Mounts`) make up.
    /// One entry per path, `None` for a missing one. The error text is shown to the client.
    fn read_rootfs_files(
        &self,
        mounts: Vec<Mount>,
        paths: Vec<String>,
    ) -> impl Future<Output = Result<Vec<Option<Vec<u8>>>, String>> + Send;
}

/// Containers on containerd.
#[derive(Debug, Clone)]
pub struct ContainerdRuntime<G> {
    containerd: Containerd,
    guest: G,
}

impl<G: GuestFiles> ContainerdRuntime<G> {
    #[must_use]
    pub fn new(containerd: Containerd, guest: G) -> Self {
        Self { containerd, guest }
    }

    async fn create_container(&self, request: CreateRequest) -> Result<(), RuntimeError> {
        let CreateRequest {
            id,
            image,
            image_reference,
            spec,
            labels,
        } = request;
        let resolved = image::resolve(&self.containerd, &image_reference)
            .await
            .map_err(|status| failed(&status))?
            .filter(|resolved| resolved.target_digest == image.id)
            .ok_or_else(|| RuntimeError::NotFound(format!("No such image: {image_reference}")))?;
        let parent = resolved
            .snapshot(&self.containerd)
            .await
            .map_err(|status| failed(&status))?
            .ok_or_else(|| {
                RuntimeError::Failed(format!(
                    "image {} is not unpacked for the {SNAPSHOTTER} snapshotter",
                    resolved.name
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
        let container = Container {
            id: id.clone(),
            labels: labels.into_iter().collect(),
            image: resolved.name.clone(),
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

    /// Puts `user` into the container's spec (and `HOME`, unless the environment has it).
    async fn apply_user(&self, id: &str, user: &ProcessUser) -> Result<(), RuntimeError> {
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
        let spec = with_user(original.clone(), user);
        if spec == original {
            return Ok(());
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
            .map(drop)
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
            .filter(|data| {
                data.type_url
                    .trim_start_matches('/')
                    .ends_with(CGROUP_V2_METRICS)
            })
            .filter_map(|data| CgroupMetrics::decode(data.value.as_slice()).ok())
            .any(|metrics| {
                metrics
                    .memory_events
                    .is_some_and(|events| events.oom_kill > 0)
            })
    }

    async fn start_task(&self, id: &str, user: &ProcessUser) -> Result<u32, RuntimeError> {
        self.apply_user(id, user).await?;
        let mounts = self.mounts(id).await?;
        self.containerd
            .tasks()
            .create(CreateTaskRequest {
                container_id: id.to_owned(),
                rootfs: mounts,
                ..CreateTaskRequest::default()
            })
            .await
            .map_err(|status| convert(&status))?;
        match self
            .containerd
            .tasks()
            .start(StartRequest {
                container_id: id.to_owned(),
                exec_id: String::new(),
            })
            .await
        {
            Ok(started) => Ok(started.into_inner().pid),
            Err(status) => {
                // Leave no task behind, so the container can be started again.
                let _ = self.delete_task_inner(id).await;
                Err(convert(&status))
            }
        }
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

/// `spec` with `process.user` set to `user` and `HOME` added unless the environment has it.
fn with_user(mut spec: Value, user: &ProcessUser) -> Value {
    let mut process_user = json!({"uid": user.uid, "gid": user.gid});
    if !user.additional_gids.is_empty() {
        process_user["additionalGids"] = json!(user.additional_gids);
    }
    spec["process"]["user"] = process_user;
    let env = &mut spec["process"]["env"];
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
    spec
}

/// The part of containerd's cgroup v2 statistics (`io.containerd.cgroups.v2.Metrics` from
/// `containerd/cgroups`) that tells OOM kills.
#[derive(Clone, PartialEq, prost::Message)]
struct CgroupMetrics {
    #[prost(message, optional, tag = "8")]
    memory_events: Option<MemoryEvents>,
}

/// `memory.events` of the cgroup.
#[derive(Clone, PartialEq, prost::Message)]
struct MemoryEvents {
    #[prost(uint64, tag = "5")]
    oom_kill: u64,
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

fn failed(status: &Status) -> RuntimeError {
    RuntimeError::Failed(status.message().to_owned())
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

impl<G: GuestFiles> ContainerRuntime for ContainerdRuntime<G> {
    async fn image(&self, reference: &str) -> Result<Option<Image>, RuntimeError> {
        match image::resolve(&self.containerd, reference).await {
            Ok(Some(resolved)) => resolved.to_image().map(Some).map_err(RuntimeError::Failed),
            Ok(None) => Ok(None),
            Err(status) => Err(failed(&status)),
        }
    }

    async fn create(&self, request: CreateRequest) -> Result<(), RuntimeError> {
        self.create_container(request).await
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

    async fn start(&self, id: &str, user: &ProcessUser) -> Result<u32, RuntimeError> {
        self.start_task(id, user).await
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
        let container = self
            .containerd
            .containers()
            .delete(DeleteContainerRequest { id: id.to_owned() })
            .await;
        let snapshot = self
            .containerd
            .snapshots()
            .remove(RemoveSnapshotRequest {
                snapshotter: SNAPSHOTTER.to_owned(),
                key: id.to_owned(),
            })
            .await;
        for result in [container.map(drop), snapshot.map(drop)] {
            match result.map_err(|status| convert(&status)) {
                Ok(()) | Err(RuntimeError::NotFound(_)) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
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
    fn home_from_the_environment_wins() {
        let spec = json!({"process": {"env": ["HOME=/data"]}});
        let spec = with_user(spec, &user(&[]));
        assert_eq!(spec["process"]["user"], json!({"uid": 1000, "gid": 100}));
        assert_eq!(spec["process"]["env"], json!(["HOME=/data"]));
    }

    #[test]
    fn decodes_oom_kills_from_cgroup_metrics() {
        // Field 8 (memory_events), length 2: field 5 (oom_kill) = 3.
        let encoded = [0x42, 0x02, 0x28, 0x03];
        let metrics = CgroupMetrics::decode(encoded.as_slice()).expect("decode");
        assert_eq!(metrics.memory_events, Some(MemoryEvents { oom_kill: 3 }));
        assert_eq!(
            CgroupMetrics::decode([].as_slice())
                .expect("decode")
                .memory_events,
            None
        );
    }
}

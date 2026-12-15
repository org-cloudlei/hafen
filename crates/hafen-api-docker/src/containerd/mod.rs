//! [`ContainerRuntime`] on containerd in the guest ([`hafen_containerd::Containerd`]), as
//! `dockerd` uses containerd: containers in the `moby` namespace, root file systems as
//! `overlayfs` snapshots of the unpacked image, tasks through the runc v2 shim (with youki as
//! `runc`, ADR-006).
//!
//! Standard streams are not connected yet (logs and attach: #39); the shim gives the process
//! `/dev/null`.

pub mod image;
pub mod reference;

use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hafen_containerd::Containerd;
use hafen_containerd::services::containers::v1::container::Runtime;
use hafen_containerd::services::containers::v1::{
    Container, CreateContainerRequest, DeleteContainerRequest,
};
use hafen_containerd::services::leases::v1::{
    CreateRequest as CreateLease, DeleteRequest as DeleteLease,
};
use hafen_containerd::services::snapshots::v1::{
    MountsRequest, PrepareSnapshotRequest, RemoveSnapshotRequest,
};
use hafen_containerd::services::tasks::v1::{
    CreateTaskRequest, DeleteTaskRequest, KillRequest, StartRequest, WaitRequest,
};
use tonic::{Code, Request, Status};

use self::image::SNAPSHOTTER;
use crate::containers::runtime::{ContainerRuntime, CreateRequest, Exit, Image, RuntimeError};
use crate::containers::spec;

/// The shim every container runs under.
pub const RUNTIME: &str = "io.containerd.runc.v2";

/// Type URL of an OCI runtime spec in containerd's `Container.spec`.
const SPEC_TYPE_URL: &str = "types.containerd.io/opencontainers/runtime-spec/1/Spec";

/// Metadata header that puts a request under a lease.
const LEASE_HEADER: &str = "containerd-lease";

/// Containers on containerd.
#[derive(Debug, Clone)]
pub struct ContainerdRuntime {
    containerd: Containerd,
}

impl ContainerdRuntime {
    #[must_use]
    pub fn new(containerd: Containerd) -> Self {
        Self { containerd }
    }

    async fn create_container(&self, request: CreateRequest) -> Result<(), RuntimeError> {
        let CreateRequest {
            id,
            image,
            image_reference,
            mut spec,
            user,
            labels,
        } = request;
        if let Some(user) = user {
            // Named users need the container's `/etc/passwd`, which the host cannot read yet.
            let Some((uid, gid)) = spec::numeric_user(&user) else {
                return Err(RuntimeError::Failed(format!(
                    "unable to find user {user}: Hafen does not resolve user names yet; use a \
                     numeric uid[:gid]"
                )));
            };
            spec["process"]["user"] = serde_json::json!({"uid": uid, "gid": gid});
        }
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

    async fn start_task(&self, id: &str) -> Result<u32, RuntimeError> {
        let mounts = self
            .containerd
            .retry(|c| async move {
                c.snapshots()
                    .mounts(MountsRequest {
                        snapshotter: SNAPSHOTTER.to_owned(),
                        key: id.to_owned(),
                    })
                    .await
            })
            .await
            .map_err(|status| convert(&status))?
            .into_inner()
            .mounts;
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

impl ContainerRuntime for ContainerdRuntime {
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

    async fn start(&self, id: &str) -> Result<u32, RuntimeError> {
        self.start_task(id).await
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
            // OOM kills arrive as `/tasks/oom` events, which are not followed yet.
            oom_killed: false,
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

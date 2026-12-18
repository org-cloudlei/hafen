//! `docker commit` on containerd, as Moby's containerd image store does it
//! (`daemon/containerd/image_commit.go` of Moby v28.5.2), with every step done by containerd in
//! the guest:
//!
//! 1. A running task is paused through the task service while its changes are read (unless the
//!    request says not to or it is paused already) and resumed afterwards, whatever happened.
//! 2. containerd's differ compares a read-only view of the container snapshot's parent (the
//!    image's top layer) with the container's snapshot and writes the changes as a gzip layer
//!    into the content store (it labels it with its diff ID). Hard links stay hard links, and
//!    mounts (binds, volumes, tmpfs) are not part of the snapshot. A diff without changes adds
//!    no layer.
//! 3. The layer is applied to a new snapshot on the same parent and committed under the new
//!    chain ID, as containerd's unpacker would name it (one that exists already is kept).
//! 4. Config (with `containerd.io/gc.ref.snapshot.overlayfs`), manifest (the parent's layers
//!    plus the new one, all referenced for the garbage collector) and the image record follow;
//!    the record carries Moby's parent label. The manifest's digest is the image ID.
//!
//! Everything is written under a lease that expires after an hour, deleted at the end: what a
//! failed commit wrote is collected, views and unfinished snapshots are removed at once. The work
//! runs in a task of its own, so a client that goes away cannot leave the container paused.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::time::SystemTime;

use hafen_containerd::services::content::v1::InfoRequest;
use hafen_containerd::services::diff::v1::{ApplyRequest, DiffRequest};
use hafen_containerd::services::leases::v1::DeleteRequest as DeleteLease;
use hafen_containerd::services::snapshots::v1::{
    CommitSnapshotRequest, Kind, MountsRequest, PrepareSnapshotRequest, RemoveSnapshotRequest,
    StatSnapshotRequest, ViewSnapshotRequest,
};
use hafen_containerd::services::tasks::v1::{GetRequest, PauseTaskRequest, ResumeTaskRequest};
use hafen_containerd::types::Mount;
use hafen_containerd::v1::types::Status as TaskStatus;
use hafen_containerd::{Containerd, stream_id};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use tonic::{Code, Status};

use super::import::{
    GC_REF_CONFIG, UNCOMPRESSED, create_lease, json_bytes, proto_descriptor, write_blob,
};
use super::{ContainerdImages, DANGLING_PREFIX, SNAPSHOTTER, image_error};
use crate::containerd::image::{read_blob, resolve};
use crate::containerd::leased;
use crate::images::commit::{EMPTY_LAYER, LAYER_MEDIA_TYPE, PARENT_LABEL, manifest};
use crate::images::import::{CONFIG_MEDIA_TYPE, Descriptor, MANIFEST_MEDIA_TYPE};
use crate::images::{CommitRequest, ImageError};

/// Prefix of the label containerd's garbage collector follows from a manifest to its layers.
const GC_REF_LAYER: &str = "containerd.io/gc.ref.content.l.";

/// Commits in a task of its own and returns the image ID.
pub(super) async fn start(
    images: &ContainerdImages,
    request: CommitRequest,
) -> Result<String, ImageError> {
    let images = images.clone();
    tokio::spawn(async move {
        let container = request.container.clone();
        let result = run(&images, &request).await;
        match &result {
            Ok(id) => tracing::info!(container, image = id, "committed"),
            Err(error) => tracing::info!(container, %error, "commit failed"),
        }
        result
    })
    .await
    .map_err(|error| ImageError::Internal(format!("the commit failed: {error}")))?
}

async fn run(images: &ContainerdImages, request: &CommitRequest) -> Result<String, ImageError> {
    let containerd = &images.containerd;
    let paused = request.pause && pause(containerd, &request.container).await;
    let result = commit(images, request).await;
    if paused {
        let resumed = containerd
            .tasks()
            .resume(ResumeTaskRequest {
                container_id: request.container.clone(),
            })
            .await;
        // Moby ignores a failed unpause, too: the image exists either way.
        if let Err(status) = resumed {
            tracing::warn!(container = request.container, %status, "could not resume the container after the commit");
        }
    }
    result
}

/// Pauses the container's task if it is running; whether it did. A container without a running
/// task (created, exited, paused already) is committed as it is.
async fn pause(containerd: &Containerd, container: &str) -> bool {
    let task = containerd
        .tasks()
        .get(GetRequest {
            container_id: container.to_owned(),
            exec_id: String::new(),
        })
        .await;
    let running = match task {
        Ok(task) => task
            .into_inner()
            .process
            .is_some_and(|process| process.status == TaskStatus::Running as i32),
        Err(status) => {
            if status.code() != Code::NotFound {
                tracing::debug!(container, %status, "no task state; committing without a pause");
            }
            false
        }
    };
    if !running {
        return false;
    }
    match containerd
        .tasks()
        .pause(PauseTaskRequest {
            container_id: container.to_owned(),
        })
        .await
    {
        Ok(_) => true,
        // As Moby's `containerPause` during a commit: a failed pause does not fail the commit.
        Err(status) => {
            tracing::warn!(container, %status, "could not pause the container for the commit");
            false
        }
    }
}

/// Everything but the pause, under a lease of its own.
async fn commit(images: &ContainerdImages, request: &CommitRequest) -> Result<String, ImageError> {
    let containerd = &images.containerd;
    let parent = resolve(containerd, &request.image)
        .await
        .map_err(|s| image_error(&s))?
        .filter(|parent| parent.target_digest == request.image)
        .ok_or_else(|| ImageError::no_such_image(&request.image))?;
    let parent_manifest: Value = serde_json::from_slice(
        &read_blob(containerd, &parent.manifest_digest)
            .await
            .map_err(|s| image_error(&s))?,
    )
    .map_err(|error| {
        ImageError::Internal(format!(
            "invalid manifest {}: {error}",
            parent.manifest_digest
        ))
    })?;
    let lease = create_lease(containerd).await?;
    let result = store(images, &lease, request, &parent.config, &parent_manifest).await;
    if let Err(status) = containerd
        .leases()
        .delete(DeleteLease {
            id: lease.clone(),
            sync: false,
        })
        .await
    {
        tracing::warn!(lease, %status, "could not delete the commit's lease");
    }
    result
}

/// Stores layer, snapshot, config, manifest and the image record; returns the image ID.
async fn store(
    images: &ContainerdImages,
    lease: &str,
    request: &CommitRequest,
    parent_config: &Value,
    parent_manifest: &Value,
) -> Result<String, ImageError> {
    let containerd = &images.containerd;
    let snapshot = stat(containerd, &request.container).await?;
    let layer = diff(containerd, lease, &request.container, &snapshot).await?;
    let mut layers = parent_manifest
        .get("layers")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    // The snapshot the image's root file system is: the parent's, or the new layer on it.
    let mut chain = snapshot.parent.clone();
    let diff_id = match &layer {
        Some((descriptor, diff_id)) => {
            chain = chain_id(&snapshot.parent, diff_id);
            unpack(containerd, lease, descriptor, &snapshot.parent, &chain).await?;
            layers.push(serde_json::to_value(descriptor).map_err(|error| {
                ImageError::Internal(format!("cannot encode a descriptor: {error}"))
            })?);
            Some(diff_id.as_str())
        }
        None => None,
    };

    let created = crate::time::rfc3339_nanos(SystemTime::now());
    let config = json_bytes(&request.config_document(parent_config, diff_id, &created))?;
    let mut config_labels = HashMap::new();
    if !chain.is_empty() {
        config_labels.insert(
            format!("containerd.io/gc.ref.snapshot.{SNAPSHOTTER}"),
            chain,
        );
    }
    let config = write_blob(containerd, lease, CONFIG_MEDIA_TYPE, config, config_labels).await?;
    let mut manifest_labels = HashMap::from([(GC_REF_CONFIG.to_owned(), config.digest.clone())]);
    for (i, layer) in layers.iter().enumerate() {
        if let Some(digest) = layer.get("digest").and_then(Value::as_str) {
            manifest_labels.insert(format!("{GC_REF_LAYER}{i}"), digest.to_owned());
        }
    }
    let manifest = json_bytes(&manifest(&config, &layers))?;
    let manifest = write_blob(
        containerd,
        lease,
        MANIFEST_MEDIA_TYPE,
        manifest,
        manifest_labels,
    )
    .await?;

    let name = request.reference.as_ref().map_or_else(
        || format!("{DANGLING_PREFIX}{}", manifest.digest),
        ToString::to_string,
    );
    images
        .put(hafen_containerd::services::images::v1::Image {
            name,
            labels: HashMap::from([(PARENT_LABEL.to_owned(), request.image.clone())]),
            target: Some(proto_descriptor(&manifest)),
            created_at: None,
            updated_at: None,
        })
        .await?;
    Ok(manifest.digest)
}

/// The container's snapshot: its kind and its parent.
async fn stat(
    containerd: &Containerd,
    key: &str,
) -> Result<hafen_containerd::services::snapshots::v1::Info, ImageError> {
    containerd
        .snapshots()
        .stat(StatSnapshotRequest {
            snapshotter: SNAPSHOTTER.to_owned(),
            key: key.to_owned(),
        })
        .await
        .map_err(|status| {
            if status.code() == Code::NotFound {
                ImageError::Internal(format!(
                    "the root file system of container {key} is missing in the runtime"
                ))
            } else {
                image_error(&status)
            }
        })?
        .into_inner()
        .info
        .ok_or_else(|| ImageError::Internal(format!("containerd has no snapshot {key}")))
}

/// Writes the container's changes as a layer into the content store; its descriptor and diff
/// ID, or `None` if nothing changed.
async fn diff(
    containerd: &Containerd,
    lease: &str,
    key: &str,
    snapshot: &hafen_containerd::services::snapshots::v1::Info,
) -> Result<Option<(Descriptor, String)>, ImageError> {
    let mut views = Vec::new();
    let result = async {
        let upper = if snapshot.kind == Kind::Active as i32 {
            containerd
                .snapshots()
                .mounts(MountsRequest {
                    snapshotter: SNAPSHOTTER.to_owned(),
                    key: key.to_owned(),
                })
                .await
                .map_err(|s| image_error(&s))?
                .into_inner()
                .mounts
        } else {
            view(containerd, lease, key, &mut views).await?
        };
        let lower = view(containerd, lease, &snapshot.parent, &mut views).await?;
        let written = containerd
            .diff()
            .diff(leased(
                lease,
                DiffRequest {
                    left: lower,
                    right: upper,
                    media_type: LAYER_MEDIA_TYPE.to_owned(),
                    r#ref: String::new(),
                    labels: HashMap::new(),
                    source_date_epoch: None,
                },
            ))
            .await
            .map_err(|status| {
                ImageError::Internal(format!(
                    "failed to export layer: CreateDiff: {}",
                    status.message()
                ))
            })?
            .into_inner()
            .diff
            .ok_or_else(|| ImageError::Internal("containerd's differ wrote no layer".into()))?;
        Ok::<_, ImageError>(written)
    }
    .await;
    for view in views {
        if let Err(status) = remove(containerd, &view).await {
            tracing::debug!(view, %status, "cannot remove the commit's view");
        }
    }
    let written = result?;
    let info = containerd
        .content()
        .info(InfoRequest {
            digest: written.digest.clone(),
        })
        .await
        .map_err(|s| image_error(&s))?
        .into_inner()
        .info
        .unwrap_or_default();
    let diff_id = info
        .labels
        .get(UNCOMPRESSED)
        .cloned()
        .ok_or_else(|| ImageError::Internal("invalid differ response with no diffID".into()))?;
    if diff_id == EMPTY_LAYER {
        return Ok(None);
    }
    Ok(Some((
        Descriptor {
            media_type: LAYER_MEDIA_TYPE.to_owned(),
            digest: written.digest,
            size: info.size,
        },
        diff_id,
    )))
}

/// A read-only view of the committed snapshot `parent` (empty: of nothing); its key goes into
/// `views` to be removed.
async fn view(
    containerd: &Containerd,
    lease: &str,
    parent: &str,
    views: &mut Vec<String>,
) -> Result<Vec<Mount>, ImageError> {
    let key = stream_id("hafen-commit-view");
    let mounts = containerd
        .snapshots()
        .view(leased(
            lease,
            ViewSnapshotRequest {
                snapshotter: SNAPSHOTTER.to_owned(),
                key: key.clone(),
                parent: parent.to_owned(),
                labels: HashMap::new(),
            },
        ))
        .await
        .map_err(|s| image_error(&s))?
        .into_inner()
        .mounts;
    views.push(key);
    Ok(mounts)
}

async fn remove(containerd: &Containerd, key: &str) -> Result<(), Status> {
    containerd
        .snapshots()
        .remove(RemoveSnapshotRequest {
            snapshotter: SNAPSHOTTER.to_owned(),
            key: key.to_owned(),
        })
        .await
        .map(drop)
}

/// Applies `layer` to a new snapshot on `parent` and commits it as `chain` (Moby's
/// `applyDiffLayer`); one that exists already is kept.
async fn unpack(
    containerd: &Containerd,
    lease: &str,
    layer: &Descriptor,
    parent: &str,
    chain: &str,
) -> Result<(), ImageError> {
    // containerd's prefix for snapshots that are being unpacked.
    let key = format!("extract-{}-{chain}", stream_id("hafen-commit"));
    let mounts = containerd
        .snapshots()
        .prepare(leased(
            lease,
            PrepareSnapshotRequest {
                snapshotter: SNAPSHOTTER.to_owned(),
                key: key.clone(),
                parent: parent.to_owned(),
                labels: HashMap::new(),
            },
        ))
        .await
        .map_err(|s| image_error(&s))?
        .into_inner()
        .mounts;
    let result = apply_and_commit(containerd, lease, layer, &key, chain, mounts).await;
    if !matches!(result, Ok(true)) {
        // Not committed: the active snapshot is no longer needed.
        if let Err(status) = remove(containerd, &key).await {
            tracing::debug!(key, %status, "cannot remove the commit's snapshot");
        }
    }
    result.map(drop)
}

/// Whether the snapshot `key` was committed (`false`: `chain` existed already).
async fn apply_and_commit(
    containerd: &Containerd,
    lease: &str,
    layer: &Descriptor,
    key: &str,
    chain: &str,
    mounts: Vec<Mount>,
) -> Result<bool, ImageError> {
    containerd
        .diff()
        .apply(leased(
            lease,
            ApplyRequest {
                diff: Some(proto_descriptor(layer)),
                mounts,
                payloads: HashMap::new(),
                sync_fs: false,
            },
        ))
        .await
        .map_err(|status| {
            ImageError::Internal(format!("failed to apply diff: {}", status.message()))
        })?;
    let committed = containerd
        .snapshots()
        .commit(leased(
            lease,
            CommitSnapshotRequest {
                snapshotter: SNAPSHOTTER.to_owned(),
                name: chain.to_owned(),
                key: key.to_owned(),
                labels: HashMap::new(),
                parent: String::new(),
            },
        ))
        .await;
    match committed {
        Ok(_) => Ok(true),
        Err(status) if status.code() == Code::AlreadyExists => Ok(false),
        Err(status) => Err(image_error(&status)),
    }
}

/// The chain ID of a layer with diff ID `diff_id` on the chain `parent` (OCI's `ChainID`):
/// `sha256(parent + " " + diff_id)`, or the diff ID itself for the first layer.
pub(super) fn chain_id(parent: &str, diff_id: &str) -> String {
    if parent.is_empty() {
        return diff_id.to_owned();
    }
    let digest = Sha256::digest(format!("{parent} {diff_id}").as_bytes());
    let mut id = String::with_capacity(7 + 64);
    id.push_str("sha256:");
    for byte in digest {
        let _ = write!(id, "{byte:02x}");
    }
    id
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chain_ids_as_oci_defines_them() {
        let a = "sha256:a3ed95caeb02ffe68cdd9fd84406680ae93d633cb16422d00e8a7c22955b46d4";
        assert_eq!(chain_id("", a), a);
        // Computed with `printf '%s %s' <parent> <diff ID> | sha256sum`.
        assert_eq!(
            chain_id(a, EMPTY_LAYER),
            "sha256:71dec89dc33c1a1cd5f73cd1e0885ec74b73b03fb9d5a98fddb6486563565072"
        );
    }
}

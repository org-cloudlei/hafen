//! A container's disk usage as Moby's containerd image store reports it
//! (`GetContainerLayerSize`): the usage of the container's active snapshot (`SizeRw`) and of
//! that snapshot with every parent (`SizeRootFs`).

use hafen_containerd::Containerd;
use hafen_containerd::services::snapshots::v1::{StatSnapshotRequest, UsageRequest};
use tonic::{Code, Status};

use super::image::SNAPSHOTTER;
use crate::containers::runtime::LayerSize;

/// Longest snapshot chain followed: an image has fewer layers; more is a cycle.
const MAX_CHAIN: usize = 1024;

/// `snapshots.Usage` of `key`; `None` if there is no such snapshot.
async fn usage(containerd: &Containerd, key: &str) -> Result<Option<i64>, Status> {
    let result = containerd
        .retry(|c| {
            let key = key.to_owned();
            async move {
                c.snapshots()
                    .usage(UsageRequest {
                        snapshotter: SNAPSHOTTER.to_owned(),
                        key,
                    })
                    .await
            }
        })
        .await;
    match result {
        Ok(usage) => Ok(Some(usage.into_inner().size)),
        Err(status) if status.code() == Code::NotFound => Ok(None),
        Err(status) => Err(status),
    }
}

/// The parent of snapshot `key` (empty for a base layer); `None` if there is no such snapshot.
async fn parent(containerd: &Containerd, key: &str) -> Result<Option<String>, Status> {
    let result = containerd
        .retry(|c| {
            let key = key.to_owned();
            async move {
                c.snapshots()
                    .stat(StatSnapshotRequest {
                        snapshotter: SNAPSHOTTER.to_owned(),
                        key,
                    })
                    .await
            }
        })
        .await;
    match result {
        Ok(response) => Ok(Some(
            response
                .into_inner()
                .info
                .map_or_else(String::new, |info| info.parent),
        )),
        Err(status) if status.code() == Code::NotFound => Ok(None),
        Err(status) => Err(status),
    }
}

/// The sizes of container `id`'s root file system (its snapshot has the container's ID as
/// key); `None` if containerd has no such snapshot. A missing parent counts as empty, as Moby
/// only logs it.
pub(super) async fn layer_size(
    containerd: &Containerd,
    id: &str,
) -> Result<Option<LayerSize>, Status> {
    let Some(rw) = usage(containerd, id).await? else {
        return Ok(None);
    };
    let mut root_fs = rw;
    let mut next = parent(containerd, id).await?.unwrap_or_default();
    for _ in 0..MAX_CHAIN {
        if next.is_empty() {
            break;
        }
        let Some(size) = usage(containerd, &next).await? else {
            tracing::warn!(container = %id, snapshot = %next, "parent of the container snapshot is missing");
            break;
        };
        root_fs = root_fs.saturating_add(size);
        next = parent(containerd, &next).await?.unwrap_or_default();
    }
    Ok(Some(LayerSize { rw, root_fs }))
}

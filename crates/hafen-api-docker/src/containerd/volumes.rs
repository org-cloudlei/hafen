//! Volumes on containerd: each one an `overlayfs` snapshot without a parent, which the
//! snapshotter keeps as a plain directory (`…/snapshots/N/fs` under `/var/lib/containerd`, on
//! the data disk once there is one) and hands out as a bind mount. containerd keeps it from
//! garbage collection (`containerd.io/gc.root`), lists and removes it; the volume's metadata
//! lives in the snapshot's labels, so nothing else needs to be stored.

use std::collections::{BTreeMap, HashMap};

use hafen_containerd::services::snapshots::v1::{
    Info, ListSnapshotsRequest, MountsRequest, PrepareSnapshotRequest, RemoveSnapshotRequest,
    StatSnapshotRequest,
};
use tonic::Code;

use super::image::SNAPSHOTTER;
use super::{ContainerdRuntime, Guest, convert, failed, system_time};
use crate::containers::runtime::RuntimeError;
use crate::volumes::runtime::{NewVolume, SubpathError, SubpathMount, VolumeInfo, VolumeRuntime};

/// Snapshot keys of volumes: this prefix and the volume name.
const KEY_PREFIX: &str = "hafen-volume/";
/// Labels of a volume's snapshot.
const NAME_LABEL: &str = "com.hafen.volume.name";
const DRIVER_LABEL: &str = "com.hafen.volume.driver";
/// The driver options and the volume's labels, as JSON objects.
const OPTIONS_LABEL: &str = "com.hafen.volume.options";
const LABELS_LABEL: &str = "com.hafen.volume.labels";
/// Keeps the snapshot from containerd's garbage collection.
const GC_ROOT_LABEL: &str = "containerd.io/gc.root";

fn key(name: &str) -> String {
    format!("{KEY_PREFIX}{name}")
}

/// The labels that describe `volume`.
fn labels(volume: &NewVolume) -> Result<HashMap<String, String>, RuntimeError> {
    let json = |map: &BTreeMap<String, String>| {
        serde_json::to_string(map)
            .map_err(|error| RuntimeError::Failed(format!("cannot encode the volume: {error}")))
    };
    Ok(HashMap::from([
        (GC_ROOT_LABEL.to_owned(), "volume".to_owned()),
        (NAME_LABEL.to_owned(), volume.name.clone()),
        (DRIVER_LABEL.to_owned(), volume.driver.clone()),
        (OPTIONS_LABEL.to_owned(), json(&volume.options)?),
        (LABELS_LABEL.to_owned(), json(&volume.labels)?),
    ]))
}

/// The volume a snapshot holds, without its mount point; `None` for other snapshots.
fn from_info(info: &Info) -> Option<VolumeInfo> {
    let name = info.labels.get(NAME_LABEL)?;
    if info.name != key(name) {
        return None;
    }
    let map = |label: &str| {
        info.labels
            .get(label)
            .and_then(|json| serde_json::from_str::<BTreeMap<String, String>>(json).ok())
            .unwrap_or_default()
    };
    Some(VolumeInfo {
        name: name.clone(),
        driver: info.labels.get(DRIVER_LABEL).cloned().unwrap_or_default(),
        options: map(OPTIONS_LABEL),
        labels: map(LABELS_LABEL),
        created: system_time(info.created_at.as_ref()),
        mountpoint: String::new(),
    })
}

impl<G: Guest> ContainerdRuntime<G> {
    /// `volume` with its mount point: the directory of its snapshot's bind mount.
    async fn with_mountpoint(&self, mut volume: VolumeInfo) -> Result<VolumeInfo, RuntimeError> {
        let key = key(&volume.name);
        let mounts = self
            .containerd
            .retry(|c| {
                let key = key.clone();
                async move {
                    c.snapshots()
                        .mounts(MountsRequest {
                            snapshotter: SNAPSHOTTER.to_owned(),
                            key,
                        })
                        .await
                }
            })
            .await
            .map_err(|status| convert(&status))?
            .into_inner()
            .mounts;
        volume.mountpoint = mounts
            .into_iter()
            .find(|mount| mount.r#type == "bind" || mount.r#type == "rbind")
            .map(|mount| mount.source)
            .ok_or_else(|| {
                RuntimeError::Failed(format!(
                    "the snapshot of volume {} is not a directory",
                    volume.name
                ))
            })?;
        Ok(volume)
    }
}

impl<G: Guest> VolumeRuntime for ContainerdRuntime<G> {
    async fn create_volume(&self, volume: NewVolume) -> Result<VolumeInfo, RuntimeError> {
        let prepared = self
            .containerd
            .snapshots()
            .prepare(PrepareSnapshotRequest {
                snapshotter: SNAPSHOTTER.to_owned(),
                key: key(&volume.name),
                parent: String::new(),
                labels: labels(&volume)?,
            })
            .await;
        match prepared {
            Ok(_) => tracing::debug!(volume = %volume.name, "volume snapshot prepared"),
            Err(status) if status.code() == Code::AlreadyExists => {}
            Err(status) => return Err(failed(&status)),
        }
        self.volume(&volume.name).await?.ok_or_else(|| {
            RuntimeError::Failed(format!("volume {} vanished after creation", volume.name))
        })
    }

    async fn volume(&self, name: &str) -> Result<Option<VolumeInfo>, RuntimeError> {
        let key = key(name);
        let stat = self
            .containerd
            .retry(|c| {
                let key = key.clone();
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
        let info = match stat {
            Ok(response) => response.into_inner().info,
            Err(status) if status.code() == Code::NotFound => return Ok(None),
            Err(status) => return Err(failed(&status)),
        };
        match info.as_ref().and_then(from_info) {
            Some(volume) => self.with_mountpoint(volume).await.map(Some),
            None => Ok(None),
        }
    }

    async fn volumes(&self) -> Result<Vec<VolumeInfo>, RuntimeError> {
        let mut stream = self
            .containerd
            .retry(|c| async move {
                c.snapshots()
                    .list(ListSnapshotsRequest {
                        snapshotter: SNAPSHOTTER.to_owned(),
                        filters: Vec::new(),
                    })
                    .await
            })
            .await
            .map_err(|status| failed(&status))?
            .into_inner();
        let mut found = Vec::new();
        while let Some(page) = stream.message().await.map_err(|status| failed(&status))? {
            found.extend(page.info.iter().filter_map(from_info));
        }
        let mut volumes = Vec::with_capacity(found.len());
        for volume in found {
            match self.with_mountpoint(volume).await {
                Ok(volume) => volumes.push(volume),
                // Removed meanwhile.
                Err(RuntimeError::NotFound(_)) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(volumes)
    }

    async fn remove_volume(&self, name: &str) -> Result<(), RuntimeError> {
        self.containerd
            .snapshots()
            .remove(RemoveSnapshotRequest {
                snapshotter: SNAPSHOTTER.to_owned(),
                key: key(name),
            })
            .await
            .map(drop)
            .map_err(|status| convert(&status))
    }

    async fn copy_up(&self, id: &str, path: &str, target: &str) -> Result<bool, RuntimeError> {
        let mounts = self.mounts(id).await?;
        self.guest
            .copy_up(mounts, path.to_owned(), target.to_owned())
            .await
            .map_err(RuntimeError::Failed)
    }

    async fn mount_subpaths(
        &self,
        id: &str,
        mounts: Vec<SubpathMount>,
    ) -> Result<(), SubpathError> {
        let mounts = mounts
            .into_iter()
            .map(|mount| hafen_guest_api::v1::SubpathMount {
                index: mount.index,
                base: mount.base,
                subpath: mount.subpath,
            })
            .collect();
        self.guest.mount_subpaths(id.to_owned(), mounts).await
    }

    async fn unmount_subpaths(&self, id: &str) -> Result<(), RuntimeError> {
        self.guest
            .unmount_subpaths(id.to_owned())
            .await
            .map_err(RuntimeError::Failed)
    }

    async fn unmount_all_subpaths(&self) -> Result<(), RuntimeError> {
        self.guest
            .unmount_all_subpaths()
            .await
            .map_err(RuntimeError::Failed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volumes_round_trip_through_snapshot_labels() {
        let volume = NewVolume {
            name: "data".to_owned(),
            driver: "local".to_owned(),
            options: BTreeMap::from([("type".to_owned(), "tmpfs".to_owned())]),
            labels: BTreeMap::from([("app".to_owned(), "web".to_owned())]),
        };
        let info = Info {
            name: "hafen-volume/data".to_owned(),
            labels: labels(&volume).expect("labels"),
            ..Info::default()
        };
        assert_eq!(info.labels[GC_ROOT_LABEL], "volume");
        let read = from_info(&info).expect("a volume");
        assert_eq!(read.name, "data");
        assert_eq!(read.driver, "local");
        assert_eq!(read.options, volume.options);
        assert_eq!(read.labels, volume.labels);
    }

    #[test]
    fn other_snapshots_are_no_volumes() {
        assert_eq!(from_info(&Info::default()), None);
        let mut info = Info {
            name: "4f2c1a3b".to_owned(),
            ..Info::default()
        };
        info.labels.insert(NAME_LABEL.to_owned(), "data".to_owned());
        assert_eq!(from_info(&info), None, "key and name must match");
    }
}

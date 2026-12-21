//! What the volume endpoints need from the guest: volumes of the `local` driver, stored in the
//! guest, and Docker's copy-up of image content into a new volume.
//!
//! On containerd ([`ContainerdRuntime`](crate::containerd::ContainerdRuntime)) a volume is an
//! `overlayfs` snapshot without a parent: a plain directory under `/var/lib/containerd` that
//! containerd keeps (a `gc.root` label), lists and removes, with the volume's metadata in its
//! labels. Containers bind-mount that directory.

use std::collections::BTreeMap;
use std::future::Future;
use std::time::SystemTime;

use crate::containers::runtime::RuntimeError;

/// Volumes in the guest.
pub trait VolumeRuntime: Send + Sync + 'static {
    /// Creates `volume` unless one with its name exists; returns the volume (an existing one
    /// unchanged).
    fn create_volume(
        &self,
        volume: NewVolume,
    ) -> impl Future<Output = Result<VolumeInfo, RuntimeError>> + Send;

    /// The volume named `name`, if it exists.
    fn volume(
        &self,
        name: &str,
    ) -> impl Future<Output = Result<Option<VolumeInfo>, RuntimeError>> + Send;

    /// Every volume.
    fn volumes(&self) -> impl Future<Output = Result<Vec<VolumeInfo>, RuntimeError>> + Send;

    /// Removes the volume and its content. [`RuntimeError::NotFound`] if there is none.
    fn remove_volume(&self, name: &str) -> impl Future<Output = Result<(), RuntimeError>> + Send;

    /// Copies the content of directory `path` in the root file system of container `id` into the
    /// guest directory `target` if `target` is empty (Docker's copy-up), with ownership, modes
    /// and times; also gives `target` the directory's ownership and mode. Returns whether it
    /// copied: not if `path` is missing or `target` was not empty.
    fn copy_up(
        &self,
        id: &str,
        path: &str,
        target: &str,
    ) -> impl Future<Output = Result<bool, RuntimeError>> + Send;

    /// Mounts the volume subpaths `mounts` of container `id` in the guest, each resolved inside
    /// its volume, at [`subpath_mount_point`](hafen_guest_api::subpath_mount_point) (Moby's
    /// `safepath.Join`): the sources of those mounts in the container's OCI spec. Replaces what
    /// the container had mounted there; nothing stays mounted on an error. A runtime that cannot
    /// do this refuses, so a subpath is never mounted unchecked.
    fn mount_subpaths(
        &self,
        id: &str,
        mounts: Vec<SubpathMount>,
    ) -> impl Future<Output = Result<(), SubpathError>> + Send {
        let _ = (id, mounts);
        std::future::ready(Err(SubpathError::Failed(
            "this runtime cannot mount volume subpaths".to_owned(),
        )))
    }

    /// Unmounts what [`mount_subpaths`](Self::mount_subpaths) mounted for container `id`
    /// (nothing is fine). A started container keeps its own copy of the mounts.
    fn unmount_subpaths(&self, id: &str) -> impl Future<Output = Result<(), RuntimeError>> + Send {
        let _ = id;
        std::future::ready(Ok(()))
    }

    /// Unmounts what [`mount_subpaths`](Self::mount_subpaths) mounted for any container: those
    /// a daemon left behind when it stopped while the VM kept running. Only called while no
    /// create or start of this daemon has subpaths mounted (the volumes' subpath lock).
    fn unmount_all_subpaths(&self) -> impl Future<Output = Result<(), RuntimeError>> + Send {
        std::future::ready(Ok(()))
    }
}

/// A volume subpath to mount for a container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubpathMount {
    /// Names the mount point ([`subpath_mount_point`](hafen_guest_api::subpath_mount_point)).
    pub index: u32,
    /// The volume's directory in the guest.
    pub base: String,
    /// Relative and clean, never `..`.
    pub subpath: String,
}

/// Why volume subpaths could not be mounted.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SubpathError {
    /// The subpath does not exist (Moby's `safepath.ErrNotAccessible`, a client error).
    #[error("{0}")]
    NotAccessible(String),
    /// The subpath leads outside its volume (Moby's `safepath.ErrEscapesBase`, a client error).
    #[error("{0}")]
    EscapesBase(String),
    /// The engine failed; the text is shown to the client.
    #[error("{0}")]
    Failed(String),
}

/// A volume to create.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewVolume {
    pub name: String,
    /// Always `local` for now.
    pub driver: String,
    /// The driver's options (`type`, `device`, `o`).
    pub options: BTreeMap<String, String>,
    pub labels: BTreeMap<String, String>,
}

/// A volume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeInfo {
    pub name: String,
    pub driver: String,
    pub options: BTreeMap<String, String>,
    pub labels: BTreeMap<String, String>,
    pub created: SystemTime,
    /// The volume's directory in the guest.
    pub mountpoint: String,
}

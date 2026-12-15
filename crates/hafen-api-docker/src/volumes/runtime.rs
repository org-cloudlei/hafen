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

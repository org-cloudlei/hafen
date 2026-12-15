//! What the container endpoints need from the container runtime in the guest (containerd with
//! youki, ADR-005/006).
//!
//! The operations map one-to-one onto containerd's API, so an implementation stays thin:
//!
//! | Operation | containerd |
//! |---|---|
//! | [`image`](ContainerRuntime::image) | `images.Get` + the image config from the content store |
//! | [`create`](ContainerRuntime::create) | `snapshots.Prepare` (from the image's chain ID) + `containers.Create` |
//! | [`read_files`](ContainerRuntime::read_files) | `snapshots.Mounts` + the guest reads the files (`ReadRootfsFiles`) |
//! | [`start`](ContainerRuntime::start) | the user into the spec (`containers.Update`), `tasks.Create` (rootfs mounts of the snapshot) + `tasks.Start` |
//! | [`kill`](ContainerRuntime::kill) | `tasks.Kill` (the init process only) |
//! | [`wait`](ContainerRuntime::wait) | `tasks.Wait`, then `tasks.Metrics` for the cgroup's OOM kills |
//! | [`delete_task`](ContainerRuntime::delete_task) | `tasks.Delete` |
//! | [`remove`](ContainerRuntime::remove) | `containers.Delete` + `snapshots.Remove` |
//!
//! Docker's semantics (names, state, conflicts, stop timeouts) live above it, in
//! [`Containers`](super::Containers); the runtime keeps no Docker state.

use std::collections::BTreeMap;
use std::future::Future;
use std::time::SystemTime;

use serde::Deserialize;

use super::user::ProcessUser;

/// The container runtime in the guest.
///
/// Every method may be called concurrently for different containers. Errors are reported to the
/// Docker client as they are, so their text should say what failed.
pub trait ContainerRuntime: Send + Sync + 'static {
    /// Looks up a local image by reference (`alpine`, `alpine:3.21`, `docker.io/library/alpine`,
    /// `sha256:…` or an ID prefix, as Docker resolves them). `None` if there is no such image.
    fn image(
        &self,
        reference: &str,
    ) -> impl Future<Output = Result<Option<Image>, RuntimeError>> + Send;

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

    /// Starts the container's init process as `user` and returns its PID (in the guest). Sets
    /// `HOME` to the user's home unless the environment has it. On failure, no task is left
    /// behind, so `start` can be called again.
    fn start(
        &self,
        id: &str,
        user: &ProcessUser,
    ) -> impl Future<Output = Result<u32, RuntimeError>> + Send;

    /// Sends `signal` to the init process. [`RuntimeError::NotFound`] if the container has no
    /// running task.
    fn kill(&self, id: &str, signal: i32) -> impl Future<Output = Result<(), RuntimeError>> + Send;

    /// Waits until the task started last exits; returns at once if it has exited already but was
    /// not deleted yet. Reports whether the kernel's OOM killer killed a process of the
    /// container while it ran.
    fn wait(&self, id: &str) -> impl Future<Output = Result<Exit, RuntimeError>> + Send;

    /// Deletes the exited task, so the container can be started again.
    fn delete_task(&self, id: &str) -> impl Future<Output = Result<(), RuntimeError>> + Send;

    /// Removes the container and its root file system. Only called without a task.
    fn remove(&self, id: &str) -> impl Future<Output = Result<(), RuntimeError>> + Send;
}

/// A local image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    /// Image ID: the digest of its config (`sha256:…`).
    pub id: String,
    /// The image's config (the `config` object of the OCI image config).
    pub config: ImageConfig,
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

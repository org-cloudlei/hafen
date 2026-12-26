//! Docker images on containerd: [`ContainerdImages`] implements the Docker API's
//! [`ImageStore`] with containerd's image, content and transfer services in the guest (namespace
//! `moby`). Lookups resolve images as the container endpoints do ([`super::image`]).
//!
//! - **Names:** containerd stores every name of an image as its own record, under the full
//!   reference (`docker.io/library/alpine:latest`), pointing at the pulled index or manifest.
//!   Images loaded without a name are stored as `moby-dangling@<digest>`, as Docker does with
//!   the containerd image store.
//! - **Id:** the digest of the record's target (its index or manifest), as Docker reports it with
//!   the containerd image store; containers report the same id.
//! - **Pull:** containerd's transfer service resolves, downloads (several layers in parallel,
//!   containerd's `max_concurrent_downloads`), verifies and unpacks into the overlayfs
//!   snapshotter. Progress and credentials travel on streams of the streaming service.
//! - **Size:** as Docker reports it with the containerd image store: a listed image's `Size` is
//!   its content (manifest, configuration, compressed layers) plus its unpacked size (the usage
//!   of its snapshots in the snapshotter); `docker inspect` reports the content only.
//! - **Save:** the archive is written from the content store ([`save`]).
//! - **Import:** a root file system tarball becomes a one-layer image, digested and unpacked by
//!   containerd ([`import`]).
//! - **Commit:** a container's snapshot is diffed against its parent by containerd's differ,
//!   and the layer is unpacked onto the parent's snapshot ([`commit`]).
//! - **Login:** credentials are checked by containerd's registry client in the guest ([`login`]).
//! - **Pull of all tags** (`docker pull --all-tags`): the tags are listed with the registry
//!   client of [`crate::registry`] (containerd has no call for it), then each one is pulled as
//!   above ([`all_tags`]).

mod all_tags;
mod commit;
mod history;
mod import;
mod load;
mod login;
mod manifests;
mod oci;
#[cfg(fuzzing)]
pub(crate) use self::load::fuzz_partial;
#[cfg(fuzzing)]
pub(crate) use self::oci::fuzz as fuzz_oci;
mod pull;
mod save;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};

use crate::images::list::{Bounds, Candidate, UnixNanos};
use crate::images::types::{GraphDriver, ImageMetadata, RootFs};
use crate::images::{
    Archive, CommitRequest, DeleteItem, HistoryItem, ImageError, ImageInspect, ImageStore,
    ImageSummary, ImportRequest, InspectOptions, ListOptions, LoginRequest, ManifestImageData,
    ManifestSize, ManifestSummary, OciDescriptor, OciPlatform, Platform, PullRequest, PullStream,
    Reference, SaveRequest, SaveStream, UnpackedSize,
};
use crate::registry::Dialer;
use hafen_containerd::Containerd;
use hafen_containerd::services::containers::v1::ListContainersRequest;
use hafen_containerd::services::images::v1::{
    CreateImageRequest, DeleteImageRequest, Image, ListImagesRequest, UpdateImageRequest,
};
use hafen_containerd::services::snapshots::v1::{StatSnapshotRequest, UsageRequest};
use hafen_containerd::services::tasks::v1::ListTasksRequest;
use hafen_containerd::v1::types::Status as TaskStatus;
use tonic::{Code, Status};

use self::oci::ImageConfig;
pub use super::image::SNAPSHOTTER;
use super::image::{Selection, read_blob, resolve_target, resolve_target_for};

/// Prefix of the names of images without one (`docker load` of an untagged image).
pub(crate) const DANGLING_PREFIX: &str = "moby-dangling@";

/// Media type of a manifest that does not name its own.
const OCI_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";

/// What an image record resolves to on the guest's platform.
#[derive(Debug, Clone)]
pub(crate) struct Resolved {
    /// `sha256:…` of the target (index or manifest): the Docker image id.
    pub(crate) id: String,
    pub(crate) config: ImageConfig,
    /// Content bytes of the platform: manifest, configuration and compressed layers.
    pub(crate) size: i64,
    /// The index's bytes, if the target is one.
    pub(crate) index_size: i64,
    /// Bytes of the unpacked layers in the snapshotter; 0 if not unpacked.
    pub(crate) unpacked: i64,
    /// The manifest of the guest's platform, else of the first other platform that is present.
    pub(crate) manifest: oci::Descriptor,
}

/// One image record with what it resolves to.
#[derive(Debug, Clone)]
pub(crate) struct Entry {
    pub(crate) image: Image,
    pub(crate) resolved: Arc<Resolved>,
}

impl Entry {
    fn name(&self) -> &str {
        &self.image.name
    }

    /// Digest of the record's target (index or manifest).
    fn target_digest(&self) -> &str {
        self.image
            .target
            .as_ref()
            .map_or("", |target| target.digest.as_str())
    }
}

/// The image store, shared by all API requests. Cheap to clone.
#[derive(Debug, Clone)]
pub struct ContainerdImages {
    containerd: Containerd,
    /// Resolved images by target digest; content is immutable, so entries never go stale. Pruned
    /// to the current images on every listing.
    cache: Arc<Mutex<HashMap<String, Arc<Resolved>>>>,
    /// Registries reached over plain HTTP (`--insecure-registry`).
    insecure_registries: Arc<[String]>,
    /// Connections to registries for calls containerd has no API for; `None`: not available.
    registry: Option<RegistryDialer>,
}

/// The [`Dialer`] of a [`ContainerdImages`].
#[derive(Clone)]
struct RegistryDialer(Arc<dyn Dialer>);

impl std::fmt::Debug for RegistryDialer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RegistryDialer")
    }
}

/// Maps a containerd error to the API's.
pub(crate) fn image_error(status: &Status) -> ImageError {
    let message = status.message().to_owned();
    match status.code() {
        Code::NotFound => ImageError::NotFound(message),
        Code::AlreadyExists | Code::FailedPrecondition => ImageError::Conflict(message),
        Code::InvalidArgument => ImageError::InvalidArgument(message),
        Code::Unauthenticated | Code::PermissionDenied => ImageError::Unauthorized(message),
        _ if hafen_containerd::is_connection_error(status) => ImageError::Internal(format!(
            "cannot reach containerd in the Hafen VM: {message}"
        )),
        _ => ImageError::Internal(message),
    }
}

/// The containerd platform of an API platform.
fn platform_proto(platform: &Platform) -> hafen_containerd::types::Platform {
    hafen_containerd::types::Platform {
        os: platform.os.clone(),
        architecture: platform.architecture.clone(),
        variant: platform.variant.clone(),
        ..Default::default()
    }
}

/// The familiar names of `names` as Docker lists them: tags and repository digests.
fn repo_names<'a>(
    names: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> (Vec<String>, Vec<String>) {
    let mut tags = Vec::new();
    let mut digests = Vec::new();
    for (name, target) in names {
        if name.starts_with(DANGLING_PREFIX) {
            continue;
        }
        let Ok(reference) = Reference::parse(name) else {
            continue;
        };
        if reference.tag().is_some() {
            tags.push(
                reference
                    .with_tag(reference.tag().unwrap_or_default())
                    .familiar(),
            );
        }
        let digest = reference.digest().unwrap_or(target);
        if !digest.is_empty() {
            digests.push(reference.with_digest(digest).familiar());
        }
    }
    tags.sort();
    tags.dedup();
    digests.sort();
    digests.dedup();
    (tags, digests)
}

/// The summary of the manifest an image resolved to.
fn manifest_summary(resolved: &Resolved) -> ManifestSummary {
    let config = &resolved.config;
    let platform = OciPlatform {
        architecture: config.architecture.clone(),
        os: config.os.clone(),
        variant: config.variant.clone(),
    };
    ManifestSummary {
        id: resolved.manifest.digest.clone(),
        descriptor: OciDescriptor {
            media_type: resolved.manifest.media_type.clone(),
            digest: resolved.manifest.digest.clone(),
            size: resolved.manifest.size,
            platform: Some(platform.clone()),
        },
        available: true,
        size: ManifestSize {
            total: resolved.size + resolved.unpacked,
            content: resolved.size,
        },
        kind: "image".to_owned(),
        attestation_data: None,
        image_data: Some(ManifestImageData {
            platform,
            containers: Vec::new(),
            size: UnpackedSize {
                unpacked: resolved.unpacked,
            },
        }),
    }
}

/// The records `options` select (Moby filters record by record, so an image is listed with the
/// names of its matching records only).
fn select(entries: Vec<Entry>, options: &ListOptions, bounds: &Bounds) -> Vec<Entry> {
    entries
        .into_iter()
        .filter(|entry| {
            let labels = entry.resolved.config.labels();
            let candidate = Candidate {
                name: entry.name(),
                dangling: entry.name().starts_with(DANGLING_PREFIX),
                record_created: entry
                    .image
                    .created_at
                    .as_ref()
                    .map(|t| i128::from(t.seconds) * 1_000_000_000 + i128::from(t.nanos)),
                image_created: oci::unix_nanos(&entry.resolved.config.created),
                labels: &labels,
            };
            options.matches(&candidate, bounds)
        })
        .collect()
}

/// The named records of `entries` in repository `repository` (`docker.io/library/alpine`).
fn same_repository<'a>(entries: &'a [Entry], repository: &str) -> Vec<&'a Entry> {
    entries
        .iter()
        .filter(|entry| {
            !entry.name().starts_with(DANGLING_PREFIX)
                && Reference::parse(entry.name()).is_ok_and(|r| r.name() == repository)
        })
        .collect()
}

/// The descriptor of a record's target, in the API's shape.
fn target_descriptor(target: &hafen_containerd::types::Descriptor) -> OciDescriptor {
    OciDescriptor {
        media_type: target.media_type.clone(),
        digest: target.digest.clone(),
        size: target.size,
        platform: None,
    }
}

/// The fields of an inspect response that come from the image configuration.
fn apply_config(inspect: &mut ImageInspect, config: &ImageConfig) {
    config.comment().clone_into(&mut inspect.comment);
    inspect.created.clone_from(&config.created);
    inspect.docker_version.clone_from(&config.docker_version);
    inspect.author.clone_from(&config.author);
    inspect.config = config
        .config
        .clone()
        .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new()));
    inspect.architecture.clone_from(&config.architecture);
    inspect.variant.clone_from(&config.variant);
    inspect.os.clone_from(&config.os);
    inspect.os_version.clone_from(&config.os_version);
    inspect.root_fs = RootFs {
        kind: if config.rootfs.kind.is_empty() {
            "layers".to_owned()
        } else {
            config.rootfs.kind.clone()
        },
        layers: config.rootfs.diff_ids.clone(),
    };
}

/// The unpacked size of a reached manifest: the guest's is unpacked, others are not.
fn unpacked_of(resolved: &Resolved, reached: &manifests::Reached) -> i64 {
    if reached.digest == resolved.manifest.digest {
        resolved.unpacked
    } else {
        0
    }
}

/// Docker's short id: 12 hex digits.
fn short_id(id: &str) -> &str {
    let hex = id.strip_prefix("sha256:").unwrap_or(id);
    &hex[..hex.len().min(12)]
}

/// Whether a containerd container uses the image with ID `id` and the record names `names`.
#[derive(Debug, PartialEq, Eq)]
enum Claim {
    Yes,
    No,
    /// Unknown from the record: only if the image it names is gone and its root file system is
    /// a snapshot on this image's layers.
    BySnapshot,
}

/// Created by this version, the container carries the image ID, which decides as in Moby
/// (the name may have moved to another image since). Older containers have only the name.
fn claim(labels: &HashMap<String, String>, image: &str, id: &str, names: &HashSet<&str>) -> Claim {
    match labels.get(super::image::IMAGE_ID_LABEL) {
        Some(label) if label == id => Claim::Yes,
        Some(_) => Claim::No,
        None if names.contains(image) => Claim::Yes,
        None => Claim::BySnapshot,
    }
}

/// A container of an image that is being removed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct User {
    id: String,
    running: bool,
}

/// What `DELETE /images/{name}` does with the image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    /// The names go; the image goes with them if they were its last.
    Remove,
    /// The names go and the image stays as a dangling one, for the container that uses it.
    Orphan,
}

/// A removal as Moby's `ImageDelete` judges it.
#[derive(Debug, Clone, Copy)]
struct Removal<'a> {
    /// The reference as the client gave it.
    name: &'a str,
    id: &'a str,
    /// Found by ID: every name of the image goes.
    by_id: bool,
    force: bool,
    /// The names to remove are all the image has.
    last: bool,
    /// How many names the image has.
    records: usize,
}

impl Removal<'_> {
    /// Moby's conflicts, in its order. By ID (`checkImageDeleteConflict`): a running container
    /// (never forced), then a stopped one, then several names. By name: a container of the
    /// image refuses the removal of its last name; forced, the name goes and the image stays.
    fn decide(&self, users: &[User]) -> Result<Outcome, ImageError> {
        let short = short_id(self.id);
        let conflict = |message: String| Err(ImageError::Conflict(message));
        let container = |user: &User| user.id[..user.id.len().min(12)].to_owned();
        if self.by_id {
            if let Some(user) = users.iter().find(|user| user.running) {
                return conflict(format!(
                    "conflict: unable to delete {short} (cannot be forced) - image is being used by running container {}",
                    container(user)
                ));
            }
            if !self.force {
                if let Some(user) = users.first() {
                    return conflict(format!(
                        "conflict: unable to delete {short} (must be forced) - image is being used by stopped container {}",
                        container(user)
                    ));
                }
                if self.records > 1 {
                    return conflict(format!(
                        "conflict: unable to delete {short} (must be forced) - image is referenced in multiple repositories"
                    ));
                }
            }
            return Ok(Outcome::Remove);
        }
        match users.first() {
            Some(user) if self.last && !self.force => conflict(format!(
                "conflict: unable to remove repository reference \"{}\" (must force) - container {} is using its referenced image {short}",
                self.name,
                container(user)
            )),
            Some(_) if self.last => Ok(Outcome::Orphan),
            _ => Ok(Outcome::Remove),
        }
    }
}

/// The record that keeps the image of `record` once its last name is gone: Moby's
/// `moby-dangling@<digest>`, with the labels but the name ones.
fn dangling_of(record: &Image) -> Image {
    let digest = record
        .target
        .as_ref()
        .map_or("", |target| target.digest.as_str());
    Image {
        name: format!("{DANGLING_PREFIX}{digest}"),
        labels: record
            .labels
            .iter()
            .filter(|(key, _)| {
                !matches!(
                    key.as_str(),
                    "io.containerd.image.name" | "org.opencontainers.image.ref.name"
                )
            })
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
        target: record.target.clone(),
        created_at: None,
        updated_at: None,
    }
}

/// The dangling record to create before `old`'s name moves to `new`'s target: none if the
/// target stays the same or the image has another record among `records`.
fn replaced(old: &Image, new: &Image, records: &[Image]) -> Option<Image> {
    let digest = |image: &Image| image.target.as_ref().map(|target| target.digest.clone());
    let target = digest(old)?;
    if digest(new).as_ref() == Some(&target) {
        return None;
    }
    let others = records
        .iter()
        .any(|record| record.name != old.name && digest(record).as_ref() == Some(&target));
    (!others).then(|| dangling_of(old))
}

impl ContainerdImages {
    /// The images in `containerd`; pulls from `insecure_registries` (`host:port`) use HTTP.
    #[must_use]
    pub fn new(containerd: Containerd, insecure_registries: Vec<String>) -> Self {
        Self {
            containerd,
            cache: Arc::default(),
            insecure_registries: insecure_registries.into(),
            registry: None,
        }
    }

    /// Lets the store talk to registries itself over `dialer`'s connections (`docker pull
    /// --all-tags` lists tags with it). Without it, those requests fail.
    #[must_use]
    pub fn with_registry(mut self, dialer: impl Dialer) -> Self {
        self.registry = Some(RegistryDialer(Arc::new(dialer)));
        self
    }

    /// Resolves a record to the configuration of the guest's platform, and sums its content.
    async fn resolve(&self, image: &Image) -> Result<Arc<Resolved>, Status> {
        let target = image
            .target
            .as_ref()
            .ok_or_else(|| Status::data_loss(format!("image {} has no target", image.name)))?;
        if let Some(resolved) = self
            .cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&target.digest)
        {
            return Ok(Arc::clone(resolved));
        }
        // As Moby's `getBestPresentImageManifest`: the guest's platform, else the first other
        // one whose content is here (an image pulled or built for another platform is still
        // listed and can be inspected).
        let found = resolve_target_for(
            &self.containerd,
            image.name.clone(),
            image.clone(),
            Selection::HostOrPresent,
        )
        .await?;
        let blob = read_blob(&self.containerd, &found.manifest_digest).await?;
        let manifest: oci::Manifest = serde_json::from_slice(&blob).map_err(|error| {
            Status::data_loss(format!(
                "invalid manifest {}: {error}",
                found.manifest_digest
            ))
        })?;
        // A size that cannot be read is reported as 0 rather than hiding the image.
        let unpacked = match found.snapshot(&self.containerd).await {
            Ok(Some(top)) => self.unpacked_size(top).await.unwrap_or_else(|status| {
                tracing::debug!(image = image.name, %status, "no unpacked size");
                None
            }),
            Ok(None) => None,
            Err(status) => {
                tracing::debug!(image = image.name, %status, "no unpacked size");
                None
            }
        };
        let config: ImageConfig = serde_json::from_value(found.config).map_err(|error| {
            Status::data_loss(format!(
                "invalid image config {}: {error}",
                found.config_digest
            ))
        })?;
        let manifest_size = i64::try_from(blob.len()).unwrap_or(i64::MAX);
        let size = manifest.content_size(manifest_size);
        let media_type = if manifest.media_type.is_empty() {
            OCI_MANIFEST.to_owned()
        } else {
            manifest.media_type
        };
        let index_size = if target.digest == found.manifest_digest {
            0
        } else {
            target.size
        };
        let resolved = Arc::new(Resolved {
            id: target.digest.clone(),
            config,
            size,
            index_size,
            unpacked: unpacked.unwrap_or(0),
            manifest: oci::Descriptor {
                media_type,
                digest: found.manifest_digest,
                size: manifest_size,
            },
        });
        // Not unpacked (yet): the size changes once it is, so it is looked up again.
        if unpacked.is_some() {
            self.cache
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(target.digest.clone(), Arc::clone(&resolved));
        }
        Ok(resolved)
    }

    /// The disk usage of a snapshot and its parents: the unpacked size of the image whose top
    /// layer it is, as Docker computes it. `None` if a snapshot of the chain is missing.
    async fn unpacked_size(&self, top: String) -> Result<Option<i64>, Status> {
        let mut key = top;
        let mut total: i64 = 0;
        // A chain is as long as the image has layers; more than this is a cycle.
        for _ in 0..1024 {
            let usage = self
                .containerd
                .retry(|c| {
                    let key = key.clone();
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
            let usage = match usage {
                Ok(usage) => usage.into_inner(),
                Err(status) if status.code() == Code::NotFound => return Ok(None),
                Err(status) => return Err(status),
            };
            total = total.saturating_add(usage.size);
            let parent = self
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
                .await?
                .into_inner()
                .info
                .map_or_else(String::new, |info| info.parent);
            if parent.is_empty() {
                return Ok(Some(total));
            }
            key = parent;
        }
        Err(Status::data_loss("snapshot chain too long"))
    }

    /// Every image record that resolves, in containerd's order.
    pub(crate) async fn entries(&self) -> Result<Vec<Entry>, Status> {
        let images = self
            .containerd
            .retry(|containerd| async move {
                containerd
                    .images()
                    .list(ListImagesRequest::default())
                    .await
                    .map(|r| r.into_inner().images)
            })
            .await?;
        let mut entries = Vec::with_capacity(images.len());
        for image in images {
            match self.resolve(&image).await {
                Ok(resolved) => entries.push(Entry { image, resolved }),
                // E.g. a pull that is still running, or content removed underneath.
                Err(status) => tracing::debug!(image = image.name, %status, "image skipped"),
            }
        }
        let live: std::collections::HashSet<&str> =
            entries.iter().map(Entry::target_digest).collect();
        self.cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|digest, _| live.contains(digest.as_str()));
        Ok(entries)
    }

    /// The record named `name` (a full reference), if any.
    async fn get(&self, name: &str) -> Result<Option<Image>, Status> {
        super::image::get(&self.containerd, name).await
    }

    /// Inspecting or tagging reads the content. Saving and deleting operate on names and
    /// must never silently pick another tag just because it has the same digest.
    async fn source(&self, name: &str) -> Result<Vec<Entry>, ImageError> {
        if !name.contains('@') {
            return self.find(name).await.map(|(found, _)| found);
        }
        let image = super::image::named_image(&self.containerd, name)
            .await
            .map_err(|s| image_error(&s))?
            .ok_or_else(|| ImageError::no_such_image(name))?;
        let resolved = self.resolve(&image).await.map_err(|s| image_error(&s))?;
        Ok(vec![Entry { image, resolved }])
    }

    /// The image `name` refers to, as Docker looks it up: a reference (tag `latest` if none), a
    /// full id (`sha256:…`) or an unambiguous id prefix. Returns every record of the image when
    /// found by id, only the named record otherwise, and whether it was found by id.
    pub(crate) async fn find(&self, name: &str) -> Result<(Vec<Entry>, bool), ImageError> {
        let by_id = |entries: Vec<Entry>, prefix: &str| {
            let matching: Vec<Entry> = entries
                .into_iter()
                .filter(|e| {
                    e.resolved
                        .id
                        .strip_prefix("sha256:")
                        .is_some_and(|hex| hex.starts_with(prefix))
                })
                .collect();
            let ids: std::collections::HashSet<&str> =
                matching.iter().map(|e| e.resolved.id.as_str()).collect();
            match ids.len() {
                1 => Ok(matching),
                0 => Err(ImageError::no_such_image(name)),
                _ => Err(ImageError::NotFound(format!(
                    "No such image: {name} (the id prefix is ambiguous)"
                ))),
            }
        };
        if let Some(hex) = name.strip_prefix("sha256:") {
            let entries = self.entries().await.map_err(|s| image_error(&s))?;
            return by_id(entries, hex).map(|e| (e, true));
        }
        if let Ok(reference) = Reference::parse(name) {
            let full = reference.with_default_tag().to_string();
            if let Some(image) = self.get(&full).await.map_err(|s| image_error(&s))? {
                let resolved = self.resolve(&image).await.map_err(|s| image_error(&s))?;
                return Ok((vec![Entry { image, resolved }], false));
            }
        }
        if !name.is_empty() && name.len() <= 64 && name.bytes().all(|b| b.is_ascii_hexdigit()) {
            let entries = self.entries().await.map_err(|s| image_error(&s))?;
            return by_id(entries, &name.to_ascii_lowercase()).map(|e| (e, true));
        }
        Err(ImageError::no_such_image(name))
    }

    /// Ids of containers created from the image `entries` are the names of: by name, or (if no
    /// image of the name they were created from is left) by their root file system, a snapshot
    /// on the image's unpacked layers.
    async fn containers_using(&self, entries: &[Entry]) -> Result<Vec<String>, Status> {
        let containers = self
            .containerd
            .containers()
            .list(ListContainersRequest::default())
            .await?
            .into_inner()
            .containers;
        if containers.is_empty() {
            return Ok(Vec::new());
        }
        let names: HashSet<&str> = entries.iter().map(Entry::name).collect();
        let mut users = Vec::new();
        let mut chain = None;
        for container in containers {
            match claim(
                &container.labels,
                &container.image,
                &entries[0].resolved.id,
                &names,
            ) {
                Claim::Yes => {
                    users.push(container.id);
                    continue;
                }
                Claim::No => continue,
                Claim::BySnapshot => {}
            }
            // A container of another image that still exists uses that one, even if its
            // layers are the same (an image built with only metadata changes).
            if container.snapshot_key.is_empty() || self.get(&container.image).await?.is_some() {
                continue;
            }
            if chain.is_none() {
                let entry = &entries[0];
                let found = resolve_target(
                    &self.containerd,
                    entry.name().to_owned(),
                    entry.image.clone(),
                )
                .await?;
                chain = Some(found.snapshot(&self.containerd).await?);
            }
            let Some(Some(chain)) = &chain else {
                // Not unpacked: no container can run on it.
                break;
            };
            let parent = self
                .containerd
                .snapshots()
                .stat(StatSnapshotRequest {
                    snapshotter: container.snapshotter.clone(),
                    key: container.snapshot_key.clone(),
                })
                .await
                .ok()
                .and_then(|r| r.into_inner().info)
                .map(|info| info.parent);
            if parent.as_ref() == Some(chain) {
                users.push(container.id);
            }
        }
        Ok(users)
    }

    async fn delete(&self, name: &str, sync: bool) -> Result<(), Status> {
        self.containerd
            .images()
            .delete(DeleteImageRequest {
                name: name.to_owned(),
                sync,
                target: None,
            })
            .await
            .map(drop)
    }

    /// The summary of every image id, from `entries`.
    fn summaries(entries: &[Entry]) -> Vec<ImageSummary> {
        let mut by_id: BTreeMap<&str, Vec<&Entry>> = BTreeMap::new();
        for entry in entries {
            by_id.entry(&entry.resolved.id).or_default().push(entry);
        }
        let mut summaries: Vec<ImageSummary> = by_id
            .into_iter()
            .map(|(id, entries)| {
                let resolved = &entries[0].resolved;
                let (repo_tags, repo_digests) =
                    repo_names(entries.iter().map(|e| (e.name(), e.target_digest())));
                ImageSummary {
                    id: id.to_owned(),
                    parent_id: String::new(),
                    repo_tags,
                    repo_digests,
                    created: oci::unix_seconds(&resolved.config.created).unwrap_or_default(),
                    size: resolved.size + resolved.unpacked,
                    shared_size: -1,
                    labels: resolved.config.labels(),
                    containers: -1,
                    descriptor: entries[0].image.target.as_ref().map(target_descriptor),
                    manifests: Some(vec![manifest_summary(resolved)]),
                }
            })
            .collect();
        // Newest first, as Docker lists them.
        summaries.sort_by(|a, b| b.created.cmp(&a.created).then_with(|| a.id.cmp(&b.id)));
        summaries
    }

    fn inspect_entries(entries: &[Entry]) -> ImageInspect {
        let resolved = &entries[0].resolved;
        let (repo_tags, repo_digests) =
            repo_names(entries.iter().map(|e| (e.name(), e.target_digest())));
        let mut inspect = ImageInspect {
            id: resolved.id.clone(),
            repo_tags,
            repo_digests,
            descriptor: entries[0].image.target.as_ref().map(target_descriptor),
            manifests: None,
            parent: String::new(),
            comment: String::new(),
            created: String::new(),
            docker_version: String::new(),
            author: String::new(),
            config: serde_json::Value::Object(serde_json::Map::new()),
            architecture: String::new(),
            variant: String::new(),
            os: String::new(),
            os_version: String::new(),
            size: resolved.size + resolved.index_size,
            graph_driver: GraphDriver {
                name: SNAPSHOTTER.to_owned(),
                data: BTreeMap::new(),
            },
            root_fs: RootFs {
                kind: String::new(),
                layers: Vec::new(),
            },
            metadata: ImageMetadata {
                last_tag_time: String::new(),
            },
        };
        apply_config(&mut inspect, &resolved.config);
        inspect
    }

    /// `docker image inspect` with its options: the guest's platform, or the requested one's
    /// manifest (its ID, descriptor, configuration and size, as Moby's inspect reports it), and
    /// every manifest with `manifests`.
    async fn inspect_image(
        &self,
        name: &str,
        options: &InspectOptions,
    ) -> Result<ImageInspect, ImageError> {
        let found = self.source(name).await?;
        let all = self.same_id(&found[0].resolved.id).await?;
        let mut inspect = Self::inspect_entries(if all.is_empty() { &found } else { &all });
        if !options.manifests && options.platform.is_none() {
            return Ok(inspect);
        }
        let record = &found[0];
        let target = record
            .image
            .target
            .as_ref()
            .ok_or_else(|| ImageError::Internal(format!("image {name} has no target")))?;
        let reached = manifests::walk(&self.containerd, target).await?;
        if let Some(platform) = &options.platform {
            let chosen = manifests::choose(&reached, platform).ok_or_else(|| {
                ImageError::NotFound(format!(
                    "image with reference {name} was found but does not provide the specified platform ({})",
                    platform.format()
                ))
            })?;
            inspect.id.clone_from(&chosen.digest);
            inspect.descriptor = Some(chosen.descriptor());
            inspect.size = chosen.content_size;
            if let Some(config) = &chosen.config {
                apply_config(&mut inspect, config);
            }
        }
        if options.manifests {
            inspect.manifests = Some(
                reached
                    .iter()
                    .map(|r| manifests::summary(r, unpacked_of(&record.resolved, r)))
                    .collect(),
            );
        }
        Ok(inspect)
    }

    /// When the images `names` refer to were created (`before`, `since`): an unknown name fails
    /// as in Moby, an image without a creation time is left out.
    async fn created_of(&self, names: &[String]) -> Result<Vec<UnixNanos>, ImageError> {
        let mut created = Vec::with_capacity(names.len());
        for name in names {
            let found = self.source(name).await?;
            created.extend(oci::unix_nanos(&found[0].resolved.config.created));
        }
        Ok(created)
    }

    /// Every record with the same image id as `entry`.
    async fn same_id(&self, id: &str) -> Result<Vec<Entry>, ImageError> {
        Ok(self
            .entries()
            .await
            .map_err(|s| image_error(&s))?
            .into_iter()
            .filter(|e| e.resolved.id == id)
            .collect())
    }

    async fn remove_image(&self, name: &str, force: bool) -> Result<Vec<DeleteItem>, ImageError> {
        if let Some(removed) = self.remove_by_digest(name, force).await? {
            return Ok(removed);
        }
        let (found, by_id) = self.find(name).await?;
        let id = found[0].resolved.id.clone();
        let all = self.same_id(&id).await?;
        self.remove_records(name, &id, found.iter().collect(), &all, by_id, force)
            .await
    }

    /// `docker rmi repo@sha256:…` without a record of that name, as Moby's `getSameReferences`
    /// resolves it: every record of the repository whose target is the digest. Removes only
    /// those names if the image has others, the image otherwise. `None`: not such a reference.
    async fn remove_by_digest(
        &self,
        name: &str,
        force: bool,
    ) -> Result<Option<Vec<DeleteItem>>, ImageError> {
        let Ok(reference) = Reference::parse(name) else {
            return Ok(None);
        };
        let Some(digest) = reference.digest() else {
            return Ok(None);
        };
        if self
            .get(&reference.to_string())
            .await
            .map_err(|s| image_error(&s))?
            .is_some()
        {
            return Ok(None);
        }
        let all = self.same_id(digest).await?;
        let same = same_repository(&all, &reference.name());
        if same.is_empty() {
            return Err(ImageError::no_such_image(name));
        }
        self.remove_records(name, digest, same, &all, false, force)
            .await
            .map(Some)
    }

    /// Removes `targets`, records of the image `id` whose records are `all`: the image with it
    /// if they are all of them, only those names otherwise.
    async fn remove_records(
        &self,
        name: &str,
        id: &str,
        found: Vec<&Entry>,
        all: &[Entry],
        by_id: bool,
        force: bool,
    ) -> Result<Vec<DeleteItem>, ImageError> {
        // By name: only that record. By id: all of them.
        let targets: Vec<&Entry> = if by_id { all.iter().collect() } else { found };
        let last = targets.len() == all.len();
        let users = if last {
            self.users(all).await.map_err(|s| image_error(&s))?
        } else {
            Vec::new()
        };
        let removal = Removal {
            name,
            id,
            by_id,
            force,
            last,
            records: all.len(),
        };
        if removal.decide(&users)? == Outcome::Orphan {
            // Moby's `softImageDelete`: the container keeps its image, without a name.
            self.keep_dangling(&targets[0].image).await?;
            let mut items = Vec::new();
            for entry in &targets {
                self.delete(entry.name(), false)
                    .await
                    .map_err(|s| image_error(&s))?;
                if let Ok(reference) = Reference::parse(entry.name()) {
                    items.push(DeleteItem::Untagged(reference.familiar()));
                }
            }
            return Ok(items);
        }
        let mut items = Vec::new();
        for (i, entry) in targets.iter().enumerate() {
            // The last deletion collects the content synchronously, so the space is free when
            // the request returns.
            let sync = last && i + 1 == targets.len();
            self.delete(entry.name(), sync)
                .await
                .map_err(|s| image_error(&s))?;
            let (tags, digests) = repo_names([(entry.name(), entry.target_digest())]);
            if last || !tags.is_empty() {
                items.extend(tags.into_iter().map(DeleteItem::Untagged));
            } else if let Ok(reference) = Reference::parse(entry.name()) {
                // A pinned name (`repo@sha256:…`) of an image that keeps others.
                items.push(DeleteItem::Untagged(reference.familiar()));
            }
            if last {
                items.extend(digests.into_iter().map(DeleteItem::Untagged));
            }
        }
        if last {
            items.push(DeleteItem::Deleted(id.to_owned()));
        }
        Ok(items)
    }

    async fn tag_image(&self, source: &str, target: Reference) -> Result<(), ImageError> {
        let found = self.source(source).await?;
        self.put(Image {
            name: target.to_string(),
            labels: HashMap::new(),
            target: found[0].image.target.clone(),
            created_at: None,
            updated_at: None,
        })
        .await
    }

    /// Creates the image record, or points the existing one of that name at the new target.
    async fn put(&self, image: Image) -> Result<(), ImageError> {
        let created = self
            .containerd
            .images()
            .create(CreateImageRequest {
                image: Some(image.clone()),
                source_date_epoch: None,
            })
            .await;
        match created {
            Ok(_) => Ok(()),
            Err(status) if status.code() == Code::AlreadyExists => {
                self.keep_replaced(&image).await?;
                self.containerd
                    .images()
                    .update(UpdateImageRequest {
                        image: Some(image),
                        update_mask: None,
                        source_date_epoch: None,
                    })
                    .await
                    .map(drop)
                    .map_err(|s| image_error(&s))
            }
            Err(status) => Err(image_error(&status)),
        }
    }

    /// Before the record named like `new` moves to `new`'s target: keeps the image it named so
    /// far as a dangling one if this was its last name, as Moby does when a tag, commit or
    /// import takes a name over (`softImageDelete`).
    async fn keep_replaced(&self, new: &Image) -> Result<(), ImageError> {
        let Some(old) = self.get(&new.name).await.map_err(|s| image_error(&s))? else {
            return Ok(());
        };
        let records = self
            .containerd
            .images()
            .list(ListImagesRequest::default())
            .await
            .map_err(|s| image_error(&s))?
            .into_inner()
            .images;
        match replaced(&old, new, &records) {
            Some(dangling) => self.create_dangling(dangling).await,
            None => Ok(()),
        }
    }

    /// Keeps the image of `record` under its dangling name (Moby's `ensureDanglingImage`).
    async fn keep_dangling(&self, record: &Image) -> Result<(), ImageError> {
        self.create_dangling(dangling_of(record)).await
    }

    async fn create_dangling(&self, image: Image) -> Result<(), ImageError> {
        let created = self
            .containerd
            .images()
            .create(CreateImageRequest {
                image: Some(image),
                source_date_epoch: None,
            })
            .await;
        match created {
            Ok(_) => Ok(()),
            Err(status) if status.code() == Code::AlreadyExists => Ok(()),
            Err(status) => Err(image_error(&status)),
        }
    }

    /// The containers of the image `entries` are the names of, with whether they run.
    async fn users(&self, entries: &[Entry]) -> Result<Vec<User>, Status> {
        let ids = self.containers_using(entries).await?;
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let tasks = self
            .containerd
            .tasks()
            .list(ListTasksRequest::default())
            .await?
            .into_inner()
            .tasks;
        // As Moby's `IsRunning`: a paused container runs. A task's ID is its container's.
        let running: HashSet<&str> = tasks
            .iter()
            .filter(|task| {
                [TaskStatus::Running, TaskStatus::Paused, TaskStatus::Pausing]
                    .iter()
                    .any(|status| task.status == *status as i32)
            })
            .map(|task| {
                if task.container_id.is_empty() {
                    task.id.as_str()
                } else {
                    task.container_id.as_str()
                }
            })
            .collect();
        Ok(ids
            .into_iter()
            .map(|id| User {
                running: running.contains(id.as_str()),
                id,
            })
            .collect())
    }
}

impl ImageStore for ContainerdImages {
    fn pull(&self, request: PullRequest) -> PullStream {
        if request.all_tags() {
            all_tags::start(self.clone(), request)
        } else {
            pull::start(self.clone(), request)
        }
    }

    fn load(&self, archive: Archive) -> PullStream {
        load::start(self.clone(), archive)
    }

    fn import(&self, request: ImportRequest) -> PullStream {
        import::start(self.clone(), request)
    }

    async fn commit(&self, request: CommitRequest) -> Result<String, ImageError> {
        commit::start(self, request).await
    }

    async fn list(&self, options: ListOptions) -> Result<Vec<ImageSummary>, ImageError> {
        let entries = self.entries().await.map_err(|s| image_error(&s))?;
        let bounds = Bounds {
            before: self.created_of(&options.before).await?,
            since: self.created_of(&options.since).await?,
        };
        let selected = select(entries, &options, &bounds);
        let mut summaries = Self::summaries(&selected);
        if options.manifests {
            for summary in &mut summaries {
                let Some(entry) = selected.iter().find(|e| e.resolved.id == summary.id) else {
                    continue;
                };
                let Some(target) = entry.image.target.as_ref() else {
                    continue;
                };
                let reached = manifests::walk(&self.containerd, target).await?;
                summary.manifests = Some(
                    reached
                        .iter()
                        .map(|r| manifests::summary(r, unpacked_of(&entry.resolved, r)))
                        .collect(),
                );
            }
        }
        Ok(summaries)
    }

    async fn inspect(
        &self,
        name: &str,
        options: InspectOptions,
    ) -> Result<ImageInspect, ImageError> {
        self.inspect_image(name, &options).await
    }

    async fn remove(&self, name: &str, force: bool) -> Result<Vec<DeleteItem>, ImageError> {
        self.remove_image(name, force).await
    }

    async fn history(
        &self,
        name: &str,
        platform: Option<Platform>,
    ) -> Result<Vec<HistoryItem>, ImageError> {
        self.history_of(name, platform.as_ref()).await
    }

    async fn tag(&self, source: &str, target: Reference) -> Result<(), ImageError> {
        self.tag_image(source, target).await
    }

    async fn save(&self, request: SaveRequest) -> Result<SaveStream, ImageError> {
        save::start(self, request).await
    }

    async fn login(&self, request: LoginRequest) -> Result<(), ImageError> {
        login::check(self, &request).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const D1: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";

    #[test]
    fn containers_are_claimed_by_image_id_first() {
        let names: HashSet<&str> = HashSet::from(["docker.io/library/app:latest"]);
        let labelled = |id: &str| {
            HashMap::from([(
                super::super::image::IMAGE_ID_LABEL.to_owned(),
                id.to_owned(),
            )])
        };
        let none = HashMap::new();
        assert_eq!(
            claim(&labelled(D1), "docker.io/library/other:1", D1, &names),
            Claim::Yes,
            "by id, whatever the name"
        );
        assert_eq!(
            claim(
                &labelled("sha256:old"),
                "docker.io/library/app:latest",
                D1,
                &names
            ),
            Claim::No,
            "the name moved to another image"
        );
        assert_eq!(
            claim(&none, "docker.io/library/app:latest", D1, &names),
            Claim::Yes
        );
        assert_eq!(
            claim(&none, "docker.io/library/gone:1", D1, &names),
            Claim::BySnapshot
        );
    }

    #[test]
    fn familiar_tags_and_digests() {
        let (tags, digests) = repo_names([
            ("docker.io/library/alpine:latest", D1),
            ("docker.io/library/alpine:3", D1),
            (
                "ghcr.io/o/a@sha256:2222222222222222222222222222222222222222222222222222222222222222",
                D1,
            ),
            (
                "moby-dangling@sha256:3333333333333333333333333333333333333333333333333333333333333333",
                D1,
            ),
        ]);
        assert_eq!(tags, ["alpine:3", "alpine:latest"]);
        assert_eq!(
            digests,
            [
                format!("alpine@{D1}"),
                "ghcr.io/o/a@sha256:2222222222222222222222222222222222222222222222222222222222222222".to_owned()
            ]
        );
    }

    fn entry(name: &str, id: &str, created: &str) -> Entry {
        Entry {
            image: Image {
                name: name.to_owned(),
                labels: HashMap::new(),
                target: Some(hafen_containerd::types::Descriptor {
                    media_type: OCI_MANIFEST.to_owned(),
                    digest: id.to_owned(),
                    size: 100,
                    annotations: HashMap::new(),
                }),
                created_at: None,
                updated_at: None,
            },
            resolved: Arc::new(Resolved {
                id: id.to_owned(),
                config: ImageConfig {
                    created: created.to_owned(),
                    ..ImageConfig::default()
                },
                size: 10,
                index_size: 0,
                unpacked: 5,
                manifest: oci::Descriptor::default(),
            }),
        }
    }

    fn list(entries: &[Entry], query: &str) -> Vec<ImageSummary> {
        let options = ListOptions::from_query(
            &crate::query::Query::parse(Some(query)),
            crate::version::MAX_VERSION,
            std::time::SystemTime::now(),
        )
        .expect("valid");
        ContainerdImages::summaries(&select(entries.to_vec(), &options, &Bounds::default()))
    }

    fn removal(by_id: bool, force: bool, last: bool, records: usize) -> Removal<'static> {
        Removal {
            name: "test1:latest",
            id: D1,
            by_id,
            force,
            last,
            records,
        }
    }

    fn user(id: &str, running: bool) -> User {
        User {
            id: id.repeat(64),
            running,
        }
    }

    fn conflict(result: Result<Outcome, ImageError>) -> String {
        match result {
            Err(ImageError::Conflict(message)) => message,
            other => panic!("expected a conflict, got {other:?}"),
        }
    }

    #[test]
    fn a_running_container_refuses_removal_by_id_even_forced() {
        // Moby's `TestRmiContainerImageNotFound` and
        // `TestRmiImageIDForceWithRunningContainersAndMultipleTags`: `docker rmi -f <id>`.
        let users = [user("a", false), user("b", true)];
        for (force, records) in [(true, 1), (true, 2), (false, 2)] {
            assert_eq!(
                conflict(removal(true, force, true, records).decide(&users)),
                "conflict: unable to delete 111111111111 (cannot be forced) - image is being \
                 used by running container bbbbbbbbbbbb"
            );
        }
    }

    #[test]
    fn removal_by_id_checks_stopped_containers_before_names() {
        let stopped = [user("a", false)];
        assert_eq!(
            conflict(removal(true, false, true, 2).decide(&stopped)),
            "conflict: unable to delete 111111111111 (must be forced) - image is being used \
             by stopped container aaaaaaaaaaaa"
        );
        assert_eq!(
            conflict(removal(true, false, true, 2).decide(&[])),
            "conflict: unable to delete 111111111111 (must be forced) - image is referenced \
             in multiple repositories"
        );
        assert_eq!(
            removal(true, true, true, 2)
                .decide(&stopped)
                .expect("forced"),
            Outcome::Remove
        );
        assert_eq!(
            removal(true, false, true, 1).decide(&[]).expect("unused"),
            Outcome::Remove
        );
    }

    #[test]
    fn removal_by_name_orphans_the_image_of_a_container() {
        let users = [user("a", true)];
        // One of several names: it just goes.
        assert_eq!(
            removal(false, false, false, 2).decide(&[]).expect("untag"),
            Outcome::Remove
        );
        // The last name of an image in use: refused, or (forced) only the name goes.
        assert_eq!(
            conflict(removal(false, false, true, 1).decide(&users)),
            "conflict: unable to remove repository reference \"test1:latest\" (must force) - \
             container aaaaaaaaaaaa is using its referenced image 111111111111"
        );
        assert_eq!(
            removal(false, true, true, 1)
                .decide(&users)
                .expect("forced"),
            Outcome::Orphan
        );
        assert_eq!(
            removal(false, false, true, 1).decide(&[]).expect("unused"),
            Outcome::Remove
        );
    }

    #[test]
    fn a_replaced_image_stays_as_dangling_if_the_name_was_its_last() {
        const D2: &str = "sha256:2222222222222222222222222222222222222222222222222222222222222222";
        // Moby's `TestImagesEnsureDanglingImageOnlyListedOnce` and `TestRemoveImageOrphaning`:
        // `docker tag busybox foobox` or a second commit takes the name over.
        let mut old = entry("docker.io/library/foobox:latest", D1, "").image;
        old.labels = HashMap::from([
            ("io.containerd.image.name".to_owned(), old.name.clone()),
            (
                "org.opencontainers.image.ref.name".to_owned(),
                "latest".to_owned(),
            ),
            ("hafen.parent".to_owned(), D2.to_owned()),
        ]);
        let new = entry("docker.io/library/foobox:latest", D2, "").image;
        let busybox = entry("docker.io/library/busybox:latest", D2, "").image;
        let records = [old.clone(), busybox];
        let dangling = replaced(&old, &new, &records).expect("the last name");
        assert_eq!(dangling.name, format!("{DANGLING_PREFIX}{D1}"));
        assert_eq!(dangling.target, old.target);
        assert_eq!(
            dangling.labels,
            HashMap::from([("hafen.parent".to_owned(), D2.to_owned())])
        );
        // The same target again (`docker tag` twice), or another name is left: nothing to keep.
        assert_eq!(replaced(&old, &old, &records), None);
        let other = entry("docker.io/library/other:latest", D1, "").image;
        assert_eq!(replaced(&old, &new, &[old.clone(), other]), None);
        // The dangling image shows up exactly once, and only as dangling.
        let entries = [
            entry(&dangling.name, D1, "2024-01-01T00:00:00Z"),
            entry(
                "docker.io/library/foobox:latest",
                D2,
                "2024-01-01T00:00:00Z",
            ),
        ];
        let listed = list(&entries, "filters=%7B%22dangling%22%3A%5B%22true%22%5D%7D");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, D1);
        let listed = list(&entries, "filters=%7B%22dangling%22%3A%5B%22false%22%5D%7D");
        assert!(listed.iter().all(|summary| summary.id != D1));
    }

    #[test]
    fn lists_only_the_matching_names_of_an_image() {
        const D2: &str = "sha256:2222222222222222222222222222222222222222222222222222222222222222";
        let entries = [
            entry(
                "docker.io/library/busybox:latest",
                D1,
                "2024-01-01T00:00:00Z",
            ),
            entry("docker.io/library/repo:v1", D1, "2024-01-01T00:00:00Z"),
            entry("docker.io/library/repo:v2", D1, "2024-01-01T00:00:00Z"),
            entry("docker.io/library/other:latest", D2, "2025-01-01T00:00:00Z"),
            entry(
                &format!("{DANGLING_PREFIX}{D2}"),
                D2,
                "2025-01-01T00:00:00Z",
            ),
        ];
        let all = list(&entries, "");
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].id, D2, "newest first");
        assert_eq!(all[1].repo_tags, ["busybox:latest", "repo:v1", "repo:v2"]);

        // `docker images -q repo`: one image, with only the repository's tags.
        let repo = list(&entries, "filters=%7B%22reference%22%3A%5B%22repo%22%5D%7D");
        assert_eq!(repo.len(), 1);
        assert_eq!(repo[0].id, D1);
        assert_eq!(repo[0].repo_tags, ["repo:v1", "repo:v2"]);
        assert_eq!(repo[0].repo_digests, [format!("repo@{D1}")]);

        let v1 = list(
            &entries,
            "filters=%7B%22reference%22%3A%5B%22repo%3Av1%22%5D%7D",
        );
        assert_eq!(v1[0].repo_tags, ["repo:v1"]);

        let none = list(
            &entries,
            "filters=%7B%22reference%22%3A%5B%22repo%3Av3%22%5D%7D",
        );
        assert_eq!(none.len(), 0);

        // The dangling record lists the image without names.
        let dangling = list(&entries, "filters=%7B%22dangling%22%3A%5B%22true%22%5D%7D");
        assert_eq!(dangling.len(), 1);
        assert_eq!(dangling[0].id, D2);
        assert!(dangling[0].repo_tags.is_empty() && dangling[0].repo_digests.is_empty());
        let named = list(&entries, "filters=%7B%22dangling%22%3A%5B%22false%22%5D%7D");
        assert_eq!(named.len(), 2);
        assert_eq!(named[0].repo_tags, ["other:latest"]);
    }

    #[test]
    fn a_digest_selects_the_repository_records_of_the_image() {
        let entries = [
            entry("docker.io/library/busybox:latest", D1, ""),
            entry("docker.io/library/test-remove-by-digest:latest", D1, ""),
            entry(
                &format!("docker.io/library/test-remove-by-digest@{D1}"),
                D1,
                "",
            ),
            entry(&format!("{DANGLING_PREFIX}{D1}"), D1, ""),
        ];
        let names = |repository: &str| -> Vec<&str> {
            same_repository(&entries, repository)
                .into_iter()
                .map(Entry::name)
                .collect()
        };
        assert_eq!(
            names("docker.io/library/test-remove-by-digest"),
            [
                "docker.io/library/test-remove-by-digest:latest".to_owned(),
                format!("docker.io/library/test-remove-by-digest@{D1}")
            ]
        );
        assert_eq!(
            names("docker.io/library/busybox"),
            ["docker.io/library/busybox:latest"]
        );
        assert_eq!(names("docker.io/library/other"), [] as [&str; 0]);
    }

    #[test]
    fn short_ids() {
        assert_eq!(short_id(D1), "111111111111");
        assert_eq!(short_id("abc"), "abc");
    }

    #[test]
    fn errors_keep_their_kind() {
        assert!(matches!(
            image_error(&Status::not_found("x")),
            ImageError::NotFound(_)
        ));
        assert!(matches!(
            image_error(&Status::unavailable("down")),
            ImageError::Internal(m) if m.contains("Hafen VM")
        ));
        assert!(matches!(
            image_error(&Status::unauthenticated("no")),
            ImageError::Unauthorized(_)
        ));
    }
}

//! `docker save` from containerd's content store: the archive ([`archive`]) is written here,
//! blob by blob, as Docker's containerd image store writes it. Exporting through containerd's
//! transfer service would name images after their records, so an image saved by id (or loaded
//! without a name, `moby-dangling@…`) would carry that record name into `manifest.json`.
//!
//! Names select images as in Moby's `ExportImage` ([`Selection`]): a digest or an id saves the
//! image without a name, a repository without tag every tagged image of it.
//!
//! Without a platform, an image is saved with its index (if any) and every platform whose
//! content is all in the store, as Moby saves all platforms available locally: the guest's
//! platform after a pull, every built one after a multi-platform build (#52), with their
//! attestations. `manifest.json` names the guest's platform. Content of other platforms is not
//! saved; both `docker load` implementations accept such an index. A requested platform saves
//! only that platform's manifest (with its configuration and layers) as the image, as Moby's
//! `getPushDescriptor` picks it; an image without that platform's content fails.

use std::collections::{BTreeMap, HashMap};

use crate::images::archive::{self, Descriptor, EntryKind, SavedImage};
use crate::images::save::Selection;
use crate::images::{ImageError, Platform, Reference, SaveRequest, SaveStream};
use hafen_containerd::Containerd;
use hafen_containerd::services::content::v1::{InfoRequest, ReadContentRequest};
use serde::Deserialize;
use tokio::sync::mpsc;
use tonic::codegen::Bytes;
use tonic::{Code, Status};

use super::{ContainerdImages, DANGLING_PREFIX, Entry, image_error, oci, read_blob};

/// Chunks buffered ahead of a slow client.
const BUFFER: usize = 16;

/// Indexes nested deeper than this are not followed (as in [`super::super::image`]).
const MAX_INDEX_DEPTH: usize = 3;

/// The annotation that marks a manifest as an attestation (`BuildKit`'s provenance, SBOM).
const REFERENCE_TYPE: &str = "vnd.docker.reference.type";
const ATTESTATION: &str = "attestation-manifest";

/// The images, then their blobs (by digest, each once) with their sizes in the store.
type Plan = (Vec<SavedImage>, BTreeMap<String, u64>);

/// Checks that every image and all its content exist, then starts streaming the archive.
pub(super) async fn start(
    images: &ContainerdImages,
    request: SaveRequest,
) -> Result<SaveStream, ImageError> {
    let (saved, blobs) = plan(images, &request).await?;
    let containerd = images.containerd.clone();
    let (sender, receiver) = mpsc::channel(BUFFER);
    tokio::spawn(async move {
        let count = saved.len();
        match write(&containerd, &saved, &blobs, &sender).await {
            Ok(true) => tracing::info!(images = count, blobs = blobs.len(), "saved"),
            Ok(false) => tracing::info!("save cancelled: the client went away"),
            Err(error) => {
                let _ = sender.send(Err(error)).await;
            }
        }
    });
    Ok(receiver)
}

/// The records `name` selects, each with the name to save it under (`None`: without one).
async fn select(
    images: &ContainerdImages,
    name: &str,
) -> Result<Vec<(Entry, Option<String>)>, ImageError> {
    // A digested reference names one record of that repository with that target.
    let lookup = if name.contains('@') {
        images.source(name).await.map(|found| (found, false))
    } else {
        images.find(name).await
    };
    let found_by_id = match &lookup {
        Ok((_, by_id)) => Some(*by_id),
        Err(ImageError::NotFound(_)) => None,
        Err(error) => return Err(error.clone()),
    };
    match Selection::of(name, found_by_id) {
        Selection::Repository => repository(images, name).await,
        Selection::Unnamed => {
            let (found, _) = lookup?;
            Ok(found
                .into_iter()
                .take(1)
                .map(|entry| (entry, None))
                .collect())
        }
        Selection::Named => {
            let (found, _) = lookup?;
            Ok(found
                .into_iter()
                .take(1)
                .map(|entry| {
                    let record = entry.image.name.clone();
                    let name = (!record.starts_with(DANGLING_PREFIX)).then_some(record);
                    (entry, name)
                })
                .collect())
        }
    }
}

/// Every record of the repository `name` with a tag (Moby's `getAllImagesWithRepository`), in
/// the store's order.
async fn repository(
    images: &ContainerdImages,
    name: &str,
) -> Result<Vec<(Entry, Option<String>)>, ImageError> {
    let repository = Reference::parse(name)?.name();
    let tagged: Vec<(Entry, Option<String>)> = images
        .entries()
        .await
        .map_err(|s| image_error(&s))?
        .into_iter()
        .filter(|entry| in_repository(&entry.image.name, &repository))
        .map(|entry| {
            let name = entry.image.name.clone();
            (entry, Some(name))
        })
        .collect();
    if tagged.is_empty() {
        return Err(ImageError::no_such_image(name));
    }
    Ok(tagged)
}

/// Whether the record `record` is a tag (not a digest) of `repository` (a full name).
fn in_repository(record: &str, repository: &str) -> bool {
    !record.starts_with(DANGLING_PREFIX)
        && Reference::parse(record).is_ok_and(|reference| {
            reference.tag().is_some()
                && reference.digest().is_none()
                && reference.name() == repository
        })
}

/// Which images and blobs the archive holds.
async fn plan(images: &ContainerdImages, request: &SaveRequest) -> Result<Plan, ImageError> {
    // Images by target digest, so two names of one image become one entry with both names.
    let mut saved: Vec<SavedImage> = Vec::new();
    let mut positions: HashMap<String, usize> = HashMap::new();
    let mut blobs = BTreeMap::new();
    for name in &request.names {
        for (entry, new_name) in select(images, name).await? {
            let record = entry
                .image
                .target
                .as_ref()
                .ok_or_else(|| ImageError::Internal(format!("image {name} has no target")))?;
            let (target, manifest) = match &request.platform {
                None => (
                    Descriptor {
                        media_type: record.media_type.clone(),
                        digest: record.digest.clone(),
                        size: record.size,
                        platform: None,
                    },
                    entry.resolved.manifest.digest.clone(),
                ),
                Some(platform) => {
                    let target = platform_target(images, &entry, platform).await?;
                    let manifest = target.digest.clone();
                    (target, manifest)
                }
            };
            if let Some(&i) = positions.get(&target.digest) {
                if let Some(new_name) = new_name
                    && !saved[i].names.contains(&new_name)
                {
                    saved[i].names.push(new_name);
                }
                continue;
            }

            let blob = read_blob(&images.containerd, &manifest)
                .await
                .map_err(|s| image_error(&s))?;
            let parsed: oci::Manifest = serde_json::from_slice(&blob).map_err(|error| {
                ImageError::Internal(format!("invalid manifest {manifest}: {error}"))
            })?;
            let mut digests = vec![manifest.clone(), parsed.config.digest.clone()];
            if target.digest != manifest {
                digests.push(target.digest.clone());
            }
            digests.extend(parsed.layers.iter().map(|l| l.digest.clone()));
            if request.platform.is_none() {
                let present = present_content(&images.containerd, &target)
                    .await
                    .map_err(|s| image_error(&s))?;
                digests.extend(present);
            }
            for digest in digests {
                archive::blob_path(&digest)?;
                if let std::collections::btree_map::Entry::Vacant(vacant) = blobs.entry(digest) {
                    let digest = vacant.key().clone();
                    let size = blob_size(&images.containerd, &digest)
                        .await
                        .map_err(|status| {
                            if status.code() == Code::NotFound {
                                ImageError::NotFound(format!(
                                    "content {digest} of image {name} is missing; pull the image again"
                                ))
                            } else {
                                image_error(&status)
                            }
                        })?;
                    vacant.insert(size);
                }
            }
            positions.insert(target.digest.clone(), saved.len());
            saved.push(SavedImage {
                target,
                names: new_name.into_iter().collect(),
                manifest,
                config: parsed.config.digest,
                layers: parsed.layers.into_iter().map(|l| l.digest).collect(),
            });
        }
    }
    Ok((saved, blobs))
}

/// A manifest reachable from an image's target.
#[derive(Debug, Clone, PartialEq)]
struct Candidate {
    /// Its descriptor, as the index lists it (with its platform).
    descriptor: Descriptor,
    /// The platform of its configuration; `None`: its content is not all in the store.
    platform: Option<Platform>,
}

/// An entry of an index, as far as choosing a platform needs it.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(super) struct IndexChild {
    pub(super) media_type: String,
    pub(super) digest: String,
    pub(super) size: i64,
    pub(super) platform: Option<serde_json::Value>,
    pub(super) annotations: BTreeMap<String, String>,
}

/// The entries of `blob` if it is an index (by media type, or by shape when that is empty).
pub(super) fn index_children(media_type: &str, blob: &[u8]) -> Option<Vec<IndexChild>> {
    #[derive(Deserialize)]
    struct Raw {
        #[serde(default, rename = "mediaType")]
        media_type: String,
        manifests: Option<Vec<IndexChild>>,
        config: Option<serde_json::Value>,
    }
    let raw: Raw = serde_json::from_slice(blob).ok()?;
    let media_type = if media_type.is_empty() {
        raw.media_type.as_str()
    } else {
        media_type
    };
    let is_index = matches!(
        media_type,
        "application/vnd.oci.image.index.v1+json"
            | "application/vnd.docker.distribution.manifest.list.v2+json"
    );
    raw.manifests.filter(|_| is_index || raw.config.is_none())
}

/// The one manifest of `candidates` for `platform`, as Moby's `getPushDescriptor` picks it for
/// an explicitly requested platform: only manifests whose content is all present count.
fn choose(
    candidates: Vec<Candidate>,
    platform: &Platform,
    image: &str,
) -> Result<Descriptor, ImageError> {
    let mut matching: Vec<Descriptor> = candidates
        .into_iter()
        .filter(|c| c.platform.as_ref().is_some_and(|p| platform.matches(p)))
        .map(|c| c.descriptor)
        .collect();
    match matching.len() {
        0 => Err(ImageError::NotFound(format!(
            "no suitable export target found: image with reference {image} was found but does \
             not provide the specified platform ({})",
            platform.format()
        ))),
        1 => Ok(matching.remove(0)),
        _ => Err(ImageError::Conflict(format!(
            "no suitable export target found: multiple manifests found for platform {}",
            platform.format()
        ))),
    }
}

/// The image's name in messages, as Moby's `imageFamiliarName`: the familiar reference, or the
/// target digest of an image without a name.
fn familiar_name(entry: &Entry) -> String {
    let record = entry.image.name.as_str();
    if record.starts_with(DANGLING_PREFIX) {
        return entry.target_digest().to_owned();
    }
    Reference::parse(record).map_or_else(|_| record.to_owned(), |r| r.familiar())
}

/// The manifest of `entry` to save for `platform`.
async fn platform_target(
    images: &ContainerdImages,
    entry: &Entry,
    platform: &Platform,
) -> Result<Descriptor, ImageError> {
    let containerd = &images.containerd;
    let record = entry
        .image
        .target
        .as_ref()
        .ok_or_else(|| ImageError::Internal(format!("image {} has no target", entry.name())))?;
    let mut pending = vec![(
        IndexChild {
            media_type: record.media_type.clone(),
            digest: record.digest.clone(),
            size: record.size,
            ..IndexChild::default()
        },
        0,
    )];
    let mut candidates = Vec::new();
    while let Some((child, depth)) = pending.pop() {
        let blob = match read_blob(containerd, &child.digest).await {
            Ok(blob) => blob,
            Err(status) if status.code() == Code::NotFound => continue,
            Err(status) => return Err(image_error(&status)),
        };
        if let Some(children) = index_children(&child.media_type, &blob) {
            if depth < MAX_INDEX_DEPTH {
                // Reversed, so the stack visits them in the index's order.
                pending.extend(
                    children
                        .into_iter()
                        .filter(|c| {
                            c.annotations.get(REFERENCE_TYPE).map(String::as_str)
                                != Some(ATTESTATION)
                        })
                        .map(|c| (c, depth + 1))
                        .rev(),
                );
            }
            continue;
        }
        let platform = manifest_platform(containerd, &blob)
            .await
            .map_err(|s| image_error(&s))?;
        candidates.push(Candidate {
            descriptor: Descriptor {
                media_type: child.media_type,
                digest: child.digest,
                size: child.size,
                platform: child.platform,
            },
            platform,
        });
    }
    choose(candidates, platform, &familiar_name(entry))
}

/// The blobs below an index `target` that are in the store: its nested indexes and every
/// manifest whose configuration and layers are all present, with those (Moby's
/// `CheckContentAvailable`). Nothing for a manifest `target`.
async fn present_content(
    containerd: &Containerd,
    target: &Descriptor,
) -> Result<Vec<String>, Status> {
    let mut present = Vec::new();
    let mut pending = vec![(target.media_type.clone(), target.digest.clone(), 0)];
    while let Some((media_type, digest, depth)) = pending.pop() {
        let blob = match read_blob(containerd, &digest).await {
            Ok(blob) => blob,
            Err(status) if status.code() == Code::NotFound => continue,
            Err(status) => return Err(status),
        };
        if let Some(children) = index_children(&media_type, &blob) {
            present.push(digest);
            if depth < MAX_INDEX_DEPTH {
                pending.extend(
                    children
                        .into_iter()
                        .map(|c| (c.media_type, c.digest, depth + 1)),
                );
            }
            continue;
        }
        if depth == 0 {
            continue;
        }
        let Ok(manifest) = serde_json::from_slice::<oci::Manifest>(&blob) else {
            continue;
        };
        let mut blobs = vec![manifest.config.digest];
        blobs.extend(manifest.layers.into_iter().map(|l| l.digest));
        let mut complete = true;
        for blob in &blobs {
            match blob_size(containerd, blob).await {
                Ok(_) => {}
                Err(status) if status.code() == Code::NotFound => {
                    complete = false;
                    break;
                }
                Err(status) => return Err(status),
            }
        }
        if complete {
            present.push(digest);
            present.extend(blobs);
        }
    }
    Ok(present)
}

/// The platform of an image manifest's configuration, if the configuration and every layer
/// are in the store (Moby's `CheckContentAvailable`); `None` otherwise.
async fn manifest_platform(
    containerd: &Containerd,
    blob: &[u8],
) -> Result<Option<Platform>, Status> {
    let Ok(manifest) = serde_json::from_slice::<oci::Manifest>(blob) else {
        return Ok(None);
    };
    let config = match read_blob(containerd, &manifest.config.digest).await {
        Ok(config) => config,
        Err(status) if status.code() == Code::NotFound => return Ok(None),
        Err(status) => return Err(status),
    };
    for layer in &manifest.layers {
        match blob_size(containerd, &layer.digest).await {
            Ok(_) => {}
            Err(status) if status.code() == Code::NotFound => return Ok(None),
            Err(status) => return Err(status),
        }
    }
    let Ok(config) = serde_json::from_slice::<oci::ImageConfig>(&config) else {
        return Ok(None);
    };
    Ok(Some(Platform {
        os: config.os,
        architecture: config.architecture,
        variant: config.variant,
    }))
}

/// The size of a blob in the store; `NotFound` if it is missing.
pub(super) async fn blob_size(containerd: &Containerd, digest: &str) -> Result<u64, Status> {
    let info = containerd
        .retry(|c| {
            let digest = digest.to_owned();
            async move { c.content().info(InfoRequest { digest }).await }
        })
        .await?
        .into_inner()
        .info
        .unwrap_or_default();
    u64::try_from(info.size).map_err(|_| Status::data_loss(format!("blob {digest} has no size")))
}

/// Sends `bytes`; `false` once the client has gone.
async fn send(sender: &mpsc::Sender<Result<Bytes, ImageError>>, bytes: impl Into<Bytes>) -> bool {
    sender.send(Ok(bytes.into())).await.is_ok()
}

/// Writes the archive. `Ok(false)` if the client went away.
async fn write(
    containerd: &Containerd,
    saved: &[SavedImage],
    blobs: &BTreeMap<String, u64>,
    sender: &mpsc::Sender<Result<Bytes, ImageError>>,
) -> Result<bool, ImageError> {
    if !send(sender, archive::directories()?).await {
        return Ok(false);
    }
    for (digest, &size) in blobs {
        let header = archive::header(&archive::blob_path(digest)?, size, EntryKind::File)?;
        if !send(sender, header.to_vec()).await {
            return Ok(false);
        }
        if !stream_blob(containerd, digest, size, sender).await? {
            return Ok(false);
        }
        let padding = archive::padding(size);
        if padding > 0 && !send(sender, vec![0; padding]).await {
            return Ok(false);
        }
    }
    Ok(send(sender, archive::metadata(saved)?).await)
}

/// Streams one blob, checking that it has the size its header announced.
async fn stream_blob(
    containerd: &Containerd,
    digest: &str,
    size: u64,
    sender: &mpsc::Sender<Result<Bytes, ImageError>>,
) -> Result<bool, ImageError> {
    let mut stream = containerd
        .content()
        .read(ReadContentRequest {
            digest: digest.to_owned(),
            offset: 0,
            size: 0,
        })
        .await
        .map_err(|s| image_error(&s))?
        .into_inner();
    let mut written: u64 = 0;
    while let Some(chunk) = stream.message().await.map_err(|s| image_error(&s))? {
        written += chunk.data.len() as u64;
        if written > size {
            break;
        }
        if !send(sender, chunk.data).await {
            return Ok(false);
        }
    }
    if written != size {
        return Err(ImageError::Internal(format!(
            "blob {digest} changed size while it was saved ({written} instead of {size} bytes)"
        )));
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digest(c: char) -> String {
        format!("sha256:{}", c.to_string().repeat(64))
    }

    fn platform(os: &str, architecture: &str, variant: &str) -> Platform {
        Platform {
            os: os.to_owned(),
            architecture: architecture.to_owned(),
            variant: variant.to_owned(),
        }
    }

    fn candidate(c: char, found: Option<Platform>) -> Candidate {
        Candidate {
            descriptor: Descriptor {
                media_type: "application/vnd.oci.image.manifest.v1+json".to_owned(),
                digest: digest(c),
                size: 100,
                platform: None,
            },
            platform: found,
        }
    }

    /// `docker save busybox` saves `busybox:latest` and `busybox:1`, never digests, dangling
    /// records or other repositories.
    #[test]
    fn a_repository_is_its_tags() {
        let repository = "docker.io/library/busybox";
        assert!(in_repository(
            "docker.io/library/busybox:latest",
            repository
        ));
        assert!(in_repository("docker.io/library/busybox:1.36", repository));
        assert!(!in_repository(
            &format!("docker.io/library/busybox@{}", digest('a')),
            repository
        ));
        assert!(!in_repository(
            &format!("docker.io/library/busybox:1@{}", digest('a')),
            repository
        ));
        assert!(!in_repository(
            &format!("{DANGLING_PREFIX}{}", digest('a')),
            repository
        ));
        assert!(!in_repository(
            "docker.io/library/busybox-x:latest",
            repository
        ));
        assert!(!in_repository("docker.io/other/busybox:latest", repository));
        assert!(!in_repository("ghcr.io/library/busybox:latest", repository));
    }

    #[test]
    fn indexes_are_told_from_manifests() {
        let index = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.index.v1+json",
            "manifests": [
                {
                    "mediaType": "application/vnd.oci.image.manifest.v1+json",
                    "digest": digest('a'),
                    "size": 10,
                    "platform": {"architecture": "arm64", "os": "linux", "variant": "v8"}
                },
                {
                    "mediaType": "application/vnd.oci.image.manifest.v1+json",
                    "digest": digest('b'),
                    "size": 11,
                    "annotations": {REFERENCE_TYPE: ATTESTATION}
                }
            ]
        })
        .to_string();
        let children = index_children("", index.as_bytes()).expect("an index");
        assert_eq!(children.len(), 2);
        assert_eq!(
            (children[0].digest.as_str(), children[0].size),
            (digest('a').as_str(), 10)
        );
        assert_eq!(
            children[0].platform,
            Some(serde_json::json!({"architecture": "arm64", "os": "linux", "variant": "v8"}))
        );
        assert_eq!(
            children[1]
                .annotations
                .get(REFERENCE_TYPE)
                .map(String::as_str),
            Some(ATTESTATION)
        );

        let manifest = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {"digest": digest('c'), "size": 1},
            "layers": []
        })
        .to_string();
        assert!(index_children("", manifest.as_bytes()).is_none());
        assert!(
            index_children(
                "application/vnd.docker.distribution.manifest.v2+json",
                manifest.as_bytes()
            )
            .is_none()
        );
        assert!(index_children("", b"not json").is_none());
    }

    #[test]
    fn a_requested_platform_picks_its_present_manifest() {
        let arm64 = platform("linux", "arm64", "v8");
        let chosen = choose(
            vec![
                candidate('a', None),
                candidate('b', Some(platform("linux", "arm64", ""))),
                candidate('c', Some(platform("linux", "amd64", ""))),
            ],
            &arm64,
            "busybox:latest",
        )
        .expect("present");
        assert_eq!(chosen.digest, digest('b'));
    }

    /// Moby's `errPlatformNotFound`, wrapped as `ExportImage` wraps it: a 404.
    #[test]
    fn a_missing_platform_is_not_found() {
        let error = choose(
            vec![
                candidate('a', Some(platform("linux", "arm64", ""))),
                // Listed in the index, but its content is not in the store.
                candidate('b', None),
            ],
            &platform("linux", "amd64", ""),
            "busybox:latest",
        )
        .expect_err("no amd64 content");
        assert_eq!(
            error,
            ImageError::NotFound(
                "no suitable export target found: image with reference busybox:latest was \
                 found but does not provide the specified platform (linux/amd64)"
                    .to_owned()
            )
        );
    }

    #[test]
    fn two_manifests_for_one_platform_conflict() {
        let error = choose(
            vec![
                candidate('a', Some(platform("linux", "arm64", ""))),
                candidate('b', Some(platform("linux", "arm64", "v8"))),
            ],
            &platform("linux", "arm64", ""),
            "x:1",
        )
        .expect_err("ambiguous");
        assert_eq!(error.status(), hyper::StatusCode::CONFLICT);
    }
}

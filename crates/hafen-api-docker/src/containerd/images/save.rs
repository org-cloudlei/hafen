//! `docker save` from containerd's content store: the archive ([`archive`]) is written here,
//! blob by blob, as Docker's containerd image store writes it. Exporting through containerd's
//! transfer service would name images after their records, so an image saved by id (or loaded
//! without a name, `moby-dangling@…`) would carry that record name into `manifest.json`.
//!
//! Every image is saved for the guest's platform: its index (if any), the platform's manifest,
//! configuration and layers. Content of other platforms is not in the store and not saved, as
//! with a pull; both `docker load` implementations accept such an index.

use std::collections::{BTreeMap, HashMap};

use crate::images::archive::{self, Descriptor, EntryKind, SavedImage};
use crate::images::{ImageError, SaveStream};
use hafen_containerd::Containerd;
use hafen_containerd::services::content::v1::{InfoRequest, ReadContentRequest};
use tokio::sync::mpsc;
use tonic::codegen::Bytes;
use tonic::{Code, Status};

use super::{ContainerdImages, DANGLING_PREFIX, image_error, oci, read_blob};

/// Chunks buffered ahead of a slow client.
const BUFFER: usize = 16;

/// The images, then their blobs (by digest, each once) with their sizes in the store.
type Plan = (Vec<SavedImage>, BTreeMap<String, u64>);

/// Checks that every image and all its content exist, then starts streaming the archive.
pub(super) async fn start(
    images: &ContainerdImages,
    names: Vec<String>,
) -> Result<SaveStream, ImageError> {
    let (saved, blobs) = plan(images, &names).await?;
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

/// Which images and blobs the archive holds.
async fn plan(images: &ContainerdImages, names: &[String]) -> Result<Plan, ImageError> {
    // Images by target digest, so two names of one image become one entry with both names.
    let mut saved: Vec<SavedImage> = Vec::new();
    let mut positions: HashMap<String, usize> = HashMap::new();
    let mut blobs = BTreeMap::new();
    for name in names {
        let (found, by_id) = images.find(name).await?;
        let entry = &found[0];
        let target = entry
            .image
            .target
            .as_ref()
            .ok_or_else(|| ImageError::Internal(format!("image {name} has no target")))?;
        // By id the image is saved without a name, as Docker does.
        let record = entry.image.name.as_str();
        let new_name = (!by_id && !record.starts_with(DANGLING_PREFIX)).then(|| record.to_owned());
        if let Some(&i) = positions.get(&target.digest) {
            if let Some(new_name) = new_name
                && !saved[i].names.contains(&new_name)
            {
                saved[i].names.push(new_name);
            }
            continue;
        }

        let manifest = &entry.resolved.manifest;
        let blob = read_blob(&images.containerd, &manifest.digest)
            .await
            .map_err(|s| image_error(&s))?;
        let parsed: oci::Manifest = serde_json::from_slice(&blob).map_err(|error| {
            ImageError::Internal(format!("invalid manifest {}: {error}", manifest.digest))
        })?;
        let mut digests = vec![manifest.digest.clone(), parsed.config.digest.clone()];
        if target.digest != manifest.digest {
            digests.push(target.digest.clone());
        }
        digests.extend(parsed.layers.iter().map(|l| l.digest.clone()));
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
            target: Descriptor {
                media_type: target.media_type.clone(),
                digest: target.digest.clone(),
                size: target.size,
            },
            names: new_name.into_iter().collect(),
            manifest: manifest.digest.clone(),
            config: parsed.config.digest,
            layers: parsed.layers.into_iter().map(|l| l.digest).collect(),
        });
    }
    Ok((saved, blobs))
}

/// The size of a blob in the store; `NotFound` if it is missing.
async fn blob_size(containerd: &Containerd, digest: &str) -> Result<u64, Status> {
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

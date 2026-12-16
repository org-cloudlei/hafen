//! `docker import` on containerd: the tarball becomes a single-layer image the way Moby's
//! containerd image store builds it, but with the digesting and unpacking done by containerd in
//! the guest.
//!
//! 1. The layer ([`compression::layer`]: gzip or zstd as sent, otherwise gzip-compressed on the
//!    host) streams into the content store through the content service's `Write` stream;
//!    containerd computes its digest, which the client reads back and commits with.
//! 2. containerd's differ applies it to a new snapshot (`snapshots.Prepare`, `diff.Apply`),
//!    which decompresses it again and reports the uncompressed digest: the layer's diff ID, also
//!    the chain ID of a one-layer image. The snapshot is committed under that name, as
//!    containerd's unpacker does; one that exists already (the same tarball imported before) is
//!    kept.
//! 3. The image config (with `containerd.io/gc.ref.snapshot.overlayfs`, so the snapshot counts
//!    as unpacked and is kept), the manifest (referencing config and layer for the garbage
//!    collector) and the image record follow. The manifest's digest is the image ID.
//!
//! Everything is written under a lease that expires after an hour, so an import that breaks off
//! (client gone, VM stopped) leaves nothing behind for long; it is deleted once the image record
//! holds the content.

use std::collections::HashMap;
use std::time::{Duration, SystemTime};

use hafen_containerd::services::content::v1::{
    AbortRequest, Info, UpdateRequest, WriteAction, WriteContentRequest,
};
use hafen_containerd::services::diff::v1::ApplyRequest;
use hafen_containerd::services::leases::v1::{
    CreateRequest as CreateLease, DeleteRequest as DeleteLease,
};
use hafen_containerd::services::snapshots::v1::{
    CommitSnapshotRequest, PrepareSnapshotRequest, RemoveSnapshotRequest,
};
use hafen_containerd::{Containerd, stream_id};
use hyper::body::Bytes;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::Code;

use super::{ContainerdImages, DANGLING_PREFIX, SNAPSHOTTER, image_error};
use crate::containerd::leased;
use crate::images::import::{
    CONFIG_MEDIA_TYPE, Descriptor, ImportedImage, MANIFEST_MEDIA_TYPE, compression, fetch, manifest,
};
use crate::images::{Archive, ImageError, ImportRequest, ImportSource, JsonMessage, PullStream};

/// Labels containerd's garbage collector follows from a manifest to its content.
pub(super) const GC_REF_CONFIG: &str = "containerd.io/gc.ref.content.config";
const GC_REF_LAYER: &str = "containerd.io/gc.ref.content.l.0";
/// Label containerd keeps a compressed layer's diff ID in.
pub(super) const UNCOMPRESSED: &str = "containerd.io/uncompressed";
/// Label of a lease's expiry.
const GC_EXPIRE: &str = "containerd.io/gc.expire";
/// How long an import's lease lives at most.
const LEASE_LIFETIME: Duration = Duration::from_secs(3600);

/// Requests buffered on the way to containerd's `Write` stream.
const WRITE_BUFFER: usize = 4;

/// Starts importing and returns the messages.
pub(super) fn start(images: ContainerdImages, request: ImportRequest) -> PullStream {
    let (sender, receiver) = mpsc::channel(16);
    tokio::spawn(async move {
        let message = match run(&images, request, sender.clone()).await {
            Ok(id) => {
                tracing::info!(image = id, "imported");
                Ok(JsonMessage::status(id))
            }
            Err(error) => {
                tracing::info!(%error, "import failed");
                Err(error)
            }
        };
        let _ = sender.send(message).await;
    });
    receiver
}

async fn run(
    images: &ContainerdImages,
    request: ImportRequest,
    messages: fetch::Messages,
) -> Result<String, ImageError> {
    let ImportRequest { source, image } = request;
    let archive = match source {
        ImportSource::Upload(archive) => archive,
        ImportSource::Url(url) => fetch::start(&url, messages).await?,
    };
    let (media_type, layer) = compression::layer(archive).await?;
    let containerd = &images.containerd;
    let lease = create_lease(containerd).await?;
    let result = store(images, &lease, media_type, layer, &image).await;
    if let Err(status) = containerd
        .leases()
        .delete(DeleteLease {
            id: lease.clone(),
            sync: false,
        })
        .await
    {
        tracing::warn!(lease, %status, "could not delete the import's lease");
    }
    result
}

pub(super) async fn create_lease(containerd: &Containerd) -> Result<String, ImageError> {
    let expires = crate::time::rfc3339_nanos(SystemTime::now() + LEASE_LIFETIME);
    containerd
        .leases()
        .create(CreateLease {
            id: String::new(),
            labels: HashMap::from([(GC_EXPIRE.to_owned(), expires)]),
        })
        .await
        .map_err(|s| image_error(&s))?
        .into_inner()
        .lease
        .map(|lease| lease.id)
        .ok_or_else(|| ImageError::Internal("containerd created no lease".into()))
}

/// Stores layer, config, manifest and the image record; returns the image ID.
async fn store(
    images: &ContainerdImages,
    lease: &str,
    media_type: &str,
    layer: Archive,
    image: &ImportedImage,
) -> Result<String, ImageError> {
    let containerd = &images.containerd;
    let layer = write_content(containerd, lease, media_type, layer, HashMap::new()).await?;
    let diff_id = unpack(containerd, lease, &layer).await?;
    containerd
        .content()
        .update(UpdateRequest {
            info: Some(Info {
                digest: layer.digest.clone(),
                labels: HashMap::from([(UNCOMPRESSED.to_owned(), diff_id.clone())]),
                ..Info::default()
            }),
            update_mask: Some(prost_types::FieldMask {
                paths: vec![format!("labels.{UNCOMPRESSED}")],
            }),
        })
        .await
        .map_err(|s| image_error(&s))?;

    let created = crate::time::rfc3339_nanos(SystemTime::now());
    let config = json_bytes(&image.config_document(&diff_id, &created))?;
    let config = write_blob(
        containerd,
        lease,
        CONFIG_MEDIA_TYPE,
        config,
        HashMap::from([(
            format!("containerd.io/gc.ref.snapshot.{SNAPSHOTTER}"),
            diff_id.clone(),
        )]),
    )
    .await?;
    let manifest_labels = HashMap::from([
        (GC_REF_CONFIG.to_owned(), config.digest.clone()),
        (GC_REF_LAYER.to_owned(), layer.digest.clone()),
    ]);
    let manifest = json_bytes(&manifest(&config, &layer))?;
    let manifest = write_blob(
        containerd,
        lease,
        MANIFEST_MEDIA_TYPE,
        manifest,
        manifest_labels,
    )
    .await?;

    let name = image.reference.as_ref().map_or_else(
        || format!("{DANGLING_PREFIX}{}", manifest.digest),
        ToString::to_string,
    );
    images
        .put(hafen_containerd::services::images::v1::Image {
            name,
            labels: HashMap::new(),
            target: Some(proto_descriptor(&manifest)),
            created_at: None,
            updated_at: None,
        })
        .await?;
    Ok(manifest.digest)
}

pub(super) fn json_bytes(value: &serde_json::Value) -> Result<Bytes, ImageError> {
    serde_json::to_vec(value)
        .map(Bytes::from)
        .map_err(|error| ImageError::Internal(format!("cannot encode a document: {error}")))
}

pub(super) fn proto_descriptor(descriptor: &Descriptor) -> hafen_containerd::types::Descriptor {
    hafen_containerd::types::Descriptor {
        media_type: descriptor.media_type.clone(),
        digest: descriptor.digest.clone(),
        size: descriptor.size,
        annotations: HashMap::new(),
    }
}

/// Applies the layer to a new snapshot and commits it under its chain ID; returns the diff ID.
async fn unpack(
    containerd: &Containerd,
    lease: &str,
    layer: &Descriptor,
) -> Result<String, ImageError> {
    let key = stream_id("hafen-import");
    let mounts = containerd
        .snapshots()
        .prepare(leased(
            lease,
            PrepareSnapshotRequest {
                snapshotter: SNAPSHOTTER.to_owned(),
                key: key.clone(),
                parent: String::new(),
                labels: HashMap::new(),
            },
        ))
        .await
        .map_err(|s| image_error(&s))?
        .into_inner()
        .mounts;
    let result = apply_and_commit(containerd, lease, layer, &key, mounts).await;
    if !matches!(result, Ok((_, true))) {
        // Not committed: the active snapshot is no longer needed.
        let removed = containerd
            .snapshots()
            .remove(RemoveSnapshotRequest {
                snapshotter: SNAPSHOTTER.to_owned(),
                key: key.clone(),
            })
            .await;
        if let Err(status) = removed {
            tracing::debug!(key, %status, "cannot remove the import's snapshot");
        }
    }
    result.map(|(diff_id, _)| diff_id)
}

/// The diff ID, and whether the snapshot `key` was committed (`false`: the layer was unpacked
/// before).
async fn apply_and_commit(
    containerd: &Containerd,
    lease: &str,
    layer: &Descriptor,
    key: &str,
    mounts: Vec<hafen_containerd::types::Mount>,
) -> Result<(String, bool), ImageError> {
    let applied = containerd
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
            if hafen_containerd::is_connection_error(&status) {
                image_error(&status)
            } else {
                // Almost always the tarball: not a tar, or cut off.
                ImageError::InvalidArgument(format!(
                    "cannot unpack the archive to import: {}",
                    status.message()
                ))
            }
        })?
        .into_inner()
        .applied
        .map(|applied| applied.digest)
        .filter(|digest| !digest.is_empty())
        .ok_or_else(|| ImageError::Internal("containerd reported no diff ID".into()))?;
    let committed = containerd
        .snapshots()
        .commit(leased(
            lease,
            CommitSnapshotRequest {
                snapshotter: SNAPSHOTTER.to_owned(),
                name: applied.clone(),
                key: key.to_owned(),
                labels: HashMap::new(),
                parent: String::new(),
            },
        ))
        .await;
    match committed {
        Ok(_) => Ok((applied, true)),
        Err(status) if status.code() == Code::AlreadyExists => Ok((applied, false)),
        Err(status) => Err(image_error(&status)),
    }
}

/// Stores `bytes` (a JSON document) in the content store.
pub(super) async fn write_blob(
    containerd: &Containerd,
    lease: &str,
    media_type: &str,
    bytes: Bytes,
    labels: HashMap<String, String>,
) -> Result<Descriptor, ImageError> {
    let (sender, chunks) = mpsc::channel(1);
    sender
        .try_send(Ok(bytes))
        .map_err(|_| ImageError::Internal("cannot queue a document".into()))?;
    drop(sender);
    write_content(containerd, lease, media_type, chunks, labels).await
}

fn write_request(action: WriteAction, reference: &str) -> WriteContentRequest {
    WriteContentRequest {
        action: action.into(),
        r#ref: reference.to_owned(),
        ..WriteContentRequest::default()
    }
}

/// Streams `chunks` into the content store and commits them with `labels`. containerd computes
/// the digest: a `STAT` after the last chunk reads it back, and the commit names it, so content
/// that exists already is accepted as it is. The upload is aborted if anything fails.
async fn write_content(
    containerd: &Containerd,
    lease: &str,
    media_type: &str,
    chunks: Archive,
    labels: HashMap<String, String>,
) -> Result<Descriptor, ImageError> {
    let reference = stream_id("hafen-import");
    let result = upload(containerd, lease, &reference, chunks, labels).await;
    if result.is_err() {
        let aborted = containerd
            .content()
            .abort(AbortRequest {
                r#ref: reference.clone(),
            })
            .await;
        if let Err(status) = aborted
            && status.code() != Code::NotFound
        {
            tracing::debug!(reference, %status, "cannot abort the upload");
        }
    }
    let (digest, size) = result?;
    Ok(Descriptor {
        media_type: media_type.to_owned(),
        digest,
        size,
    })
}

/// The `Write` stream of [`write_content`]; returns digest and size.
async fn upload(
    containerd: &Containerd,
    lease: &str,
    reference: &str,
    mut chunks: Archive,
    labels: HashMap<String, String>,
) -> Result<(String, i64), ImageError> {
    let (requests, outbound) = mpsc::channel(WRITE_BUFFER);
    let closed = || ImageError::Internal("containerd closed the upload".into());
    // A first `STAT` opens the writer and makes containerd answer, which starts the call.
    requests
        .send(write_request(WriteAction::Stat, reference))
        .await
        .map_err(|_| closed())?;
    let mut responses = containerd
        .content()
        .write(leased(lease, ReceiverStream::new(outbound)))
        .await
        .map_err(|s| image_error(&s))?
        .into_inner();
    // containerd answers every request in order; the answer to the last `STAT` has the digest.
    let (mut sent, mut answered) = (1_u64, 0_u64);
    let mut offset: i64 = 0;
    let mut digest = String::new();
    let mut input_done = false;
    while !(input_done && answered == sent) {
        tokio::select! {
            response = responses.message() => match response {
                Ok(Some(response)) => {
                    answered += 1;
                    digest = response.digest;
                }
                Ok(None) => return Err(closed()),
                Err(status) => return Err(image_error(&status)),
            },
            chunk = chunks.recv(), if !input_done => {
                let request = match chunk {
                    Some(Ok(data)) => {
                        let len = i64::try_from(data.len()).unwrap_or(i64::MAX);
                        let request = WriteContentRequest {
                            offset,
                            data: data.to_vec(),
                            ..write_request(WriteAction::Write, reference)
                        };
                        offset = offset.saturating_add(len);
                        request
                    }
                    Some(Err(error)) => return Err(ImageError::InvalidArgument(error)),
                    None => {
                        input_done = true;
                        write_request(WriteAction::Stat, reference)
                    }
                };
                requests.send(request).await.map_err(|_| closed())?;
                sent += 1;
            }
        }
    }
    if digest.is_empty() {
        return Err(ImageError::Internal(
            "containerd reported no digest for the upload".into(),
        ));
    }
    // The offset must be the current one: containerd truncates the upload at a commit with
    // offset 0.
    requests
        .send(WriteContentRequest {
            offset,
            total: offset,
            expected: digest.clone(),
            labels,
            ..write_request(WriteAction::Commit, reference)
        })
        .await
        .map_err(|_| closed())?;
    match responses.message().await {
        Ok(Some(_)) => {}
        // The same content was stored before.
        Err(status) if status.code() == Code::AlreadyExists => {}
        Ok(None) => return Err(closed()),
        Err(status) => return Err(image_error(&status)),
    }
    drop(requests);
    while let Ok(Some(_)) = responses.message().await {}
    Ok((digest, offset))
}

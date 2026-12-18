//! `docker load` through containerd's transfer service: the uploaded tar (`docker save` or OCI
//! layout) is streamed to containerd's importer, which stores the content, names the images and
//! unpacks them into the snapshotter.
//!
//! The tar travels on a stream of the streaming service with containerd's flow control: the
//! importer grants a window (`WindowUpdate`) and the client sends at most that many bytes as
//! `Data` before it waits for the next grant; closing the stream ends the tar.

mod partial;

#[cfg(fuzzing)]
pub(crate) use self::partial::fuzz as fuzz_partial;

use crate::containerd::leased;
use crate::images::{Archive, ImageError, JsonMessage, Platform, PullStream, Reference};
use hafen_containerd::services::leases::v1::DeleteRequest as DeleteLease;
use hafen_containerd::services::transfer::v1::{TransferOptions, TransferRequest};
use hafen_containerd::types::transfer::{
    Data, ImageImportStream, ImageReference, ImageStore, Progress, UnpackConfiguration,
    WindowUpdate,
};
use hafen_containerd::{Stream, from_any, stream_id, to_any};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tonic::codegen::Bytes;

use super::{ContainerdImages, DANGLING_PREFIX, SNAPSHOTTER, image_error, platform_proto};

/// Largest `Data` message, as containerd's own client sends them.
const MAX_DATA: usize = 32 << 10;

/// Starts loading and returns the messages.
pub(super) fn start(images: ContainerdImages, archive: Archive) -> PullStream {
    let (sender, receiver) = mpsc::channel(16);
    tokio::spawn(async move {
        let result = run(&images, archive).await;
        match result {
            Ok(loaded) => {
                for message in loaded {
                    if sender.send(Ok(message)).await.is_err() {
                        break;
                    }
                }
            }
            Err(error) => {
                tracing::info!(%error, "load failed");
                let _ = sender.send(Err(error)).await;
            }
        }
    });
    receiver
}

/// Sends the archive on `stream` within the windows containerd grants, then closes it and waits
/// until containerd has closed its side.
///
/// The next chunk is taken before waiting for a window, so the end of the archive closes the
/// stream without another grant: containerd grants only while its importer reads, and the importer
/// stops at the tar's end-of-archive marker (#133).
async fn send_archive(
    mut stream: Stream,
    mut archive: Archive,
    mut capture: partial::Capture,
) -> Result<(), String> {
    let mut window: usize = 0;
    let mut pending: Option<Bytes> = None;
    loop {
        let mut chunk: Bytes = match pending.take() {
            Some(chunk) => chunk,
            None => match archive.recv().await {
                Some(Ok(bytes)) if bytes.is_empty() => continue,
                Some(Ok(bytes)) => bytes,
                Some(Err(error)) => return Err(error),
                None => break,
            },
        };
        // Wait for a grant whenever the window is spent.
        while window == 0 {
            match stream.receiver.message().await {
                Ok(Some(any)) => {
                    if let Some(update) = from_any::<WindowUpdate>(&any) {
                        window += usize::try_from(update.update).unwrap_or(0);
                    }
                }
                Ok(None) => return Err("containerd stopped reading the archive".into()),
                Err(status) => return Err(status.message().to_owned()),
            }
        }
        let piece = chunk.split_to(chunk.len().min(window).min(MAX_DATA));
        window -= piece.len();
        if !chunk.is_empty() {
            pending = Some(chunk);
        }
        capture.observe(&piece);
        if stream
            .sender
            .send(to_any(&Data {
                data: piece.to_vec(),
            }))
            .await
            .is_err()
        {
            return Err("containerd closed the archive stream".into());
        }
    }
    // End of the tar: close our side, then let containerd finish reading before the call ends.
    let Stream {
        sender,
        mut receiver,
    } = stream;
    drop(sender);
    while let Ok(Some(_)) = receiver.message().await {}
    Ok(())
}

/// How long a failed import waits for the upload to report why it broke off.
const UPLOAD_GRACE: Duration = Duration::from_secs(1);

/// Ends the upload once the transfer is over and returns its error, if it had one by then.
///
/// After a successful import the upload may still wait for a window containerd never grants:
/// the importer is done at the tar's end-of-archive marker, while padding behind it (or a client
/// still sending) is left. Waiting for the upload then hangs the request (#133), so it is stopped
/// instead; the server drains or closes the rest of the request body. After a failure the upload
/// usually ends with containerd's side of the stream and tells why, but is not waited for longer
/// than `grace`.
async fn finish_upload(
    transfer_ok: bool,
    mut upload: JoinHandle<Result<(), String>>,
    grace: Duration,
) -> Option<String> {
    // A zero timeout still polls once, so an upload that already ended reports its outcome.
    let wait = if transfer_ok { Duration::ZERO } else { grace };
    let outcome = tokio::time::timeout(wait, &mut upload).await.ok();
    upload.abort();
    match outcome {
        Some(Ok(Err(error))) => Some(error),
        _ => None,
    }
}

/// What `docker load` prints for a stored image name, carrying the image's ID (`target`) for
/// the `load` event.
fn loaded_message(name: &str, target: &str) -> JsonMessage {
    let mut message = if name.starts_with(DANGLING_PREFIX) {
        JsonMessage::stream(format!("Loaded image ID: {target}"))
    } else {
        match Reference::parse(name) {
            Ok(reference) => JsonMessage::stream(format!("Loaded image: {}", reference.familiar())),
            Err(_) => JsonMessage::stream(format!("Loaded image: {name}")),
        }
    };
    target.clone_into(&mut message.image_id);
    message
}

/// Where an imported archive goes: every platform it carries is stored, like Moby's containerd
/// image store does for `docker load` (an amd64-only image stays loadable and inspectable on
/// arm64); only the guest's platform is unpacked.
fn import_destination() -> ImageStore {
    ImageStore {
        platforms: Vec::new(),
        // Images the archive names keep their names; the others are kept by digest.
        extra_references: vec![ImageReference {
            name: DANGLING_PREFIX.trim_end_matches('@').to_owned(),
            is_prefix: true,
            allow_overwrite: true,
            add_digest: true,
            skip_named_digest: true,
        }],
        unpacks: vec![UnpackConfiguration {
            platform: Some(platform_proto(&Platform::guest())),
            snapshotter: SNAPSHOTTER.to_owned(),
        }],
        ..Default::default()
    }
}

async fn run(images: &ContainerdImages, archive: Archive) -> Result<Vec<JsonMessage>, ImageError> {
    // Keep ingested content alive between the two transfer calls for a partial OCI index.
    let lease = super::import::create_lease(&images.containerd).await?;
    let (sender, mut index) = oneshot::channel();
    let mut result = transfer(images, archive, &lease, import_destination(), Some(sender)).await;
    if matches!(result, Err(ImageError::NotFound(_)))
        && let Ok(index) = index.try_recv()
        && let Some(replay) = partial::replay(&images.containerd, &index).await
        && let Some(tar) = partial::metadata(&index)
    {
        result = match partial::reference_children(&images.containerd, &replay.skipped).await {
            Ok(()) => {
                let destination = ImageStore {
                    platforms: replay.platforms,
                    ..import_destination()
                };
                let (sender, metadata) = mpsc::channel(1);
                let _ = sender.try_send(Ok(Bytes::from(tar)));
                drop(sender);
                transfer(images, metadata, &lease, destination, None).await
            }
            Err(error) => Err(error),
        };
    }
    if let Err(status) = images
        .containerd
        .leases()
        .delete(DeleteLease {
            id: lease.clone(),
            sync: false,
        })
        .await
    {
        tracing::warn!(lease, %status, "could not delete the load's lease");
    }
    result
}

async fn transfer(
    images: &ContainerdImages,
    archive: Archive,
    lease: &str,
    destination: ImageStore,
    index: Option<oneshot::Sender<Vec<u8>>>,
) -> Result<Vec<JsonMessage>, ImageError> {
    let containerd = &images.containerd;
    let data_id = stream_id("import");
    let data = containerd
        .open_stream(&data_id)
        .await
        .map_err(|s| image_error(&s))?;
    let progress_id = stream_id("progress");
    let mut progress = containerd
        .open_stream(&progress_id)
        .await
        .map_err(|s| image_error(&s))?;

    let request = TransferRequest {
        source: Some(to_any(&ImageImportStream {
            stream: data_id,
            media_type: String::new(),
            force_compress: false,
        })),
        destination: Some(to_any(&destination)),
        options: Some(TransferOptions {
            progress_stream: progress_id,
        }),
    };

    let mut client = containerd.transfer();
    let transfer = client.transfer(leased(lease, request));
    let upload = tokio::spawn(send_archive(data, archive, partial::Capture::new(index)));
    tokio::pin!(transfer);
    let mut saved: Saved = Vec::new();
    let mut record = |any: &hafen_containerd::Any| {
        if let Some(event) = from_any::<Progress>(any)
            && event.event == "saved"
            && !event.name.is_empty()
        {
            let target = event.desc.map_or_else(String::new, |d| d.digest);
            saved.push((event.name, target));
        }
    };
    let result = loop {
        tokio::select! {
            result = &mut transfer => break result,
            event = progress.receiver.message() => match event {
                Ok(Some(any)) => record(&any),
                _ => break (&mut transfer).await,
            },
        }
    };
    let upload_error = finish_upload(result.is_ok(), upload, UPLOAD_GRACE).await;
    if let Err(status) = result {
        if let Some(error) = upload_error {
            return Err(ImageError::InvalidArgument(error));
        }
        return Err(image_error(&status));
    }
    while let Ok(Ok(Some(any))) =
        tokio::time::timeout(Duration::from_millis(500), progress.receiver.message()).await
    {
        record(&any);
    }
    saved.dedup();
    let (dangling, named) = split_dangling(saved);
    let reported = if named.is_empty() {
        dangling
    } else {
        // The importer also keeps the archive's other manifests (the index, a Docker
        // `manifest.json` entry) by digest; with names present they are noise, as in Docker.
        for (name, _) in &dangling {
            if let Err(status) = images.delete(name, false).await {
                tracing::debug!(image = name, %status, "cannot remove a digest-only name");
            }
        }
        named
    };
    tracing::info!(images = reported.len(), "loaded");
    Ok(reported
        .iter()
        .map(|(name, target)| loaded_message(name, target))
        .collect())
}

/// Image names with their targets, as the importer saved them.
type Saved = Vec<(String, String)>;

/// The saved names, split into digest-only (`moby-dangling@…`) and real ones.
fn split_dangling(saved: Saved) -> (Saved, Saved) {
    saved
        .into_iter()
        .partition(|(name, _)| name.starts_with(DANGLING_PREFIX))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_import_keeps_every_platform_and_unpacks_the_guests() {
        let destination = import_destination();
        assert!(
            destination.platforms.is_empty(),
            "no platform filter on the stored content"
        );
        let unpack: Vec<_> = destination
            .unpacks
            .iter()
            .map(|u| u.platform.clone())
            .collect();
        assert_eq!(unpack, [Some(platform_proto(&Platform::guest()))]);
    }

    #[tokio::test]
    async fn a_successful_import_does_not_wait_for_the_upload() {
        // An upload stuck waiting for a window containerd never grants (#133).
        let stuck = tokio::spawn(std::future::pending::<Result<(), String>>());
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            finish_upload(true, stuck, Duration::from_secs(60)),
        )
        .await
        .expect("did not wait for the stuck upload");
        assert_eq!(error, None);
    }

    #[tokio::test]
    async fn a_failed_import_reports_why_the_upload_broke_off() {
        let failed = tokio::spawn(async { Err::<(), _>("not a tar".to_owned()) });
        let error = finish_upload(false, failed, Duration::from_secs(5)).await;
        assert_eq!(error.as_deref(), Some("not a tar"));
    }

    #[tokio::test]
    async fn a_failed_import_waits_only_briefly_for_the_upload() {
        let stuck = tokio::spawn(std::future::pending::<Result<(), String>>());
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            finish_upload(false, stuck, Duration::from_millis(10)),
        )
        .await
        .expect("gave up on the stuck upload");
        assert_eq!(error, None);
    }

    #[test]
    fn digest_only_names_are_told_apart() {
        let (dangling, named) = split_dangling(vec![
            ("moby-dangling@sha256:i".into(), "sha256:i".into()),
            ("docker.io/library/busybox:1.37".into(), "sha256:m".into()),
        ]);
        assert_eq!(dangling.len(), 1);
        assert_eq!(named[0].0, "docker.io/library/busybox:1.37");
    }

    #[test]
    fn loaded_images_read_like_docker() {
        assert_eq!(
            loaded_message("docker.io/library/alpine:3", "sha256:t").stream,
            "Loaded image: alpine:3\n"
        );
        assert_eq!(
            loaded_message("moby-dangling@sha256:t", "sha256:t").stream,
            "Loaded image ID: sha256:t\n"
        );
        let named = loaded_message("docker.io/library/alpine:3", "sha256:t");
        assert_eq!(named.image_id, "sha256:t");
        assert!(
            !String::from_utf8_lossy(&named.to_line()).contains("image_id"),
            "never sent"
        );
    }
}

//! Docker saves an image index intact, even if only one platform is present locally.
//! Moby loads such archives with `WithSkipMissing`. containerd's transfer service has no
//! equivalent option. It ingests the blobs first, then walks the index. If that walk fails
//! on an absent manifest, the same lease lets us replay only the OCI metadata with an
//! explicit list of the complete platforms. No image layer is buffered or uploaded twice.
//!
//! The replay can only filter by platform, and Docker gives every attestation manifest the
//! platform `unknown/unknown`: the attestation of a present image and that of an absent one
//! look the same to the filter (#122). A platform that a missing manifest also has is therefore
//! left out of the list, and the present attestations of that platform get the garbage
//! collector references the walk would have given them ([`reference_children`]), so they stay
//! as under Moby. A present image manifest is never left to that; such an archive still fails.
use std::collections::{BTreeMap, HashMap};

use hafen_containerd::Containerd;
use hafen_containerd::services::content::v1::{Info, UpdateRequest};
use hafen_containerd::types::Descriptor;
use serde::Deserialize;
use tokio::sync::oneshot;

use super::super::manifests::{self, Kind, Reached};
use super::super::{image_error, platform_proto, read_blob, save};
use crate::images::archive::{self, BLOCK};
use crate::images::{ImageError, Platform};

/// Limit the extra memory per upload. Other formats still go to containerd unchanged.
const MAX_INDEX: usize = 1024 * 1024;

/// Observe plain Docker/OCI tar streams only. Nothing here extracts files. An unfamiliar header,
/// a duplicate index or an oversized index disables the retry and leaves validation to containerd.
#[derive(Default)]
pub(super) struct Capture {
    sender: Option<oneshot::Sender<Vec<u8>>>,
    header: Vec<u8>,
    skip: usize,
    remaining: usize,
    index: Vec<u8>,
    layout: bool,
}

impl Capture {
    pub(super) fn new(sender: Option<oneshot::Sender<Vec<u8>>>) -> Self {
        Self {
            sender,
            ..Self::default()
        }
    }

    pub(super) fn observe(&mut self, mut bytes: &[u8]) {
        while self.sender.is_some() && !bytes.is_empty() {
            if self.remaining > 0 {
                let length = bytes.len().min(self.remaining);
                self.index.extend_from_slice(&bytes[..length]);
                self.remaining -= length;
                bytes = &bytes[length..];
            } else if self.skip > 0 {
                let length = bytes.len().min(self.skip);
                self.skip -= length;
                bytes = &bytes[length..];
            } else {
                let length = bytes.len().min(BLOCK - self.header.len());
                self.header.extend_from_slice(&bytes[..length]);
                bytes = &bytes[length..];
                if self.header.len() == BLOCK {
                    if self.header.iter().all(|&b| b == 0) {
                        if let Some(sender) = self.sender.take()
                            && self.layout
                            && !self.index.is_empty()
                        {
                            let _ = sender.send(std::mem::take(&mut self.index));
                        }
                    } else if self.entry().is_none() {
                        self.sender = None;
                    }
                    self.header.clear();
                }
            }
        }
    }

    fn entry(&mut self) -> Option<()> {
        let header = &self.header;
        if &header[257..262] != b"ustar" || !matches!(header[156], 0 | b'0' | b'5') {
            return None;
        }
        let size = std::str::from_utf8(&header[124..136])
            .ok()?
            .trim_matches(['\0', ' ']);
        let size = usize::from_str_radix(size, 8).ok()?;
        self.skip = size.checked_add(archive::padding(size as u64))?;
        let name = header[..100].split(|b| *b == 0).next()?;
        let name = name.strip_prefix(b"./").unwrap_or(name);
        // A prefix or further path normalization could give a second header the same
        // effective name as index.json. Do not retry such archives.
        if header[345] != 0 || name.split(|b| *b == b'/').any(|p| p == b".." || p == b".") {
            return None;
        }
        if header[156] != b'5' {
            match name {
                b"index.json" => {
                    if !self.index.is_empty() || !(1..=MAX_INDEX).contains(&size) {
                        return None;
                    }
                    self.remaining = size;
                    self.skip -= size;
                }
                b"oci-layout" => self.layout = true,
                _ => {}
            }
        }
        Some(())
    }
}

/// How the metadata replay imports a partially saved archive.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Replay {
    /// The platforms the replay walks. Never empty: containerd reads no platform as all.
    pub(super) platforms: Vec<hafen_containerd::types::Platform>,
    /// Attestation manifests present in full whose platform a missing manifest shares, so the
    /// walk must skip them.
    pub(super) skipped: Vec<String>,
}

/// The replay for the archive's `index`, if it is a valid partial save. Each named image
/// must have a complete manifest. A missing layer, config or top-level target is an error,
/// never a reason to mask a broken archive with a different platform.
pub(super) async fn replay(containerd: &Containerd, index: &[u8]) -> Option<Replay> {
    let children = save::index_children("", index)?;
    let mut images = Vec::with_capacity(children.len());
    for child in children {
        let target = Descriptor {
            media_type: child.media_type,
            digest: child.digest,
            size: child.size,
            ..Descriptor::default()
        };
        images.push(manifests::walk(containerd, &target).await.ok()?);
    }
    plan(&images)
}

/// The replay for the manifests each named image reaches (see [`replay`]).
fn plan(images: &[Vec<Reached>]) -> Option<Replay> {
    let mut missing: Vec<Platform> = Vec::new();
    for manifest in images.iter().flatten().filter(|m| !m.available) {
        // Some of it is here: broken, not left out by the save. Without a platform in the
        // index, the filter cannot skip it.
        if manifest.content_size != 0 {
            return None;
        }
        missing.push(manifest.index_platform.clone()?);
    }
    if missing.is_empty() {
        return None;
    }
    let mut platforms: Vec<Platform> = Vec::new();
    let mut skipped = Vec::new();
    for image in images {
        let mut complete = false;
        for manifest in image.iter().filter(|m| m.available) {
            // A manifest without a platform passes the filter anyway.
            let Some(platform) = &manifest.index_platform else {
                complete |= manifest.kind == Kind::Image;
                continue;
            };
            if missing.iter().any(|m| m.matches(platform)) {
                if manifest.kind != Kind::Attestation {
                    return None;
                }
                skipped.push(manifest.digest.clone());
                continue;
            }
            complete |= manifest.kind == Kind::Image;
            if !platforms.iter().any(|p| p.matches(platform)) {
                platforms.push(platform.clone());
            }
        }
        if !complete {
            return None;
        }
    }
    (!platforms.is_empty()).then(|| Replay {
        platforms: platforms.iter().map(platform_proto).collect(),
        skipped,
    })
}

/// containerd's annotation for a referrer, whose label carries part of the digest.
const MANIFEST_SUBJECT: &str = "io.containerd.manifest.subject";

/// A child of a manifest, as containerd labels it.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Child {
    media_type: String,
    digest: String,
    annotations: BTreeMap<String, String>,
}

/// The labels containerd's import walk sets on a manifest for its configuration and layers
/// (`images.SetChildrenMappedLabels` with `images.ChildGCLabels`). `None` for anything this
/// does not mirror; the load then fails as before.
fn child_labels(manifest: &[u8]) -> Option<Vec<(String, String)>> {
    #[derive(Deserialize)]
    struct Manifest {
        config: Child,
        #[serde(default)]
        layers: Vec<Child>,
    }
    let manifest: Manifest = serde_json::from_slice(manifest).ok()?;
    let mut counts: HashMap<&str, usize> = HashMap::new();
    let mut labels = Vec::new();
    for child in std::iter::once(&manifest.config).chain(&manifest.layers) {
        if child.digest.is_empty() || child.annotations.contains_key(MANIFEST_SUBJECT) {
            return None;
        }
        let key = gc_label(&child.media_type);
        let count = counts.entry(key).or_default();
        let index = *count;
        *count += 1;
        let key = if index > 0 || key.ends_with('.') {
            format!("{key}{index}")
        } else {
            key.to_owned()
        };
        labels.push((key, child.digest.clone()));
    }
    Some(labels)
}

/// containerd's `images.ChildGCLabels` for a child that is no referrer.
fn gc_label(media_type: &str) -> &'static str {
    const CONFIGS: [&str; 4] = [
        "application/vnd.docker.container.image.v1+json",
        "application/vnd.oci.image.config.v1+json",
        "application/vnd.containerd.container.criu.checkpoint.criu.tar",
        "application/vnd.containerd.container.checkpoint.config.v1+proto",
    ];
    const MANIFESTS: [&str; 2] = [
        "application/vnd.docker.distribution.manifest.v2+json",
        "application/vnd.oci.image.manifest.v1+json",
    ];
    const LAYERS: [&str; 6] = [
        "application/vnd.docker.image.rootfs.diff.tar",
        "application/vnd.docker.image.rootfs.diff.tar.gzip",
        "application/vnd.docker.image.rootfs.foreign.diff.tar",
        "application/vnd.docker.image.rootfs.foreign.diff.tar.gzip",
        "application/vnd.docker.image.rootfs.diff.tar.zstd",
        "application/vnd.erofs.layer.v1",
    ];
    let base = media_type.split('+').next().unwrap_or_default();
    if CONFIGS.contains(&media_type) {
        "containerd.io/gc.ref.content.config"
    } else if MANIFESTS.contains(&media_type) {
        "containerd.io/gc.ref.content.m."
    } else if media_type.starts_with("application/vnd.oci.image.layer.") || LAYERS.contains(&base) {
        "containerd.io/gc.ref.content.l."
    } else {
        "containerd.io/gc.ref.content."
    }
}

/// Gives the skipped manifests the references to their content that the walk would have set,
/// so the garbage collector keeps it once the load's lease is gone. The index refers to the
/// manifests themselves: containerd labels an index's children before filtering them.
pub(super) async fn reference_children(
    containerd: &Containerd,
    skipped: &[String],
) -> Result<(), ImageError> {
    for digest in skipped {
        let blob = read_blob(containerd, digest)
            .await
            .map_err(|s| image_error(&s))?;
        let labels = child_labels(&blob).ok_or_else(|| {
            ImageError::InvalidArgument(format!("unsupported attestation manifest {digest}"))
        })?;
        let paths = labels
            .iter()
            .map(|(key, _)| format!("labels.{key}"))
            .collect();
        containerd
            .content()
            .update(UpdateRequest {
                info: Some(Info {
                    digest: digest.clone(),
                    labels: labels.into_iter().collect(),
                    ..Info::default()
                }),
                update_mask: Some(prost_types::FieldMask { paths }),
            })
            .await
            .map_err(|s| image_error(&s))?;
    }
    Ok(())
}

/// Fuzzing hook (`fuzz/`, `--cfg fuzzing`): the labels for a manifest from an archive.
#[cfg(fuzzing)]
pub(crate) fn fuzz(data: &[u8]) {
    let _ = child_labels(data);
}

pub(super) fn metadata(index: &[u8]) -> Option<Vec<u8>> {
    let mut tar = archive::file("index.json", index).ok()?;
    tar.extend(archive::file("oci-layout", archive::oci_layout()).ok()?);
    tar.extend_from_slice(&archive::trailer());
    Some(tar)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capture(archive: &[u8], chunk: usize) -> Option<Vec<u8>> {
        let (sender, mut receiver) = oneshot::channel();
        let mut capture = Capture::new(Some(sender));
        for part in archive.chunks(chunk) {
            capture.observe(part);
        }
        receiver.try_recv().ok()
    }

    /// A manifest of a saved index: present in full or absent (`content_size` 0).
    fn manifest(digest: &str, platform: &str, kind: Kind, available: bool) -> Reached {
        Reached {
            media_type: "application/vnd.oci.image.manifest.v1+json".into(),
            digest: digest.into(),
            size: 500,
            index_platform: Some(Platform::parse(platform).expect("platform")),
            kind,
            attests: None,
            available,
            content_size: if available { 1000 } else { 0 },
            config: None,
        }
    }

    fn proto(platform: &str) -> hafen_containerd::types::Platform {
        platform_proto(&Platform::parse(platform).expect("platform"))
    }

    /// The index `docker image save alpine:latest` writes on an arm64 Docker 29 (#122): every
    /// image and attestation of the registry's index, of which only arm64's are present.
    fn docker_alpine() -> Vec<Reached> {
        vec![
            manifest("sha256:amd64", "linux/amd64", Kind::Image, false),
            manifest("sha256:arm64", "linux/arm64/v8", Kind::Image, true),
            manifest(
                "sha256:att-amd64",
                "unknown/unknown",
                Kind::Attestation,
                false,
            ),
            manifest(
                "sha256:att-arm64",
                "unknown/unknown",
                Kind::Attestation,
                true,
            ),
        ]
    }

    #[test]
    fn a_partial_save_with_attestations_skips_the_shared_unknown_platform() {
        let replay = plan(&[docker_alpine()]).expect("a valid partial save");
        assert_eq!(replay.platforms, [proto("linux/arm64/v8")]);
        assert_eq!(replay.skipped, ["sha256:att-arm64"]);
    }

    #[test]
    fn a_partial_save_without_attestations_lists_its_platforms() {
        let busybox = vec![
            manifest("sha256:amd64", "linux/amd64", Kind::Image, false),
            manifest("sha256:arm64", "linux/arm64", Kind::Image, true),
            manifest("sha256:armv7", "linux/arm/v7", Kind::Image, true),
        ];
        let replay = plan(&[busybox]).expect("a valid partial save");
        assert_eq!(
            replay.platforms,
            [proto("linux/arm64"), proto("linux/arm/v7")]
        );
        assert_eq!(replay.skipped, Vec::<String>::new());
    }

    #[test]
    fn present_attestations_of_present_images_are_walked() {
        // Only an image is missing; no attestation shares a platform with it.
        let mut index = docker_alpine();
        index[2].available = true;
        index[2].content_size = 1000;
        let replay = plan(&[index]).expect("a valid partial save");
        assert_eq!(
            replay.platforms,
            [proto("linux/arm64/v8"), proto("unknown/unknown")]
        );
        assert_eq!(replay.skipped, Vec::<String>::new());
    }

    #[test]
    fn no_replay_for_a_complete_or_broken_save() {
        let mut complete = docker_alpine();
        for manifest in &mut complete {
            manifest.available = true;
            manifest.content_size = 1000;
        }
        assert_eq!(plan(&[complete]), None, "nothing is missing");

        let mut broken_image = docker_alpine();
        broken_image[1].available = false;
        assert_eq!(plan(&[broken_image]), None, "arm64 lacks a layer or config");

        let mut broken_attestation = docker_alpine();
        broken_attestation[3].available = false;
        assert_eq!(
            plan(&[broken_attestation]),
            None,
            "the present attestation lacks content"
        );

        let mut missing_target = docker_alpine();
        missing_target[0].index_platform = None;
        assert_eq!(plan(&[missing_target]), None, "no platform to skip it by");

        let only_attestations = vec![
            manifest("sha256:amd64", "linux/amd64", Kind::Image, false),
            manifest(
                "sha256:att-amd64",
                "unknown/unknown",
                Kind::Attestation,
                true,
            ),
        ];
        assert_eq!(plan(&[only_attestations]), None, "no image is complete");

        let one_complete = vec![
            manifest("sha256:arm64", "linux/arm64", Kind::Image, true),
            manifest("sha256:amd64", "linux/amd64", Kind::Image, false),
        ];
        let none_complete = vec![manifest("sha256:s390x", "linux/s390x", Kind::Image, false)];
        assert_eq!(
            plan(&[one_complete, none_complete]),
            None,
            "every named image needs a complete manifest"
        );
    }

    #[test]
    fn a_present_image_is_never_skipped() {
        // The filter cannot keep two arm64 manifests apart; the present one would not be
        // unpacked, so the load fails instead.
        let mut index = docker_alpine();
        index[0].index_platform = Some(Platform::parse("linux/arm64").expect("platform"));
        assert_eq!(plan(&[index]), None);
    }

    #[test]
    fn labels_children_as_containerds_import_walk() {
        let attestation = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": "sha256:c", "size": 1},
            "layers": [
                {"mediaType": "application/vnd.in-toto+json", "digest": "sha256:p", "size": 1,
                 "annotations": {"in-toto.io/predicate-type": "https://slsa.dev/provenance/v0.2"}},
                {"mediaType": "application/vnd.in-toto+json", "digest": "sha256:s", "size": 1},
            ],
        });
        assert_eq!(
            child_labels(attestation.to_string().as_bytes()),
            Some(vec![
                (
                    "containerd.io/gc.ref.content.config".into(),
                    "sha256:c".into()
                ),
                ("containerd.io/gc.ref.content.0".into(), "sha256:p".into()),
                ("containerd.io/gc.ref.content.1".into(), "sha256:s".into()),
            ])
        );
        let image = serde_json::json!({
            "config": {"mediaType": "application/vnd.docker.container.image.v1+json", "digest": "sha256:c"},
            "layers": [
                {"mediaType": "application/vnd.oci.image.layer.v1.tar+gzip", "digest": "sha256:a"},
                {"mediaType": "application/vnd.docker.image.rootfs.diff.tar.gzip", "digest": "sha256:b"},
                {"mediaType": "application/vnd.oci.image.layer.v1.tar+zstd+encrypted", "digest": "sha256:e"},
                {"mediaType": "application/x-unknown", "digest": "sha256:u"},
            ],
        });
        assert_eq!(
            child_labels(image.to_string().as_bytes()),
            Some(vec![
                (
                    "containerd.io/gc.ref.content.config".into(),
                    "sha256:c".into()
                ),
                ("containerd.io/gc.ref.content.l.0".into(), "sha256:a".into()),
                ("containerd.io/gc.ref.content.l.1".into(), "sha256:b".into()),
                ("containerd.io/gc.ref.content.l.2".into(), "sha256:e".into()),
                ("containerd.io/gc.ref.content.0".into(), "sha256:u".into()),
            ])
        );
    }

    #[test]
    fn no_labels_for_what_is_not_mirrored() {
        let referrer = serde_json::json!({
            "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": "sha256:c"},
            "layers": [{"mediaType": "application/vnd.in-toto+json", "digest": "sha256:p",
                        "annotations": {MANIFEST_SUBJECT: "sha256:s"}}],
        });
        assert_eq!(child_labels(referrer.to_string().as_bytes()), None);
        assert_eq!(child_labels(b"{}"), None, "no config");
        assert_eq!(child_labels(b"not json"), None);
    }

    #[test]
    fn keeps_only_the_index_across_arbitrary_upload_boundaries() {
        let index = vec![b'X'; BLOCK + 17];
        let mut tar = archive::directories().unwrap();
        tar.extend(archive::file("blobs/sha256/ignore", &metadata(b"nested").unwrap()).unwrap());
        tar.extend(metadata(&index).unwrap());
        for chunk in [1, BLOCK - 1, BLOCK, BLOCK + 1, tar.len()] {
            assert_eq!(capture(&tar, chunk).as_deref(), Some(index.as_slice()));
        }
    }

    #[test]
    fn no_retry_for_incomplete_or_ambiguous_metadata() {
        let mut tar = archive::file("index.json", b"one").unwrap();
        assert_eq!(capture(&tar, 50), None);
        tar.extend(metadata(b"two").unwrap());
        assert_eq!(capture(&tar, BLOCK), None);
        let mut tar = metadata(b"index").unwrap();
        tar[156] = b'x';
        assert_eq!(capture(&tar, 17), None);
        assert_eq!(
            capture(&metadata(&vec![0; MAX_INDEX + 1]).unwrap(), BLOCK),
            None
        );
    }
}

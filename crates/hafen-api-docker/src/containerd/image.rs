//! Local images in containerd: resolving a Docker reference to the image, its platform manifest
//! and its config, the way `dockerd` with the containerd image store does.
//!
//! The image ID is the digest of the image's target (its index or manifest), as Docker reports it
//! with the containerd image store.

use hafen_containerd::Containerd;
use hafen_containerd::services::content::v1::{InfoRequest, ReadContentRequest};
use hafen_containerd::services::images::v1::{
    GetImageRequest, Image as ImageRecord, ListImagesRequest,
};
use serde::Deserialize;
use serde_json::Value;
use tonic::{Code, Status};

use super::reference;
use crate::containers::platform::Platform as OciPlatform;
use crate::containers::runtime::{Image, ImageConfig, ImageSource};
use crate::images::Reference;

/// The platform containers run on.
pub const OS: &str = "linux";
pub const ARCHITECTURE: &str = "arm64";

/// Largest manifest or config read into memory.
const MAX_BLOB_BYTES: usize = 16 << 20;

/// Label of a containerd container: the ID of the image (its target digest) it was created
/// from, as Moby's `Container.ImageID`. `docker rmi` checks it, not the name, which may have
/// moved to another image since.
pub const IMAGE_ID_LABEL: &str = "com.hafen.image.id";

/// Snapshotter the images are unpacked with.
pub const SNAPSHOTTER: &str = "overlayfs";

/// An image resolved down to its config for [`ARCHITECTURE`].
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedImage {
    /// The image's name in containerd (`docker.io/library/alpine:latest`).
    pub name: String,
    /// Digest of the image's target (index or manifest): the image ID.
    pub target_digest: String,
    /// Digest of the platform manifest.
    pub manifest_digest: String,
    /// Digest of the config blob.
    pub config_digest: String,
    /// The OCI image config (`architecture`, `os`, `config`, `rootfs`, `history`, …).
    pub config: Value,
}

impl ResolvedImage {
    /// The runtime defaults of the image (`config` of the OCI image config).
    pub fn image_config(&self) -> Result<ImageConfig, String> {
        match self.config.get("config") {
            None | Some(Value::Null) => Ok(ImageConfig::default()),
            Some(config) => ImageConfig::deserialize(config)
                .map_err(|error| format!("invalid image config {}: {error}", self.config_digest)),
        }
    }

    /// As the container endpoints need it.
    pub fn to_image(&self) -> Result<Image, String> {
        Ok(Image {
            id: self.target_digest.clone(),
            config: self.image_config()?,
            platform: self.platform(),
            source: Some(ImageSource {
                name: self.name.clone(),
                config_digest: self.config_digest.clone(),
            }),
        })
    }

    /// The platform the image config names (`os`, `architecture`, `variant`).
    #[must_use]
    pub fn platform(&self) -> OciPlatform {
        let field = |name: &str| {
            self.config
                .get(name)
                .and_then(Value::as_str)
                .unwrap_or_default()
        };
        OciPlatform::new(field("os"), field("architecture"), field("variant"))
    }

    /// The chain ID of the image's unpacked root file system in [`SNAPSHOTTER`], which
    /// containerd records on the config blob when it unpacks the image
    /// (`containerd.io/gc.ref.snapshot.<snapshotter>`). `None` if it is not unpacked.
    pub async fn snapshot(&self, containerd: &Containerd) -> Result<Option<String>, Status> {
        snapshot(containerd, &self.config_digest).await
    }
}

/// The chain ID of the unpacked root file system of the image whose config is `config_digest`
/// ([`ResolvedImage::snapshot`]).
pub async fn snapshot(
    containerd: &Containerd,
    config_digest: &str,
) -> Result<Option<String>, Status> {
    let info = containerd
        .retry(|c| {
            let digest = config_digest.to_owned();
            async move { c.content().info(InfoRequest { digest }).await }
        })
        .await?
        .into_inner()
        .info
        .unwrap_or_default();
    Ok(info
        .labels
        .get(&format!("containerd.io/gc.ref.snapshot.{SNAPSHOTTER}"))
        .cloned())
}

/// Which manifest of an index a resolution takes.
#[derive(Debug, Clone, Copy)]
pub enum Selection<'a> {
    /// `linux/arm64` only.
    Host,
    /// `linux/arm64` if the index has it, else the first other platform whose manifest is
    /// present (Moby's `matchAllWithPreference` for containers created without a platform).
    HostOrPresent,
    /// Exactly this platform, after normalization (`platforms.OnlyStrict`), present.
    Exactly(&'a OciPlatform),
}

/// Finds a local image as Docker does: by name (normalized), then by a unique ID prefix.
/// `Ok(None)` if there is none.
pub async fn resolve(
    containerd: &Containerd,
    reference: &str,
) -> Result<Option<ResolvedImage>, Status> {
    resolve_for(containerd, reference, Selection::Host).await
}

/// [`resolve`] with the manifest `selection` picks from an index.
pub async fn resolve_for(
    containerd: &Containerd,
    reference: &str,
    selection: Selection<'_>,
) -> Result<Option<ResolvedImage>, Status> {
    if let Some(image) = named_image(containerd, reference).await? {
        return resolve_target_for(containerd, image.name.clone(), image, selection)
            .await
            .map(Some);
    }
    let Some(prefix) = reference::id_prefix(reference) else {
        return Ok(None);
    };
    let images = containerd
        .retry(|c| async move { c.images().list(ListImagesRequest::default()).await })
        .await?
        .into_inner()
        .images;
    let mut matches = images.into_iter().filter(|image| {
        image
            .target
            .as_ref()
            .and_then(|target| target.digest.strip_prefix("sha256:"))
            .is_some_and(|hex| hex.starts_with(prefix))
    });
    let Some(first) = matches.next() else {
        return Ok(None);
    };
    // Several names may share one target; they are the same image.
    let digest = first.target.as_ref().map(|t| t.digest.clone());
    if matches.any(|other| other.target.as_ref().map(|t| t.digest.clone()) != digest) {
        return Err(Status::invalid_argument(format!(
            "multiple IDs found with provided prefix: {reference}"
        )));
    }
    resolve_target_for(containerd, first.name.clone(), first, selection)
        .await
        .map(Some)
}

/// A digest pins the content within a repository. The tag is only a hint, and the local
/// record may have been stored under a tag, a digest, or both. Use the record's actual
/// name when creating the container so containerd can keep track of the reference.
pub(super) async fn named_image(
    containerd: &Containerd,
    name: &str,
) -> Result<Option<ImageRecord>, Status> {
    if name.contains('@') {
        let Ok(reference) = Reference::parse(name) else {
            return Ok(None);
        };
        let Some(digest) = reference.digest() else {
            return Ok(None);
        };
        let repository = reference.name();
        let response = containerd
            .retry(|c| async move {
                c.images()
                    .list(ListImagesRequest {
                        filters: vec![format!("target.digest=={digest}")],
                    })
                    .await
            })
            .await?;
        return Ok(response.into_inner().images.into_iter().find(|image| {
            image.target.as_ref().is_some_and(|t| t.digest == digest)
                && Reference::parse(&image.name).is_ok_and(|stored| stored.name() == repository)
        }));
    }
    let Some(name) = reference::normalize(name) else {
        return Ok(None);
    };
    get(containerd, &name).await
}

pub(super) async fn get(
    containerd: &Containerd,
    name: &str,
) -> Result<Option<ImageRecord>, Status> {
    let result = containerd
        .retry(|c| {
            let name = name.to_owned();
            async move { c.images().get(GetImageRequest { name }).await }
        })
        .await;
    match result {
        Ok(response) => Ok(response.into_inner().image),
        Err(status) if status.code() == Code::NotFound => Ok(None),
        Err(status) => Err(status),
    }
}

/// Resolves the image record `image` (named `name`) to its platform manifest and config.
pub(crate) async fn resolve_target(
    containerd: &Containerd,
    name: String,
    image: hafen_containerd::services::images::v1::Image,
) -> Result<ResolvedImage, Status> {
    resolve_target_for(containerd, name, image, Selection::Host).await
}

/// [`resolve_target`] with the manifest `selection` picks from an index.
pub(crate) async fn resolve_target_for(
    containerd: &Containerd,
    name: String,
    image: hafen_containerd::services::images::v1::Image,
    selection: Selection<'_>,
) -> Result<ResolvedImage, Status> {
    let target = image
        .target
        .ok_or_else(|| Status::failed_precondition(format!("image {name} has no target")))?;
    let mut descriptor = (target.media_type.clone(), target.digest.clone());
    let mut blob = read_blob(containerd, &descriptor.1).await?;
    // An index may nest one more index (rare); more is not followed.
    for _ in 0..3 {
        match parse_manifest(&descriptor.0, &blob).map_err(Status::failed_precondition)? {
            Manifest::Index(entries) => {
                (descriptor, blob) = first_present(containerd, &entries, selection).await?;
            }
            Manifest::Image { config_digest } => {
                let config = read_blob(containerd, &config_digest).await?;
                let config = serde_json::from_slice(&config).map_err(|error| {
                    Status::failed_precondition(format!(
                        "invalid image config {config_digest}: {error}"
                    ))
                })?;
                return Ok(ResolvedImage {
                    name,
                    target_digest: target.digest,
                    manifest_digest: descriptor.1,
                    config_digest,
                    config,
                });
            }
        }
    }
    Err(Status::failed_precondition(format!(
        "image {name}: manifest indexes nest too deep"
    )))
}

/// The first of the index's `entries` that `selection` accepts and whose manifest is in the
/// content store, with that manifest.
async fn first_present(
    containerd: &Containerd,
    entries: &[IndexEntry],
    selection: Selection<'_>,
) -> Result<((String, String), Vec<u8>), Status> {
    let mut missing = None;
    for candidate in candidates(entries, selection) {
        match read_blob(containerd, &candidate.1).await {
            Ok(blob) => return Ok((candidate, blob)),
            Err(status) if status.code() == Code::NotFound => missing = Some(status),
            Err(status) => return Err(status),
        }
    }
    Err(missing.unwrap_or_else(|| {
        Status::not_found(match selection {
            Selection::Host => {
                format!("no matching manifest for {OS}/{ARCHITECTURE} in the manifest list entries")
            }
            Selection::Exactly(platform) => {
                format!("no matching manifest for {platform} in the manifest list entries")
            }
            Selection::HostOrPresent => "the image provides no platform".to_owned(),
        })
    }))
}

/// A blob of the content store, whole. Idempotent, so retried on connection errors.
pub async fn read_blob(containerd: &Containerd, digest: &str) -> Result<Vec<u8>, Status> {
    containerd
        .retry(|c| {
            let digest = digest.to_owned();
            async move {
                let mut stream = c
                    .content()
                    .read(ReadContentRequest {
                        digest: digest.clone(),
                        offset: 0,
                        size: 0,
                    })
                    .await?
                    .into_inner();
                let mut blob = Vec::new();
                while let Some(chunk) = stream.message().await? {
                    blob.extend_from_slice(&chunk.data);
                    if blob.len() > MAX_BLOB_BYTES {
                        return Err(Status::resource_exhausted(format!(
                            "blob {digest} is larger than {MAX_BLOB_BYTES} bytes"
                        )));
                    }
                }
                Ok(blob)
            }
        })
        .await
}

/// A parsed manifest blob.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Manifest {
    /// An index (manifest list): `(media type, digest, platform)` of each entry.
    Index(Vec<IndexEntry>),
    /// An image manifest.
    Image { config_digest: String },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct IndexEntry {
    media_type: String,
    digest: String,
    platform: Option<Platform>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
struct Platform {
    architecture: String,
    os: String,
    variant: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawManifest {
    #[serde(default)]
    media_type: String,
    manifests: Option<Vec<IndexEntry>>,
    config: Option<IndexEntry>,
}

fn is_index(media_type: &str) -> bool {
    matches!(
        media_type,
        "application/vnd.oci.image.index.v1+json"
            | "application/vnd.docker.distribution.manifest.list.v2+json"
    )
}

/// Parses an index or image manifest; `media_type` is the descriptor's, the blob's own field
/// and its shape decide when that is empty.
fn parse_manifest(media_type: &str, blob: &[u8]) -> Result<Manifest, String> {
    let raw: RawManifest =
        serde_json::from_slice(blob).map_err(|error| format!("invalid manifest: {error}"))?;
    let media_type = if media_type.is_empty() {
        raw.media_type.as_str()
    } else {
        media_type
    };
    if let Some(manifests) = raw
        .manifests
        .filter(|_| is_index(media_type) || raw.config.is_none())
    {
        return Ok(Manifest::Index(manifests));
    }
    match raw.config {
        Some(config) if !config.digest.is_empty() => Ok(Manifest::Image {
            config_digest: config.digest,
        }),
        _ => Err("manifest without a config".to_owned()),
    }
}

/// The entry for `linux/arm64` of an index, with the platform normalized as containerd does
/// (`aarch64`, variant `v8` or none).
fn select_platform(entries: &[IndexEntry]) -> Option<(String, String)> {
    let guest = crate::images::Platform::guest();
    entries
        .iter()
        .find(|entry| {
            entry.platform.as_ref().is_some_and(|p| {
                guest.matches(&crate::images::Platform {
                    os: p.os.clone(),
                    architecture: p.architecture.clone(),
                    variant: p.variant.clone(),
                })
            })
        })
        .map(|entry| (entry.media_type.clone(), entry.digest.clone()))
}

/// The entries `selection` accepts, in the order to try them: `(media type, digest)`.
fn candidates(entries: &[IndexEntry], selection: Selection<'_>) -> Vec<(String, String)> {
    let descriptor = |entry: &IndexEntry| (entry.media_type.clone(), entry.digest.clone());
    let platform = |entry: &IndexEntry| {
        entry
            .platform
            .as_ref()
            .map(|p| OciPlatform::new(&p.os, &p.architecture, &p.variant))
    };
    match selection {
        Selection::Host => select_platform(entries).into_iter().collect(),
        Selection::Exactly(wanted) => entries
            .iter()
            .filter(|entry| platform(entry).is_some_and(|p| wanted.matches_strictly(&p)))
            .map(descriptor)
            .collect(),
        Selection::HostOrPresent => {
            let host = select_platform(entries);
            // Attestation manifests (`unknown/unknown`) are not images.
            let others = entries
                .iter()
                .filter(|entry| {
                    platform(entry).is_none_or(|p| p.os != "unknown" && !p.os.is_empty())
                })
                .map(descriptor)
                .filter(|candidate| host.as_ref() != Some(candidate));
            host.clone().into_iter().chain(others).collect()
        }
    }
}

/// Fuzzing hook (`fuzz/`, `--cfg fuzzing`): manifest and index parsing, platform selection
/// and the image config, as [`resolve_target`] does them on blobs from a registry.
#[cfg(fuzzing)]
pub(crate) fn fuzz(media_type: &str, blob: &[u8]) {
    if let Ok(Manifest::Index(entries)) = parse_manifest(media_type, blob) {
        let _ = select_platform(&entries);
    }
    if let Ok(config) = serde_json::from_slice::<Value>(blob) {
        let resolved = ResolvedImage {
            name: String::new(),
            target_digest: String::new(),
            manifest_digest: String::new(),
            config_digest: String::new(),
            config,
        };
        let _ = resolved.to_image();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_an_index_and_picks_arm64() {
        let index = br#"{
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.index.v1+json",
            "manifests": [
                {"mediaType": "application/vnd.oci.image.manifest.v1+json", "digest": "sha256:amd",
                 "platform": {"architecture": "amd64", "os": "linux"}},
                {"mediaType": "application/vnd.oci.image.manifest.v1+json", "digest": "sha256:v7",
                 "platform": {"architecture": "arm", "os": "linux", "variant": "v7"}},
                {"mediaType": "application/vnd.oci.image.manifest.v1+json", "digest": "sha256:arm",
                 "platform": {"architecture": "arm64", "os": "linux", "variant": "v8"}},
                {"mediaType": "application/vnd.oci.image.manifest.v1+json", "digest": "sha256:att",
                 "platform": {"architecture": "unknown", "os": "unknown"}}
            ]
        }"#;
        let Ok(Manifest::Index(entries)) = parse_manifest("", index) else {
            panic!("an index");
        };
        assert_eq!(entries.len(), 4);
        assert_eq!(
            select_platform(&entries),
            Some((
                "application/vnd.oci.image.manifest.v1+json".to_owned(),
                "sha256:arm".to_owned()
            ))
        );
        assert_eq!(select_platform(&entries[..2]), None);
    }

    #[test]
    fn candidates_follow_the_selection() {
        let index = br#"{"manifests": [
            {"mediaType": "m", "digest": "sha256:amd",
             "platform": {"architecture": "amd64", "os": "linux"}},
            {"mediaType": "m", "digest": "sha256:v7",
             "platform": {"architecture": "arm", "os": "linux", "variant": "v7"}},
            {"mediaType": "m", "digest": "sha256:arm",
             "platform": {"architecture": "arm64", "os": "linux", "variant": "v8"}},
            {"mediaType": "m", "digest": "sha256:att",
             "platform": {"architecture": "unknown", "os": "unknown"}}
        ]}"#;
        let Ok(Manifest::Index(entries)) = parse_manifest("", index) else {
            panic!("an index");
        };
        let digests = |selection| -> Vec<String> {
            candidates(&entries, selection)
                .into_iter()
                .map(|(_, digest)| digest)
                .collect()
        };
        assert_eq!(digests(Selection::Host), ["sha256:arm"]);
        assert_eq!(
            digests(Selection::HostOrPresent),
            ["sha256:arm", "sha256:amd", "sha256:v7"]
        );
        let amd64 = OciPlatform::parse("linux/amd64").expect("platform");
        assert_eq!(digests(Selection::Exactly(&amd64)), ["sha256:amd"]);
        let arm64 = OciPlatform::parse("linux/arm64").expect("platform");
        assert_eq!(digests(Selection::Exactly(&arm64)), ["sha256:arm"]);
        let other = OciPlatform::parse("linuxDifferentOS/arm64/v8").expect("platform");
        assert_eq!(digests(Selection::Exactly(&other)), Vec::<String>::new());
        // Only the 32-bit ARM manifest: any platform is taken without a request.
        assert_eq!(
            candidates(&entries[1..2], Selection::HostOrPresent),
            [("m".to_owned(), "sha256:v7".to_owned())]
        );
        assert_eq!(candidates(&entries[1..2], Selection::Host), Vec::new());
    }

    #[test]
    fn the_platform_comes_from_the_config() {
        let image = ResolvedImage {
            name: "docker.io/arm32v7/hello-world:latest".to_owned(),
            target_digest: "sha256:t".to_owned(),
            manifest_digest: "sha256:m".to_owned(),
            config_digest: "sha256:c".to_owned(),
            config: serde_json::json!({"os": "linux", "architecture": "arm", "variant": "v7"}),
        };
        assert_eq!(image.platform(), OciPlatform::new("linux", "arm", "v7"));
        assert_eq!(image.to_image().expect("image").platform, image.platform());
    }

    #[test]
    fn picks_aarch64_as_arm64() {
        // Moby's test images name the platform as `docker info` reports the architecture.
        let index = br#"{"manifests": [
            {"digest": "sha256:win", "platform": {"architecture": "amd64", "os": "windows"}},
            {"digest": "sha256:native", "platform": {"architecture": "aarch64", "os": "linux"}}
        ]}"#;
        let Ok(Manifest::Index(entries)) = parse_manifest("", index) else {
            panic!("an index");
        };
        assert_eq!(
            select_platform(&entries).map(|(_, digest)| digest),
            Some("sha256:native".to_owned())
        );
    }

    #[test]
    fn parses_a_docker_manifest_list_by_descriptor_type() {
        let list = br#"{"manifests": [{"digest": "sha256:a",
            "platform": {"architecture": "arm64", "os": "linux"}}]}"#;
        assert!(matches!(
            parse_manifest(
                "application/vnd.docker.distribution.manifest.list.v2+json",
                list
            ),
            Ok(Manifest::Index(_))
        ));
    }

    #[test]
    fn parses_an_image_manifest() {
        let manifest = br#"{
            "schemaVersion": 2,
            "mediaType": "application/vnd.docker.distribution.manifest.v2+json",
            "config": {"mediaType": "application/vnd.docker.container.image.v1+json",
                       "digest": "sha256:cfg", "size": 1},
            "layers": []
        }"#;
        assert_eq!(
            parse_manifest("", manifest),
            Ok(Manifest::Image {
                config_digest: "sha256:cfg".to_owned()
            })
        );
        assert!(parse_manifest("", b"{}").is_err());
        assert!(parse_manifest("", b"not json").is_err());
    }

    #[test]
    fn image_config_from_the_oci_config() {
        let image = ResolvedImage {
            name: "hafen.test/selftest:1".to_owned(),
            target_digest: "sha256:t".to_owned(),
            manifest_digest: "sha256:m".to_owned(),
            config_digest: "sha256:c".to_owned(),
            config: serde_json::json!({
                "architecture": "arm64", "os": "linux",
                "config": {"Env": ["PATH=/bin"], "Cmd": ["/bin/sh"], "Entrypoint": null,
                           "Labels": null, "WorkingDir": ""},
                "rootfs": {"type": "layers", "diff_ids": []}
            }),
        };
        let converted = image.to_image().expect("valid config");
        assert_eq!(converted.id, "sha256:t");
        assert_eq!(converted.config.env, ["PATH=/bin"]);
        assert_eq!(converted.config.cmd, Some(vec!["/bin/sh".to_owned()]));
        assert_eq!(converted.config.entrypoint, None);

        let bare = ResolvedImage {
            config: serde_json::json!({"architecture": "arm64"}),
            ..image
        };
        assert_eq!(bare.image_config(), Ok(ImageConfig::default()));
    }
}

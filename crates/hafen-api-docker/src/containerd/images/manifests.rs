//! The manifests an image record reaches, as Moby's containerd image store walks them for
//! `docker images --tree` (`manifests=1`) and `docker image inspect` with `manifests` or
//! `platform`: every manifest of its index (or the record's own manifest), whether all its
//! content is in the store, its kind (image or attestation), its platform and its sizes.
//!
//! The walk reads from containerd's content store; [`summary`] and [`choose`] are pure.

use hafen_containerd::Containerd;
use tonic::Code;

use super::save::{IndexChild, blob_size, index_children};
use super::{ImageConfig, image_error, oci, read_blob};
use crate::images::types::AttestationProperties;
use crate::images::{
    ImageError, ManifestImageData, ManifestSize, ManifestSummary, OciDescriptor, OciPlatform,
    Platform, UnpackedSize,
};

/// Indexes nested deeper than this are not followed (as in [`super::super::image`]).
const MAX_INDEX_DEPTH: usize = 3;
/// The annotations that mark a manifest as an attestation (`BuildKit`'s provenance, SBOM) and
/// name the manifest it is about.
const REFERENCE_TYPE: &str = "vnd.docker.reference.type";
const REFERENCE_DIGEST: &str = "vnd.docker.reference.digest";
const ATTESTATION: &str = "attestation-manifest";

/// What a manifest is (`image.ManifestKind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Image,
    Attestation,
}

/// One manifest reachable from a record's target.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Reached {
    pub(super) media_type: String,
    pub(super) digest: String,
    pub(super) size: i64,
    /// The platform the index names for it, if any.
    pub(super) index_platform: Option<Platform>,
    pub(super) kind: Kind,
    /// The manifest an attestation is about.
    pub(super) attests: Option<String>,
    /// The manifest, its configuration and every layer are in the store.
    pub(super) available: bool,
    /// Bytes of its content in the store: manifest, configuration, layers that are present.
    pub(super) content_size: i64,
    /// Its configuration, if available.
    pub(super) config: Option<ImageConfig>,
}

impl Reached {
    /// The platform as Moby reports it: the index's, else the configuration's.
    pub(super) fn platform(&self) -> Option<Platform> {
        self.index_platform.clone().or_else(|| {
            self.config.as_ref().map(|config| Platform {
                os: config.os.clone(),
                architecture: config.architecture.clone(),
                variant: config.variant.clone(),
            })
        })
    }

    /// The descriptor of the manifest, with the platform the index names.
    pub(super) fn descriptor(&self) -> OciDescriptor {
        OciDescriptor {
            media_type: self.media_type.clone(),
            digest: self.digest.clone(),
            size: self.size,
            platform: self.index_platform.as_ref().map(oci_platform),
        }
    }
}

fn oci_platform(platform: &Platform) -> OciPlatform {
    OciPlatform {
        architecture: platform.architecture.clone(),
        os: platform.os.clone(),
        variant: platform.variant.clone(),
    }
}

/// The platform of an index entry's `platform` object.
fn platform_of(value: Option<&serde_json::Value>) -> Option<Platform> {
    let value = value?;
    let field = |name: &str| {
        value
            .get(name)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let platform = Platform {
        os: field("os"),
        architecture: field("architecture"),
        variant: field("variant"),
    };
    (!platform.os.is_empty() || !platform.architecture.is_empty()).then_some(platform)
}

/// Every manifest `target` (an index or a manifest) reaches, in the index's order.
pub(super) async fn walk(
    containerd: &Containerd,
    target: &hafen_containerd::types::Descriptor,
) -> Result<Vec<Reached>, ImageError> {
    let mut pending = vec![(
        IndexChild {
            media_type: target.media_type.clone(),
            digest: target.digest.clone(),
            size: target.size,
            ..IndexChild::default()
        },
        0,
    )];
    let mut reached = Vec::new();
    while let Some((child, depth)) = pending.pop() {
        let blob = match read_blob(containerd, &child.digest).await {
            Ok(blob) => Some(blob),
            Err(status) if status.code() == Code::NotFound => None,
            Err(status) => return Err(image_error(&status)),
        };
        if let Some(children) = blob
            .as_deref()
            .and_then(|blob| index_children(&child.media_type, blob))
        {
            if depth < MAX_INDEX_DEPTH {
                // Reversed, so the stack visits them in the index's order.
                pending.extend(children.into_iter().map(|c| (c, depth + 1)).rev());
            }
            continue;
        }
        reached.push(reach(containerd, child, blob.as_deref()).await?);
    }
    Ok(reached)
}

/// One manifest: its kind, what of it is present and its configuration.
async fn reach(
    containerd: &Containerd,
    child: IndexChild,
    blob: Option<&[u8]>,
) -> Result<Reached, ImageError> {
    let kind = if child.annotations.get(REFERENCE_TYPE).map(String::as_str) == Some(ATTESTATION) {
        Kind::Attestation
    } else {
        Kind::Image
    };
    let mut reached = Reached {
        index_platform: platform_of(child.platform.as_ref()),
        attests: child.annotations.get(REFERENCE_DIGEST).cloned(),
        media_type: child.media_type,
        digest: child.digest,
        size: child.size,
        kind,
        available: false,
        content_size: 0,
        config: None,
    };
    let Some(blob) = blob else {
        return Ok(reached);
    };
    reached.content_size = i64::try_from(blob.len()).unwrap_or(i64::MAX);
    let Ok(manifest) = serde_json::from_slice::<oci::Manifest>(blob) else {
        return Ok(reached);
    };
    let mut available = true;
    for layer in std::iter::once(&manifest.config).chain(&manifest.layers) {
        match blob_size(containerd, &layer.digest).await {
            Ok(size) => {
                let size = i64::try_from(size).unwrap_or(i64::MAX);
                reached.content_size = reached.content_size.saturating_add(size);
            }
            Err(status) if status.code() == Code::NotFound => available = false,
            Err(status) => return Err(image_error(&status)),
        }
    }
    if available && kind == Kind::Image {
        let config = read_blob(containerd, &manifest.config.digest)
            .await
            .map_err(|s| image_error(&s))?;
        reached.config = serde_json::from_slice(&config).ok();
    }
    reached.available = available;
    Ok(reached)
}

/// `image.ManifestSummary` of a manifest; `unpacked` is its size in the snapshotter.
pub(super) fn summary(reached: &Reached, unpacked: i64) -> ManifestSummary {
    let (kind, image_data, attestation_data) = match reached.kind {
        Kind::Image => (
            "image",
            Some(ManifestImageData {
                platform: reached.platform().as_ref().map_or_else(
                    || OciPlatform {
                        architecture: String::new(),
                        os: String::new(),
                        variant: String::new(),
                    },
                    oci_platform,
                ),
                containers: Vec::new(),
                size: UnpackedSize { unpacked },
            }),
            None,
        ),
        Kind::Attestation => (
            "attestation",
            None,
            reached
                .attests
                .clone()
                .map(|digest| AttestationProperties { for_: digest }),
        ),
    };
    ManifestSummary {
        id: reached.digest.clone(),
        descriptor: reached.descriptor(),
        available: reached.available,
        size: ManifestSize {
            total: reached.content_size.saturating_add(unpacked),
            content: reached.content_size,
        },
        kind: kind.to_owned(),
        image_data,
        attestation_data,
    }
}

/// The one available image manifest for `platform` (containerd's `OnlyStrict`), as Moby's
/// inspect picks it; `None` if the image does not provide it.
pub(super) fn choose<'a>(reached: &'a [Reached], platform: &Platform) -> Option<&'a Reached> {
    reached.iter().find(|r| {
        r.kind == Kind::Image && r.available && r.platform().is_some_and(|p| platform.matches(&p))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reached(digest: &str, platform: Option<Platform>, kind: Kind, available: bool) -> Reached {
        Reached {
            media_type: "application/vnd.oci.image.manifest.v1+json".into(),
            digest: digest.into(),
            size: 500,
            index_platform: platform,
            kind,
            attests: (kind == Kind::Attestation).then(|| "sha256:1".to_owned()),
            available,
            content_size: 1000,
            config: None,
        }
    }

    fn platform(s: &str) -> Platform {
        Platform::parse(s).expect("platform")
    }

    #[test]
    fn index_platforms_are_read_from_json() {
        let json = serde_json::json!({"os": "linux", "architecture": "arm", "variant": "v7"});
        assert_eq!(platform_of(Some(&json)), Some(platform("linux/arm/v7")));
        assert_eq!(platform_of(Some(&serde_json::json!({}))), None);
        assert_eq!(platform_of(None), None);
    }

    #[test]
    fn chooses_only_an_available_image_of_the_platform() {
        let all = [
            reached(
                "sha256:a",
                Some(platform("linux/amd64")),
                Kind::Image,
                false,
            ),
            reached("sha256:b", Some(platform("linux/arm64")), Kind::Image, true),
            reached("sha256:c", None, Kind::Attestation, true),
            reached(
                "sha256:d",
                Some(platform("windows/amd64")),
                Kind::Image,
                true,
            ),
        ];
        let digest = |p: &str| choose(&all, &platform(p)).map(|r| r.digest.as_str());
        assert_eq!(digest("linux/arm64"), Some("sha256:b"));
        assert_eq!(
            digest("linux/aarch64/v8"),
            Some("sha256:b"),
            "normalized as containerd does"
        );
        assert_eq!(digest("windows/amd64"), Some("sha256:d"));
        assert_eq!(digest("linux/amd64"), None, "its content is not here");
        assert_eq!(digest("linux/arm/v7"), None);
    }

    #[test]
    fn summaries_as_moby_writes_them() {
        let image = summary(
            &reached("sha256:b", Some(platform("linux/arm64")), Kind::Image, true),
            24,
        );
        let json = serde_json::to_value(&image).expect("json");
        assert_eq!(json["ID"], "sha256:b");
        assert_eq!(json["Kind"], "image");
        assert_eq!(json["Available"], true);
        assert_eq!(
            json["Size"],
            serde_json::json!({"Total": 1024, "Content": 1000})
        );
        assert_eq!(json["Descriptor"]["platform"]["architecture"], "arm64");
        assert_eq!(json["ImageData"]["Platform"]["os"], "linux");
        assert_eq!(json["ImageData"]["Size"]["Unpacked"], 24);
        assert!(json.get("AttestationData").is_none());

        let attestation = summary(&reached("sha256:c", None, Kind::Attestation, true), 0);
        let json = serde_json::to_value(&attestation).expect("json");
        assert_eq!(json["Kind"], "attestation");
        assert_eq!(json["AttestationData"]["For"], "sha256:1");
        assert!(json.get("ImageData").is_none());
        assert!(json["Descriptor"].get("platform").is_none());
    }
}

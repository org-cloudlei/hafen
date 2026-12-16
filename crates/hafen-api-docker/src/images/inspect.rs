//! `GET /images/{name}/json` (`docker image inspect`): its options as Moby's image router reads
//! them, and the response fields that depend on the API version.

use super::save::decode_platforms;
use super::{ImageError, ImageInspect, Platform};
use crate::query::Query;
use crate::version::ApiVersion;

/// The API version that added `manifests` and `Descriptor`.
const MANIFESTS_VERSION: ApiVersion = ApiVersion::new(1, 48);
/// The API version that added `platform`.
const PLATFORM_VERSION: ApiVersion = ApiVersion::new(1, 49);

/// A validated image inspect request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InspectOptions {
    /// `manifests=1`: list the image's manifests.
    pub manifests: bool,
    /// Inspect the manifest of this platform instead of the guest's.
    pub platform: Option<Platform>,
}

impl InspectOptions {
    /// Reads the query; parameters newer than `version` are ignored, as in Moby.
    pub fn from_query(query: &Query, version: ApiVersion) -> Result<Self, ImageError> {
        let manifests = version >= MANIFESTS_VERSION && query.bool("manifests");
        let platform = if version >= PLATFORM_VERSION {
            decode_platforms(query.pairs())?
        } else {
            None
        };
        if manifests && platform.is_some() {
            return Err(ImageError::InvalidArgument(
                "conflicting options: manifests and platform options cannot both be set".into(),
            ));
        }
        Ok(Self {
            manifests,
            platform,
        })
    }
}

/// The inspect response as `version` shows it.
#[must_use]
pub fn shape(mut image: ImageInspect, version: ApiVersion) -> ImageInspect {
    if version < MANIFESTS_VERSION {
        image.descriptor = None;
        image.manifests = None;
    }
    image
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(query: &str, version: ApiVersion) -> Result<InspectOptions, ImageError> {
        InspectOptions::from_query(&Query::parse(Some(query)), version)
    }

    #[test]
    fn reads_manifests_and_platform_by_version() {
        let v151 = crate::version::MAX_VERSION;
        assert_eq!(options("", v151), Ok(InspectOptions::default()));
        assert!(options("manifests=1", v151).expect("valid").manifests);
        assert!(
            !options("manifests=1", ApiVersion::new(1, 47))
                .expect("valid")
                .manifests
        );
        let platform = "platform=%7B%22os%22%3A%22linux%22%2C%22architecture%22%3A%22amd64%22%7D";
        assert_eq!(
            options(platform, v151).expect("valid").platform,
            Some(Platform::parse("linux/amd64").expect("platform"))
        );
        assert_eq!(
            options(platform, ApiVersion::new(1, 48))
                .expect("valid")
                .platform,
            None
        );
        assert_eq!(
            options(&format!("manifests=1&{platform}"), v151),
            Err(ImageError::InvalidArgument(
                "conflicting options: manifests and platform options cannot both be set".into()
            ))
        );
        assert!(matches!(
            options("platform=%7B%22os%22%3A%22linux%22%7D", v151),
            Err(ImageError::InvalidArgument(m)) if m.contains("both OS and Architecture")
        ));
    }

    #[test]
    fn descriptor_and_manifests_need_api_1_48() {
        use crate::images::OciDescriptor;
        use crate::images::types::{GraphDriver, ImageMetadata, RootFs};
        let image = ImageInspect {
            id: "sha256:1".into(),
            repo_tags: Vec::new(),
            repo_digests: Vec::new(),
            descriptor: Some(OciDescriptor {
                media_type: "application/vnd.oci.image.index.v1+json".into(),
                digest: "sha256:1".into(),
                size: 10,
                platform: None,
            }),
            manifests: Some(Vec::new()),
            parent: String::new(),
            comment: String::new(),
            created: String::new(),
            docker_version: String::new(),
            author: String::new(),
            config: serde_json::json!({}),
            architecture: "arm64".into(),
            variant: String::new(),
            os: "linux".into(),
            os_version: String::new(),
            size: 10,
            graph_driver: GraphDriver {
                name: "overlayfs".into(),
                data: std::collections::BTreeMap::new(),
            },
            root_fs: RootFs {
                kind: "layers".into(),
                layers: Vec::new(),
            },
            metadata: ImageMetadata {
                last_tag_time: String::new(),
            },
        };
        let json = |version| serde_json::to_value(shape(image.clone(), version)).expect("json");
        let new = json(ApiVersion::new(1, 48));
        assert_eq!(new["Descriptor"]["digest"], "sha256:1");
        assert_eq!(new["Manifests"], serde_json::json!([]));
        let old = json(ApiVersion::new(1, 47));
        assert!(old.get("Descriptor").is_none() && old.get("Manifests").is_none());
    }
}

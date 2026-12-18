//! JSON shapes of the image endpoints (Moby `api/types/image`), API 1.44 and later: no
//! `VirtualSize`, `Container` or `ContainerConfig`.

use std::collections::BTreeMap;

use serde::Serialize;

/// One entry of `GET /images/{name}/history` (`image.HistoryResponseItem`), newest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct HistoryItem {
    /// The image ID for the entry of the image itself, `<missing>` for the layers below it.
    pub id: String,
    /// Unix seconds; 0 if the image does not say.
    pub created: i64,
    pub created_by: String,
    /// Familiar names of the image, on its own entry; `null` on the others.
    pub tags: Option<Vec<String>>,
    /// Bytes of the step's layer in the snapshotter; 0 for a step without a layer.
    pub size: i64,
    pub comment: String,
}

/// One entry of `GET /images/json` (`image.Summary`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct ImageSummary {
    /// `sha256:<config digest>`.
    pub id: String,
    pub parent_id: String,
    /// Familiar names with tag (`alpine:latest`).
    pub repo_tags: Vec<String>,
    /// Familiar names with the manifest digest (`alpine@sha256:…`).
    pub repo_digests: Vec<String>,
    /// Unix seconds, from the image configuration.
    pub created: i64,
    /// Bytes of the image's content in the store.
    pub size: i64,
    /// Not computed: `-1`, as Docker sends without `shared-size=1`.
    pub shared_size: i64,
    pub labels: BTreeMap<String, String>,
    /// Not computed: `-1`, as Docker sends without `containers=1`.
    pub containers: i64,
    /// The image's target (index or manifest), API 1.48.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub descriptor: Option<OciDescriptor>,
    /// The manifests present locally, API 1.47 with `manifests=1` (the CLI's tree view reads
    /// sizes from it); omitted otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifests: Option<Vec<ManifestSummary>>,
}

/// An OCI content descriptor, in OCI's JSON spelling.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OciDescriptor {
    #[serde(rename = "mediaType")]
    pub media_type: String,
    pub digest: String,
    pub size: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub platform: Option<OciPlatform>,
}

/// An OCI platform, in OCI's JSON spelling.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OciPlatform {
    pub architecture: String,
    pub os: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub variant: String,
}

/// One manifest of an image (`image.ManifestSummary`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct ManifestSummary {
    #[serde(rename = "ID")]
    pub id: String,
    pub descriptor: OciDescriptor,
    /// Is all its content present?
    pub available: bool,
    pub size: ManifestSize,
    /// `image`, `attestation` or `unknown`.
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_data: Option<ManifestImageData>,
    /// For an attestation: the manifest it is about.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attestation_data: Option<AttestationProperties>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AttestationProperties {
    /// The digest of the manifest the attestation is about.
    #[serde(rename = "For")]
    pub for_: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct ManifestSize {
    /// Content plus unpacked size.
    pub total: i64,
    /// Bytes of the manifest's content (manifest, configuration, compressed layers).
    pub content: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct ManifestImageData {
    pub platform: OciPlatform,
    pub containers: Vec<String>,
    pub size: UnpackedSize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct UnpackedSize {
    /// Not computed yet: 0.
    pub unpacked: i64,
}

/// `GET /images/{name}/json` (`image.InspectResponse`).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct ImageInspect {
    pub id: String,
    pub repo_tags: Vec<String>,
    pub repo_digests: Vec<String>,
    /// What the image's name points at (its index or manifest), or the manifest of a requested
    /// platform; API 1.48.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub descriptor: Option<OciDescriptor>,
    /// The manifests of the image, with `manifests=1` (API 1.48).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifests: Option<Vec<ManifestSummary>>,
    pub parent: String,
    pub comment: String,
    /// RFC 3339, as in the image configuration (empty if it has none).
    pub created: String,
    pub docker_version: String,
    pub author: String,
    /// The image configuration's `config` object, as stored.
    pub config: serde_json::Value,
    pub architecture: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub variant: String,
    pub os: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub os_version: String,
    pub size: i64,
    pub graph_driver: GraphDriver,
    #[serde(rename = "RootFS")]
    pub root_fs: RootFs,
    pub metadata: ImageMetadata,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct GraphDriver {
    pub name: String,
    pub data: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct RootFs {
    #[serde(rename = "Type")]
    pub kind: String,
    /// The uncompressed layer digests (`diff_ids`).
    pub layers: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct ImageMetadata {
    /// When the image was last tagged; Hafen does not track it (empty, omitted by Docker too).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub last_tag_time: String,
}

/// One entry of `DELETE /images/{name}` (`image.DeleteResponse`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum DeleteItem {
    /// A name that was removed.
    Untagged(String),
    /// An image whose content was removed.
    Deleted(String),
}

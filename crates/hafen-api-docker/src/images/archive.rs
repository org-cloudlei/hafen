//! The layout of a `docker save` archive, as Docker writes it with the containerd image store:
//! an OCI image layout (`oci-layout`, `index.json`, `blobs/sha256/…`) that also carries Docker's
//! `manifest.json`, so both `docker load` implementations (Docker's classic store reads
//! `manifest.json`, containerd's importer `index.json`) accept it.
//!
//! Pure: the tar headers and the JSON files. The blobs come from the image store, which streams
//! them between the headers this module writes.

use std::collections::BTreeMap;

use serde::Serialize;

use super::{ImageError, Reference};

/// Size of a tar block; headers and padded contents are multiples of it.
pub const BLOCK: usize = 512;

/// `org.opencontainers.image.ref.name`: the tag of an `index.json` entry.
const OCI_REF_NAME: &str = "org.opencontainers.image.ref.name";
/// `io.containerd.image.name`: the full name of an `index.json` entry (containerd's importer
/// names the image after it).
const CONTAINERD_IMAGE_NAME: &str = "io.containerd.image.name";
const OCI_INDEX: &str = "application/vnd.oci.image.index.v1+json";

/// A content descriptor (`mediaType`, `digest`, `size`, and the `platform` of a manifest picked
/// from an index).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Descriptor {
    #[serde(rename = "mediaType")]
    pub media_type: String,
    pub digest: String,
    pub size: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub platform: Option<serde_json::Value>,
}

/// One image to save.
#[derive(Debug, Clone, PartialEq)]
pub struct SavedImage {
    /// What the image's name points at: its index or manifest.
    pub target: Descriptor,
    /// Full names (`docker.io/library/alpine:3`) to give it; empty when saved by id.
    pub names: Vec<String>,
    /// The manifest of the saved platform.
    pub manifest: String,
    /// Its configuration and layers, in order.
    pub config: String,
    pub layers: Vec<String>,
}

/// The path of a blob: `blobs/sha256/<hex>`. Only well-formed SHA-256 digests are accepted, so a
/// digest from the store can never escape the directory.
pub fn blob_path(digest: &str) -> Result<String, ImageError> {
    match digest.strip_prefix("sha256:") {
        Some(hex)
            if hex.len() == 64
                && hex
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) =>
        {
            Ok(format!("blobs/sha256/{hex}"))
        }
        _ => Err(ImageError::Internal(format!(
            "cannot save content with digest {digest:?}"
        ))),
    }
}

/// What a tar entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Directory,
}

/// The ustar header of one entry. Names are at most 100 bytes (all of this layout's are).
pub fn header(name: &str, size: u64, kind: EntryKind) -> Result<[u8; BLOCK], ImageError> {
    let mut block = [0u8; BLOCK];
    if name.len() > 100 {
        return Err(ImageError::Internal(format!(
            "tar entry name {name} is too long"
        )));
    }
    block[..name.len()].copy_from_slice(name.as_bytes());
    let (mode, flag) = match kind {
        EntryKind::File => (0o644, b'0'),
        EntryKind::Directory => (0o755, b'5'),
    };
    octal(&mut block[100..108], mode);
    octal(&mut block[108..116], 0); // uid
    octal(&mut block[116..124], 0); // gid
    if size >= 1 << 33 {
        // Larger than the 11 octal digits hold: GNU's base-256 form, which Go's reader accepts.
        block[124] = 0x80;
        block[128..136].copy_from_slice(&size.to_be_bytes());
    } else {
        octal(&mut block[124..136], size);
    }
    octal(&mut block[136..148], 0); // mtime
    block[156] = flag;
    block[257..263].copy_from_slice(b"ustar\0");
    block[263..265].copy_from_slice(b"00");
    // The checksum is computed with its own field as spaces.
    block[148..156].fill(b' ');
    let sum: u32 = block.iter().map(|&b| u32::from(b)).sum();
    octal(&mut block[148..155], u64::from(sum));
    block[155] = b' ';
    Ok(block)
}

/// Writes `value` as zero-padded octal into `field`, NUL-terminated.
fn octal(field: &mut [u8], value: u64) {
    let digits = field.len() - 1;
    let text = format!("{value:0digits$o}");
    field[..digits].copy_from_slice(&text.as_bytes()[text.len() - digits..]);
    field[digits] = 0;
}

/// Zero bytes after a file of `size` bytes, up to the next block.
#[must_use]
pub fn padding(size: u64) -> usize {
    let rest = usize::try_from(size % BLOCK as u64).unwrap_or(0);
    if rest == 0 { 0 } else { BLOCK - rest }
}

/// The end of an archive: two zero blocks.
#[must_use]
pub fn trailer() -> [u8; 2 * BLOCK] {
    [0; 2 * BLOCK]
}

/// One complete entry (header, contents, padding).
pub fn file(name: &str, contents: &[u8]) -> Result<Vec<u8>, ImageError> {
    let size = contents.len() as u64;
    let mut entry = header(name, size, EntryKind::File)?.to_vec();
    entry.extend_from_slice(contents);
    entry.resize(entry.len() + padding(size), 0);
    Ok(entry)
}

#[derive(Serialize)]
struct IndexEntry<'a> {
    #[serde(flatten)]
    descriptor: &'a Descriptor,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    annotations: BTreeMap<&'static str, String>,
}

#[derive(Serialize)]
struct Index<'a> {
    #[serde(rename = "schemaVersion")]
    schema_version: u32,
    #[serde(rename = "mediaType")]
    media_type: &'static str,
    manifests: Vec<IndexEntry<'a>>,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct DockerManifest {
    config: String,
    repo_tags: Option<Vec<String>>,
    layers: Vec<String>,
}

/// `index.json`: one entry per name (an image saved by id gets one without a name).
#[must_use]
pub fn index_json(images: &[SavedImage]) -> Vec<u8> {
    let mut manifests = Vec::new();
    for image in images {
        if image.names.is_empty() {
            manifests.push(IndexEntry {
                descriptor: &image.target,
                annotations: BTreeMap::new(),
            });
        }
        for name in &image.names {
            let mut annotations = BTreeMap::new();
            annotations.insert(CONTAINERD_IMAGE_NAME, name.clone());
            if let Ok(reference) = Reference::parse(name)
                && let Some(tag) = reference.tag()
            {
                annotations.insert(OCI_REF_NAME, tag.to_owned());
            }
            manifests.push(IndexEntry {
                descriptor: &image.target,
                annotations,
            });
        }
    }
    serde_json::to_vec(&Index {
        schema_version: 2,
        media_type: OCI_INDEX,
        manifests,
    })
    .unwrap_or_default()
}

/// Docker's `manifest.json`: one entry per platform manifest with the familiar tagged names of
/// every image saved with it (`null` if none).
pub fn manifest_json(images: &[SavedImage]) -> Result<Vec<u8>, ImageError> {
    let mut entries: Vec<(&str, DockerManifest)> = Vec::new();
    for image in images {
        let tags = image.names.iter().filter_map(|name| {
            let reference = Reference::parse(name).ok()?;
            let tag = reference.tag()?;
            Some(reference.with_tag(tag).familiar())
        });
        let i = if let Some(i) = entries.iter().position(|(m, _)| *m == image.manifest) {
            i
        } else {
            let layers = image
                .layers
                .iter()
                .map(|l| blob_path(l))
                .collect::<Result<_, _>>()?;
            entries.push((
                &image.manifest,
                DockerManifest {
                    config: blob_path(&image.config)?,
                    repo_tags: None,
                    layers,
                },
            ));
            entries.len() - 1
        };
        let entry = &mut entries[i].1;
        for tag in tags {
            let repo_tags = entry.repo_tags.get_or_insert_with(Vec::new);
            if !repo_tags.contains(&tag) {
                repo_tags.push(tag);
            }
        }
    }
    let manifests: Vec<DockerManifest> = entries.into_iter().map(|(_, m)| m).collect();
    serde_json::to_vec(&manifests).map_err(|error| ImageError::Internal(error.to_string()))
}

/// `oci-layout`.
#[must_use]
pub fn oci_layout() -> &'static [u8] {
    br#"{"imageLayoutVersion":"1.0.0"}"#
}

/// The files after the blobs, in archive order: `index.json`, `manifest.json`, `oci-layout`.
/// They come last, so an archive cut off while the blobs stream has no manifest and is refused
/// by `docker load` instead of loading part of an image.
pub fn metadata(images: &[SavedImage]) -> Result<Vec<u8>, ImageError> {
    let mut tail = file("index.json", &index_json(images))?;
    tail.extend(file("manifest.json", &manifest_json(images)?)?);
    tail.extend(file("oci-layout", oci_layout())?);
    tail.extend_from_slice(&trailer());
    Ok(tail)
}

/// The directory entries before the blobs.
pub fn directories() -> Result<Vec<u8>, ImageError> {
    let mut head = header("blobs/", 0, EntryKind::Directory)?.to_vec();
    head.extend_from_slice(&header("blobs/sha256/", 0, EntryKind::Directory)?);
    Ok(head)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digest(c: char) -> String {
        format!("sha256:{}", c.to_string().repeat(64))
    }

    fn image(names: &[&str]) -> SavedImage {
        SavedImage {
            target: Descriptor {
                media_type: OCI_INDEX.to_owned(),
                digest: digest('a'),
                size: 10,
                platform: None,
            },
            names: names.iter().map(|&n| n.to_owned()).collect(),
            manifest: digest('b'),
            config: digest('c'),
            layers: vec![digest('d'), digest('e')],
        }
    }

    /// The entries of a tar: (name, type flag, contents). A minimal reader for the tests.
    fn entries(tar: &[u8]) -> Vec<(String, u8, Vec<u8>)> {
        let mut entries = Vec::new();
        let mut at = 0;
        while at + BLOCK <= tar.len() {
            let block = &tar[at..at + BLOCK];
            if block.iter().all(|&b| b == 0) {
                break;
            }
            let name = String::from_utf8_lossy(&block[..100])
                .trim_end_matches('\0')
                .to_owned();
            let size_text = String::from_utf8_lossy(&block[124..135]).into_owned();
            let size = usize::from_str_radix(&size_text, 8).expect("octal size");
            // The checksum covers the header with its field as spaces.
            let mut copy = block.to_vec();
            copy[148..156].fill(b' ');
            let sum: u32 = copy.iter().map(|&b| u32::from(b)).sum();
            let stored = u32::from_str_radix(
                String::from_utf8_lossy(&block[148..155]).trim_end_matches('\0'),
                8,
            )
            .expect("octal checksum");
            assert_eq!(sum, stored, "checksum of {name}");
            let contents = tar[at + BLOCK..at + BLOCK + size].to_vec();
            entries.push((name, block[156], contents));
            at += BLOCK + size + padding(size as u64);
        }
        assert_eq!(&tar[at..], &[0; 2 * BLOCK], "ends with the trailer");
        entries
    }

    #[test]
    fn headers_are_ustar() {
        let block = header("blobs/sha256/abc", 1234, EntryKind::File).expect("short name");
        assert_eq!(&block[124..136], b"00000002322\0");
        assert_eq!(&block[257..265], b"ustar\x0000");
        assert_eq!(block[156], b'0');
        let dir = header("blobs/", 0, EntryKind::Directory).expect("short name");
        assert_eq!((dir[156], &dir[100..108]), (b'5', &b"0000755\0"[..]));
        assert!(header(&"x".repeat(101), 0, EntryKind::File).is_err());
        // Beyond 8 GiB the size is binary.
        let big = header("big", 1 << 34, EntryKind::File).expect("short name");
        assert_eq!(big[124], 0x80);
        assert_eq!(&big[128..136], &(1u64 << 34).to_be_bytes());
    }

    #[test]
    fn padding_fills_the_last_block() {
        assert_eq!(padding(0), 0);
        assert_eq!(padding(1), 511);
        assert_eq!(padding(512), 0);
        assert_eq!(padding(513), 511);
    }

    #[test]
    fn blob_paths_only_for_sha256() {
        assert_eq!(
            blob_path(&digest('f')).expect("valid"),
            format!("blobs/sha256/{}", "f".repeat(64))
        );
        assert!(blob_path("sha256:../../etc/passwd").is_err());
        assert!(blob_path(&format!("sha512:{}", "a".repeat(128))).is_err());
        assert!(blob_path(&format!("sha256:{}", "A".repeat(64))).is_err());
    }

    #[test]
    fn names_go_into_both_indexes() {
        let images = [image(&[
            "docker.io/library/alpine:3",
            "ghcr.io/o/app:v1",
            "docker.io/library/alpine@sha256:0000000000000000000000000000000000000000000000000000000000000000",
        ])];
        let index: serde_json::Value = serde_json::from_slice(&index_json(&images)).expect("json");
        assert_eq!(index["schemaVersion"], 2);
        let manifests = index["manifests"].as_array().expect("array");
        assert_eq!(manifests.len(), 3);
        assert_eq!(manifests[0]["digest"], digest('a'));
        assert_eq!(manifests[0]["mediaType"], OCI_INDEX);
        assert_eq!(
            manifests[0]["annotations"],
            serde_json::json!({
                "io.containerd.image.name": "docker.io/library/alpine:3",
                "org.opencontainers.image.ref.name": "3"
            })
        );
        assert!(manifests[2]["annotations"].get(OCI_REF_NAME).is_none());

        let docker: serde_json::Value =
            serde_json::from_slice(&manifest_json(&images).expect("valid")).expect("json");
        assert_eq!(
            docker,
            serde_json::json!([{
                "Config": format!("blobs/sha256/{}", "c".repeat(64)),
                "RepoTags": ["alpine:3", "ghcr.io/o/app:v1"],
                "Layers": [
                    format!("blobs/sha256/{}", "d".repeat(64)),
                    format!("blobs/sha256/{}", "e".repeat(64)),
                ],
            }])
        );
    }

    #[test]
    fn an_image_saved_by_id_has_no_names() {
        let images = [image(&[])];
        let index: serde_json::Value = serde_json::from_slice(&index_json(&images)).expect("json");
        assert!(index["manifests"][0].get("annotations").is_none());
        let docker: serde_json::Value =
            serde_json::from_slice(&manifest_json(&images).expect("valid")).expect("json");
        assert_eq!(docker[0]["RepoTags"], serde_json::Value::Null);
    }

    /// `docker save --platform`: the platform's manifest is the saved image, listed with the
    /// platform its index gave it, and `manifest.json` points at it.
    #[test]
    fn a_platform_manifest_is_saved_as_the_image() {
        let platform = serde_json::json!({"architecture": "arm64", "os": "linux", "variant": "v8"});
        let mut saved = image(&["docker.io/library/busybox:latest"]);
        saved.target = Descriptor {
            media_type: "application/vnd.oci.image.manifest.v1+json".to_owned(),
            digest: digest('b'),
            size: 20,
            platform: Some(platform.clone()),
        };
        let index: serde_json::Value =
            serde_json::from_slice(&index_json(&[saved.clone()])).expect("json");
        let entry = &index["manifests"][0];
        assert_eq!(entry["digest"], digest('b'));
        assert_eq!(entry["platform"], platform);
        assert_eq!(
            entry["annotations"]["org.opencontainers.image.ref.name"],
            "latest"
        );
        let docker: serde_json::Value =
            serde_json::from_slice(&manifest_json(&[saved]).expect("valid")).expect("json");
        assert_eq!(docker[0]["RepoTags"], serde_json::json!(["busybox:latest"]));
        // Without a platform the field is left out, as for a record's own target.
        let index: serde_json::Value =
            serde_json::from_slice(&index_json(&[image(&[])])).expect("json");
        assert!(index["manifests"][0].get("platform").is_none());
    }

    #[test]
    fn images_with_one_manifest_share_an_entry() {
        let images = [
            image(&["docker.io/library/a:1"]),
            image(&["docker.io/library/b:2"]),
        ];
        let docker: serde_json::Value =
            serde_json::from_slice(&manifest_json(&images).expect("valid")).expect("json");
        assert_eq!(docker.as_array().map(Vec::len), Some(1));
        assert_eq!(docker[0]["RepoTags"], serde_json::json!(["a:1", "b:2"]));
    }

    #[test]
    fn the_archive_is_a_valid_tar_with_metadata_last() {
        let images = [image(&["docker.io/library/alpine:3"])];
        let mut tar = directories().expect("valid");
        let blob = b"layer bytes";
        tar.extend_from_slice(
            &header(
                &blob_path(&digest('d')).expect("valid"),
                blob.len() as u64,
                EntryKind::File,
            )
            .expect("valid"),
        );
        tar.extend_from_slice(blob);
        tar.resize(tar.len() + padding(blob.len() as u64), 0);
        tar.extend(metadata(&images).expect("valid"));
        assert_eq!(tar.len() % BLOCK, 0);
        let entries = entries(&tar);
        let names: Vec<&str> = entries.iter().map(|(n, _, _)| n.as_str()).collect();
        assert_eq!(
            names,
            [
                "blobs/",
                "blobs/sha256/",
                &format!("blobs/sha256/{}", "d".repeat(64)),
                "index.json",
                "manifest.json",
                "oci-layout",
            ]
        );
        assert_eq!(entries[0].1, b'5');
        assert_eq!(entries[2].2, blob);
        assert_eq!(entries[5].2, oci_layout());
    }
}

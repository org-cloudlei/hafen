//! `docker import` (`POST /images/create?fromSrc=…`): a root file system tarball becomes a
//! single-layer image, as Moby's containerd image store builds it.
//!
//! - **Source:** `fromSrc=-` takes the request body (the CLI sends stdin or a local file there);
//!   anything else is a URL the daemon downloads ([`fetch`]), `http://` if it names no scheme.
//! - **Layer:** gzip and zstd tarballs are stored as they are, plain, xz and bzip2 ones as gzip
//!   ([`compression`]). The store computes the digests (in `hafend`: containerd in the guest,
//!   which also unpacks the layer and so reports its diff ID).
//! - **Config:** `--change` instructions ([`changes`]) on an empty container config, the
//!   platform (`platform`, default the guest's), `created` now, and one history entry whose
//!   comment is `--message` (default `Imported from <fromSrc>`).
//!   [`ImportedImage::config_document`] and [`manifest`] write the documents.
//! - **Name:** `repo` (and `tag`, default `latest`); without one the image is dangling.
//! - **Output:** with a URL `Downloading from …` and `Importing` progress, then the image ID as
//!   a status message, which the CLI prints; an `import` event once it succeeded.
//!
//! Errors in the request (an invalid name, change or platform) fail before anything is read.

pub mod changes;
pub mod compression;
pub mod fetch;

use serde::Serialize;
use serde_json::{Value, json};

pub use self::changes::ContainerConfig;
use super::{Archive, ImageError, Platform, Reference};

/// Where the tarball comes from.
#[derive(Debug)]
pub enum ImportSource {
    /// The request body (`fromSrc=-`).
    Upload(Archive),
    /// A URL to download, normalized ([`fetch::normalize_url`]).
    Url(String),
}

/// A validated `POST /images/create?fromSrc=…`.
#[derive(Debug)]
pub struct ImportRequest {
    pub source: ImportSource,
    pub image: ImportedImage,
}

/// What the new image is made of besides its layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedImage {
    /// The name, with a tag; `None` for a dangling image.
    pub reference: Option<Reference>,
    /// The comment of the image's history entry.
    pub message: String,
    pub config: ContainerConfig,
    pub platform: Platform,
}

impl ImportRequest {
    /// Builds an import from the query of `POST /images/create` (with `fromSrc` set) and the
    /// request body (`upload`, used for `fromSrc=-`).
    pub fn from_query(
        query: &[(String, String)],
        upload: Option<Archive>,
    ) -> Result<Self, ImageError> {
        let get = |key: &str| {
            query
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.as_str())
                .filter(|v| !v.is_empty())
        };
        let from_src = get("fromSrc").ok_or_else(|| {
            ImageError::InvalidArgument("fromImage or fromSrc must be specified".into())
        })?;
        let reference = match get("repo") {
            None => None,
            Some(repo) => {
                let repo = Reference::parse(repo)?;
                if repo.digest().is_some() {
                    return Err(ImageError::InvalidArgument(
                        "cannot import digest reference".into(),
                    ));
                }
                Some(match get("tag") {
                    Some(tag) => Reference::parse(&format!("{}:{tag}", repo.name()))?,
                    None => repo.with_default_tag(),
                })
            }
        };
        let changes: Vec<String> = query
            .iter()
            .filter(|(k, _)| k == "changes")
            .map(|(_, v)| v.clone())
            .collect();
        let config = changes::apply(&changes).map_err(ImageError::InvalidArgument)?;
        let platform = get("platform")
            .map(Platform::parse)
            .transpose()?
            .unwrap_or_else(default_platform);
        let message = get("message").map_or_else(
            || format!("Imported from {from_src}"),
            std::borrow::ToOwned::to_owned,
        );
        let source = if from_src == "-" {
            ImportSource::Upload(upload.ok_or_else(|| {
                ImageError::InvalidArgument("the request has no archive to import".into())
            })?)
        } else {
            ImportSource::Url(fetch::normalize_url(from_src)?)
        };
        Ok(Self {
            source,
            image: ImportedImage {
                reference,
                message,
                config,
                platform,
            },
        })
    }
}

/// The platform of an import without `platform`: the guest's, with the variant Docker's
/// default platform has on arm64 (`linux/arm64/v8`).
#[must_use]
pub fn default_platform() -> Platform {
    let mut platform = Platform::guest();
    if platform.architecture == "arm64" {
        "v8".clone_into(&mut platform.variant);
    }
    platform
}

/// One entry of the image's history.
#[derive(Debug, Serialize)]
struct History<'a> {
    created: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    comment: &'a str,
}

impl ImportedImage {
    /// The OCI image config (Moby's `DockerOCIImage`): `diff_id` is the digest of the
    /// uncompressed layer, `created` an RFC 3339 time.
    #[must_use]
    pub fn config_document(&self, diff_id: &str, created: &str) -> Value {
        let mut config = json!({
            "created": created,
            "architecture": self.platform.architecture,
            "os": self.platform.os,
            "config": self.config,
            "rootfs": {"type": "layers", "diff_ids": [diff_id]},
            "history": [History { created, comment: &self.message }],
        });
        if !self.platform.variant.is_empty() {
            config["variant"] = json!(self.platform.variant);
        }
        config
    }
}

/// A content descriptor in a manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Descriptor {
    pub media_type: String,
    pub digest: String,
    pub size: i64,
}

/// Media types of the image's config and manifest.
pub const CONFIG_MEDIA_TYPE: &str = "application/vnd.oci.image.config.v1+json";
pub const MANIFEST_MEDIA_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";

/// The OCI image manifest of `config` with its single `layer`.
#[must_use]
pub fn manifest(config: &Descriptor, layer: &Descriptor) -> Value {
    json!({
        "schemaVersion": 2,
        "mediaType": MANIFEST_MEDIA_TYPE,
        "config": config,
        "layers": [layer],
    })
}

#[cfg(test)]
mod tests {
    use tokio::sync::mpsc;

    use super::*;

    fn query(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    fn upload() -> Archive {
        mpsc::channel(1).1
    }

    #[test]
    fn imports_as_the_cli_sends_them() {
        // `docker import -c 'ENV A=1' -m hi rootfs.tar me/app:v1`
        let import = ImportRequest::from_query(
            &query(&[
                ("fromSrc", "-"),
                ("repo", "me/app:v1"),
                ("changes", "ENV A=1"),
                ("changes", "CMD [\"/bin/sh\"]"),
                ("message", "hi"),
            ]),
            Some(upload()),
        )
        .expect("valid");
        assert!(matches!(import.source, ImportSource::Upload(_)));
        assert_eq!(
            import.image.reference.map(|r| r.to_string()).as_deref(),
            Some("docker.io/me/app:v1")
        );
        assert_eq!(import.image.message, "hi");
        assert_eq!(import.image.config.env, ["A=1"]);
        assert_eq!(import.image.config.cmd, ["/bin/sh"]);
        assert_eq!(import.image.platform, default_platform());

        // A URL, a separate tag, no name.
        let import = ImportRequest::from_query(
            &query(&[
                ("fromSrc", "example.com/rootfs.tgz"),
                ("repo", "app"),
                ("tag", "2"),
                ("platform", "linux/amd64"),
            ]),
            None,
        )
        .expect("valid");
        assert!(
            matches!(&import.source, ImportSource::Url(url) if url == "http://example.com/rootfs.tgz")
        );
        assert_eq!(
            import.image.reference.map(|r| r.familiar()).as_deref(),
            Some("app:2")
        );
        assert_eq!(import.image.message, "Imported from example.com/rootfs.tgz");
        assert_eq!(import.image.platform.architecture, "amd64");

        let import =
            ImportRequest::from_query(&query(&[("fromSrc", "-"), ("repo", "app")]), Some(upload()))
                .expect("valid");
        assert_eq!(
            import.image.reference.map(|r| r.familiar()).as_deref(),
            Some("app:latest")
        );
        let import =
            ImportRequest::from_query(&query(&[("fromSrc", "-")]), Some(upload())).expect("valid");
        assert!(import.image.reference.is_none());
        assert_eq!(import.image.message, "Imported from -");
    }

    #[test]
    fn invalid_imports_are_bad_requests() {
        let error = |pairs: &[(&str, &str)]| {
            ImportRequest::from_query(&query(pairs), Some(upload())).expect_err("invalid")
        };
        for (pairs, needle) in [
            (&[("fromSrc", "")][..], "fromSrc"),
            (&[("fromSrc", "-"), ("repo", "App")][..], "lowercase"),
            (
                &[
                    ("fromSrc", "-"),
                    (
                        "repo",
                        "a@sha256:4bcff63911fcb4448bd4fdacec207030997caf25e9bea4045fa6c8c44de311d1",
                    ),
                ][..],
                "digest",
            ),
            (
                &[("fromSrc", "-"), ("changes", "RUN x")][..],
                "valid change",
            ),
            (&[("fromSrc", "-"), ("platform", "linux/")][..], "platform"),
            (&[("fromSrc", "file:///etc/passwd")][..], "scheme"),
        ] {
            let error = error(pairs);
            assert_eq!(error.status(), hyper::StatusCode::BAD_REQUEST, "{pairs:?}");
            assert!(error.to_string().contains(needle), "{pairs:?}: {error}");
        }
        assert!(ImportRequest::from_query(&query(&[("fromSrc", "-")]), None).is_err());
    }

    #[test]
    fn documents_as_moby_writes_them() {
        let import = ImportRequest::from_query(
            &query(&[("fromSrc", "-"), ("changes", "ENV A=1")]),
            Some(upload()),
        )
        .expect("valid");
        let config = import
            .image
            .config_document("sha256:d", "2026-12-15T10:00:00.5Z");
        assert_eq!(
            config,
            json!({
                "created": "2026-12-15T10:00:00.5Z",
                "architecture": "arm64",
                "os": "linux",
                "variant": "v8",
                "config": {"Env": ["A=1"]},
                "rootfs": {"type": "layers", "diff_ids": ["sha256:d"]},
                "history": [{"created": "2026-12-15T10:00:00.5Z", "comment": "Imported from -"}],
            })
        );
        let config_descriptor = Descriptor {
            media_type: CONFIG_MEDIA_TYPE.to_owned(),
            digest: "sha256:c".to_owned(),
            size: 10,
        };
        let layer = Descriptor {
            media_type: compression::GZIP_LAYER.to_owned(),
            digest: "sha256:l".to_owned(),
            size: 20,
        };
        assert_eq!(
            manifest(&config_descriptor, &layer),
            json!({
                "schemaVersion": 2,
                "mediaType": MANIFEST_MEDIA_TYPE,
                "config": {"mediaType": CONFIG_MEDIA_TYPE, "digest": "sha256:c", "size": 10},
                "layers": [{"mediaType": compression::GZIP_LAYER, "digest": "sha256:l", "size": 20}],
            })
        );
    }
}

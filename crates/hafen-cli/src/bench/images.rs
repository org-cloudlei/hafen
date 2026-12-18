//! The images the scenarios run, pinned by digest, and the proof that every engine runs the same
//! bytes.
//!
//! A tag (`alpine:3.23`) can point to different images on two engines, and even an index digest
//! leaves the platform open. What the scenarios need equal is the content: the uncompressed layer
//! digests (`RootFS.Layers`, the diff IDs of the image config) of the `linux/arm64` image. The
//! pinned images below carry the diff IDs their arm64 config lists in the registry; an engine whose
//! pulled image reports other layers or another architecture does not get measured with it.
//!
//! Pulling by digest creates no tag, so no tag the user has on an engine is moved or replaced.
//! The harness never removes an image: it may have been there before.

use serde::{Deserialize, Serialize};

use super::docker::ImageInfo;

/// The platform every image is pulled for: the scenarios compare Apple Silicon engines.
pub(crate) const PLATFORM: &str = "linux/arm64";
/// The architecture `GET /images/{name}/json` must report.
pub(crate) const ARCHITECTURE: &str = "arm64";

/// What a scenario needs an image for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Role {
    /// `run-api`, `run-cli`: the SLO's `run alpine true`.
    Run,
    /// `read-*`, `tcp-*`: the container side in Python (`guest.py`).
    Io,
    /// `npm-ci`: Node and npm.
    Install,
}

impl Role {
    pub(crate) fn id(self) -> &'static str {
        match self {
            Self::Run => "run",
            Self::Io => "io",
            Self::Install => "install",
        }
    }
}

/// An image pinned by its index digest, with the layers its `linux/arm64` image must have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Pinned {
    pub(crate) role: Role,
    /// Human-readable name; only `reference` is pulled.
    pub(crate) name: &'static str,
    /// `registry/repository@sha256:<index digest>`.
    pub(crate) reference: &'static str,
    /// Diff IDs of the `linux/arm64` image config, bottom layer first.
    pub(crate) layers: &'static [&'static str],
}

/// `alpine:3.23`, index digest as of 2026-12-16.
pub(crate) const ALPINE: Pinned = Pinned {
    role: Role::Run,
    name: "alpine:3.23",
    reference: "docker.io/library/alpine@sha256:469c9ea410b9215eaee7976ba6c0639039b444be8e5d638f7abbada189971eb2",
    layers: &["sha256:4154419d13c4db5f2e910214abf684812a6cc507f3e8d77e793da4ce07adedfd"],
};

/// `python:3.13-slim-bookworm` (Python 3.13.18), index digest as of 2026-12-16.
pub(crate) const PYTHON: Pinned = Pinned {
    role: Role::Io,
    name: "python:3.13-slim-bookworm",
    reference: "docker.io/library/python@sha256:f0fa218d5b06f9b9235024fa061cde2cb141f726de52134471053d2d9b5324a3",
    layers: &[
        "sha256:dffde27e47b1a49c13d02cea2eb7f917ba25136c4d2f25dd4c09c0f74e182322",
        "sha256:29f61ae2f57d1aa46a21a1945ed02fccca17ce6eb5664b5df9bc9a2e2fe46a7c",
        "sha256:d73f7307f9ce665d21c2fc24e4f8613276e91f4f9e705bbfe2592b2d2f56b7a4",
        "sha256:1cbd933318ec706c018afc4c1c63bd93342b266ba470267ef2728316e9f24d2c",
    ],
};

/// `node:26.15.0-bookworm-slim`, the image `bench/npm-install.sh` pins (matches `docs/.nvmrc`).
pub(crate) const NODE: Pinned = Pinned {
    role: Role::Install,
    name: "node:26.15.0-bookworm-slim",
    reference: "docker.io/library/node@sha256:4a5807762790d6e489c993634938788d597859e636be4c5219f4f3690119ba2f",
    layers: &[
        "sha256:dffde27e47b1a49c13d02cea2eb7f917ba25136c4d2f25dd4c09c0f74e182322",
        "sha256:1095c22a4bd41dd0978fc1a7ddcc3a564b9503f9eb4a2dbfc3928ccee144a6b6",
        "sha256:d31c93e01b9d8ace153639826d52e89fd8bfdaa9c313e1825b84b895afaa942c",
        "sha256:fb236837fcdbe4eb551331e0df97c9f05014529e125fa66c18ec00dca0d17e91",
    ],
};

/// The image a role uses in this run: the pinned one, or a user-supplied reference whose layers
/// are not known in advance (then all engines must at least agree with each other).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Wanted {
    pub(crate) role: Role,
    pub(crate) name: String,
    pub(crate) reference: String,
    /// Expected diff IDs; empty for a user-supplied image.
    pub(crate) expected_layers: Vec<String>,
}

impl Wanted {
    pub(crate) fn pinned(p: &Pinned) -> Self {
        Self {
            role: p.role,
            name: p.name.to_owned(),
            reference: p.reference.to_owned(),
            expected_layers: p.layers.iter().map(|l| (*l).to_owned()).collect(),
        }
    }

    /// A user-supplied reference: the pinned one if it names it, otherwise without expectations.
    pub(crate) fn custom(role: Role, reference: &str, pinned: &Pinned) -> Self {
        if reference == pinned.reference || reference == pinned.name {
            return Self::pinned(pinned);
        }
        Self {
            role,
            name: reference.to_owned(),
            reference: reference.to_owned(),
            expected_layers: Vec::new(),
        }
    }
}

/// One image on one engine, as recorded in the result document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ImageCheck {
    pub(crate) role: Role,
    pub(crate) reference: String,
    /// Whether the harness pulled it (it was not present before).
    pub(crate) pulled: bool,
    pub(crate) info: Option<ImageInfo>,
    /// Why the image cannot be used on this engine; `None` if it can.
    pub(crate) error: Option<String>,
}

/// Checks the inspected image against the platform and the expected layers.
pub(crate) fn check(wanted: &Wanted, info: &ImageInfo) -> Result<(), String> {
    if info.os.as_deref() != Some("linux") || info.architecture.as_deref() != Some(ARCHITECTURE) {
        return Err(format!(
            "{} is {}/{}, not {PLATFORM}",
            wanted.name,
            info.os.as_deref().unwrap_or("?"),
            info.architecture.as_deref().unwrap_or("?")
        ));
    }
    if info.layers.is_empty() {
        return Err(format!(
            "{}: the engine reports no RootFS layers, so equal content cannot be shown",
            wanted.name
        ));
    }
    if !wanted.expected_layers.is_empty() && info.layers != wanted.expected_layers {
        return Err(format!(
            "{}: layers {} differ from the pinned linux/arm64 layers {}",
            wanted.name,
            short_layers(&info.layers),
            short_layers(&wanted.expected_layers)
        ));
    }
    Ok(())
}

/// For a user-supplied image (no expected layers): every engine must report the layers of the
/// first engine that has the image. Returns the error per engine, in input order.
pub(crate) fn cross_check(images: &[(&str, Option<&ImageInfo>)]) -> Vec<Option<String>> {
    let reference = images
        .iter()
        .find_map(|(engine, info)| info.map(|i| (*engine, &i.layers)));
    images
        .iter()
        .map(|(_, info)| {
            let (first, layers) = reference?;
            let info = (*info)?;
            (info.layers != *layers).then(|| {
                format!(
                    "layers {} differ from {first}'s {}",
                    short_layers(&info.layers),
                    short_layers(layers)
                )
            })
        })
        .collect()
}

/// `[4154419d13c4, …]`: the first 12 hex digits of each digest.
fn short_layers(layers: &[String]) -> String {
    let short: Vec<&str> = layers
        .iter()
        .map(|l| {
            let hex = l.strip_prefix("sha256:").unwrap_or(l);
            &hex[..hex.len().min(12)]
        })
        .collect();
    format!("[{}]", short.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(arch: &str, layers: &[&str]) -> ImageInfo {
        ImageInfo {
            id: "sha256:cfg".into(),
            os: Some("linux".into()),
            architecture: Some(arch.into()),
            variant: Some("v8".into()),
            layers: layers.iter().map(|l| (*l).to_owned()).collect(),
        }
    }

    #[test]
    fn pinned_images_are_digests_with_layers() {
        for p in [ALPINE, PYTHON, NODE] {
            let (_, digest) = p.reference.split_once("@sha256:").expect("by digest");
            assert_eq!(digest.len(), 64, "{}", p.name);
            assert_ne!(p.layers.len(), 0, "{}", p.name);
            for l in p.layers {
                assert_eq!(l.strip_prefix("sha256:").map(str::len), Some(64), "{l}");
            }
        }
        // Python and Node share Debian bookworm's base layer.
        assert_eq!(PYTHON.layers[0], NODE.layers[0]);
    }

    #[test]
    fn accepts_the_pinned_layers_only() {
        let wanted = Wanted::pinned(&ALPINE);
        assert_eq!(check(&wanted, &info("arm64", ALPINE.layers)), Ok(()));

        let amd = check(&wanted, &info("amd64", ALPINE.layers)).unwrap_err();
        assert!(amd.contains("linux/amd64, not linux/arm64"), "{amd}");

        let other = check(&wanted, &info("arm64", &["sha256:deadbeef"])).unwrap_err();
        assert!(
            other.contains(
                "layers [deadbeef] differ from the pinned linux/arm64 layers [4154419d13c4]"
            ),
            "{other}"
        );

        let none = check(&wanted, &info("arm64", &[])).unwrap_err();
        assert!(none.contains("no RootFS layers"), "{none}");
    }

    #[test]
    fn custom_images_must_agree_across_engines() {
        let wanted = Wanted::custom(Role::Run, "example/app:1", &ALPINE);
        assert_eq!(wanted.expected_layers.len(), 0);
        assert_eq!(check(&wanted, &info("arm64", &["sha256:aa"])), Ok(()));
        assert_eq!(
            Wanted::custom(Role::Run, ALPINE.name, &ALPINE),
            Wanted::pinned(&ALPINE)
        );

        let a = info("arm64", &["sha256:aa", "sha256:bb"]);
        let b = info("arm64", &["sha256:aa", "sha256:cc"]);
        let errors = cross_check(&[
            ("one", None),
            ("two", Some(&a)),
            ("three", Some(&b)),
            ("four", Some(&a)),
        ]);
        assert_eq!(errors[0], None);
        assert_eq!(errors[1], None);
        assert_eq!(
            errors[2].as_deref(),
            Some("layers [aa, cc] differ from two's [aa, bb]")
        );
        assert_eq!(errors[3], None);
    }
}

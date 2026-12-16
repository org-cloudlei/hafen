//! `GET /images/get` and `GET /images/{name}/get` (`docker save`): the request, and how its names
//! select images, as Moby's containerd image store exports them (`ExportImage`). Pure; the
//! store resolves the names ([`super::ImageStore::save`]).
//!
//! - A reference with a digest (`busybox@sha256:…`) or an image id saves that image without a
//!   name, so `docker load` restores it untagged.
//! - A tagged reference saves that record with its name.
//! - A repository without tag or digest (`busybox`) saves every tagged image of the repository.
//! - `platform` (API 1.48+, one at most, OCI platform JSON) saves only that platform's manifest
//!   instead of the image's index; an image without it fails.

use serde::Deserialize;

use super::{ImageError, Platform, Reference};
use crate::version::ApiVersion;

/// The API version that added `platform` to `docker save` and `docker load`.
pub const PLATFORM_VERSION: ApiVersion = ApiVersion::new(1, 48);

/// A validated `docker save` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveRequest {
    /// The names as sent: references, ids or id prefixes, in order.
    pub names: Vec<String>,
    /// Only this platform's manifest; `None`: the images as stored.
    pub platform: Option<Platform>,
}

impl SaveRequest {
    /// Builds a request from the route's name (`/images/{name}/get`) or the query's `names`, and
    /// the query's `platform` (ignored below [`PLATFORM_VERSION`], as Moby does).
    pub fn new(
        name: Option<&str>,
        query: &[(String, String)],
        version: ApiVersion,
    ) -> Result<Self, ImageError> {
        let names: Vec<String> = match name {
            Some(name) => vec![name.to_owned()],
            None => query
                .iter()
                .filter(|(key, value)| key == "names" && !value.is_empty())
                .map(|(_, value)| value.clone())
                .collect(),
        };
        let platform = if version >= PLATFORM_VERSION {
            decode_platforms(query)?
        } else {
            None
        };
        if names.is_empty() {
            return Err(ImageError::InvalidArgument("no images to save".into()));
        }
        Ok(Self { names, platform })
    }
}

/// The `platform` parameter as Moby's `httputils.DecodePlatform` reads it: at most one, JSON
/// with both `os` and `architecture`. An empty value means none.
pub fn decode_platforms(query: &[(String, String)]) -> Result<Option<Platform>, ImageError> {
    let values: Vec<&str> = query
        .iter()
        .filter(|(key, _)| key == "platform")
        .map(|(_, value)| value.as_str())
        .collect();
    if values.len() > 1 {
        return Err(ImageError::InvalidArgument(
            "multiple platform parameters not supported".into(),
        ));
    }
    match values.first() {
        None | Some(&"") => Ok(None),
        Some(json) => decode_platform(json).map(Some),
    }
}

/// One OCI platform in JSON (`{"os":"linux","architecture":"arm64","variant":"v8"}`).
fn decode_platform(json: &str) -> Result<Platform, ImageError> {
    #[derive(Deserialize)]
    struct Json {
        #[serde(default)]
        os: String,
        #[serde(default)]
        architecture: String,
        #[serde(default)]
        variant: String,
        #[serde(default, rename = "os.version")]
        os_version: String,
        #[serde(default, rename = "os.features")]
        os_features: Vec<String>,
    }
    let platform: Json = serde_json::from_str(json).map_err(|error| {
        ImageError::InvalidArgument(format!("failed to parse platform: {error}"))
    })?;
    let optional = !platform.variant.is_empty()
        || !platform.os_version.is_empty()
        || !platform.os_features.is_empty();
    if platform.os.is_empty() && platform.architecture.is_empty() && optional {
        return Err(ImageError::InvalidArgument(
            "optional platform fields provided, but OS and Architecture are missing".into(),
        ));
    }
    if platform.os.is_empty() || platform.architecture.is_empty() {
        return Err(ImageError::InvalidArgument(
            "both OS and Architecture must be provided".into(),
        ));
    }
    Ok(Platform {
        os: platform.os,
        architecture: platform.architecture,
        variant: platform.variant,
    })
}

impl Platform {
    /// containerd's `platforms.Normalize`: lower-case OS, canonical architecture names and the
    /// variants that mean the default dropped (`arm64/v8`, `amd64/v1`).
    #[must_use]
    pub fn normalized(&self) -> Self {
        let os = self.os.to_ascii_lowercase();
        let mut variant = self.variant.to_ascii_lowercase();
        let architecture = match self.architecture.to_ascii_lowercase().as_str() {
            "i386" => "386".to_owned(),
            "x86_64" | "x86-64" | "amd64" => {
                if variant == "v1" {
                    variant.clear();
                }
                "amd64".to_owned()
            }
            "aarch64" | "arm64" => {
                match variant.as_str() {
                    "8" | "v8" | "v8.0" => variant.clear(),
                    "9" | "9.0" | "v9.0" => "v9".clone_into(&mut variant),
                    _ => {}
                }
                "arm64".to_owned()
            }
            "armhf" => {
                "v7".clone_into(&mut variant);
                "arm".to_owned()
            }
            "armel" => {
                "v6".clone_into(&mut variant);
                "arm".to_owned()
            }
            "arm" => {
                match variant.as_str() {
                    "" | "7" => "v7".clone_into(&mut variant),
                    "5" | "6" | "8" => variant = format!("v{variant}"),
                    _ => {}
                }
                "arm".to_owned()
            }
            other => other.to_owned(),
        };
        Self {
            os,
            architecture,
            variant,
        }
    }

    /// Whether an image for `other` is one for this platform, exactly (containerd's
    /// `platforms.OnlyStrict`, as Moby matches a requested platform: no fallback to
    /// compatible variants or architectures).
    #[must_use]
    pub fn matches(&self, other: &Self) -> bool {
        self.normalized() == other.normalized()
    }

    /// `os/architecture[/variant]`, as containerd formats a platform in messages.
    #[must_use]
    pub fn format(&self) -> String {
        if self.variant.is_empty() {
            format!("{}/{}", self.os, self.architecture)
        } else {
            format!("{}/{}/{}", self.os, self.architecture, self.variant)
        }
    }
}

/// What one name of a save request selects, once the store knows whether it named an image by
/// id or by a reference that exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Selection {
    /// That image without a name: an id, an id prefix or a digested reference.
    Unnamed,
    /// That image under the record's name: a reference with a tag.
    Named,
    /// Every tagged image of the repository: a reference with neither tag nor digest.
    Repository,
}

impl Selection {
    /// How `name` selects images. `found_by_id`: the store resolved it as an image id or id
    /// prefix (`None`: it resolved to nothing). Moby checks the id first, so a hex name that is
    /// an id prefix saves that image even though it also reads as a repository.
    #[must_use]
    pub fn of(name: &str, found_by_id: Option<bool>) -> Self {
        let reference = Reference::parse(name).ok();
        if reference.as_ref().is_some_and(|r| r.digest().is_some()) || found_by_id == Some(true) {
            return Self::Unnamed;
        }
        if reference.is_some_and(|r| r.tag().is_none()) {
            return Self::Repository;
        }
        Self::Named
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|&(k, v)| (k.to_owned(), v.to_owned()))
            .collect()
    }

    const V1_51: ApiVersion = ApiVersion::new(1, 51);

    fn platform(os: &str, architecture: &str, variant: &str) -> Platform {
        Platform {
            os: os.to_owned(),
            architecture: architecture.to_owned(),
            variant: variant.to_owned(),
        }
    }

    #[test]
    fn names_come_from_the_route_or_the_query() {
        let request =
            SaveRequest::new(Some("busybox"), &query(&[("names", "x")]), V1_51).expect("valid");
        assert_eq!(request.names, ["busybox"]);
        let request = SaveRequest::new(
            None,
            &query(&[("names", "a"), ("names", ""), ("names", "b:1")]),
            V1_51,
        )
        .expect("valid");
        assert_eq!(request.names, ["a", "b:1"]);
        assert_eq!(request.platform, None);
        assert_eq!(
            SaveRequest::new(None, &query(&[]), V1_51),
            Err(ImageError::InvalidArgument("no images to save".into()))
        );
    }

    /// Moby's `TestSavePlatform`: two platforms are refused with its message, as a 400.
    #[test]
    fn several_platforms_are_refused() {
        let error = SaveRequest::new(
            None,
            &query(&[
                ("names", "busybox:latest"),
                ("platform", r#"{"architecture":"amd64","os":"linux"}"#),
                (
                    "platform",
                    r#"{"architecture":"arm64","os":"linux","variant":"v8"}"#,
                ),
            ]),
            V1_51,
        )
        .expect_err("two platforms");
        assert_eq!(
            error,
            ImageError::InvalidArgument("multiple platform parameters not supported".into())
        );
        assert_eq!(error.status(), hyper::StatusCode::BAD_REQUEST);
    }

    #[test]
    fn one_platform_is_decoded_from_json() {
        let request = SaveRequest::new(
            None,
            &query(&[
                ("names", "busybox"),
                (
                    "platform",
                    r#"{"architecture":"arm64","os":"linux","variant":"v8"}"#,
                ),
            ]),
            V1_51,
        )
        .expect("valid");
        assert_eq!(request.platform, Some(platform("linux", "arm64", "v8")));
        // An empty value is no platform.
        let request = SaveRequest::new(None, &query(&[("names", "a"), ("platform", "")]), V1_51)
            .expect("valid");
        assert_eq!(request.platform, None);
    }

    #[test]
    fn invalid_platforms_are_refused_with_mobys_messages() {
        for (json, message) in [
            ("linux/arm64", "failed to parse platform: "),
            (
                r#"{"variant":"v8"}"#,
                "optional platform fields provided, but OS and Architecture are missing",
            ),
            (
                r#"{"os":"linux"}"#,
                "both OS and Architecture must be provided",
            ),
            (
                r#"{"architecture":"arm64"}"#,
                "both OS and Architecture must be provided",
            ),
        ] {
            let error =
                SaveRequest::new(None, &query(&[("names", "a"), ("platform", json)]), V1_51)
                    .expect_err(json);
            let ImageError::InvalidArgument(text) = error else {
                panic!("{json}: not a 400: {error:?}");
            };
            assert!(text.starts_with(message), "{json}: {text}");
        }
    }

    #[test]
    fn platforms_are_ignored_before_api_1_48() {
        let pairs = query(&[("names", "a"), ("platform", "{}"), ("platform", "{}")]);
        let request = SaveRequest::new(None, &pairs, ApiVersion::new(1, 47)).expect("ignored");
        assert_eq!(request.platform, None);
        assert!(SaveRequest::new(None, &pairs, PLATFORM_VERSION).is_err());
    }

    #[test]
    fn platforms_match_strictly_after_normalizing() {
        let arm64 = platform("linux", "arm64", "");
        assert!(arm64.matches(&platform("linux", "arm64", "v8")));
        assert!(arm64.matches(&platform("Linux", "aarch64", "")));
        assert!(!arm64.matches(&platform("linux", "arm64", "v9")));
        assert!(!arm64.matches(&platform("linux", "amd64", "")));
        assert!(!arm64.matches(&platform("linux", "arm", "v7")));
        assert!(!arm64.matches(&platform("windows", "arm64", "")));
        assert!(platform("linux", "amd64", "").matches(&platform("linux", "x86_64", "v1")));
        assert!(platform("linux", "arm", "").matches(&platform("linux", "arm", "v7")));
        assert_eq!(platform("linux", "amd64", "").format(), "linux/amd64");
        assert_eq!(platform("linux", "arm64", "v8").format(), "linux/arm64/v8");
    }

    /// Moby's `ExportImage`: digests and ids save without a name, repositories every tag.
    #[test]
    fn names_select_like_mobys_export() {
        let digested = format!("busybox@sha256:{}", "4".repeat(64));
        assert_eq!(Selection::of(&digested, Some(false)), Selection::Unnamed);
        assert_eq!(Selection::of(&digested, None), Selection::Unnamed);
        let tagged_digest = format!("busybox:1@sha256:{}", "4".repeat(64));
        assert_eq!(
            Selection::of(&tagged_digest, Some(false)),
            Selection::Unnamed
        );
        let id = format!("sha256:{}", "a".repeat(64));
        assert_eq!(Selection::of(&id, Some(true)), Selection::Unnamed);
        assert_eq!(Selection::of("abc123", Some(true)), Selection::Unnamed);
        assert_eq!(
            Selection::of("busybox:latest", Some(false)),
            Selection::Named
        );
        assert_eq!(Selection::of("busybox:latest", None), Selection::Named);
        assert_eq!(Selection::of("busybox", Some(false)), Selection::Repository);
        assert_eq!(Selection::of("busybox", None), Selection::Repository);
        assert_eq!(Selection::of("ghcr.io/o/app", None), Selection::Repository);
        // Not a reference at all (upper case): looked up as given.
        assert_eq!(Selection::of("Busybox", None), Selection::Named);
    }
}

//! Image references, parsed and normalized as Docker does (`distribution/reference`).
//!
//! `alpine` is `docker.io/library/alpine`, `alpine:3.20` is `docker.io/library/alpine:3.20`,
//! `ghcr.io/org/app@sha256:…` keeps its registry. containerd stores images under the full name
//! (`docker.io/library/alpine:latest`); the API shows the familiar one (`alpine:latest`).

use std::fmt;

/// Registry of references that name none.
pub const DEFAULT_DOMAIN: &str = "docker.io";
/// An alternative spelling of [`DEFAULT_DOMAIN`] that clients use.
const LEGACY_DEFAULT_DOMAIN: &str = "index.docker.io";
/// Repository prefix of Docker Hub's official images.
const OFFICIAL_REPO_PREFIX: &str = "library/";
/// Tag of references that name neither a tag nor a digest.
pub const DEFAULT_TAG: &str = "latest";
/// Longest repository name (domain and path).
const NAME_TOTAL_LENGTH_MAX: usize = 255;

/// Why a reference is invalid. The messages are Docker's.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReferenceError {
    #[error("invalid reference format")]
    Format,
    #[error("invalid reference format: repository name ({0}) must be lowercase")]
    Uppercase(String),
    #[error("repository name must not be more than {NAME_TOTAL_LENGTH_MAX} characters")]
    NameTooLong,
    #[error("invalid repository name ({0}), cannot specify 64-byte hexadecimal strings")]
    HexName(String),
    #[error("invalid digest format")]
    Digest,
}

/// A parsed, normalized reference: `domain/path[:tag][@digest]`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Reference {
    domain: String,
    path: String,
    tag: Option<String>,
    digest: Option<String>,
}

impl Reference {
    /// Parses `s` as Docker's `ParseNormalizedNamed`: adds `docker.io` and `library/` where
    /// they are implied, keeps a missing tag missing.
    pub fn parse(s: &str) -> Result<Self, ReferenceError> {
        if s.len() == 64
            && s.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return Err(ReferenceError::HexName(s.to_owned()));
        }
        let (rest, digest) = match s.split_once('@') {
            Some((rest, digest)) => {
                if !is_digest(digest) {
                    return Err(ReferenceError::Digest);
                }
                (rest, Some(digest.to_owned()))
            }
            None => (s, None),
        };
        // A tag follows the last ':' after the last '/' (a port belongs to the domain).
        let last_slash = rest.rfind('/').map_or(0, |i| i + 1);
        let (name, tag) = match rest[last_slash..].rfind(':') {
            Some(i) => {
                let i = last_slash + i;
                let tag = &rest[i + 1..];
                if !is_tag(tag) {
                    return Err(ReferenceError::Format);
                }
                (&rest[..i], Some(tag.to_owned()))
            }
            None => (rest, None),
        };
        let (domain, path) = split_domain(name);
        if path.bytes().any(|b| b.is_ascii_uppercase()) {
            return Err(ReferenceError::Uppercase(name.to_owned()));
        }
        if !is_domain(&domain) || !is_path(&path) {
            return Err(ReferenceError::Format);
        }
        if domain.len() + 1 + path.len() > NAME_TOTAL_LENGTH_MAX {
            return Err(ReferenceError::NameTooLong);
        }
        Ok(Self {
            domain,
            path,
            tag,
            digest,
        })
    }

    /// The registry (`docker.io`, `ghcr.io`, `localhost:5000`).
    #[must_use]
    pub fn domain(&self) -> &str {
        &self.domain
    }

    /// The repository within the registry (`library/alpine`).
    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }

    #[must_use]
    pub fn tag(&self) -> Option<&str> {
        self.tag.as_deref()
    }

    #[must_use]
    pub fn digest(&self) -> Option<&str> {
        self.digest.as_deref()
    }

    /// `domain/path`: the repository without tag or digest.
    #[must_use]
    pub fn name(&self) -> String {
        format!("{}/{}", self.domain, self.path)
    }

    /// The repository as users write it (`alpine`, `org/app`, `ghcr.io/org/app`).
    #[must_use]
    pub fn familiar_name(&self) -> String {
        if self.domain == DEFAULT_DOMAIN {
            match self.path.strip_prefix(OFFICIAL_REPO_PREFIX) {
                Some(official) if !official.contains('/') => official.to_owned(),
                _ => self.path.clone(),
            }
        } else {
            self.name()
        }
    }

    /// The reference with [`DEFAULT_TAG`] if it names neither tag nor digest.
    #[must_use]
    pub fn with_default_tag(mut self) -> Self {
        if self.tag.is_none() && self.digest.is_none() {
            self.tag = Some(DEFAULT_TAG.to_owned());
        }
        self
    }

    /// The reference with `tag` instead of its tag and without a digest.
    #[must_use]
    pub fn with_tag(&self, tag: &str) -> Self {
        Self {
            tag: Some(tag.to_owned()),
            digest: None,
            ..self.clone()
        }
    }

    /// The repository pinned to `digest`, without a tag (`alpine@sha256:…`).
    #[must_use]
    pub fn with_digest(&self, digest: &str) -> Self {
        Self {
            tag: None,
            digest: Some(digest.to_owned()),
            ..self.clone()
        }
    }

    /// The familiar form with tag and digest (`alpine:latest`, `ghcr.io/org/app@sha256:…`).
    #[must_use]
    pub fn familiar(&self) -> String {
        self.format(&self.familiar_name())
    }

    fn format(&self, name: &str) -> String {
        let mut out = name.to_owned();
        if let Some(tag) = &self.tag {
            out.push(':');
            out.push_str(tag);
        }
        if let Some(digest) = &self.digest {
            out.push('@');
            out.push_str(digest);
        }
        out
    }
}

/// The full form (`docker.io/library/alpine:latest`), as containerd stores image names.
impl fmt::Display for Reference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.format(&self.name()))
    }
}

/// Splits off the registry: the first component is one if it contains `.` or `:`, is
/// `localhost` or has upper-case letters; otherwise the registry is Docker Hub.
fn split_domain(name: &str) -> (String, String) {
    let (domain, path) = match name.split_once('/') {
        Some((first, rest))
            if first.contains(['.', ':'])
                || first == "localhost"
                || first.bytes().any(|b| b.is_ascii_uppercase()) =>
        {
            (first, rest.to_owned())
        }
        _ => (DEFAULT_DOMAIN, name.to_owned()),
    };
    let domain = if domain == LEGACY_DEFAULT_DOMAIN {
        DEFAULT_DOMAIN
    } else {
        domain
    };
    let path = if domain == DEFAULT_DOMAIN && !path.contains('/') {
        format!("{OFFICIAL_REPO_PREFIX}{path}")
    } else {
        path
    };
    (domain.to_owned(), path)
}

/// `domain-component ('.' domain-component)* [':' port]`, or an IPv6 address in brackets.
fn is_domain(domain: &str) -> bool {
    let (host, port) = if let Some(rest) = domain.strip_prefix('[') {
        let Some((v6, rest)) = rest.split_once(']') else {
            return false;
        };
        if v6.is_empty() || !v6.bytes().all(|b| b.is_ascii_hexdigit() || b == b':') {
            return false;
        }
        match rest {
            "" => return true,
            _ => match rest.strip_prefix(':') {
                Some(port) => ("x", Some(port)),
                None => return false,
            },
        }
    } else {
        match domain.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (domain, None),
        }
    };
    let component_ok = |c: &str| {
        !c.is_empty()
            && c.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && !c.starts_with('-')
            && !c.ends_with('-')
    };
    host.split('.').all(component_ok)
        && port.is_none_or(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

/// Path components: lower-case alphanumerics, separated by `.`, `_`, `__` or dashes.
fn is_path(path: &str) -> bool {
    !path.is_empty() && path.split('/').all(is_path_component)
}

fn is_path_component(component: &str) -> bool {
    let bytes = component.as_bytes();
    let alnum = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    let (Some(&first), Some(&last)) = (bytes.first(), bytes.last()) else {
        return false;
    };
    if !alnum(first) || !alnum(last) {
        return false;
    }
    let mut i = 0;
    while i < bytes.len() {
        if alnum(bytes[i]) {
            i += 1;
            continue;
        }
        // A separator: `.`, `_`, `__` or one or more `-`, between alphanumerics.
        let start = i;
        while i < bytes.len() && !alnum(bytes[i]) {
            i += 1;
        }
        let separator = &component[start..i];
        let valid = matches!(separator, "." | "_" | "__") || separator.bytes().all(|b| b == b'-');
        if !valid {
            return false;
        }
    }
    true
}

/// `[\w][\w.-]{0,127}`.
fn is_tag(tag: &str) -> bool {
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let bytes = tag.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 128
        && word(bytes[0])
        && bytes[1..]
            .iter()
            .all(|&b| word(b) || b == b'.' || b == b'-')
}

/// `algorithm:hex`, with the length of the known algorithms checked.
#[must_use]
pub fn is_digest(digest: &str) -> bool {
    let Some((algorithm, hex)) = digest.split_once(':') else {
        return false;
    };
    let expected = match algorithm {
        "sha256" => 64,
        "sha384" => 96,
        "sha512" => 128,
        _ => return false,
    };
    hex.len() == expected
        && hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIGEST: &str = "sha256:4bcff63911fcb4448bd4fdacec207030997caf25e9bea4045fa6c8c44de311d1";

    fn full(s: &str) -> String {
        Reference::parse(s).expect(s).to_string()
    }

    #[test]
    fn normalizes_like_docker() {
        assert_eq!(full("alpine"), "docker.io/library/alpine");
        assert_eq!(full("alpine:3.20"), "docker.io/library/alpine:3.20");
        assert_eq!(full("library/alpine"), "docker.io/library/alpine");
        assert_eq!(full("docker.io/alpine"), "docker.io/library/alpine");
        assert_eq!(full("index.docker.io/alpine"), "docker.io/library/alpine");
        assert_eq!(full("org/app"), "docker.io/org/app");
        assert_eq!(full("ghcr.io/org/app:v1"), "ghcr.io/org/app:v1");
        assert_eq!(full("localhost/app"), "localhost/app");
        assert_eq!(full("localhost:5000/app:1"), "localhost:5000/app:1");
        assert_eq!(full("192.168.64.1:5000/a/b/c"), "192.168.64.1:5000/a/b/c");
        assert_eq!(full("[::1]:5000/app"), "[::1]:5000/app");
        assert_eq!(
            full(&format!("alpine@{DIGEST}")),
            format!("docker.io/library/alpine@{DIGEST}")
        );
        assert_eq!(
            full(&format!("alpine:3@{DIGEST}")),
            format!("docker.io/library/alpine:3@{DIGEST}")
        );
    }

    #[test]
    fn familiar_name_can_look_like_an_image_id() {
        let id = "a".repeat(64);
        let image = Reference::parse(&format!("library/{id}")).expect("qualified name");
        assert_eq!(image.familiar(), id);
        assert_eq!(Reference::parse(&id), Err(ReferenceError::HexName(id)));
        let tagged = image.with_default_tag();
        assert_eq!(Reference::parse(&tagged.familiar()), Ok(tagged));
    }

    #[test]
    fn familiar_forms() {
        let familiar = |s: &str| Reference::parse(s).expect(s).familiar();
        assert_eq!(familiar("docker.io/library/alpine:latest"), "alpine:latest");
        assert_eq!(familiar("docker.io/org/app"), "org/app");
        assert_eq!(familiar("docker.io/library/a/b"), "library/a/b");
        assert_eq!(familiar("ghcr.io/org/app:v1"), "ghcr.io/org/app:v1");
        let alpine = Reference::parse("alpine").expect("valid");
        assert_eq!(alpine.familiar_name(), "alpine");
        assert_eq!(alpine.name(), "docker.io/library/alpine");
    }

    #[test]
    fn default_tag_and_replacements() {
        let alpine = Reference::parse("alpine").expect("valid");
        assert_eq!(alpine.tag(), None);
        let latest = alpine.clone().with_default_tag();
        assert_eq!(latest.tag(), Some("latest"));
        assert_eq!(latest.to_string(), "docker.io/library/alpine:latest");
        let pinned = Reference::parse(&format!("alpine@{DIGEST}")).expect("valid");
        assert_eq!(
            pinned.clone().with_default_tag(),
            pinned,
            "a digest needs no tag"
        );
        assert_eq!(latest.with_tag("3").familiar(), "alpine:3");
        assert_eq!(
            latest.with_digest(DIGEST).familiar(),
            format!("alpine@{DIGEST}")
        );
    }

    #[test]
    fn rejects_what_docker_rejects() {
        let error = |s: &str| Reference::parse(s).expect_err(s);
        assert_eq!(error("Alpine"), ReferenceError::Uppercase("Alpine".into()));
        assert_eq!(error("alpine:"), ReferenceError::Format);
        assert_eq!(error("alpine:-x"), ReferenceError::Format);
        assert_eq!(error("-alpine"), ReferenceError::Format);
        assert_eq!(error("alp--ine_"), ReferenceError::Format);
        assert_eq!(error("a..b"), ReferenceError::Format);
        assert_eq!(error(""), ReferenceError::Format);
        assert_eq!(error("ghcr.io/"), ReferenceError::Format);
        assert_eq!(error("alpine@sha256:abc"), ReferenceError::Digest);
        assert!(matches!(error(&DIGEST[7..]), ReferenceError::HexName(_)));
        assert_eq!(
            error(&format!("a/{}", "b".repeat(260))),
            ReferenceError::NameTooLong
        );
        assert!(Reference::parse("org/my_app.v2/x__y-z---w").is_ok());
        // A first component with a dot is a registry, and `_` is not valid there.
        assert_eq!(error("my_app.v2/x"), ReferenceError::Format);
        assert!(Reference::parse(&format!("a:{}", "t".repeat(128))).is_ok());
        assert!(Reference::parse(&format!("a:{}", "t".repeat(129))).is_err());
    }

    #[test]
    fn digests() {
        assert!(is_digest(DIGEST));
        assert!(!is_digest("sha256:ABC"));
        assert!(!is_digest("md5:d41d8cd98f00b204e9800998ecf8427e"));
    }
}

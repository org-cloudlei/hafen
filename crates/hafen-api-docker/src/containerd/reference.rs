//! Docker image references, normalized as Docker's `reference.ParseNormalizedNamed` does:
//! `alpine` → `docker.io/library/alpine:latest`, `me/app` → `docker.io/me/app:latest`,
//! `ghcr.io/x/y:1` stays. These full names are the image names in containerd.

/// Registry of references that name none.
const DEFAULT_DOMAIN: &str = "docker.io";
const LEGACY_DEFAULT_DOMAIN: &str = "index.docker.io";
/// Repository prefix of official images on Docker Hub.
const OFFICIAL_REPO_PREFIX: &str = "library/";
const DEFAULT_TAG: &str = "latest";

/// The full name of `reference`, with a tag (`latest` unless it has a tag or a digest); `None`
/// if it is not a valid reference.
#[must_use]
pub fn normalize(reference: &str) -> Option<String> {
    let (name, digest) = match reference.split_once('@') {
        Some((name, digest)) => (name, Some(digest)),
        None => (reference, None),
    };
    // A tag is a `:` after the last `/` (a `:` before it is a registry port).
    let last_slash = name.rfind('/').map_or(0, |i| i + 1);
    let (repository, tag) = match name[last_slash..].rfind(':') {
        Some(i) => (&name[..last_slash + i], Some(&name[last_slash + i + 1..])),
        None => (name, None),
    };
    let (domain, path) = split_domain(repository);
    if path.is_empty()
        || !path.split('/').all(valid_path_component)
        || tag.is_some_and(|tag| !valid_tag(tag))
        || digest.is_some_and(|digest| !valid_digest(digest))
    {
        return None;
    }
    let mut full = format!("{domain}/{path}");
    match (tag, digest) {
        (Some(tag), _) => {
            full.push(':');
            full.push_str(tag);
        }
        (None, None) => {
            full.push(':');
            full.push_str(DEFAULT_TAG);
        }
        (None, Some(_)) => {}
    }
    if let Some(digest) = digest {
        full.push('@');
        full.push_str(digest);
    }
    Some(full)
}

/// `(domain, path)`: the first component is a domain if it has a `.` or `:`, is `localhost`, or
/// has upper-case letters; official images get `library/`.
fn split_domain(repository: &str) -> (&str, String) {
    match repository.split_once('/') {
        Some((first, rest))
            if first.contains(['.', ':'])
                || first == "localhost"
                || first.bytes().any(|b| b.is_ascii_uppercase()) =>
        {
            let domain = if first == LEGACY_DEFAULT_DOMAIN {
                DEFAULT_DOMAIN
            } else {
                first
            };
            if domain == DEFAULT_DOMAIN && !rest.contains('/') {
                (domain, format!("{OFFICIAL_REPO_PREFIX}{rest}"))
            } else {
                (domain, rest.to_owned())
            }
        }
        Some(_) => (DEFAULT_DOMAIN, repository.to_owned()),
        None => (
            DEFAULT_DOMAIN,
            format!("{OFFICIAL_REPO_PREFIX}{repository}"),
        ),
    }
}

/// `[a-z0-9]+(?:(?:[._]|__|[-]+)[a-z0-9]+)*`, simplified: lower-case alphanumerics and
/// separators, starting and ending with an alphanumeric.
fn valid_path_component(component: &str) -> bool {
    let bytes = component.as_bytes();
    let alnum = |b: &u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    !bytes.is_empty()
        && bytes.first().is_some_and(alnum)
        && bytes.last().is_some_and(alnum)
        && bytes
            .iter()
            .all(|b| alnum(b) || matches!(b, b'.' | b'_' | b'-'))
}

/// `[\w][\w.-]{0,127}`.
fn valid_tag(tag: &str) -> bool {
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    tag.len() <= 128
        && tag.bytes().next().is_some_and(word)
        && tag.bytes().all(|b| word(b) || matches!(b, b'.' | b'-'))
}

fn valid_digest(digest: &str) -> bool {
    digest.split_once(':').is_some_and(|(algorithm, hex)| {
        !algorithm.is_empty() && hex.len() >= 32 && hex.bytes().all(|b| b.is_ascii_hexdigit())
    })
}

/// Whether `reference` can only be an image ID (prefix): `sha256:<hex>` or bare lower-case hex.
#[must_use]
pub fn id_prefix(reference: &str) -> Option<&str> {
    let hex = reference.strip_prefix("sha256:").unwrap_or(reference);
    (!hex.is_empty()
        && hex.len() <= 64
        && hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
    .then_some(hex)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_like_docker() {
        for (reference, full) in [
            ("alpine", "docker.io/library/alpine:latest"),
            ("alpine:3.21", "docker.io/library/alpine:3.21"),
            ("library/alpine", "docker.io/library/alpine:latest"),
            ("me/app", "docker.io/me/app:latest"),
            ("docker.io/alpine", "docker.io/library/alpine:latest"),
            ("index.docker.io/me/app:v1", "docker.io/me/app:v1"),
            ("ghcr.io/org/tool:1.2", "ghcr.io/org/tool:1.2"),
            ("localhost:5000/app", "localhost:5000/app:latest"),
            ("localhost/app", "localhost/app:latest"),
            ("hafen.test/selftest:1", "hafen.test/selftest:1"),
            (
                "alpine@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                "docker.io/library/alpine@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            ),
        ] {
            assert_eq!(normalize(reference).as_deref(), Some(full), "{reference}");
        }
    }

    #[test]
    fn rejects_invalid_references() {
        for reference in [
            "",
            "Alpine",
            "alpine:",
            "alpine:-x",
            "-x",
            "a//b",
            "app@sha256:xyz",
            ":tag",
        ] {
            assert_eq!(normalize(reference), None, "{reference}");
        }
    }

    #[test]
    fn id_prefixes() {
        assert_eq!(id_prefix("sha256:abc123"), Some("abc123"));
        assert_eq!(id_prefix("abc123"), Some("abc123"));
        assert_eq!(id_prefix("alpine"), None);
        assert_eq!(id_prefix("ABC"), None);
        assert_eq!(id_prefix("sha256:"), None);
    }
}

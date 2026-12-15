//! Docker image references, normalized as Docker's `reference.ParseNormalizedNamed` does:
//! `alpine` → `docker.io/library/alpine:latest`, `me/app` → `docker.io/me/app:latest`,
//! `ghcr.io/x/y:1` stays. These full names are the image names in containerd.

use crate::images::Reference;

/// The full name of `reference`, with a tag (`latest` unless it has a tag or a digest); `None`
/// if it is not a valid reference. Parsed by [`Reference`], the full Docker grammar.
#[must_use]
pub fn normalize(reference: &str) -> Option<String> {
    Reference::parse(reference)
        .ok()
        .map(|reference| reference.with_default_tag().to_string())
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

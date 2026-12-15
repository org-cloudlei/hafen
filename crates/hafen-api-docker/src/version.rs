//! API versions and their negotiation.
//!
//! Docker clients ask `/_ping` for the daemon's `Api-Version` header, use the lower of that and
//! their own version, and then prefix every path with it (`/v1.51/info`). Requests without a
//! prefix use [`MAX_VERSION`]. A prefix outside [`MIN_VERSION`]..=[`MAX_VERSION`] is rejected with
//! `400 Bad Request`, worded like Moby's error so clients and users recognize it.

use std::fmt;

/// A Docker Engine API version, `major.minor` (e.g. `1.51`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ApiVersion {
    pub major: u32,
    pub minor: u32,
}

impl ApiVersion {
    #[must_use]
    pub const fn new(major: u32, minor: u32) -> Self {
        Self { major, minor }
    }

    /// Parses `major.minor`; both parts are decimal numbers without sign.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        let (major, minor) = s.split_once('.')?;
        let number = |part: &str| {
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            part.parse().ok()
        };
        Some(Self::new(number(major)?, number(minor)?))
    }
}

impl fmt::Display for ApiVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

/// The newest API version Hafen serves, advertised in `Api-Version` and used for requests without
/// a version prefix.
///
/// 1.51 is the newest version whose specification the served JSON shapes have been checked
/// against (Moby 28). Raise it only together with the changes of the newer specification.
pub const MAX_VERSION: ApiVersion = ApiVersion::new(1, 51);

/// The oldest API version Hafen accepts. Same as Moby 29's minimum: older versions carry
/// semantics that current clients no longer use.
pub const MIN_VERSION: ApiVersion = ApiVersion::new(1, 44);

/// Why a requested API version is not served.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum VersionError {
    #[error("client version {0} is too new. Maximum supported API version is {MAX_VERSION}")]
    TooNew(ApiVersion),
    #[error(
        "client version {0} is too old. Minimum supported API version is {MIN_VERSION}, \
         please upgrade your client to a newer version"
    )]
    TooOld(ApiVersion),
}

/// Checks that `version` is served.
pub fn check(version: ApiVersion) -> Result<ApiVersion, VersionError> {
    if version > MAX_VERSION {
        Err(VersionError::TooNew(version))
    } else if version < MIN_VERSION {
        Err(VersionError::TooOld(version))
    } else {
        Ok(version)
    }
}

/// Splits a request path into its version prefix (if any) and the rest: `/v1.51/info` →
/// `(Some(1.51), "/info")`. A segment that only looks like a version (`/v1/info`, `/vx/info`) is
/// no prefix; such paths are unknown endpoints, as in Moby.
#[must_use]
pub fn split_path(path: &str) -> (Option<ApiVersion>, &str) {
    let Some(rest) = path.strip_prefix("/v") else {
        return (None, path);
    };
    let (segment, tail) = rest.find('/').map_or((rest, ""), |i| rest.split_at(i));
    match ApiVersion::parse(segment) {
        Some(version) => (Some(version), if tail.is_empty() { "/" } else { tail }),
        None => (None, path),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_versions() {
        assert_eq!(ApiVersion::parse("1.47"), Some(ApiVersion::new(1, 47)));
        assert_eq!(ApiVersion::parse("1.5"), Some(ApiVersion::new(1, 5)));
        for bad in ["", "1", "1.", ".1", "1.x", "1.-2", "+1.2", "1.2.3", "v1.2"] {
            assert_eq!(ApiVersion::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn orders_numerically() {
        assert!(ApiVersion::new(1, 9) < ApiVersion::new(1, 10));
        assert!(ApiVersion::new(1, 99) < ApiVersion::new(2, 0));
        assert_eq!(MAX_VERSION.to_string(), "1.51");
    }

    #[test]
    fn serves_at_least_1_47() {
        assert!(MIN_VERSION <= ApiVersion::new(1, 47));
        assert!(MAX_VERSION >= ApiVersion::new(1, 47));
        assert_eq!(check(ApiVersion::new(1, 47)), Ok(ApiVersion::new(1, 47)));
        assert_eq!(check(MIN_VERSION), Ok(MIN_VERSION));
        assert_eq!(check(MAX_VERSION), Ok(MAX_VERSION));
    }

    #[test]
    fn rejects_versions_out_of_range_like_moby() {
        let new = check(ApiVersion::new(1, 99)).expect_err("too new");
        assert_eq!(
            new.to_string(),
            "client version 1.99 is too new. Maximum supported API version is 1.51"
        );
        let old = check(ApiVersion::new(1, 12)).expect_err("too old");
        assert_eq!(
            old.to_string(),
            "client version 1.12 is too old. Minimum supported API version is 1.44, please \
             upgrade your client to a newer version"
        );
    }

    #[test]
    fn splits_the_version_prefix() {
        let v = Some(ApiVersion::new(1, 47));
        assert_eq!(split_path("/v1.47/info"), (v, "/info"));
        assert_eq!(
            split_path("/v1.47/containers/json"),
            (v, "/containers/json")
        );
        assert_eq!(split_path("/v1.47"), (v, "/"));
        assert_eq!(split_path("/_ping"), (None, "/_ping"));
        assert_eq!(split_path("/v1/info"), (None, "/v1/info"));
        assert_eq!(split_path("/volumes"), (None, "/volumes"));
        assert_eq!(split_path("/version"), (None, "/version"));
    }
}

//! Host detection and minimum-requirement checks.
//!
//! v1.0 supports only macOS 14 or later on Apple Silicon (ADR-001).

use std::fmt;
use std::process::Command;

use serde::Serialize;

/// Oldest supported macOS version.
pub const MIN_MACOS: MacosVersion = MacosVersion {
    major: 14,
    minor: 0,
};

/// macOS version as `major.minor`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct MacosVersion {
    pub major: u32,
    pub minor: u32,
}

impl MacosVersion {
    /// Parses versions such as `14`, `15.3` or `26.1.2` (the patch level is ignored).
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        let mut parts = s.trim().split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = match parts.next() {
            Some(m) => m.parse().ok()?,
            None => 0,
        };
        Some(Self { major, minor })
    }
}

impl fmt::Display for MacosVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

/// Why the host is not supported.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Unsupported {
    #[error("Hafen currently runs only on macOS (found: {0})")]
    Os(String),
    #[error("Hafen requires Apple Silicon (found: {0})")]
    Arch(String),
    #[error("could not determine the macOS version")]
    UnknownVersion,
    #[error("Hafen requires macOS {min} or later (found: {found})", min = MIN_MACOS)]
    TooOld { found: MacosVersion },
}

/// Description of the host system.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Host {
    pub os: String,
    pub arch: String,
    pub macos_version: Option<MacosVersion>,
}

impl Host {
    /// Detects the current host system.
    #[must_use]
    pub fn detect() -> Self {
        Self {
            os: std::env::consts::OS.to_owned(),
            arch: std::env::consts::ARCH.to_owned(),
            macos_version: detect_macos_version(),
        }
    }

    /// Checks the minimum requirements for v1.0.
    pub fn check_supported(&self) -> Result<(), Unsupported> {
        if self.os != "macos" {
            return Err(Unsupported::Os(self.os.clone()));
        }
        if self.arch != "aarch64" {
            return Err(Unsupported::Arch(self.arch.clone()));
        }
        match self.macos_version {
            None => Err(Unsupported::UnknownVersion),
            Some(found) if found < MIN_MACOS => Err(Unsupported::TooOld { found }),
            Some(_) => Ok(()),
        }
    }
}

fn detect_macos_version() -> Option<MacosVersion> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let out = Command::new("/usr/sbin/sysctl")
        .args(["-n", "kern.osproductversion"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    MacosVersion::parse(std::str::from_utf8(&out.stdout).ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mac(version: &str) -> Host {
        Host {
            os: "macos".into(),
            arch: "aarch64".into(),
            macos_version: MacosVersion::parse(version),
        }
    }

    #[test]
    fn parses_versions() {
        assert_eq!(
            MacosVersion::parse("26.2.1\n"),
            Some(MacosVersion {
                major: 26,
                minor: 2
            })
        );
        assert_eq!(
            MacosVersion::parse("14"),
            Some(MacosVersion {
                major: 14,
                minor: 0
            })
        );
        assert_eq!(MacosVersion::parse(""), None);
        assert_eq!(MacosVersion::parse("x.1"), None);
    }

    #[test]
    fn accepts_supported_hosts() {
        assert_eq!(mac("14.0").check_supported(), Ok(()));
        assert_eq!(mac("27.2").check_supported(), Ok(()));
    }

    #[test]
    fn rejects_unsupported_hosts() {
        assert!(matches!(
            mac("13.6").check_supported(),
            Err(Unsupported::TooOld { .. })
        ));
        let intel = Host {
            arch: "x86_64".into(),
            ..mac("15.0")
        };
        assert!(matches!(intel.check_supported(), Err(Unsupported::Arch(_))));
        let linux = Host {
            os: "linux".into(),
            macos_version: None,
            ..mac("15.0")
        };
        assert!(matches!(linux.check_supported(), Err(Unsupported::Os(_))));
    }

    #[test]
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    fn detects_this_mac() {
        assert!(Host::detect().macos_version.is_some());
    }
}

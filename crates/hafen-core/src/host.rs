//! Host detection and minimum-requirement checks.
//!
//! v1.0 supports only macOS 14 or later on Apple Silicon (ADR-001).

use std::fmt;
use std::process::Command;

use serde::{Deserialize, Serialize};

/// Oldest supported macOS version.
pub const MIN_MACOS: MacosVersion = MacosVersion {
    major: 14,
    minor: 0,
};

/// macOS version as `major.minor`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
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
///
/// The hardware fields are informational (benchmark results, bug reports); they are `None` when
/// they cannot be determined, e.g. on hosts other than macOS.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Host {
    pub os: String,
    pub arch: String,
    pub macos_version: Option<MacosVersion>,
    /// Hardware model identifier, e.g. `Mac14,3` (`sysctl hw.model`).
    #[serde(default)]
    pub model: Option<String>,
    /// CPU brand string, e.g. `Apple M2` (`sysctl machdep.cpu.brand_string`).
    #[serde(default)]
    pub chip: Option<String>,
    /// Number of logical CPUs.
    #[serde(default)]
    pub cpus: Option<u32>,
    /// Physical memory in bytes (`sysctl hw.memsize`).
    #[serde(default)]
    pub memory_bytes: Option<u64>,
}

impl Host {
    /// Detects the current host system.
    #[must_use]
    pub fn detect() -> Self {
        Self {
            os: std::env::consts::OS.to_owned(),
            arch: std::env::consts::ARCH.to_owned(),
            macos_version: sysctl("kern.osproductversion").and_then(|v| MacosVersion::parse(&v)),
            model: sysctl("hw.model"),
            chip: sysctl("machdep.cpu.brand_string"),
            cpus: std::thread::available_parallelism()
                .ok()
                .and_then(|n| u32::try_from(n.get()).ok()),
            memory_bytes: sysctl("hw.memsize").and_then(|v| v.parse().ok()),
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

/// Reads a `sysctl` value as trimmed text (`None` off macOS or on any error).
fn sysctl(name: &str) -> Option<String> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let out = Command::new("/usr/sbin/sysctl")
        .args(["-n", name])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let value = std::str::from_utf8(&out.stdout).ok()?.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mac(version: &str) -> Host {
        Host {
            os: "macos".into(),
            arch: "aarch64".into(),
            macos_version: MacosVersion::parse(version),
            model: None,
            chip: None,
            cpus: None,
            memory_bytes: None,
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
        let host = Host::detect();
        assert!(host.macos_version.is_some());
        assert!(host.model.is_some());
        assert!(host.chip.is_some_and(|c| c.starts_with("Apple")));
        assert!(host.memory_bytes.is_some_and(|m| m > 0));
    }

    #[test]
    fn host_round_trips_through_json() {
        let host = Host {
            model: Some("Mac14,3".into()),
            chip: Some("Apple M2".into()),
            cpus: Some(8),
            memory_bytes: Some(16 << 30),
            ..mac("15.3")
        };
        let json = serde_json::to_string(&host).expect("serializes");
        assert_eq!(serde_json::from_str::<Host>(&json).expect("parses"), host);
        // Older documents without hardware fields still parse.
        let old = r#"{"os":"macos","arch":"aarch64","macos_version":{"major":14,"minor":0}}"#;
        assert_eq!(
            serde_json::from_str::<Host>(old).expect("parses"),
            mac("14.0")
        );
    }
}

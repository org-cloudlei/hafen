//! Image platforms for `POST /containers/create?platform=…`, as containerd's `platforms`
//! package parses, normalizes and matches them (the version Moby v28.5 vendors).
//!
//! Without a platform Moby's containerd image store takes any present platform of the image,
//! preferring the host's, and warns when the one it took cannot run on the host. With one, only
//! that platform (strictly, after normalization) is accepted; an image without it is "not
//! found".

use std::fmt;

/// The platform Hafen's containers run on.
pub const HOST_OS: &str = "linux";
/// The host architecture (Go's `GOARCH`).
pub const HOST_ARCHITECTURE: &str = "arm64";
/// The variant `platforms.DefaultSpec` reports on Apple Silicon.
pub const HOST_VARIANT: &str = "v8";

/// An OCI platform (`os/architecture[/variant]`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Platform {
    pub os: String,
    pub architecture: String,
    pub variant: String,
}

const KNOWN_OS: [&str; 17] = [
    "aix",
    "android",
    "darwin",
    "dragonfly",
    "freebsd",
    "hurd",
    "illumos",
    "ios",
    "js",
    "linux",
    "nacl",
    "netbsd",
    "openbsd",
    "plan9",
    "solaris",
    "windows",
    "zos",
];

const KNOWN_ARCH: [&str; 24] = [
    "386",
    "amd64",
    "amd64p32",
    "arm",
    "armbe",
    "arm64",
    "arm64be",
    "ppc64",
    "ppc64le",
    "loong64",
    "mips",
    "mipsle",
    "mips64",
    "mips64le",
    "mips64p32",
    "mips64p32le",
    "ppc",
    "riscv",
    "riscv64",
    "s390",
    "s390x",
    "sparc",
    "sparc64",
    "wasm",
];

const SPECIFIER_PATTERN: &str = "^[A-Za-z0-9_.-]+$";

fn normalize_os(os: &str) -> String {
    let os = os.to_ascii_lowercase();
    if os == "macos" {
        "darwin".to_owned()
    } else {
        os
    }
}

/// containerd's `normalizeArch`.
fn normalize_arch(architecture: &str, variant: &str) -> (String, String) {
    let architecture = architecture.to_ascii_lowercase();
    let variant = variant.to_ascii_lowercase();
    match architecture.as_str() {
        "i386" => ("386".to_owned(), String::new()),
        "x86_64" | "x86-64" | "amd64" => {
            let variant = if variant == "v1" {
                String::new()
            } else {
                variant
            };
            ("amd64".to_owned(), variant)
        }
        "aarch64" | "arm64" => {
            let variant = match variant.as_str() {
                "8" | "v8" | "v8.0" => String::new(),
                "9" | "9.0" | "v9.0" => "v9".to_owned(),
                _ => variant,
            };
            ("arm64".to_owned(), variant)
        }
        "armhf" => ("arm".to_owned(), "v7".to_owned()),
        "armel" => ("arm".to_owned(), "v6".to_owned()),
        "arm" => {
            let variant = match variant.as_str() {
                "" | "7" => "v7".to_owned(),
                "5" | "6" | "8" => format!("v{variant}"),
                _ => variant,
            };
            ("arm".to_owned(), variant)
        }
        _ => (architecture, variant),
    }
}

impl Platform {
    #[must_use]
    pub fn new(os: &str, architecture: &str, variant: &str) -> Self {
        Self {
            os: os.to_owned(),
            architecture: architecture.to_owned(),
            variant: variant.to_owned(),
        }
    }

    /// The platform `platforms.DefaultSpec` reports for the guest.
    #[must_use]
    pub fn host() -> Self {
        Self::new(HOST_OS, HOST_ARCHITECTURE, HOST_VARIANT)
    }

    /// containerd's `platforms.Parse`; the error text is its own.
    pub fn parse(specifier: &str) -> Result<Self, String> {
        let invalid = |reason: String| format!("{reason}: invalid argument");
        if specifier.contains('*') {
            return Err(invalid(format!(
                "{specifier:?}: wildcards not yet supported"
            )));
        }
        let parts: Vec<&str> = specifier.splitn(4, '/').collect();
        for (index, part) in parts.iter().enumerate() {
            // The OS may carry a version in parentheses (`windows(10.0.17763)`), ignored here.
            let part = if index == 0 {
                part.split_once('(')
                    .filter(|(_, rest)| rest.ends_with(')'))
                    .map_or(*part, |(os, _)| os)
            } else {
                part
            };
            if part.is_empty()
                || !part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
            {
                return Err(invalid(format!(
                    "{part:?} is an invalid component of {specifier:?}: platform specifier \
                     component must match {SPECIFIER_PATTERN:?}"
                )));
            }
        }
        let os_part = parts[0].split('(').next().unwrap_or(parts[0]);
        match parts.as_slice() {
            [_] => {
                let os = normalize_os(os_part);
                if KNOWN_OS.contains(&os.as_str()) {
                    return Ok(Self::new(&os, HOST_ARCHITECTURE, ""));
                }
                let (architecture, mut variant) = normalize_arch(os_part, "");
                if architecture == "arm" && variant == "v7" {
                    variant.clear();
                }
                if KNOWN_ARCH.contains(&architecture.as_str()) {
                    return Ok(Self::new(HOST_OS, &architecture, &variant));
                }
                Err(invalid(format!(
                    "{specifier:?}: unknown operating system or architecture"
                )))
            }
            [_, architecture] => {
                let (architecture, variant) = normalize_arch(architecture, "");
                Ok(Self::new(&normalize_os(os_part), &architecture, &variant))
            }
            [_, architecture, variant] => {
                let (architecture, mut variant) = normalize_arch(architecture, variant);
                if architecture == "arm64" && variant.is_empty() {
                    "v8".clone_into(&mut variant);
                }
                Ok(Self::new(&normalize_os(os_part), &architecture, &variant))
            }
            _ => Err(invalid(format!(
                "{specifier:?}: cannot parse platform: too many components"
            ))),
        }
    }

    /// containerd's `platforms.Normalize`.
    #[must_use]
    pub fn normalized(&self) -> Self {
        let (architecture, variant) = normalize_arch(&self.architecture, &self.variant);
        Self {
            os: normalize_os(&self.os),
            architecture,
            variant,
        }
    }

    /// `platforms.OnlyStrict(self).Match(other)`: the same platform after normalization.
    #[must_use]
    pub fn matches_strictly(&self, other: &Self) -> bool {
        self.normalized() == other.normalized()
    }

    /// Whether the host runs images of this platform: Moby's
    /// `OnlyPlatformWithFallback(maximumSpec())`, which on arm64 also accepts 32-bit ARM.
    #[must_use]
    pub fn runs_on_host(&self) -> bool {
        let platform = self.normalized();
        if platform.os != HOST_OS {
            return false;
        }
        match platform.architecture.as_str() {
            "arm64" => platform.variant.is_empty(),
            "arm" => matches!(platform.variant.as_str(), "v5" | "v6" | "v7" | "v8"),
            _ => false,
        }
    }
}

/// `platforms.FormatAll`: `os/architecture[/variant]`, `unknown` without an OS.
impl fmt::Display for Platform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.os.is_empty() {
            return f.write_str("unknown");
        }
        let parts = [&self.os, &self.architecture, &self.variant];
        let joined: Vec<&str> = parts
            .iter()
            .map(|part| part.as_str())
            .filter(|part| !part.is_empty())
            .collect();
        f.write_str(&joined.join("/"))
    }
}

/// Moby's warning for an image whose platform the host cannot run, chosen without a platform
/// in the request.
#[must_use]
pub fn mismatch_warning(image: &Platform) -> Option<String> {
    (!image.os.is_empty() && !image.runs_on_host()).then(|| {
        format!(
            "The requested image's platform ({image}) does not match the detected host platform \
             ({}) and no specific platform was requested",
            Platform::host()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_like_containerd() {
        let cases = [
            ("linux", Platform::new("linux", "arm64", "")),
            ("arm64", Platform::new("linux", "arm64", "")),
            ("amd64", Platform::new("linux", "amd64", "")),
            ("armhf", Platform::new("linux", "arm", "")),
            ("linux/amd64", Platform::new("linux", "amd64", "")),
            ("Linux/AARCH64", Platform::new("linux", "arm64", "")),
            ("linux/arm64/v8", Platform::new("linux", "arm64", "v8")),
            ("linux/arm", Platform::new("linux", "arm", "v7")),
            ("linux/arm/6", Platform::new("linux", "arm", "v6")),
            ("macos/arm64", Platform::new("darwin", "arm64", "")),
            (
                "linuxDifferentOS/arm64/v8",
                Platform::new("linuxdifferentos", "arm64", "v8"),
            ),
            (
                "linux/arm64DifferentArch",
                Platform::new("linux", "arm64differentarch", ""),
            ),
            (
                "windows(10.0.17763)/amd64",
                Platform::new("windows", "amd64", ""),
            ),
        ];
        for (specifier, expected) in cases {
            assert_eq!(Platform::parse(specifier), Ok(expected), "{specifier}");
        }
    }

    #[test]
    fn rejects_what_containerd_rejects() {
        assert_eq!(
            Platform::parse("linux/*"),
            Err("\"linux/*\": wildcards not yet supported: invalid argument".to_owned())
        );
        assert_eq!(
            Platform::parse("nonsense"),
            Err(
                "\"nonsense\": unknown operating system or architecture: invalid argument"
                    .to_owned()
            )
        );
        assert_eq!(
            Platform::parse("linux/arm64/v8/x"),
            Err("\"linux/arm64/v8/x\": cannot parse platform: too many components: invalid argument"
                .to_owned())
        );
        assert!(
            Platform::parse("linux//arm64")
                .expect_err("empty component")
                .contains("is an invalid component of")
        );
        assert!(Platform::parse("linux/a b").is_err());
    }

    #[test]
    fn strict_matching_normalizes_both_sides() {
        let busybox = Platform::new("linux", "arm64", "v8");
        assert!(
            Platform::parse("linux/arm64")
                .unwrap()
                .matches_strictly(&busybox)
        );
        assert!(
            Platform::new("linux", "aarch64", "")
                .matches_strictly(&Platform::new("linux", "arm64", ""))
        );
        assert!(
            !Platform::parse("linuxDifferentOS/arm64/v8")
                .unwrap()
                .matches_strictly(&busybox)
        );
        assert!(
            !Platform::parse("linux/arm64DifferentArch")
                .unwrap()
                .matches_strictly(&busybox)
        );
        assert!(
            !Platform::parse("linux/arm/v7")
                .unwrap()
                .matches_strictly(&busybox)
        );
    }

    #[test]
    fn the_host_runs_arm64_and_32_bit_arm() {
        assert!(Platform::new("linux", "arm64", "").runs_on_host());
        assert!(Platform::new("linux", "arm64", "v8").runs_on_host());
        assert!(Platform::new("linux", "arm", "v7").runs_on_host());
        assert!(!Platform::new("linux", "amd64", "").runs_on_host());
        assert!(!Platform::new("windows", "arm64", "").runs_on_host());
        assert_eq!(mismatch_warning(&Platform::new("linux", "arm", "v7")), None);
        assert_eq!(
            mismatch_warning(&Platform::new("linux", "amd64", "")),
            Some(
                "The requested image's platform (linux/amd64) does not match the detected \
                 host platform (linux/arm64/v8) and no specific platform was requested"
                    .to_owned()
            )
        );
    }

    #[test]
    fn formats_like_format_all() {
        assert_eq!(
            Platform::new("linux", "arm", "v7").to_string(),
            "linux/arm/v7"
        );
        assert_eq!(
            Platform::new("linux", "amd64", "").to_string(),
            "linux/amd64"
        );
        assert_eq!(Platform::default().to_string(), "unknown");
    }
}

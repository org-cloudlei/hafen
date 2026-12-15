//! `HostConfig.SecurityOpt` (`--security-opt`) and the security settings of the OCI spec that
//! follow from it: seccomp, `no-new-privileges` and writable cgroups (Moby's
//! `parseSecurityOpt` in `daemon/daemon_unix.go` and `WithSeccomp` in `daemon/seccomp_linux.go`).
//!
//! `label=…`, `disable` and `apparmor=…` are accepted and have no effect: the guest kernel has
//! neither `SELinux` nor `AppArmor`, where Moby ignores them too.

use super::seccomp::{self, KernelVersion, LinuxSeccomp, SeccompError, Target};

/// `seccomp=unconfined`: no filter.
const UNCONFINED: &str = "unconfined";
/// `seccomp=builtin`: Docker's default profile, also when the daemon has another default.
const BUILTIN: &str = "builtin";

/// What `--security-opt` asked for (Moby's `container.SecurityOptions`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SecurityOptions {
    /// `seccomp=…`: empty (Docker's default), `unconfined`, `builtin` or a profile (JSON).
    pub seccomp_profile: String,
    pub no_new_privileges: bool,
    /// `writable-cgroups=…`; unset follows `--privileged`.
    pub writable_cgroups: Option<bool>,
}

/// A `--security-opt` Moby does not accept, with its message.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SecurityOptError {
    #[error("invalid --security-opt 1: {}", quote(.0))]
    NoValue(String),
    #[error("invalid --security-opt 2: {}", quote(.0))]
    Invalid(String),
}

/// Go's `%q`, for the strings these messages show.
fn quote(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| format!("\"{s}\""))
}

impl SecurityOptions {
    /// Parses `HostConfig.SecurityOpt` as Moby does: flags (`no-new-privileges`,
    /// `writable-cgroups`, `disable`) and `key=value` (or the deprecated `key:value`).
    pub fn parse(options: &[String]) -> Result<Self, SecurityOptError> {
        let mut parsed = Self::default();
        for opt in options {
            match opt.as_str() {
                "no-new-privileges" => {
                    parsed.no_new_privileges = true;
                    continue;
                }
                "writable-cgroups" => {
                    parsed.writable_cgroups = Some(true);
                    continue;
                }
                "disable" => continue,
                _ => {}
            }
            let (key, value) = opt
                .split_once('=')
                .or_else(|| opt.split_once(':'))
                .ok_or_else(|| SecurityOptError::NoValue(opt.clone()))?;
            let invalid = || SecurityOptError::Invalid(opt.clone());
            match key {
                "label" | "apparmor" => {}
                "seccomp" => value.clone_into(&mut parsed.seccomp_profile),
                "no-new-privileges" => {
                    parsed.no_new_privileges = parse_bool(value).ok_or_else(invalid)?;
                }
                "writable-cgroups" => {
                    parsed.writable_cgroups = Some(parse_bool(value).ok_or_else(invalid)?);
                }
                _ => return Err(invalid()),
            }
        }
        Ok(parsed)
    }

    /// The container's `linux.seccomp` (Moby's `WithSeccomp`): none for `unconfined`; for
    /// `--privileged` none unless a profile was given; otherwise the given profile or Docker's
    /// default. `capabilities` is the container's bounding set, `kernel` the guest's release
    /// (the pinned guest kernel's version when unknown).
    pub fn seccomp(
        &self,
        privileged: bool,
        capabilities: &[String],
        kernel: Option<&str>,
    ) -> Result<Option<LinuxSeccomp>, SeccompError> {
        let target = Target {
            capabilities,
            kernel: kernel
                .and_then(KernelVersion::from_release)
                .unwrap_or(seccomp::GUEST_KERNEL),
        };
        let profile = self.seccomp_profile.as_str();
        match profile {
            UNCONFINED => Ok(None),
            // As in Moby, a privileged container loads whatever was given, even `builtin`
            // (which then fails to decode).
            _ if privileged => {
                if profile.is_empty() {
                    Ok(None)
                } else {
                    seccomp::load_profile(profile, &target)
                }
            }
            "" | BUILTIN => Ok(Some(seccomp::default_profile(&target))),
            _ => seccomp::load_profile(profile, &target),
        }
    }
}

/// Go's `strconv.ParseBool`.
fn parse_bool(value: &str) -> Option<bool> {
    match value {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(options: &[&str]) -> Result<SecurityOptions, SecurityOptError> {
        let options: Vec<String> = options.iter().map(|&o| o.to_owned()).collect();
        SecurityOptions::parse(&options)
    }

    #[test]
    fn parses_what_the_docker_cli_sends() {
        assert_eq!(parse(&[]), Ok(SecurityOptions::default()));
        let profile = r#"{"defaultAction":"SCMP_ACT_ALLOW"}"#;
        let parsed = parse(&[
            "no-new-privileges",
            &format!("seccomp={profile}"),
            "label=disable",
            "apparmor=unconfined",
            "writable-cgroups=false",
        ])
        .expect("valid");
        assert_eq!(
            parsed,
            SecurityOptions {
                seccomp_profile: profile.to_owned(),
                no_new_privileges: true,
                writable_cgroups: Some(false),
            }
        );
        // The deprecated `:` separator and explicit booleans.
        let parsed = parse(&["seccomp:unconfined", "no-new-privileges=true"]).expect("valid");
        assert_eq!(parsed.seccomp_profile, "unconfined");
        assert!(parsed.no_new_privileges);
        assert!(
            !parse(&["no-new-privileges", "no-new-privileges=0"])
                .expect("valid")
                .no_new_privileges
        );
        // A profile with `:` in it splits at `=`.
        assert_eq!(
            parse(&[r#"seccomp={"a":1}"#])
                .expect("valid")
                .seccomp_profile,
            r#"{"a":1}"#
        );
    }

    #[test]
    fn rejects_like_moby() {
        assert_eq!(
            parse(&["bogus"]).map_err(|e| e.to_string()),
            Err(r#"invalid --security-opt 1: "bogus""#.to_owned())
        );
        assert_eq!(
            parse(&["bogus=1"]).map_err(|e| e.to_string()),
            Err(r#"invalid --security-opt 2: "bogus=1""#.to_owned())
        );
        assert_eq!(
            parse(&["no-new-privileges=maybe"]).map_err(|e| e.to_string()),
            Err(r#"invalid --security-opt 2: "no-new-privileges=maybe""#.to_owned())
        );
    }

    #[test]
    fn seccomp_follows_unconfined_privileged_and_custom_profiles() {
        let caps: Vec<String> = super::super::spec::DEFAULT_CAPABILITIES
            .iter()
            .map(|&c| c.to_owned())
            .collect();
        let with = |profile: &str| SecurityOptions {
            seccomp_profile: profile.to_owned(),
            ..SecurityOptions::default()
        };
        let custom = r#"{"defaultAction":"SCMP_ACT_LOG"}"#;
        let resolve = |options: &SecurityOptions, privileged: bool| {
            options
                .seccomp(privileged, &caps, Some("6.18.68-hafen"))
                .map(|p| p.map(|p| p.default_action))
        };

        let default = Ok(Some("SCMP_ACT_ERRNO".to_owned()));
        assert_eq!(resolve(&with(""), false), default);
        assert_eq!(resolve(&with("builtin"), false), default);
        assert_eq!(resolve(&with("unconfined"), false), Ok(None));
        assert_eq!(
            resolve(&with(custom), false),
            Ok(Some("SCMP_ACT_LOG".to_owned()))
        );
        // `--privileged`: no filter, unless one was given explicitly.
        assert_eq!(resolve(&with(""), true), Ok(None));
        assert_eq!(resolve(&with("unconfined"), true), Ok(None));
        assert_eq!(
            resolve(&with(custom), true),
            Ok(Some("SCMP_ACT_LOG".to_owned()))
        );
        assert!(matches!(
            resolve(&with("builtin"), true),
            Err(SeccompError::Decode(_))
        ));
        assert!(matches!(
            resolve(&with("not json"), false),
            Err(SeccompError::Decode(_))
        ));
        // Without a reported kernel release, the pinned guest kernel decides `minKernel`.
        assert_eq!(
            with("").seccomp(false, &caps, None),
            with("").seccomp(false, &caps, Some("6.18.1"))
        );
    }
}

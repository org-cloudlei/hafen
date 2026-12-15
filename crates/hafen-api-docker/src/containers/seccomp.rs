//! Seccomp profiles in Docker's format, turned into the OCI spec's `linux.seccomp` as Moby does
//! it (`github.com/moby/profiles/seccomp`, `setupSeccomp`).
//!
//! A Docker profile extends the OCI one with conditions: `archMap` lists architectures with
//! their sub-architectures, and each syscall rule may `include` or `exclude` itself by
//! architecture, by the container's capabilities (its bounding set) and by the kernel version.
//! Resolving them for one container gives a plain OCI profile. Moby resolves them for the
//! daemon's own architecture and kernel; Hafen's containers run in the guest, so these are the
//! guest's: arm64, and the kernel release the guest reported.
//!
//! The default profile (`seccomp/default.json`) is Moby's, unchanged; its source and version
//! are in `seccomp/README.md`.

use serde::{Deserialize, Deserializer, Serialize};

use crate::serde_util::null_default;

/// Docker's default profile, from moby/profiles [`MOBY_PROFILES_VERSION`].
const DEFAULT_PROFILE: &str = include_str!("seccomp/default.json");

/// The moby/profiles tag `seccomp/default.json` comes from (vendored by Docker Engine
/// `docker-v29.10.2`).
pub const MOBY_PROFILES_VERSION: &str = "seccomp/v0.3.0";

/// The guest's seccomp architecture (`archMap` key) …
const NATIVE_ARCH: &str = "SCMP_ARCH_AARCH64";
/// … and libseccomp's name for it, used by `arches` filters.
const NATIVE_ARCH_NAME: &str = "arm64";

/// The kernel `minKernel` rules are checked against when the guest has not reported its own
/// release: the version of the pinned guest kernel (`guest/kernel/linux.env`).
pub const GUEST_KERNEL: KernelVersion = KernelVersion {
    kernel: 6,
    major: 18,
};

/// Why a profile cannot be used, with Moby's messages.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SeccompError {
    #[error("Decoding seccomp profile failed: {0}")]
    Decode(String),
    #[error(
        "both 'architectures' and 'archMap' are specified in the seccomp profile, use either 'architectures' or 'archMap'"
    )]
    ArchitecturesAndArchMap,
    #[error(
        "both 'name' and 'names' are specified in the seccomp profile, use either 'name' or 'names'"
    )]
    NameAndNames,
}

/// A kernel version as far as profiles compare it: `<kernel>.<major>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct KernelVersion {
    pub kernel: u64,
    pub major: u64,
}

impl KernelVersion {
    /// The version of a kernel release (`uname -r`, e.g. `6.18.68-hafen`): its first two
    /// numbers, like Moby's `parseRelease` (`fmt.Sscanf("%d.%d")`).
    #[must_use]
    pub fn from_release(release: &str) -> Option<Self> {
        let number = |s: &str| -> Option<(u64, usize)> {
            let digits = s.bytes().take_while(u8::is_ascii_digit).count();
            Some((s[..digits].parse().ok()?, digits))
        };
        let (kernel, len) = number(release)?;
        let rest = release[len..].strip_prefix('.')?;
        let (major, _) = number(rest)?;
        Some(Self { kernel, major })
    }

    /// A profile's `minKernel` (`"<kernel>.<major>"`), with the checks and messages of Moby's
    /// `KernelVersion.UnmarshalJSON`. `raw` is the JSON text, quotes included, for the messages.
    fn from_min_kernel(version: &str, raw: &str) -> Result<Self, String> {
        let invalid = |detail: &str| {
            format!(r#"invalid kernel version: {raw}, expected "<kernel>.<major>"{detail}"#)
        };
        let parts: Vec<&str> = version.splitn(3, '.').collect();
        let [kernel, major] = parts[..] else {
            return Err(invalid(""));
        };
        // `strconv.ParseUint(s, 10, 8)`: decimal digits only, at most 255.
        let parse = |s: &str| {
            if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
                return Err(invalid(&format!(
                    ": strconv.ParseUint: parsing {s:?}: invalid syntax"
                )));
            }
            s.parse::<u8>().map(u64::from).map_err(|_| {
                invalid(&format!(
                    ": strconv.ParseUint: parsing {s:?}: value out of range"
                ))
            })
        };
        let version = Self {
            kernel: parse(kernel)?,
            major: parse(major)?,
        };
        if version
            == (Self {
                kernel: 0,
                major: 0,
            })
        {
            return Err(invalid(": version cannot be 0.0"));
        }
        Ok(version)
    }
}

/// `minKernel`: a version string; empty means no condition.
fn min_kernel<'de, D>(deserializer: D) -> Result<Option<KernelVersion>, D::Error>
where
    D: Deserializer<'de>,
{
    let Some(version) = Option::<String>::deserialize(deserializer)? else {
        return Ok(None);
    };
    if version.is_empty() {
        return Ok(None);
    }
    let raw = serde_json::to_string(&version).map_err(serde::de::Error::custom)?;
    KernelVersion::from_min_kernel(&version, &raw)
        .map(Some)
        .map_err(serde::de::Error::custom)
}

/// A profile as Docker reads it (Moby's `seccomp.Seccomp`). Unknown fields are ignored, as by
/// Go's JSON decoder.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Profile {
    #[serde(default, deserialize_with = "null_default")]
    default_action: String,
    #[serde(default)]
    default_errno_ret: Option<u32>,
    #[serde(default, deserialize_with = "null_default")]
    architectures: Vec<String>,
    #[serde(default, deserialize_with = "null_default")]
    flags: Vec<String>,
    #[serde(default, deserialize_with = "null_default")]
    listener_path: String,
    #[serde(default, deserialize_with = "null_default")]
    listener_metadata: String,
    #[serde(default, deserialize_with = "null_default")]
    arch_map: Vec<Architecture>,
    #[serde(default, deserialize_with = "null_default")]
    syscalls: Vec<Syscall>,
}

#[derive(Debug, Default, Deserialize)]
struct Architecture {
    #[serde(default, deserialize_with = "null_default")]
    architecture: String,
    #[serde(
        default,
        rename = "subArchitectures",
        deserialize_with = "null_default"
    )]
    sub_architectures: Vec<String>,
}

/// One rule: OCI's `LinuxSyscall` plus the deprecated single `name` and the conditions.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Syscall {
    #[serde(default, deserialize_with = "null_default")]
    names: Vec<String>,
    #[serde(default, deserialize_with = "null_default")]
    name: String,
    #[serde(default, deserialize_with = "null_default")]
    action: String,
    #[serde(default)]
    errno_ret: Option<u32>,
    #[serde(default, deserialize_with = "null_default")]
    args: Vec<Arg>,
    #[serde(default)]
    includes: Option<Filter>,
    #[serde(default)]
    excludes: Option<Filter>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Filter {
    #[serde(default, deserialize_with = "null_default")]
    caps: Vec<String>,
    #[serde(default, deserialize_with = "null_default")]
    arches: Vec<String>,
    #[serde(default, deserialize_with = "min_kernel")]
    min_kernel: Option<KernelVersion>,
}

impl Filter {
    /// `excludes`: whether any of its conditions holds (Moby checks each list only if set).
    fn excludes(&self, target: &Target<'_>) -> bool {
        self.arches.iter().any(|a| a == NATIVE_ARCH_NAME)
            || self.caps.iter().any(|c| target.capabilities.contains(c))
            || self.min_kernel.is_some_and(|min| target.kernel >= min)
    }

    /// `includes`: whether all of its conditions hold.
    fn includes(&self, target: &Target<'_>) -> bool {
        (self.arches.is_empty() || self.arches.iter().any(|a| a == NATIVE_ARCH_NAME))
            && self.caps.iter().all(|c| target.capabilities.contains(c))
            && self.min_kernel.is_none_or(|min| target.kernel >= min)
    }
}

/// The OCI spec's `linux.seccomp`, field for field as Go's `specs.LinuxSeccomp` writes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinuxSeccomp {
    pub default_action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_errno_ret: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub architectures: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub flags: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub listener_path: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub listener_metadata: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub syscalls: Vec<LinuxSyscall>,
}

/// `specs.LinuxSyscall`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinuxSyscall {
    pub names: Vec<String>,
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub errno_ret: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<Arg>,
}

/// `specs.LinuxSeccompArg`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Arg {
    #[serde(default)]
    pub index: u32,
    #[serde(default)]
    pub value: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub value_two: u64,
    #[serde(default, deserialize_with = "null_default")]
    pub op: String,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes a reference"
)]
fn is_zero(value: &u64) -> bool {
    *value == 0
}

/// What a profile is resolved for: the container's bounding capabilities and the guest kernel.
#[derive(Debug, Clone, Copy)]
pub struct Target<'a> {
    /// `process.capabilities.bounding`, `CAP_`-prefixed.
    pub capabilities: &'a [String],
    pub kernel: KernelVersion,
}

/// Docker's default profile for `target` (Moby's `GetDefaultProfile`).
#[must_use]
pub fn default_profile(target: &Target<'_>) -> LinuxSeccomp {
    load_profile(DEFAULT_PROFILE, target)
        .expect("the vendored default profile is valid (tested)")
        .expect("the vendored default profile has rules (tested)")
}

/// A profile sent by the client (`--security-opt seccomp=<file>`: the CLI sends the file's
/// content), resolved for `target` (Moby's `LoadProfile`). `None`: the profile has neither a
/// default action nor rules, which Moby takes as no filter at all.
pub fn load_profile(body: &str, target: &Target<'_>) -> Result<Option<LinuxSeccomp>, SeccompError> {
    let profile: Profile =
        serde_json::from_str(body).map_err(|error| SeccompError::Decode(error.to_string()))?;
    setup(profile, target)
}

/// Moby's `setupSeccomp`.
fn setup(profile: Profile, target: &Target<'_>) -> Result<Option<LinuxSeccomp>, SeccompError> {
    if profile.default_action.is_empty() && profile.syscalls.is_empty() {
        return Ok(None);
    }
    if !profile.architectures.is_empty() && !profile.arch_map.is_empty() {
        return Err(SeccompError::ArchitecturesAndArchMap);
    }
    let mut architectures = profile.architectures;
    if let Some(native) = profile
        .arch_map
        .into_iter()
        .find(|a| a.architecture == NATIVE_ARCH)
    {
        architectures.push(native.architecture);
        architectures.extend(native.sub_architectures);
    }

    let mut syscalls = Vec::new();
    for call in profile.syscalls {
        let mut names = call.names;
        if !call.name.is_empty() {
            if !names.is_empty() {
                return Err(SeccompError::NameAndNames);
            }
            names = vec![call.name];
        }
        let excluded = call.excludes.as_ref().is_some_and(|f| f.excludes(target));
        let included = call.includes.as_ref().is_none_or(|f| f.includes(target));
        if excluded || !included {
            continue;
        }
        syscalls.push(LinuxSyscall {
            names,
            action: call.action,
            errno_ret: call.errno_ret,
            args: call.args,
        });
    }

    Ok(Some(LinuxSeccomp {
        default_action: profile.default_action,
        default_errno_ret: profile.default_errno_ret,
        architectures,
        flags: profile.flags,
        listener_path: profile.listener_path,
        listener_metadata: profile.listener_metadata,
        syscalls,
    }))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::containers::spec::DEFAULT_CAPABILITIES;

    fn caps(caps: &[&str]) -> Vec<String> {
        caps.iter().map(|&c| c.to_owned()).collect()
    }

    fn default_caps() -> Vec<String> {
        caps(DEFAULT_CAPABILITIES)
    }

    fn target(capabilities: &[String]) -> Target<'_> {
        Target {
            capabilities,
            kernel: GUEST_KERNEL,
        }
    }

    /// Every syscall name the profile allows.
    fn allowed(profile: &LinuxSeccomp) -> Vec<&str> {
        profile
            .syscalls
            .iter()
            .filter(|s| s.action == "SCMP_ACT_ALLOW")
            .flat_map(|s| s.names.iter().map(String::as_str))
            .collect()
    }

    /// Whether `name` is allowed without conditions on its arguments.
    fn allows(profile: &LinuxSeccomp, name: &str) -> bool {
        profile.syscalls.iter().any(|s| {
            s.action == "SCMP_ACT_ALLOW" && s.args.is_empty() && s.names.iter().any(|n| n == name)
        })
    }

    #[test]
    fn vendored_profile_parses() {
        let profile: Profile = serde_json::from_str(DEFAULT_PROFILE).expect("valid profile");
        assert_eq!(profile.default_action, "SCMP_ACT_ERRNO");
        assert!(profile.syscalls.len() > 50);
    }

    #[test]
    fn default_profile_denies_with_eperm_on_arm64() {
        let profile = default_profile(&target(&default_caps()));
        assert_eq!(profile.default_action, "SCMP_ACT_ERRNO");
        assert_eq!(profile.default_errno_ret, Some(1));
        assert_eq!(
            profile.architectures,
            ["SCMP_ARCH_AARCH64", "SCMP_ARCH_ARM"]
        );
        for call in [
            "read",
            "write",
            "openat",
            "clone",
            "execve",
            "exit_group",
            "ptrace",
        ] {
            assert!(allowed(&profile).contains(&call), "{call} is allowed");
        }
        // arm-only rules are in; those of other architectures are not.
        assert!(allows(&profile, "arm_fadvise64_64"));
        assert!(allows(&profile, "set_tls"));
        assert!(!allowed(&profile).contains(&"arch_prctl"));
        assert!(!allowed(&profile).contains(&"s390_pci_mmio_read"));
        // Blocked: keyring, kernel modules, mounts and namespaces without CAP_SYS_ADMIN.
        for call in [
            "add_key",
            "keyctl",
            "request_key",
            "init_module",
            "mount",
            "umount2",
            "unshare",
            "setns",
            "bpf",
            "reboot",
            "kexec_load",
        ] {
            assert!(!allowed(&profile).contains(&call), "{call} is blocked");
        }
        // `clone` is allowed only without namespace flags; `clone3` returns ENOSYS so that libc
        // falls back to `clone`.
        let clone = profile
            .syscalls
            .iter()
            .find(|s| s.names == ["clone"] && !s.args.is_empty())
            .expect("clone rule");
        // The namespace flags (`CLONE_NEWNS | CLONE_NEWUTS | …`) must all be clear.
        assert_eq!(clone.args[0].index, 0);
        assert_eq!(clone.args[0].op, "SCMP_CMP_MASKED_EQ");
        assert_eq!(clone.args[0].value, 0x7E02_0000);
        assert_eq!(clone.args[0].value_two, 0);
        let clone3 = profile
            .syscalls
            .iter()
            .find(|s| s.names == ["clone3"])
            .expect("clone3 rule");
        assert_eq!(clone3.action, "SCMP_ACT_ERRNO");
        assert_eq!(clone3.errno_ret, Some(38));
    }

    #[test]
    fn capabilities_unlock_rules() {
        let base = default_profile(&target(&default_caps()));
        let with = |extra: &[&str]| {
            let mut capabilities = default_caps();
            capabilities.extend(caps(extra));
            default_profile(&target(&capabilities))
        };

        // `includes.caps`: CAP_SYS_ADMIN unlocks mounts and namespaces.
        let admin = with(&["CAP_SYS_ADMIN"]);
        for call in [
            "mount",
            "umount2",
            "unshare",
            "setns",
            "clone3",
            "fsopen",
            "sethostname",
        ] {
            assert!(!allows(&base, call), "{call} needs CAP_SYS_ADMIN");
            assert!(allows(&admin, call), "{call} with CAP_SYS_ADMIN");
        }
        // `excludes.caps`: with CAP_SYS_ADMIN, neither the flag restriction on `clone` nor the
        // ENOSYS rule for `clone3` applies.
        let restricted = |profile: &LinuxSeccomp| {
            profile
                .syscalls
                .iter()
                .filter(|s| !s.args.is_empty() && s.names == ["clone"])
                .count()
        };
        assert_eq!(restricted(&base), 1);
        assert_eq!(restricted(&admin), 0);
        assert!(!admin.syscalls.iter().any(|s| s.action == "SCMP_ACT_ERRNO"));

        // Other capabilities unlock their own syscalls.
        for (cap, call) in [
            ("CAP_SYS_MODULE", "init_module"),
            ("CAP_SYS_TIME", "settimeofday"),
            ("CAP_SYS_PTRACE", "kcmp"),
            ("CAP_SYS_BOOT", "reboot"),
            ("CAP_BPF", "bpf"),
            ("CAP_PERFMON", "perf_event_open"),
            ("CAP_DAC_READ_SEARCH", "open_by_handle_at"),
        ] {
            assert!(!allows(&base, call), "{call} is blocked by default");
            assert!(allows(&with(&[cap]), call), "{call} with {cap}");
        }

        // Dropping CAP_SYS_CHROOT (a default capability) takes `chroot` away.
        assert!(allows(&base, "chroot"));
        let mut without_chroot = default_caps();
        without_chroot.retain(|c| c != "CAP_SYS_CHROOT");
        assert!(!allows(
            &default_profile(&target(&without_chroot)),
            "chroot"
        ));
    }

    #[test]
    fn min_kernel_rules_follow_the_guest_kernel() {
        let capabilities = default_caps();
        let old = Target {
            capabilities: &capabilities,
            kernel: KernelVersion {
                kernel: 4,
                major: 4,
            },
        };
        let new = target(&capabilities);
        // `ptrace` (and `process_vm_readv`/`writev`) is allowed from 4.8 on.
        assert!(allows(&default_profile(&new), "ptrace"));
        assert!(!allows(&default_profile(&old), "ptrace"));
    }

    #[test]
    fn kernel_releases() {
        let version = |kernel, major| Some(KernelVersion { kernel, major });
        assert_eq!(KernelVersion::from_release("6.18.68-hafen"), version(6, 18));
        assert_eq!(KernelVersion::from_release("3.12-1-amd64"), version(3, 12));
        assert_eq!(KernelVersion::from_release("4.8"), version(4, 8));
        assert_eq!(KernelVersion::from_release("6"), None);
        assert_eq!(KernelVersion::from_release(""), None);
    }

    #[test]
    fn guest_kernel_matches_the_pinned_kernel() {
        let env = include_str!("../../../../guest/kernel/linux.env");
        let release = env
            .lines()
            .find_map(|line| line.strip_prefix("KERNEL_VERSION="))
            .expect("KERNEL_VERSION in linux.env");
        assert_eq!(KernelVersion::from_release(release), Some(GUEST_KERNEL));
    }

    #[test]
    fn custom_profiles() {
        let capabilities = default_caps();
        let target = target(&capabilities);
        let load = |profile: serde_json::Value| load_profile(&profile.to_string(), &target);

        // Plain OCI-style profile: kept as written.
        let profile = load(json!({
            "defaultAction": "SCMP_ACT_ALLOW",
            "architectures": ["SCMP_ARCH_AARCH64"],
            "syscalls": [
                {"names": ["mkdir", "mkdirat"], "action": "SCMP_ACT_ERRNO", "errnoRet": 13},
                {"name": "chmod", "action": "SCMP_ACT_ERRNO",
                 "args": [{"index": 1, "value": 511, "op": "SCMP_CMP_EQ"}]},
            ],
        }))
        .expect("valid")
        .expect("a filter");
        assert_eq!(
            serde_json::to_value(&profile).expect("JSON"),
            json!({
                "defaultAction": "SCMP_ACT_ALLOW",
                "architectures": ["SCMP_ARCH_AARCH64"],
                "syscalls": [
                    {"names": ["mkdir", "mkdirat"], "action": "SCMP_ACT_ERRNO", "errnoRet": 13},
                    {"names": ["chmod"], "action": "SCMP_ACT_ERRNO",
                     "args": [{"index": 1, "value": 511, "op": "SCMP_CMP_EQ"}]},
                ],
            })
        );

        // Conditions are resolved; the archMap picks arm64 only.
        let profile = load(json!({
            "defaultAction": "SCMP_ACT_ERRNO",
            "archMap": [
                {"architecture": "SCMP_ARCH_X86_64", "subArchitectures": ["SCMP_ARCH_X86"]},
                {"architecture": "SCMP_ARCH_AARCH64", "subArchitectures": null},
            ],
            "syscalls": [
                {"names": ["a"], "action": "SCMP_ACT_ALLOW", "includes": {"arches": ["amd64"]}},
                {"names": ["b"], "action": "SCMP_ACT_ALLOW", "includes": {"caps": ["CAP_BPF"]}},
                {"names": ["c"], "action": "SCMP_ACT_ALLOW", "excludes": {"caps": ["CAP_KILL"]}},
                {"names": ["d"], "action": "SCMP_ACT_ALLOW", "includes": {"minKernel": "9.9"}},
                {"names": ["e"], "action": "SCMP_ACT_ALLOW", "excludes": {"minKernel": "5.0"}},
                {"names": ["f"], "action": "SCMP_ACT_ALLOW",
                 "includes": {"arches": ["arm64"], "caps": ["CAP_CHOWN"], "minKernel": ""}},
            ],
        }))
        .expect("valid")
        .expect("a filter");
        assert_eq!(profile.architectures, ["SCMP_ARCH_AARCH64"]);
        assert_eq!(allowed(&profile), ["f"]);

        // Neither a default action nor rules: no filter, as in Moby.
        assert_eq!(load(json!({})), Ok(None));
    }

    #[test]
    fn invalid_profiles_are_rejected_with_mobys_messages() {
        let capabilities = default_caps();
        let target = target(&capabilities);
        let load = |body: &str| load_profile(body, &target).map(|_| ());

        let Err(SeccompError::Decode(message)) = load("{not json") else {
            panic!("broken JSON is rejected");
        };
        assert!(message.starts_with("key must be a string"), "{message}");
        assert!(
            SeccompError::Decode(message)
                .to_string()
                .starts_with("Decoding seccomp profile failed: ")
        );

        assert_eq!(
            load(
                r#"{"defaultAction": "SCMP_ACT_ERRNO", "architectures": ["SCMP_ARCH_AARCH64"],
                    "archMap": [{"architecture": "SCMP_ARCH_AARCH64"}]}"#
            ),
            Err(SeccompError::ArchitecturesAndArchMap)
        );
        assert_eq!(
            load(
                r#"{"defaultAction": "SCMP_ACT_ERRNO",
                    "syscalls": [{"name": "a", "names": ["b"], "action": "SCMP_ACT_ALLOW"}]}"#
            ),
            Err(SeccompError::NameAndNames)
        );
        assert_eq!(
            SeccompError::NameAndNames.to_string(),
            "both 'name' and 'names' are specified in the seccomp profile, use either 'name' or 'names'"
        );

        for (min, detail) in [
            ("4.8.1", ""),
            ("4", ""),
            ("0.0", ": version cannot be 0.0"),
            ("x.1", r#": strconv.ParseUint: parsing "x": invalid syntax"#),
            (
                "300.1",
                r#": strconv.ParseUint: parsing "300": value out of range"#,
            ),
        ] {
            let body = format!(
                r#"{{"defaultAction": "SCMP_ACT_ERRNO",
                     "syscalls": [{{"names": ["a"], "action": "SCMP_ACT_ALLOW",
                                    "includes": {{"minKernel": "{min}"}}}}]}}"#
            );
            let Err(SeccompError::Decode(message)) = load(&body) else {
                panic!("minKernel {min} is rejected");
            };
            let expected =
                format!(r#"invalid kernel version: "{min}", expected "<kernel>.<major>"{detail}"#);
            assert!(message.starts_with(&expected), "{message}");
        }
    }

    /// The self-test (`guest/rootfs/selftest/run`) checks that youki enforces this profile:
    /// Docker's default for the default capabilities, as Hafen generates it.
    #[test]
    fn selftest_profile_is_current() {
        const PATH: &str = "../../guest/rootfs/selftest/seccomp-default.json";
        let current = include_str!("../../../../guest/rootfs/selftest/seccomp-default.json");
        let mut generated =
            serde_json::to_string_pretty(&default_profile(&target(&default_caps()))).expect("JSON");
        generated.push('\n');
        if current != generated {
            if std::env::var_os("HAFEN_BLESS").is_some() {
                std::fs::write(PATH, &generated).expect("write the self-test profile");
            } else {
                panic!(
                    "{PATH} is out of date; regenerate it with \
                     `HAFEN_BLESS=1 cargo nextest run -p hafen-api-docker selftest_profile` \
                     and rebuild the rootfs"
                );
            }
        }
    }
}

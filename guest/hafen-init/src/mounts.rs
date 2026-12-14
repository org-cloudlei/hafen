//! The file systems PID 1 mounts at boot (pure data, applied by `pid1`).

/// Mount options hafen-init uses. Kept independent of `nix` so the table is testable on the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "mirrors independent mount flags"
)]
pub struct MountFlags {
    /// `MS_NOSUID`
    pub nosuid: bool,
    /// `MS_NODEV`
    pub nodev: bool,
    /// `MS_NOEXEC`
    pub noexec: bool,
}

/// `nosuid,nodev,noexec`: for kernel interfaces.
const LOCKED: MountFlags = MountFlags {
    nosuid: true,
    nodev: true,
    noexec: true,
};
/// `nosuid,nodev`: for scratch space that may hold executables.
const SCRATCH: MountFlags = MountFlags {
    nosuid: true,
    nodev: true,
    noexec: false,
};

/// One mount.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mount {
    /// Source shown in `/proc/mounts`.
    pub source: &'static str,
    /// Absolute mount point; created if missing.
    pub target: &'static str,
    /// File system type.
    pub fstype: &'static str,
    /// Mount flags.
    pub flags: MountFlags,
    /// File-system-specific options.
    pub data: Option<&'static str>,
    /// Boot fails without it. Optional mounts only log a warning.
    pub required: bool,
}

/// Mounted in this order; a mount never comes before the mount it lives in.
pub const MOUNTS: &[Mount] = &[
    Mount {
        source: "proc",
        target: "/proc",
        fstype: "proc",
        flags: LOCKED,
        data: None,
        required: true,
    },
    Mount {
        source: "sysfs",
        target: "/sys",
        fstype: "sysfs",
        flags: LOCKED,
        data: None,
        required: true,
    },
    Mount {
        source: "devtmpfs",
        target: "/dev",
        fstype: "devtmpfs",
        flags: MountFlags {
            nosuid: true,
            nodev: false,
            noexec: true,
        },
        data: Some("mode=0755"),
        required: true,
    },
    Mount {
        source: "devpts",
        target: "/dev/pts",
        fstype: "devpts",
        flags: MountFlags {
            nosuid: true,
            nodev: false,
            noexec: true,
        },
        data: Some("mode=0620,ptmxmode=0666"),
        required: true,
    },
    Mount {
        source: "shm",
        target: "/dev/shm",
        fstype: "tmpfs",
        flags: SCRATCH,
        data: Some("mode=1777"),
        required: true,
    },
    Mount {
        source: "tmpfs",
        target: "/run",
        fstype: "tmpfs",
        flags: SCRATCH,
        data: Some("mode=0755"),
        required: true,
    },
    Mount {
        source: "tmpfs",
        target: "/tmp",
        fstype: "tmpfs",
        flags: SCRATCH,
        data: Some("mode=1777"),
        required: true,
    },
    // containerd and youki need cgroup v2 (ADR-006). Optional so a kernel without it still
    // boots far enough to report the problem over the control channel.
    Mount {
        source: "cgroup2",
        target: "/sys/fs/cgroup",
        fstype: "cgroup2",
        flags: LOCKED,
        data: Some("nsdelegate"),
        required: false,
    },
];

/// Symlinks devtmpfs does not create but shells and runtimes expect: `(link, target)`.
pub const DEV_SYMLINKS: &[(&str, &str)] = &[
    ("/dev/fd", "/proc/self/fd"),
    ("/dev/stdin", "/proc/self/fd/0"),
    ("/dev/stdout", "/proc/self/fd/1"),
    ("/dev/stderr", "/proc/self/fd/2"),
];

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    /// `true` if `path` is `base` or lies below it.
    fn is_within(path: &str, base: &str) -> bool {
        path.strip_prefix(base)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    }

    #[test]
    fn targets_are_absolute_and_unique() {
        let mut seen = HashSet::new();
        for mount in MOUNTS {
            assert!(mount.target.starts_with('/'), "{}", mount.target);
            assert!(seen.insert(mount.target), "duplicate {}", mount.target);
        }
    }

    #[test]
    fn parents_are_mounted_before_children() {
        for (i, earlier) in MOUNTS.iter().enumerate() {
            for later in &MOUNTS[i + 1..] {
                assert!(
                    !is_within(earlier.target, later.target),
                    "{} is mounted before its parent {}",
                    earlier.target,
                    later.target
                );
            }
        }
    }

    #[test]
    fn kernel_interfaces_are_mounted_first_and_required() {
        let targets: Vec<_> = MOUNTS.iter().map(|m| m.target).collect();
        assert_eq!(targets[..3], ["/proc", "/sys", "/dev"]);
        assert!(MOUNTS[..3].iter().all(|m| m.required));
    }

    #[test]
    fn dev_symlinks_live_in_dev_and_point_into_proc() {
        for (link, target) in DEV_SYMLINKS {
            assert!(is_within(link, "/dev"), "{link}");
            assert!(is_within(target, "/proc"), "{target}");
        }
    }

    #[test]
    fn is_within_respects_path_components() {
        assert!(is_within("/dev/pts", "/dev"));
        assert!(is_within("/dev", "/dev"));
        assert!(!is_within("/devices", "/dev"));
        assert!(!is_within("/", "/dev"));
    }
}

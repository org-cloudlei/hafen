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

/// Where writable container state lives: containerd's root (`/var/lib/containerd`), later
/// volumes and the `BuildKit` cache. The rootfs is read-only and only has the empty directory.
pub const DATA_MOUNT_POINT: &str = "/var/lib";

/// The file system mounted on [`DATA_MOUNT_POINT`]. Mounted without `nosuid`/`nodev`: image
/// layers contain setuid binaries, and overlayfs whiteouts are device nodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DataMount<'a> {
    /// Device or `tmpfs`.
    pub source: &'a str,
    /// File system type.
    pub fstype: &'static str,
    /// File-system-specific options.
    pub data: Option<&'static str>,
}

/// The data disk (`hafen.data=`, ext4) if the host attached one, else a tmpfs: container state
/// then lives in guest memory and is lost when the VM stops (the prototype default, #44).
#[must_use]
pub fn data_mount(disk: Option<&str>) -> DataMount<'_> {
    match disk {
        Some(device) => DataMount {
            source: device,
            fstype: "ext4",
            data: None,
        },
        None => DATA_TMPFS,
    }
}

/// The fallback for [`DATA_MOUNT_POINT`]: no data disk, or it could not be mounted.
pub const DATA_TMPFS: DataMount<'static> = DataMount {
    source: "tmpfs",
    fstype: "tmpfs",
    data: Some("mode=0755"),
};

/// What to unmount before power-off, in this order: every mount below [`DATA_MOUNT_POINT`] or
/// below `/run` (container root file systems, the self-test disk), the latest first, then the
/// data mount point itself. Unmounting the data disk is what leaves its ext4 clean; it fails as
/// long as overlays still use it, hence the order. `mountinfo` is `/proc/self/mountinfo`.
#[must_use]
pub fn unmount_order(mountinfo: &str) -> Vec<String> {
    let in_scope = |target: &str| {
        is_within(target, DATA_MOUNT_POINT) || (is_within(target, "/run") && target != "/run")
    };
    let mut targets: Vec<String> = mountinfo
        .lines()
        .filter_map(|line| line.split(' ').nth(4))
        .map(unescape_mountinfo)
        .filter(|target| in_scope(target))
        .collect();
    targets.reverse();
    // The data mount point goes last, after everything that may live on it.
    if let Some(i) = targets.iter().position(|t| t == DATA_MOUNT_POINT) {
        let data = targets.remove(i);
        targets.retain(|t| t != DATA_MOUNT_POINT);
        targets.push(data);
    }
    targets
}

/// Undoes the octal escapes of `/proc/self/mountinfo` (`\040` for a space and so on).
fn unescape_mountinfo(field: &str) -> String {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && let Some(octal) = bytes.get(i + 1..i + 4)
            && let Ok(code) = u8::from_str_radix(std::str::from_utf8(octal).unwrap_or("x"), 8)
        {
            out.push(code);
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `true` if `path` is `base` or lies below it.
fn is_within(path: &str, base: &str) -> bool {
    path.strip_prefix(base)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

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
    fn data_lives_on_the_disk_or_in_memory() {
        let disk = data_mount(Some("/dev/vdb"));
        assert_eq!((disk.source, disk.fstype), ("/dev/vdb", "ext4"));
        assert_eq!(data_mount(None), DATA_TMPFS);
        assert_eq!(DATA_TMPFS.fstype, "tmpfs");
        // Not below one of the tmpfs or kernel mounts, so it needs its own mount point in the
        // rootfs image (guest/rootfs/scripts/build.sh).
        assert!(
            MOUNTS
                .iter()
                .all(|m| !is_within(DATA_MOUNT_POINT, m.target))
        );
    }

    #[test]
    fn unmounts_container_mounts_before_the_data_disk() {
        let mountinfo = "\
22 1 254:0 / / ro,relatime - erofs /dev/vda ro
23 22 0:5 / /run rw,nosuid,nodev - tmpfs tmpfs rw
24 22 0:21 / /var/lib rw,relatime - ext4 /dev/vdb rw
25 22 0:22 / /sys/fs/cgroup rw - cgroup2 cgroup2 rw
26 23 254:32 / /run/selftest ro - erofs /dev/vdc ro
27 23 0:40 / /run/containerd/io.containerd.runtime.v2.task/default/a\\040b/rootfs rw - overlay overlay rw
28 24 0:41 / /var/lib/containerd/tmpmounts/m1 rw - overlay overlay rw
29 22 0:42 / /variable rw - tmpfs tmpfs rw
";
        assert_eq!(
            unmount_order(mountinfo),
            [
                "/var/lib/containerd/tmpmounts/m1",
                "/run/containerd/io.containerd.runtime.v2.task/default/a b/rootfs",
                "/run/selftest",
                "/var/lib",
            ]
        );
        assert_eq!(unmount_order(""), Vec::<String>::new());
    }

    #[test]
    fn unescapes_mountinfo() {
        assert_eq!(unescape_mountinfo("/a\\040b\\134c"), "/a b\\c");
        assert_eq!(unescape_mountinfo("/plain"), "/plain");
        assert_eq!(unescape_mountinfo("/bad\\9"), "/bad\\9");
    }

    #[test]
    fn is_within_respects_path_components() {
        assert!(is_within("/dev/pts", "/dev"));
        assert!(is_within("/dev", "/dev"));
        assert!(!is_within("/devices", "/dev"));
        assert!(!is_within("/", "/dev"));
    }
}

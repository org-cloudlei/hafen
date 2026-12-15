//! The cgroup v2 layout `hafen-init` relies on (pure helpers; the file system work is in `pid1`).
//!
//! ```text
//! /sys/fs/cgroup/            root: PID 1 and kernel threads
//! ├── system/                every process hafen-init starts (containerd, the shims it forks)
//! └── <anything else>/       containers: the OCI runtime (youki) creates their cgroups, e.g.
//!                            /default/<id> for `ctr`, /docker/<id> for Docker clients
//! ```
//!
//! The split lets a shutdown stop containers before containerd: every top-level cgroup except
//! `system` belongs to containers.

/// Mount point of the cgroup v2 hierarchy (`mounts.rs`).
pub const ROOT: &str = "/sys/fs/cgroup";

/// Top-level cgroup of the services `hafen-init` starts.
pub const SYSTEM: &str = "system";

/// `true` if the top-level cgroup `name` holds containers (anything but [`SYSTEM`]).
#[must_use]
pub fn is_container_group(name: &str) -> bool {
    name != SYSTEM
}

/// Reads `populated` from a `cgroup.events` file: `true` while the cgroup or a descendant has a
/// live process. `None` if the line is missing.
#[must_use]
pub fn parse_populated(events: &str) -> Option<bool> {
    events.lines().find_map(|line| match line.split_once(' ') {
        Some(("populated", "1")) => Some(true),
        Some(("populated", "0")) => Some(false),
        _ => None,
    })
}

/// The PIDs in a `cgroup.procs` file. Malformed lines are skipped.
#[must_use]
pub fn parse_procs(procs: &str) -> Vec<i32> {
    procs
        .lines()
        .filter_map(|line| line.trim().parse().ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_is_not_a_container_group() {
        assert!(!is_container_group("system"));
        assert!(is_container_group("default"));
        assert!(is_container_group("docker"));
        assert!(is_container_group("systemd"));
    }

    #[test]
    fn reads_populated() {
        assert_eq!(parse_populated("populated 1\nfrozen 0\n"), Some(true));
        assert_eq!(parse_populated("populated 0\nfrozen 0\n"), Some(false));
        assert_eq!(parse_populated("frozen 0\n"), None);
        assert_eq!(parse_populated(""), None);
    }

    #[test]
    fn reads_procs() {
        assert_eq!(parse_procs("12\n345\n"), [12, 345]);
        assert_eq!(parse_procs(""), Vec::<i32>::new());
        assert_eq!(parse_procs("1\nx\n 2 \n"), [1, 2]);
    }
}

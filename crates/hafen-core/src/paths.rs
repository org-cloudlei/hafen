//! Fixed paths of Hafen on the host.
//!
//! The socket deliberately lives in `~/.hafen/run/` rather than `~/Library/Application Support`:
//! Unix socket paths are limited to 104 bytes on macOS, and the space in that path breaks scripts.

use std::path::PathBuf;

/// Environment variable that overrides the socket path (tests, multiple instances).
pub const SOCKET_ENV: &str = "HAFEN_SOCKET";

/// Environment variable that overrides the Docker API socket path (tests, multiple instances).
pub const DOCKER_SOCKET_ENV: &str = "HAFEN_DOCKER_SOCKET";

/// Environment variable that overrides the containers directory (tests, multiple instances).
pub const CONTAINERS_DIR_ENV: &str = "HAFEN_CONTAINERS_DIR";
/// Environment variable that overrides the state database path (tests, multiple instances).
pub const STATE_ENV: &str = "HAFEN_STATE";

/// Maximum length of a Unix socket path on macOS (`sun_path`), including the NUL byte.
pub const MAX_SOCKET_PATH: usize = 104;

/// Base directory `~/.hafen`.
#[must_use]
pub fn home_dir() -> Option<PathBuf> {
    std::env::home_dir().map(|h| h.join(".hafen"))
}

/// Path of `hafend`'s gRPC socket: `$HAFEN_SOCKET` or `~/.hafen/run/hafend.sock`.
#[must_use]
pub fn socket_path() -> Option<PathBuf> {
    match std::env::var_os(SOCKET_ENV) {
        Some(p) if !p.is_empty() => Some(PathBuf::from(p)),
        _ => home_dir().map(|h| h.join("run").join("hafend.sock")),
    }
}

/// Path of `hafend`'s Docker Engine API socket: `$HAFEN_DOCKER_SOCKET` or
/// `~/.hafen/run/docker.sock` (use it as `DOCKER_HOST=unix://…`).
#[must_use]
pub fn docker_socket_path() -> Option<PathBuf> {
    match std::env::var_os(DOCKER_SOCKET_ENV) {
        Some(p) if !p.is_empty() => Some(PathBuf::from(p)),
        _ => home_dir().map(|h| h.join("run").join("docker.sock")),
    }
}

/// Directory with one subdirectory per container (its `json-file` log):
/// `$HAFEN_CONTAINERS_DIR` or `~/.hafen/containers`.
#[must_use]
pub fn containers_dir() -> Option<PathBuf> {
    match std::env::var_os(CONTAINERS_DIR_ENV) {
        Some(p) if !p.is_empty() => Some(PathBuf::from(p)),
        _ => home_dir().map(|h| h.join("containers")),
    }
}

/// Directory of the guest VM's files: `~/.hafen/vm`.
#[must_use]
pub fn vm_dir() -> Option<PathBuf> {
    home_dir().map(|h| h.join("vm"))
}

/// Default guest kernel (uncompressed arm64 `Image`): `~/.hafen/vm/Image`.
#[must_use]
pub fn kernel_path() -> Option<PathBuf> {
    vm_dir().map(|d| d.join("Image"))
}

/// Default guest root file system (read-only erofs image with `hafen-init`, built by
/// `cargo xtask rootfs`): `~/.hafen/vm/rootfs.erofs`.
#[must_use]
pub fn rootfs_path() -> Option<PathBuf> {
    vm_dir().map(|d| d.join("rootfs.erofs"))
}

/// The guest's MAC address, generated once and reused on every boot:
/// `~/.hafen/vm/mac-address`.
#[must_use]
pub fn mac_address_path() -> Option<PathBuf> {
    vm_dir().map(|d| d.join("mac-address"))
}

/// Default data disk: `~/.hafen/vm/data.img`, the guest's `/var/lib` (images, containers).
/// `hafend` creates it from [`data_template_path`] on its first start and never replaces it.
#[must_use]
pub fn data_disk_path() -> Option<PathBuf> {
    vm_dir().map(|d| d.join("data.img"))
}

/// Default empty data disk template (sparse ext4, built by `cargo xtask rootfs`, installed by
/// `cargo xtask install-vm`): `~/.hafen/vm/data.ext4`.
#[must_use]
pub fn data_template_path() -> Option<PathBuf> {
    vm_dir().map(|d| d.join("data.ext4"))
}

/// Default guest console log: `~/.hafen/vm/console.log`.
#[must_use]
pub fn console_log_path() -> Option<PathBuf> {
    vm_dir().map(|d| d.join("console.log"))
}

/// Path of `hafend`'s state database (SQLite, WAL): `$HAFEN_STATE` or
/// `~/.hafen/state/hafen.db`. SQLite keeps its `-wal` and `-shm` files next to it.
#[must_use]
pub fn state_db_path() -> Option<PathBuf> {
    match std::env::var_os(STATE_ENV) {
        Some(p) if !p.is_empty() => Some(PathBuf::from(p)),
        _ => home_dir().map(|h| h.join("state").join("hafen.db")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vm_files_live_in_the_vm_dir() {
        let Some(dir) = vm_dir() else {
            return; // no home directory
        };
        assert!(dir.ends_with(".hafen/vm"));
        for path in [
            kernel_path(),
            rootfs_path(),
            console_log_path(),
            mac_address_path(),
            data_disk_path(),
            data_template_path(),
        ] {
            assert_eq!(path.expect("home is known").parent(), Some(dir.as_path()));
        }
    }
}

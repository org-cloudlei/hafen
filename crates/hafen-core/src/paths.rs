//! Fixed paths of Hafen on the host.
//!
//! The socket deliberately lives in `~/.hafen/run/` rather than `~/Library/Application Support`:
//! Unix socket paths are limited to 104 bytes on macOS, and the space in that path breaks scripts.

use std::path::PathBuf;

/// Environment variable that overrides the socket path (tests, multiple instances).
pub const SOCKET_ENV: &str = "HAFEN_SOCKET";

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

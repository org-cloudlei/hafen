//! Guest side of the virtiofs benchmark (`cargo xtask bench-fs`, #43) and of the virtiofs VM
//! test (`cargo xtask vm-test`).
//!
//! Test-only: it is packed into a separate initramfs as `/init`, next to `hafen-init`, and is
//! never part of the production root file system. When it runs as PID 1 it forks: the child
//! serves requests on vsock port [`protocol::PORT`], the parent `exec`s [`INIT_PATH`], so
//! `hafen-init` is PID 1 as in production and mounts the shares when the host asks
//! (`MountShares`).
//!
//! The child answers the commands of [`protocol`]: read a file (with cold or warm guest caches),
//! run the [`workload`] in a directory, or wait for an inotify event in a directory.
//!
//! [`workload`] is plain `std::fs` and platform-independent: the host benchmark runs the same
//! code natively on macOS for the "× native" comparison. [`protocol`] and [`workload`] are
//! tested on the host; `linux` only builds for the guest.

#[cfg(target_os = "linux")]
pub mod linux;
pub mod protocol;
pub mod workload;

/// Where the initramfs has `hafen-init`; PID 1 `exec`s it after forking the server.
pub const INIT_PATH: &str = "/hafen-init";

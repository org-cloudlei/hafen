//! `hafen-init`: PID 1 inside the guest VM.
//!
//! Mounts the kernel file systems, reaps zombies, starts and supervises containerd (ADR-005),
//! turns signals into an orderly shutdown and serves the vsock control channel to `hafend`
//! (protocol: `hafen-guest-api`).
//!
//! The platform-independent logic ([`boot`], [`cgroups`], [`control`], [`mounts`],
//! [`nftables`], [`ports`], [`service`], [`shares`],
//! [`shutdown`]) is tested on the host; the Linux runtime
//! (`pid1`, `netlink`, `supervisor`) only builds for the guest (`cargo xtask guest`).

pub mod boot;
pub mod cgroups;
pub mod control;
pub mod mounts;
#[cfg(target_os = "linux")]
pub mod netlink;
pub mod nftables;
#[cfg(target_os = "linux")]
pub mod pid1;
pub mod ports;
pub mod service;
pub mod shares;
pub mod shutdown;
#[cfg(target_os = "linux")]
pub mod supervisor;

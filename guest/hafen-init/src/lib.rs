//! `hafen-init`: PID 1 inside the guest VM.
//!
//! Mounts the kernel file systems, reaps zombies, starts and supervises containerd (ADR-005),
//! turns signals into an orderly shutdown, serves the vsock control channel to `hafend`
//! (protocol: `hafen-guest-api`), forwards a second vsock port to containerd's gRPC socket
//! ([`relay`]), relays the standard streams of container processes over a third (`stdio`) and
//! configures the guest's uplink by DHCP on its own thread (`uplink`).
//!
//! The platform-independent logic ([`boot`], [`cgroups`], [`control`], [`copyup`] (its planning), [`dhcp`], [`mounts`],
//! [`network`], [`nftables`], [`ports`], [`relay`], [`rootfs`] (its planning), [`service`],
//! [`shares`], [`shutdown`], [`datadisk`]) is tested on the host; the Linux runtime (`pid1`,
//! `data`, `netlink`, `stdio`, `supervisor`, `uplink`) only builds for the guest
//! (`cargo xtask guest`).

pub mod boot;
pub mod cgroups;
pub mod control;
pub mod copyup;
#[cfg(target_os = "linux")]
pub mod data;
pub mod datadisk;
pub mod dhcp;
pub mod mounts;
#[cfg(target_os = "linux")]
pub mod netlink;
pub mod network;
pub mod nftables;
#[cfg(target_os = "linux")]
pub mod pid1;
pub mod ports;
pub mod relay;
pub mod rootfs;
pub mod service;
pub mod shares;
pub mod shutdown;
#[cfg(target_os = "linux")]
pub mod stdio;
#[cfg(target_os = "linux")]
pub mod supervisor;
#[cfg(target_os = "linux")]
pub mod uplink;

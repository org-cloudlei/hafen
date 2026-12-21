//! `hafen-init`: PID 1 inside the guest VM.
//!
//! Mounts the kernel file systems, reaps zombies, starts and supervises containerd (ADR-005),
//! turns signals into an orderly shutdown, serves the vsock control channel to `hafend`
//! (protocol: `hafen-guest-api`), forwards a second vsock port to containerd's gRPC socket
//! ([`relay`]), relays the standard streams of container processes over a third (`stdio`),
//! streams containers' root file systems as tar archives ([`export`], `docker export`),
//! configures the guest's uplink by DHCP on its own thread (`uplink`), and runs Docker's bridge
//! networks for containers ([`bridge`]: Linux bridges, network namespaces, veth pairs,
//! masquerading, and the embedded DNS server of [`dns`] on its own thread).
//!
//! The platform-independent logic ([`boot`], [`bridge`], [`cgroups`], [`control`], [`copyup`]
//! (its planning), [`dhcp`], [`dns`], [`mounts`], [`napi`], [`network`], [`nftables`], [`ports`],
//! [`export`] (its archive format), [`procs`],
//! [`relay`], [`rootfs`] (its planning), [`rtnetlink`], [`service`], [`shares`], [`shutdown`],
//! [`subpath`] (its planning; resolving and mounting under `unshare -Ur`),
//! [`datadisk`]) is tested on the host; the Linux runtime (`pid1`, `data`, `netlink`, `netdev`,
//! `dns_server`, `stdio`, `supervisor`, `uplink`) only builds for the guest (`cargo xtask guest`).

pub mod archive;
pub mod boot;
pub mod bridge;
pub mod cgroups;
pub mod control;
pub mod copyup;
#[cfg(target_os = "linux")]
pub mod data;
pub mod datadisk;
pub mod dhcp;
pub mod dns;
#[cfg(target_os = "linux")]
pub mod dns_server;
pub mod export;
pub mod fuse;
pub mod mounts;
pub mod napi;
#[cfg(target_os = "linux")]
pub mod netdev;
#[cfg(target_os = "linux")]
pub mod netlink;
pub mod network;
pub mod nftables;
#[cfg(target_os = "linux")]
pub mod pid1;
pub mod ports;
pub mod procs;
pub mod registry;
pub mod relay;
pub mod rootfs;
pub mod rtnetlink;
pub mod service;
pub mod shares;
pub mod shutdown;
pub mod stats;
#[cfg(target_os = "linux")]
pub mod stdio;
pub mod subpath;
#[cfg(target_os = "linux")]
pub mod supervisor;
#[cfg(target_os = "linux")]
pub mod uplink;
pub mod workdir;

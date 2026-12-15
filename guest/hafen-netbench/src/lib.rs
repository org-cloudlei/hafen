//! Guest side of the network throughput benchmark (`cargo xtask bench-net`, #22).
//!
//! Test-only: it is packed into a separate benchmark initramfs as `/init`, next to
//! `hafen-init`, and is never part of the production root file system. When it runs as PID 1 it
//! forks: the child serves the benchmark, the parent `exec`s [`INIT_PATH`], so `hafen-init` is
//! PID 1 as in production (and reaps the child, and kills it on shutdown).
//!
//! The child
//!
//! - brings up the first network interface (`eth0`, virtio-net behind Virtualization.framework's
//!   NAT) and configures its IPv4 address by DHCP ([`dhcp`]),
//! - listens on vsock port [`protocol::PORT`] and on TCP port [`protocol::PORT`] (all
//!   addresses) and serves the commands of [`protocol`] on every connection: report the
//!   address, sink bytes, or source bytes.
//!
//! The host publishes a port through `hafen-init`'s nftables DNAT (`AddPortMappings`) to the TCP
//! listener, so the benchmark measures the published-port path as far as it exists today.
//!
//! The platform-independent logic ([`dhcp`], [`protocol`]) is tested on the host; `linux` only
//! builds for the guest.

pub mod dhcp;
#[cfg(target_os = "linux")]
pub mod linux;
pub mod protocol;

/// Where the benchmark initramfs has `hafen-init`; PID 1 `exec`s it after forking the server.
pub const INIT_PATH: &str = "/hafen-init";

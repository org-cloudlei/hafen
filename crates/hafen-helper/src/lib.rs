//! `hafen-helper`: the privileged helper, kept as small as possible (PLAN.md, chapter 11).
//!
//! Today it does one thing: host routes for container networks through the VM's address, so the
//! Mac reaches container IPs without a user-space proxy (#18, #20). `/etc/resolver` and the CA
//! import come later.
//!
//! - [`server`]: request handling and rollback, over a [`server::RouteTable`].
//! - `system` (macOS): the real routing table (routing socket, `NET_RT_DUMP`, `getifaddrs`).
//! - `xpc` (macOS): the Mach service listener and the client `hafend` uses, both pinning the
//!   peer's code signature.
//! - `service` (macOS): `SMAppService` registration of the launchd daemon.
//!
//! Protocol and policy live in `hafen-net`. Design, threat model, lifecycle and the Apple
//! prerequisites are in this crate's `README.md`.
#![cfg_attr(target_os = "macos", allow(unsafe_code))]

pub mod server;
#[cfg(target_os = "macos")]
pub mod service;
#[cfg(target_os = "macos")]
pub mod system;
#[cfg(target_os = "macos")]
pub mod xpc;

/// Code signing requirement a client must satisfy, fixed at build time
/// (`HAFEN_HELPER_CLIENT_REQUIREMENT`). A helper built without one refuses to serve: an ad hoc
/// identifier alone can be forged by any local process.
pub const CLIENT_REQUIREMENT: Option<&str> = option_env!("HAFEN_HELPER_CLIENT_REQUIREMENT");

/// Code signing requirement the client checks the helper against, fixed at build time
/// (`HAFEN_HELPER_REQUIREMENT`). Without one the client relies on the system domain: only
/// launchd (root) can register a Mach service there.
pub const HELPER_REQUIREMENT: Option<&str> = option_env!("HAFEN_HELPER_REQUIREMENT");

pub use hafen_net::protocol::SERVICE_NAME;

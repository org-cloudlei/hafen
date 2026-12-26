//! Experimental FUSE file server for bind mounts (RFC 0001 spike, issue #43). **Off by default.**
//!
//! Virtualization.framework's built-in virtiofs server decides how many synchronous requests a
//! file costs and offers no settings (`bench/fs.md`). This crate is the spike RFC 0001
//! proposes: a FUSE server of our own that the guest kernel reaches through `/dev/fuse` and a
//! relay in `hafen-init`, and that negotiates fewer synchronous requests
//! ([`Profile`]) while keeping the guest's caches coherent with the host
//! ([`Server::invalidate`]).
//!
//! It is isolated on purpose: nothing in `hafend` uses it unless the experiment is switched on,
//! and virtiofs stays the default until the RFC's gate is met on the Mac.
//!
//! - [`abi`]: the wire format, parsed without trusting the guest;
//! - [`server`]: the operations on the host directory, beneath its root, never following
//!   symlinks;
//! - [`relay`]: the guest side, `/dev/fuse` ↔ a stream to the host;
//! - [`names`]: the lookups the relay answers itself, from what the host told it within the
//!   profile's timeouts (`+relay` profiles, #43);
//! - [`session`]: transports (`/dev/fuse`, a byte stream such as vsock) and the worker pool;
//! - [`stats`]: request counts per opcode, the figure that carries over from Linux to the Mac;
//! - [`cache`]: when the guest may keep a file's pages across opens, from the host's data
//!   generation (`--experimental-fuse-shares=validated`, #79);
//! - [`backing`] (Linux, the guest): large reads from a private read-only virtiofs mount of the
//!   same share, delivered only if they match the host's digest (#79); for files larger than
//!   the guest's memory, a kept prefix and pages dropped behind sequential readers
//!   ([`backing::Retention`], #43).
//!
//! The server is portable Rust over `rustix`: it runs on macOS (production) and on Linux, where
//! `tests/mount.rs` mounts it through the real kernel client in a user namespace.

pub mod abi;
#[cfg(target_os = "linux")]
pub mod backing;
pub mod cache;
mod host;
pub mod names;
pub mod relay;
pub mod server;
pub mod session;
pub mod stats;

pub use cache::{Generations, Stamp};
pub use server::{Config, Notifier, Profile, Server};
pub use session::{MessageFd, Sink, Source, StreamSink, StreamSource, serve, serve_socket};
pub use stats::Stats;

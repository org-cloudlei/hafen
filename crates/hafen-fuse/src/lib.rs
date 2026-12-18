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
//! - [`session`]: transports (`/dev/fuse`, a byte stream such as vsock) and the worker pool;
//! - [`stats`]: request counts per opcode, the figure that carries over from Linux to the Mac.
//!
//! The server is portable Rust over `rustix`: it runs on macOS (production) and on Linux, where
//! `tests/mount.rs` mounts it through the real kernel client in a user namespace.

pub mod abi;
mod host;
pub mod relay;
pub mod server;
pub mod session;
pub mod stats;

pub use server::{Config, Notifier, Profile, Server};
pub use session::{MessageFd, Sink, Source, StreamSink, StreamSource, serve};
pub use stats::Stats;

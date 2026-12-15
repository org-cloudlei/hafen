//! Hafen's engine core: state, scheduler, events and host detection.
//!
//! The core is platform-independent. Platform-specific code lives behind traits in
//! `hafen-vmm`, `hafen-net` and `hafen-fs` (see `PLAN.md`, chapter 6).

pub mod bench;
pub mod events;
pub mod host;
pub mod paths;
#[cfg(feature = "state")]
pub mod state;

/// Hafen's version (from the workspace `Cargo.toml`).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

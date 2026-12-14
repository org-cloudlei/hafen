//! `hafen-init`: PID 1 inside the guest VM.
//!
//! Mounts the kernel file systems, reaps zombies, turns signals into an orderly shutdown and
//! serves the vsock control channel to `hafend` (protocol: `hafen-guest-api`).
//!
//! The platform-independent logic ([`control`], [`mounts`], [`shutdown`]) is tested on the
//! host; the Linux runtime (`pid1`) only builds for the guest (`cargo xtask guest`).

pub mod control;
pub mod mounts;
#[cfg(target_os = "linux")]
pub mod pid1;
pub mod shutdown;

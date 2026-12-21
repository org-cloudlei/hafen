//! File system: virtiofs bind mounts and the `FSEvents` → inotify bridge (PLAN.md 5.3 and 9).
//!
//! Host directories reach the guest as virtiofs shares (`hafen_vmm::SharedDirectory`), mounted
//! by `hafen-init` at the same path as on the host (default: `/Users`), so a `docker run -v
//! /Users/me/app:/app` needs no path translation. Apple's virtiofs server decides the FUSE cache
//! timeouts; measurements and what that means are in `bench/fs.md`.
//!
//! Changes made on the Mac raise no inotify events in the guest. The [`bridge`] watches the
//! shares with `FSEvents` ([`fsevents`], macOS) and hands the changed paths, mapped into the
//! guest ([`paths`]), without echoes ([`debounce`]) and coalesced, to a notifier; `hafend` sends
//! them to `hafen-init`, which turns each into an `IN_ATTRIB` event (`NotifyFileChanges` in
//! `control.proto`).
//!
//! [`generation`] reads a file's APFS data generation, the validator of the experimental cache
//! of `hafen-fuse` shares (#79).

#![cfg_attr(target_os = "macos", allow(unsafe_code))]
#![warn(clippy::undocumented_unsafe_blocks)]

pub mod bridge;
pub mod debounce;
#[cfg(target_os = "macos")]
pub mod fsevents;
pub mod generation;
pub mod paths;

pub use bridge::{Bridge, BridgeConfig, Change};
pub use debounce::{Debouncer, FileState};
pub use paths::{Mapping, ShareMap, coalesce};

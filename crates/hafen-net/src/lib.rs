//! Networking on the Mac: the route helper's protocol and policy, and the BSD routing messages it
//! sends.
//!
//! The privileged helper (`hafen-helper`) adds host routes for container networks through the
//! VM's address, so the Mac reaches container IPs without a user-space proxy (#18, #20). Everything
//! here is pure logic without system calls or `unsafe`, so both sides of the helper's interface
//! and its safety checks are tested on any platform:
//!
//! - [`prefix`]: IPv4 prefixes, parsed strictly.
//! - [`policy`]: which routes the helper may add, given the host's interfaces and routing table.
//! - [`protocol`]: requests and replies, as the flat fields of an XPC dictionary.
//! - [`rtmsg`]: `RTM_ADD`/`RTM_DELETE` messages and the parser for the `NET_RT_DUMP` table.
//!
//! The design, threat model and lifecycle are in `crates/hafen-helper/README.md`.

pub mod policy;
pub mod prefix;
pub mod protocol;
pub mod rtmsg;

pub use prefix::Ipv4Prefix;

//! `hafen-helper`: the privileged helper, kept as small as possible.
//!
//! Responsible only for network routes, `/etc/resolver/hafen.test` and the CA import.
//! Signed and connected via SMAppService/XPC (see `PLAN.md`, chapter 11).
//!
//! Status: scaffold. Implementation starts in Phase 0 (port-forwarding prototype).

use std::process::ExitCode;

fn main() -> ExitCode {
    eprintln!("hafen-helper: not implemented yet");
    ExitCode::FAILURE
}

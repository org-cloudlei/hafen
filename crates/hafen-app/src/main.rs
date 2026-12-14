//! Hafen desktop app built on GPUI.
//!
//! Status: scaffold. GPUI is added during the Phase 0 spike and pinned to a fixed version
//! (see `PLAN.md`, chapter 8.3). The app is an ordinary client of the daemon via
//! `hafen-client`; there is no FFI (ADR-003).

use std::process::ExitCode;

fn main() -> ExitCode {
    eprintln!("hafen-app: not implemented yet (GPUI spike in Phase 0)");
    ExitCode::FAILURE
}

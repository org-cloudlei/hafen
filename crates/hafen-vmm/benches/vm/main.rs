//! VM cold start and wake benchmark (#16, SLOs in PLAN.md chapter 4).
//!
//! Measures through `hafen-vmm` directly (no daemon): VM creation → first `Ping` answered by
//! `hafen-init` over vsock, and the wake paths Virtualization.framework offers (pause/resume,
//! save/restore). Definitions, phases and results: `bench/methodology.md` and `bench/vm.md`.
//!
//! Needs a kernel, the test initramfs and the virtualization entitlement, so it runs through
//! `cargo xtask bench-vm`, which builds both and signs this binary (`xtask run-signed`). It
//! writes a `hafen-bench` result document (schema v1, plus per-phase timings).

#[cfg_attr(
    not(all(target_os = "macos", target_arch = "aarch64")),
    expect(dead_code, reason = "only the macOS benchmark uses it")
)]
mod parse;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod vz;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn main() -> std::process::ExitCode {
    vz::main()
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn main() -> std::process::ExitCode {
    eprintln!("the VM benchmark needs macOS on Apple Silicon (Virtualization.framework)");
    std::process::ExitCode::from(2)
}

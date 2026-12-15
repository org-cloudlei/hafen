//! virtiofs benchmark (#43; SLOs in PLAN.md chapter 4: bind mount read of 1 GB ≥ 2 GB/s,
//! `npm install` on a bind mount ≤ 1.5× native).
//!
//! Measures through `hafen-vmm` directly (no daemon): a host directory shared with the VM over
//! virtiofs (`SharedDirectory`), mounted by `hafen-init` (`MountShares`). The guest side is the
//! test-only `guest/hafen-fsbench`; the many-small-files workload is the same code on both sides
//! (`hafen_fsbench::workload`), run natively on macOS for the comparison. Definitions and
//! results: `bench/fs.md`.
//!
//! Needs a kernel, the file system benchmark initramfs and the virtualization entitlement, so it
//! runs through `cargo xtask bench-fs`, which builds the initramfs and signs this binary. It
//! writes a `hafen-bench` result document (schema v1: samples are nanoseconds per operation, so
//! `hafen bench compare` works unchanged; GB/s and phase times are added).

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod vz;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn main() -> std::process::ExitCode {
    vz::main()
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn main() -> std::process::ExitCode {
    eprintln!("the file system benchmark needs macOS on Apple Silicon (Virtualization.framework)");
    std::process::ExitCode::from(2)
}

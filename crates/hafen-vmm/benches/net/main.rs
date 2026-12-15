//! Network throughput benchmark (#22; SLO in PLAN.md chapter 4: published-port throughput
//! ≥ 40 Gbit/s).
//!
//! Measures through `hafen-vmm` directly (no daemon) what exists of the published-port path
//! today: host → guest TCP over virtio-net behind Virtualization.framework's NAT, through
//! `hafen-init`'s nftables DNAT rule (`AddPortMappings`), without it, and vsock as a transport
//! baseline. The guest side is the test-only `guest/hafen-netbench`. Definitions and results:
//! `bench/methodology.md` and `bench/network.md`.
//!
//! Needs a kernel, the network benchmark initramfs and the virtualization entitlement, so it
//! runs through `cargo xtask bench-net`, which builds the initramfs and signs this binary. It
//! writes a `hafen-bench` result document (schema v1: samples are the nanoseconds one transfer
//! of a fixed size takes, so `hafen bench compare` works unchanged; Gbit/s are added).

#[cfg_attr(
    not(all(target_os = "macos", target_arch = "aarch64")),
    expect(dead_code, reason = "only the macOS benchmark uses it")
)]
mod scenario;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod vz;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn main() -> std::process::ExitCode {
    vz::main()
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn main() -> std::process::ExitCode {
    eprintln!("the network benchmark needs macOS on Apple Silicon (Virtualization.framework)");
    std::process::ExitCode::from(2)
}

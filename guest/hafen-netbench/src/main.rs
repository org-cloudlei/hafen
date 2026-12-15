//! `hafen-netbench`: test-only `/init` of the network benchmark initramfs.
//!
//! Built as a static Linux binary (aarch64, musl) by `cargo xtask bench-net`; see the crate docs.

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    hafen_netbench::linux::main()
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("hafen-netbench only runs inside the Linux guest (cargo xtask bench-net)");
    std::process::ExitCode::FAILURE
}

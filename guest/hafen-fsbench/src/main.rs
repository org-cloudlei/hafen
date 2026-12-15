//! `hafen-fsbench`: test-only `/init` of the file system benchmark initramfs.
//!
//! Built as a static Linux binary (aarch64, musl) by `cargo xtask bench-fs`; see the crate docs.

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    hafen_fsbench::linux::main()
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("hafen-fsbench only runs inside the Linux guest (cargo xtask bench-fs)");
    std::process::ExitCode::FAILURE
}

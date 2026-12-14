//! `hafen-init`: PID 1 inside the guest VM.
//!
//! Built as a static Linux binary (aarch64, musl): `cargo xtask guest`.
//! On the Mac it can only be checked (`cargo xtask ci`), not run.
//!
//! Status: scaffold. Implementation starts in Phase 0 (boot guest kernel and hafen-init).

#[cfg(target_os = "linux")]
fn main() {
    eprintln!(
        "hafen-init {}: not implemented yet",
        env!("CARGO_PKG_VERSION")
    );
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("hafen-init only runs inside the Linux guest. Build it with: cargo xtask guest");
    std::process::ExitCode::FAILURE
}

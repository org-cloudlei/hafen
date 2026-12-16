//! Generates `BuildKit`'s gRPC client and servers from `proto/`, the API of the `BuildKit` release in
//! the guest, plus the gRPC health service a session serves. Uses `protox` (pure Rust), so no
//! `protoc` is needed.

fn main() -> Result<(), Box<dyn std::error::Error>> {
    const PROTOS: &[&str] = &[
        "github.com/moby/buildkit/api/services/control/control.proto",
        "github.com/moby/buildkit/session/upload/upload.proto",
        "grpc/health/v1/health.proto",
    ];
    println!("cargo:rerun-if-changed=proto");

    let fds = protox::compile(PROTOS, ["proto"])?;
    tonic_prost_build::configure()
        // The transport is the crate's own (a dialer, or a session tunnel).
        .build_transport(false)
        // Servers answer `Unimplemented` for methods they leave out (the session services, the
        // fake `buildkitd` of the tests).
        .generate_default_stubs(true)
        // BuildKit's comments are written for Go; as Rust docs they would turn into failing doc
        // tests. They are in `proto/`.
        .disable_comments(["."])
        // One file with the module tree, so cross-package paths (`super::super::…`) resolve.
        .include_file("buildkit.rs")
        .compile_fds(fds)?;
    Ok(())
}

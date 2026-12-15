//! Generates the gRPC code from `proto/`. Uses `protox` (pure Rust), so no `protoc` is needed.

fn main() -> Result<(), Box<dyn std::error::Error>> {
    const PROTOS: &[&str] = &[
        "hafen/v1/containers.proto",
        "hafen/v1/events.proto",
        "hafen/v1/system.proto",
    ];
    println!("cargo:rerun-if-changed=proto");

    let fds = protox::compile(PROTOS, ["proto"])?;
    tonic_prost_build::configure()
        // Transport (channel/server) is chosen by the crates themselves: hafend (server), hafen-client (client).
        .build_transport(false)
        .compile_fds(fds)?;
    Ok(())
}

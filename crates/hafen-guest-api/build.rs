//! Generates the message types from `proto/`. Uses `protox` (pure Rust), so no `protoc` is needed.

fn main() -> Result<(), Box<dyn std::error::Error>> {
    const PROTOS: &[&str] = &[
        "hafen/guest/v1/control.proto",
        "hafen/guest/v1/archive.proto",
    ];
    println!("cargo:rerun-if-changed=proto");

    let fds = protox::compile(PROTOS, ["proto"])?;
    // Messages only: the channel is plain framed Protobuf, not gRPC, so PID 1 stays small.
    tonic_prost_build::configure()
        .build_client(false)
        .build_server(false)
        // Keeps `GetInfoResponse`, and with it every `Response`, small.
        .boxed(".hafen.guest.v1.GetInfoResponse.uplink")
        .compile_fds(fds)?;
    Ok(())
}

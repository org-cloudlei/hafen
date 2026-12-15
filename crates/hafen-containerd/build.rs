//! Generates containerd's gRPC client (and server, for test fakes) from `proto/`, the API of the
//! containerd release in the guest. Uses `protox` (pure Rust), so no `protoc` is needed.

fn main() -> Result<(), Box<dyn std::error::Error>> {
    const PROTOS: &[&str] = &[
        "services/containers/v1/containers.proto",
        "services/content/v1/content.proto",
        "services/diff/v1/diff.proto",
        "services/events/v1/events.proto",
        "services/images/v1/images.proto",
        "services/leases/v1/leases.proto",
        "services/namespaces/v1/namespace.proto",
        "services/snapshots/v1/snapshots.proto",
        "services/streaming/v1/streaming.proto",
        "services/tasks/v1/tasks.proto",
        "services/transfer/v1/transfer.proto",
        "services/version/v1/version.proto",
        "types/runc/options/oci.proto",
        "types/transfer/container.proto",
        "types/transfer/imagestore.proto",
        "types/transfer/importexport.proto",
        "types/transfer/progress.proto",
        "types/transfer/registry.proto",
        "types/transfer/streaming.proto",
        "events/container.proto",
        "events/content.proto",
        "events/image.proto",
        "events/namespace.proto",
        "events/snapshot.proto",
        "events/task.proto",
    ];
    println!("cargo:rerun-if-changed=proto");

    let fds = protox::compile(PROTOS, ["proto"])?;
    let mut config = tonic_prost_build::Config::new();
    // `Any` payloads of the transfer and event services are matched by their type URL
    // (`prost::Name`).
    config.enable_type_names();
    tonic_prost_build::configure()
        // The transport is the crate's own (a dialer); servers are only used by test fakes.
        .build_transport(false)
        // containerd's comments are written for Go; as Rust docs they would turn into failing
        // doc tests. They are in `proto/`.
        .disable_comments(["."])
        // One file with the module tree, so cross-package paths (`super::super::…`) resolve.
        .include_file("containerd.rs")
        .compile_fds_with_config(fds, config)?;
    Ok(())
}

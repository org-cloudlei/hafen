//! `docker load` of a partially saved image index with attestations on a real containerd
//! (#122), through [`ContainerdImages`]: the archive Docker Engine 29 writes for
//! `docker image save alpine:latest` on arm64 ([`partial_index`]), its save → rmi → load round
//! trip, and broken variants that must still fail.
//!
//! Opt-in: needs a private, throwaway containerd 2.x (the guest's version), so it is
//! `#[ignore]`d. Point `HAFEN_TEST_CONTAINERD_SOCKET` at its socket; each run uses fresh
//! namespaces of its own. On the Mac, `cargo xtask vm-test` runs the same checks in the VM
//! (`tests/images.rs`), including unpacking. Never point it at a containerd that holds data.

#[path = "support/partial_index.rs"]
mod partial_index;

use std::path::PathBuf;

use hafen_containerd::Containerd;

#[tokio::test]
#[ignore = "needs a throwaway containerd: set HAFEN_TEST_CONTAINERD_SOCKET"]
async fn loads_partial_indexes_with_attestations() {
    let socket = PathBuf::from(
        std::env::var_os("HAFEN_TEST_CONTAINERD_SOCKET")
            .expect("HAFEN_TEST_CONTAINERD_SOCKET names a throwaway containerd's socket"),
    );
    let containerd = Containerd::lazy(move || tokio::net::UnixStream::connect(socket.clone()));
    containerd.version().await.expect("containerd answers");
    // An arm64 host unpacks the guest's platform; others only store it.
    let unpacks = cfg!(target_arch = "aarch64")
        && std::env::var_os("HAFEN_TEST_CONTAINERD_UNPACKS").is_some();
    let prefix = format!("hafen-test-122-{}", std::process::id());
    partial_index::check(&containerd, &prefix, unpacks).await;
}

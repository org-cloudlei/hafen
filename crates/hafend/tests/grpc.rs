//! End-to-end: start the real `hafend` binary and query it over the Unix socket.

#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

use std::path::PathBuf;
use std::time::Duration;

use hafen_client::Client;
use hafen_client::v1::GetInfoRequest;
use tokio::process::Command;

fn socket_path() -> PathBuf {
    // Short path: Unix sockets on macOS are limited to 104 bytes.
    PathBuf::from(format!("/tmp/hafend-test-{}.sock", std::process::id()))
}

#[tokio::test]
async fn serves_get_info_and_cleans_up() {
    let socket = socket_path();
    let mut daemon = Command::new(env!("CARGO_BIN_EXE_hafend"))
        .arg("--socket")
        .arg(&socket)
        .env("HAFEN_LOG", "warn")
        .kill_on_drop(true)
        .spawn()
        .expect("start hafend");

    let mut client = None;
    for _ in 0..100 {
        if let Ok(c) = Client::connect(&socket).await {
            client = Some(c);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let client = client.expect("hafend did not open its socket within 2 s");

    let info = client
        .system()
        .get_info(GetInfoRequest {})
        .await
        .expect("GetInfo")
        .into_inner();
    assert_eq!(info.version, env!("CARGO_PKG_VERSION"));
    assert!(!info.vm_running);

    // SIGTERM → clean shutdown, socket is removed.
    let pid = daemon.id().expect("pid").to_string();
    let status = std::process::Command::new("kill")
        .args(["-TERM", &pid])
        .status()
        .expect("kill");
    assert!(status.success());
    let exit = tokio::time::timeout(Duration::from_secs(5), daemon.wait())
        .await
        .expect("hafend did not stop within 5 s")
        .expect("wait");
    assert!(exit.success(), "hafend exited with {exit}");
    assert!(!socket.exists(), "socket was not removed");
}

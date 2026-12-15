//! End-to-end: start the real `hafend` binary and query it over the Unix socket.

#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

use std::path::{Path, PathBuf};
use std::time::Duration;

use hafen_client::Client;
use hafen_client::v1::{GetInfoRequest, VmState};
use tokio::process::{Child, Command};

fn socket_path(name: &str) -> PathBuf {
    // Short path: Unix sockets on macOS are limited to 104 bytes.
    PathBuf::from(format!("/tmp/hafend-{name}-{}.sock", std::process::id()))
}

async fn connect(socket: &Path) -> Client {
    for _ in 0..100 {
        if let Ok(c) = Client::connect(socket).await {
            return c;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("hafend did not open its socket within 2 s");
}

fn hafend(socket: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hafend"));
    command
        .arg("--socket")
        .arg(socket)
        .env("HAFEN_LOG", "warn")
        .kill_on_drop(true);
    command
}

async fn terminate(mut daemon: Child) {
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
}

#[tokio::test]
async fn serves_get_info_and_cleans_up() {
    let socket = socket_path("api");
    let daemon = hafend(&socket)
        .arg("--no-vm")
        .spawn()
        .expect("start hafend");
    let client = connect(&socket).await;

    let info = client
        .system()
        .get_info(GetInfoRequest {})
        .await
        .expect("GetInfo")
        .into_inner();
    assert_eq!(info.version, env!("CARGO_PKG_VERSION"));
    assert!(!info.vm_running);
    assert_eq!(info.vm_state(), VmState::Disabled);
    assert_eq!(info.vm_error, "");

    // SIGTERM → clean shutdown, socket is removed.
    terminate(daemon).await;
    assert!(!socket.exists(), "socket was not removed");
}

/// A VM that cannot boot does not stop the daemon: the API reports why.
#[tokio::test]
async fn reports_a_vm_that_cannot_boot() {
    let socket = socket_path("novm");
    let console = std::env::temp_dir().join(format!("hafend-console-{}.log", std::process::id()));
    let daemon = hafend(&socket)
        .args(["--kernel", "/nonexistent/hafen/Image"])
        .args(["--initramfs", "/nonexistent/hafen/initramfs.cpio"])
        .arg("--console-log")
        .arg(&console)
        .spawn()
        .expect("start hafend");
    let client = connect(&socket).await;

    let mut info = None;
    for _ in 0..100 {
        let current = client
            .system()
            .get_info(GetInfoRequest {})
            .await
            .expect("GetInfo")
            .into_inner();
        if current.vm_state() == VmState::Failed {
            info = Some(current);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let info = info.expect("VM state did not become failed within 2 s");
    assert!(!info.vm_running);
    // Hosts without nested virtualization (e.g. GitHub's macOS runners, which are VMs themselves)
    // fail before the kernel path is checked; both errors are a VM that cannot boot.
    assert!(
        info.vm_error.contains("/nonexistent/hafen/Image")
            || info.vm_error.contains("virtualization is not available"),
        "error names the kernel or missing virtualization: {}",
        info.vm_error
    );

    terminate(daemon).await;
    let _ = std::fs::remove_file(console);
}

//! The server on a real Unix socket, spoken to with raw HTTP/1.1 like a Docker client.

use std::path::PathBuf;
use std::sync::Arc;

use hafen_api_docker::{Api, Engine, SystemState, server};
use hafen_core::host::Host;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{UnixListener, UnixStream};

struct Disabled;

impl Engine for Disabled {
    fn system(&self) -> SystemState {
        SystemState {
            vm_state: "disabled".to_owned(),
            ..SystemState::default()
        }
    }
}

async fn request(socket: &PathBuf, method: &str, path: &str) -> String {
    let mut stream = UnixStream::connect(socket).await.expect("connect");
    let request = format!("{method} {path} HTTP/1.1\r\nHost: docker\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.expect("write");
    let mut response = String::new();
    stream.read_to_string(&mut response).await.expect("read");
    response
}

#[tokio::test]
async fn serves_http_on_a_unix_socket_until_shutdown() {
    // Short path: Unix sockets on macOS are limited to 104 bytes.
    let socket = PathBuf::from(format!("/tmp/hafen-docker-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket).expect("bind");
    let api = Arc::new(Api::new(Host::detect(), Disabled));
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(server::serve(listener, api, async {
        let _ = stopped.await;
    }));

    let ping = request(&socket, "GET", "/_ping").await;
    assert!(ping.starts_with("HTTP/1.1 200 OK\r\n"), "{ping}");
    assert!(ping.contains("\r\nApi-Version: 1.51\r\n"), "{ping}");
    assert!(ping.contains("\r\nOstype: linux\r\n"), "{ping}");
    assert!(ping.ends_with("\r\n\r\nOK"), "{ping}");

    let head = request(&socket, "HEAD", "/_ping").await;
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert!(head.ends_with("\r\n\r\n"), "no body: {head}");

    let version = request(&socket, "GET", "/v1.47/version").await;
    assert!(version.starts_with("HTTP/1.1 200 OK\r\n"), "{version}");
    assert!(version.contains("\"ApiVersion\":\"1.51\""), "{version}");

    let too_new = request(&socket, "GET", "/v9.0/info").await;
    assert!(
        too_new.starts_with("HTTP/1.1 400 Bad Request\r\n"),
        "{too_new}"
    );
    assert!(
        too_new.contains("{\"message\":\"client version 9.0 is too new"),
        "{too_new}"
    );

    stop.send(()).expect("server alive");
    server.await.expect("server task");
    std::fs::remove_file(&socket).expect("remove socket");
}

//! The server on a real Unix socket, spoken to with raw HTTP/1.1 like a Docker client.

use std::path::PathBuf;
use std::sync::Arc;

use std::future::Future;

use hafen_api_docker::containers::runtime::{
    ContainerRuntime, CreateRequest, ExecProcess, Exit, Image, RuntimeError, Started, Stdio,
};
use hafen_api_docker::containers::user::ProcessUser;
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

fn unsupported() -> RuntimeError {
    RuntimeError::Failed("no containers in this test".to_owned())
}

/// A runtime without images: every create ends in "No such image".
struct NoImages;

impl ContainerRuntime for NoImages {
    fn image(&self, _: &str) -> impl Future<Output = Result<Option<Image>, RuntimeError>> + Send {
        std::future::ready(Ok(None))
    }
    fn create(&self, _: CreateRequest) -> impl Future<Output = Result<(), RuntimeError>> + Send {
        std::future::ready(Err(unsupported()))
    }
    fn read_files(
        &self,
        _: &str,
        _: &[&str],
    ) -> impl Future<Output = Result<Vec<Option<Vec<u8>>>, RuntimeError>> + Send {
        std::future::ready(Err(unsupported()))
    }
    fn start(
        &self,
        _: &str,
        _: &ProcessUser,
        _: Stdio,
    ) -> impl Future<Output = Result<Started, RuntimeError>> + Send {
        std::future::ready(Err(unsupported()))
    }
    fn exec(
        &self,
        _: &str,
        _: &str,
        _: ExecProcess,
        _: Stdio,
    ) -> impl Future<Output = Result<Started, RuntimeError>> + Send {
        std::future::ready(Err(unsupported()))
    }
    fn wait_exec(
        &self,
        _: &str,
        _: &str,
    ) -> impl Future<Output = Result<Exit, RuntimeError>> + Send {
        std::future::ready(Err(unsupported()))
    }
    fn resize(
        &self,
        _: &str,
        _: Option<&str>,
        _: u32,
        _: u32,
    ) -> impl Future<Output = Result<(), RuntimeError>> + Send {
        std::future::ready(Err(unsupported()))
    }
    fn kill(&self, _: &str, _: i32) -> impl Future<Output = Result<(), RuntimeError>> + Send {
        std::future::ready(Err(unsupported()))
    }
    fn wait(&self, _: &str) -> impl Future<Output = Result<Exit, RuntimeError>> + Send {
        std::future::ready(Err(unsupported()))
    }
    fn delete_task(&self, _: &str) -> impl Future<Output = Result<(), RuntimeError>> + Send {
        std::future::ready(Err(unsupported()))
    }
    fn remove(&self, _: &str) -> impl Future<Output = Result<(), RuntimeError>> + Send {
        std::future::ready(Err(unsupported()))
    }
}

async fn request(socket: &PathBuf, method: &str, path: &str) -> String {
    request_with_body(socket, method, path, "").await
}

async fn request_with_body(socket: &PathBuf, method: &str, path: &str, body: &str) -> String {
    let mut stream = UnixStream::connect(socket).await.expect("connect");
    let content_type = if body.is_empty() {
        ""
    } else {
        "Content-Type: application/json\r\n"
    };
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: docker\r\nConnection: close\r\n{content_type}\
         Content-Length: {}\r\n\r\n{body}",
        body.len()
    );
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
    let api = Arc::new(Api::new(Host::detect(), Disabled, NoImages));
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

    // Request bodies reach the API.
    let create = request_with_body(
        &socket,
        "POST",
        "/v1.47/containers/create?name=web",
        r#"{"Image": "alpine"}"#,
    )
    .await;
    assert!(create.starts_with("HTTP/1.1 404 Not Found\r\n"), "{create}");
    assert!(
        create.contains("{\"message\":\"No such image: alpine:latest\"}"),
        "{create}"
    );
    let list = request(&socket, "GET", "/v1.47/containers/json?all=1").await;
    assert!(list.starts_with("HTTP/1.1 200 OK\r\n"), "{list}");
    assert!(list.ends_with("\r\n\r\n[]\n"), "{list}");

    stop.send(()).expect("server alive");
    server.await.expect("server task");
    std::fs::remove_file(&socket).expect("remove socket");
}

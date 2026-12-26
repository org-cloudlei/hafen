//! The server on a real Unix socket, spoken to with raw HTTP/1.1 like a Docker client.

use std::path::PathBuf;
use std::sync::Arc;

use std::future::Future;

use hafen_api_docker::containers::runtime::{
    ContainerRuntime, CreateRequest, ExecProcess, Exit, Image, RuntimeError, Started, Stdio,
};
use hafen_api_docker::containers::user::ProcessUser;
use hafen_api_docker::volumes::runtime::{NewVolume, VolumeInfo, VolumeRuntime};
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
        _: Option<&[String]>,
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

impl VolumeRuntime for NoImages {
    fn create_volume(
        &self,
        _: NewVolume,
    ) -> impl Future<Output = Result<VolumeInfo, RuntimeError>> + Send {
        std::future::ready(Err(unsupported()))
    }
    fn volume(
        &self,
        _: &str,
    ) -> impl Future<Output = Result<Option<VolumeInfo>, RuntimeError>> + Send {
        std::future::ready(Ok(None))
    }
    fn volumes(&self) -> impl Future<Output = Result<Vec<VolumeInfo>, RuntimeError>> + Send {
        std::future::ready(Ok(Vec::new()))
    }
    fn remove_volume(&self, _: &str) -> impl Future<Output = Result<(), RuntimeError>> + Send {
        std::future::ready(Err(unsupported()))
    }
    fn copy_up(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> impl Future<Output = Result<bool, RuntimeError>> + Send {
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

/// `docker load` against a fake containerd that imports like the real one: it grants windows
/// only while its importer reads and stops reading at the tar's end-of-archive marker.
mod load {
    use std::collections::HashMap;
    use std::pin::Pin;
    use std::sync::Mutex;
    use std::time::Duration;

    use hafen_api_docker::containerd::images::ContainerdImages;
    use hafen_containerd::services::leases::v1 as leases;
    use hafen_containerd::services::leases::v1::leases_server::{Leases, LeasesServer};
    use hafen_containerd::services::streaming::v1::StreamInit;
    use hafen_containerd::services::streaming::v1::streaming_server::{Streaming, StreamingServer};
    use hafen_containerd::services::transfer::v1::TransferRequest;
    use hafen_containerd::services::transfer::v1::transfer_server::{Transfer, TransferServer};
    use hafen_containerd::types::transfer::{Data, ImageImportStream, Progress, WindowUpdate};
    use hafen_containerd::{Any, Containerd, from_any, to_any};
    use tokio::sync::mpsc;
    use tokio_stream::wrappers::{ReceiverStream, UnixListenerStream};
    use tonic::{Request, Response, Status, Streaming as Inbound};

    use super::*;

    /// Small, so the archive needs several grants and the padding behind its end needs its own.
    const WINDOW: i32 = 1024;
    const IMAGE: &str = "docker.io/library/fake:1";

    type Outbound = mpsc::Sender<Result<Any, Status>>;
    /// Both directions of one stream.
    type Open = (Inbound<Any>, Outbound);

    /// The client's streams by id, kept open like containerd keeps them.
    #[derive(Clone, Default)]
    struct Fake {
        streams: Arc<Mutex<HashMap<String, Open>>>,
    }

    impl Fake {
        fn take(&self, id: &str) -> Result<Open, Status> {
            self.streams
                .lock()
                .expect("lock")
                .remove(id)
                .ok_or_else(|| Status::not_found(format!("no stream {id}")))
        }

        fn keep(&self, id: &str, stream: Open) {
            self.streams
                .lock()
                .expect("lock")
                .insert(id.to_owned(), stream);
        }
    }

    #[tonic::async_trait]
    impl Streaming for Fake {
        type StreamStream = Pin<Box<dyn tokio_stream::Stream<Item = Result<Any, Status>> + Send>>;

        async fn stream(
            &self,
            request: Request<Inbound<Any>>,
        ) -> Result<Response<Self::StreamStream>, Status> {
            let mut inbound = request.into_inner();
            let init = inbound
                .message()
                .await?
                .and_then(|any| from_any::<StreamInit>(&any))
                .ok_or_else(|| Status::invalid_argument("no StreamInit"))?;
            let (sender, receiver) = mpsc::channel(16);
            sender
                .send(Ok(to_any(&StreamInit {
                    id: init.id.clone(),
                })))
                .await
                .map_err(|_| Status::internal("ack"))?;
            self.keep(&init.id, (inbound, sender));
            Ok(Response::new(Box::pin(ReceiverStream::new(receiver))))
        }
    }

    /// containerd's receiving side of a stream: a grant whenever the window runs low, then the
    /// next `Data`; nothing is received while the importer does not ask for more.
    struct Receive {
        inbound: Inbound<Any>,
        outbound: Outbound,
        window: i32,
        buffer: Vec<u8>,
    }

    impl Receive {
        async fn read(&mut self, n: usize) -> Result<Vec<u8>, Status> {
            while self.buffer.len() < n {
                if self.window < WINDOW {
                    let update = to_any(&WindowUpdate { update: WINDOW });
                    self.outbound
                        .send(Ok(update))
                        .await
                        .map_err(|_| Status::internal("grant"))?;
                    self.window += WINDOW;
                }
                let any = self
                    .inbound
                    .message()
                    .await?
                    .ok_or_else(|| Status::invalid_argument("unexpected end of archive"))?;
                let data = from_any::<Data>(&any).ok_or_else(|| Status::internal("not Data"))?;
                self.window -= i32::try_from(data.data.len()).expect("small");
                self.buffer.extend_from_slice(&data.data);
            }
            Ok(self.buffer.drain(..n).collect())
        }
    }

    #[tonic::async_trait]
    impl Leases for Fake {
        async fn create(
            &self,
            _: Request<leases::CreateRequest>,
        ) -> Result<Response<leases::CreateResponse>, Status> {
            Ok(Response::new(leases::CreateResponse {
                lease: Some(leases::Lease {
                    id: "load-lease".to_owned(),
                    ..leases::Lease::default()
                }),
            }))
        }

        async fn delete(
            &self,
            request: Request<leases::DeleteRequest>,
        ) -> Result<Response<()>, Status> {
            assert_eq!(request.into_inner().id, "load-lease");
            Ok(Response::new(()))
        }

        async fn list(
            &self,
            _: Request<leases::ListRequest>,
        ) -> Result<Response<leases::ListResponse>, Status> {
            Err(Status::unimplemented("list"))
        }
        async fn add_resource(
            &self,
            _: Request<leases::AddResourceRequest>,
        ) -> Result<Response<()>, Status> {
            Err(Status::unimplemented("add_resource"))
        }
        async fn delete_resource(
            &self,
            _: Request<leases::DeleteResourceRequest>,
        ) -> Result<Response<()>, Status> {
            Err(Status::unimplemented("delete_resource"))
        }
        async fn list_resources(
            &self,
            _: Request<leases::ListResourcesRequest>,
        ) -> Result<Response<leases::ListResourcesResponse>, Status> {
            Err(Status::unimplemented("list_resources"))
        }
    }

    #[tonic::async_trait]
    impl Transfer for Fake {
        async fn transfer(
            &self,
            request: Request<TransferRequest>,
        ) -> Result<Response<()>, Status> {
            assert_eq!(
                request
                    .metadata()
                    .get("containerd-lease")
                    .expect("load lease"),
                "load-lease"
            );
            let request = request.into_inner();
            let source = request
                .source
                .as_ref()
                .and_then(from_any::<ImageImportStream>)
                .ok_or_else(|| Status::invalid_argument("not an import"))?;
            let progress_id = request.options.map_or_default(|o| o.progress_stream);
            let (inbound, outbound) = self.take(&source.stream)?;
            let mut receive = Receive {
                inbound,
                outbound,
                window: 0,
                buffer: Vec::new(),
            };
            // The importer: tar entries up to the first zero block (end-of-archive marker).
            loop {
                let header = receive.read(512).await?;
                if header.iter().all(|&b| b == 0) {
                    break;
                }
                let size = std::str::from_utf8(&header[124..135])
                    .ok()
                    .and_then(|octal| usize::from_str_radix(octal.trim_matches('\0'), 8).ok())
                    .ok_or_else(|| Status::invalid_argument("bad tar header"))?;
                receive.read(size.div_ceil(512) * 512).await?;
            }
            // Done: containerd keeps the stream open (and stops granting) after the import.
            self.keep(&source.stream, (receive.inbound, receive.outbound));
            let (_, progress) = self.take(&progress_id)?;
            let saved = Progress {
                event: "saved".to_owned(),
                name: IMAGE.to_owned(),
                ..Progress::default()
            };
            let _ = progress.send(Ok(to_any(&saved))).await;
            Ok(Response::new(()))
        }
    }

    /// A tar with one file, padded to a whole 10 KiB record behind its end marker like `tar`
    /// and `docker save` write it.
    fn tar() -> Vec<u8> {
        let content = vec![b'x'; 3000];
        let mut header = [0u8; 512];
        header[..13].copy_from_slice(b"manifest.json");
        header[100..107].copy_from_slice(b"0000644");
        header[124..135].copy_from_slice(format!("{:011o}", content.len()).as_bytes());
        header[156] = b'0';
        header[257..263].copy_from_slice(b"ustar\0");
        header[148..156].copy_from_slice(b"        ");
        let sum: u32 = header.iter().map(|&b| u32::from(b)).sum();
        header[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
        let mut tar = header.to_vec();
        tar.extend_from_slice(&content);
        tar.resize(tar.len().div_ceil(512) * 512, 0);
        tar.resize(tar.len() + 1024, 0);
        tar.resize(tar.len().div_ceil(10240) * 10240, 0);
        tar
    }

    /// Head and body in one write (#133), as a client that pipelines them sends it.
    #[tokio::test]
    async fn answers_when_head_and_body_arrive_in_one_write() {
        let dir = std::env::temp_dir();
        let containerd_socket = dir.join(format!("hafen-fake-cd-{}.sock", std::process::id()));
        let docker_socket = dir.join(format!("hafen-load-{}.sock", std::process::id()));
        for socket in [&containerd_socket, &docker_socket] {
            let _ = std::fs::remove_file(socket);
        }

        let fake = Fake::default();
        let listener = UnixListener::bind(&containerd_socket).expect("bind containerd");
        tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(LeasesServer::new(fake.clone()))
                .add_service(StreamingServer::new(fake.clone()))
                .add_service(TransferServer::new(fake))
                .serve_with_incoming(UnixListenerStream::new(listener)),
        );
        let path = containerd_socket.clone();
        let containerd = Containerd::lazy(move || UnixStream::connect(path.clone()));
        let images = ContainerdImages::new(containerd, Vec::new());
        let api = Arc::new(Api::new(Host::detect(), Disabled, NoImages).with_images(images));
        let listener = UnixListener::bind(&docker_socket).expect("bind docker");
        tokio::spawn(server::serve(listener, api, std::future::pending()));

        let tar = tar();
        let mut request = format!(
            "POST /v1.51/images/load?quiet=1 HTTP/1.1\r\nHost: docker\r\nConnection: close\r\n\
             Content-Type: application/x-tar\r\nContent-Length: {}\r\n\r\n",
            tar.len()
        )
        .into_bytes();
        request.extend_from_slice(&tar);
        let mut stream = UnixStream::connect(&docker_socket).await.expect("connect");
        stream.write_all(&request).await.expect("write");
        let mut response = String::new();
        tokio::time::timeout(
            Duration::from_secs(10),
            stream.read_to_string(&mut response),
        )
        .await
        .expect("an answer")
        .expect("read");
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
        assert!(response.contains("Loaded image: fake:1"), "{response}");

        for socket in [&containerd_socket, &docker_socket] {
            std::fs::remove_file(socket).expect("remove socket");
        }
    }
}

//! The client against a fake containerd (the generated server) on a Unix socket.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::net::UnixListener;
use tokio_stream::wrappers::UnixListenerStream;
use tonic::{Response, Status};

use super::*;
use crate::services::version::v1::version_server::{Version, VersionServer};

/// Answers `Version` and records the namespace of every request.
#[derive(Debug, Default)]
struct FakeVersion {
    namespaces: Arc<Mutex<Vec<String>>>,
}

#[tonic::async_trait]
impl Version for FakeVersion {
    async fn version(&self, request: Request<()>) -> Result<Response<VersionResponse>, Status> {
        let namespace = request
            .metadata()
            .get(NAMESPACE_HEADER)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        self.namespaces.lock().expect("lock").push(namespace);
        Ok(Response::new(VersionResponse {
            version: "2.4.3".into(),
            revision: "test".into(),
        }))
    }
}

/// A short socket path (104-byte limit on macOS) that is removed again.
struct Socket(PathBuf);

impl Socket {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("hcd-{name}-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        Self(path)
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// The fake server on its own runtime thread; dropping it closes the listener and every
/// connection, like containerd or the VM going away.
struct Server {
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Server {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            thread.join().expect("server thread");
        }
    }
}

/// Serves the fake on `path`.
fn serve(path: &Path) -> (Arc<Mutex<Vec<String>>>, Server) {
    let fake = FakeVersion::default();
    let namespaces = Arc::clone(&fake.namespaces);
    let listener = std::os::unix::net::UnixListener::bind(path).expect("bind");
    listener.set_nonblocking(true).expect("nonblocking");
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let thread = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async move {
            let listener = UnixListener::from_std(listener).expect("listener");
            let serve = tonic::transport::Server::builder()
                .add_service(VersionServer::new(fake))
                .serve_with_incoming(UnixListenerStream::new(listener));
            // No graceful shutdown: it would wait for the client's connection to end.
            tokio::select! {
                result = serve => result.expect("serve"),
                _ = stopped => {}
            }
        });
        // Dropping the runtime ends the connection tasks.
    });
    let server = Server {
        stop: Some(stop),
        thread: Some(thread),
    };
    (namespaces, server)
}

/// A client whose dialer connects to `path` and counts its attempts.
fn client(path: &Path) -> (Containerd, Arc<AtomicUsize>) {
    let dials = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&dials);
    let path = path.to_owned();
    let containerd = Containerd::lazy(move || {
        counter.fetch_add(1, Ordering::SeqCst);
        UnixStream::connect(path.clone())
    });
    (containerd, dials)
}

#[tokio::test]
async fn sends_the_namespace_with_every_request() {
    let socket = Socket::new("ns");
    let (namespaces, server) = serve(&socket.0);
    let (containerd, dials) = client(&socket.0);
    assert_eq!(
        dials.load(Ordering::SeqCst),
        0,
        "lazy: no dial before a request"
    );

    let version = containerd.version().await.expect("version");
    assert_eq!(version.version, "2.4.3");
    let k8s = containerd
        .with_namespace("k8s.io")
        .expect("valid namespace");
    assert_eq!(k8s.namespace(), "k8s.io");
    k8s.version().await.expect("version");
    containerd.version().await.expect("version");

    assert_eq!(
        *namespaces.lock().expect("lock"),
        ["moby", "k8s.io", "moby"],
        "the header of each handle"
    );
    assert_eq!(dials.load(Ordering::SeqCst), 1, "one shared connection");
    drop(server);
}

#[test]
fn rejects_invalid_namespaces() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let _guard = runtime.enter();
    let containerd = Containerd::lazy(|| async { Err(io::Error::other("unused")) });
    assert_eq!(containerd.namespace(), NAMESPACE);
    assert!(containerd.with_namespace("").is_err());
    assert!(containerd.with_namespace("bad\nname").is_err());
}

#[tokio::test]
async fn a_failed_dial_is_unavailable_and_retried() {
    let socket = Socket::new("down");
    let (containerd, dials) = client(&socket.0);

    // Nobody listens: every attempt fails, and so does the call.
    let error = containerd.version().await.expect_err("nothing listens");
    assert!(is_connection_error(&error), "{error:?}");
    assert_eq!(error.code(), Code::Unavailable);
    assert_eq!(dials.load(Ordering::SeqCst), 3, "three attempts");

    // containerd comes up: the same handle connects.
    let (_, _server) = serve(&socket.0);
    containerd.version().await.expect("version once it listens");
}

#[tokio::test]
async fn reconnects_after_the_connection_breaks() {
    let socket = Socket::new("re");
    let (_, server) = serve(&socket.0);
    let (containerd, dials) = client(&socket.0);
    containerd.version().await.expect("first connection");

    // containerd (or the VM) goes away and comes back: the old connection is dead.
    drop(server);
    std::fs::remove_file(&socket.0).expect("remove socket");
    let (_, server) = serve(&socket.0);

    containerd
        .version()
        .await
        .expect("retried on a new connection");
    assert!(dials.load(Ordering::SeqCst) >= 2, "dialed again");
    drop(server);
}

#[test]
fn only_connection_errors_are_retried() {
    assert!(is_connection_error(&Status::unavailable("down")));
    assert!(!is_connection_error(&Status::not_found("no such image")));
    assert!(!is_connection_error(&Status::unknown("containerd said so")));
    assert!(is_connection_error(&Status::from_error(Box::new(
        io::Error::from(io::ErrorKind::ConnectionReset)
    ))));
}

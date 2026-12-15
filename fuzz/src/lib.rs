//! Shared harness of the fuzz targets in `fuzz_targets/`: the input formats, an in-memory
//! container runtime and image store for the Docker API, and the fakes `hafen-init`'s control
//! handling needs.
//!
//! Every fake is deterministic and does no I/O, so a crash always points at the parser under
//! test, never at the harness.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use hafen_api_docker::containers::runtime::{
    ContainerRuntime, CreateRequest, Exit, Image, ImageConfig, RuntimeError,
};
use hafen_api_docker::containers::user::ProcessUser;
use hafen_api_docker::images::{
    Archive, DeleteItem, ImageError, ImageInspect, ImageStore, ImageSummary, JsonMessage,
    PullProgress, PullRequest, PullStream, Reference, TransferEvent,
};
use hafen_api_docker::{ApiRequest, Engine, SystemState, Upload};
use hyper::Method;
use hyper::body::Bytes;
use hyper::header::{HeaderMap, HeaderName, HeaderValue};
use tokio::sync::{mpsc, watch};

/// Splits `data` at every `separator`, at most `max` parts (the last one keeps the rest).
#[must_use]
pub fn split<'a>(data: &'a [u8], separator: &[u8], max: usize) -> Vec<&'a [u8]> {
    let mut parts = Vec::new();
    let mut rest = data;
    while parts.len() + 1 < max {
        let Some(at) = rest
            .windows(separator.len())
            .position(|window| window == separator)
        else {
            break;
        };
        parts.push(&rest[..at]);
        rest = &rest[at + separator.len()..];
    }
    parts.push(rest);
    parts
}

/// The text of `bytes`, invalid UTF-8 replaced (the HTTP layer hands the API strings).
#[must_use]
pub fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Requests in one input are separated by this line.
pub const REQUEST_SEPARATOR: &[u8] = b"\n=====\n";

/// Most requests per input.
pub const MAX_REQUESTS: usize = 8;

/// Parses one request in the seed format, a plain HTTP/1.1 request without the version:
///
/// ```text
/// POST /v1.47/containers/create?name=web
/// Content-Type: application/json
///
/// {"Image":"alpine","Cmd":["sh"]}
/// ```
///
/// `None` if the method or a header is not valid HTTP; hyper rejects those before the API.
#[must_use]
pub fn parse_request(data: &[u8]) -> Option<ApiRequest> {
    let parts = split(data, b"\n\n", 2);
    let head = std::str::from_utf8(parts[0]).ok()?;
    let body = parts.get(1).copied().unwrap_or_default();
    let mut lines = head.lines();
    let (method, target) = lines.next()?.split_once(' ')?;
    let method = Method::from_bytes(method.as_bytes()).ok()?;
    // hyper only accepts an origin-form target.
    if !target.starts_with('/') || target.contains(' ') {
        return None;
    }
    let mut request = ApiRequest::new(method, target);
    let mut headers = HeaderMap::new();
    for line in lines {
        let (name, value) = line.split_once(':')?;
        let name = HeaderName::from_bytes(name.trim().as_bytes()).ok()?;
        let value = HeaderValue::from_bytes(value.trim().as_bytes()).ok()?;
        if name == hyper::header::CONTENT_TYPE {
            request.content_type = Some(value.to_str().ok()?.to_owned());
        }
        headers.append(name, value);
    }
    request.headers = headers;
    // As the server does it: upload endpoints get the body as a stream.
    if hafen_api_docker::images::is_upload(&request.method, &request.path) {
        let (sender, receiver) = mpsc::channel(body.len().max(1));
        for chunk in body.chunks(4096) {
            let _ = sender.try_send(Ok(Bytes::copy_from_slice(chunk)));
        }
        request.upload = Some(Upload::new(receiver));
    } else {
        request.body = Bytes::copy_from_slice(body);
    }
    Some(request)
}

/// A current-thread runtime on a paused clock: timers fire as soon as nothing else can run, so
/// stop timeouts and waits take no real time.
#[must_use]
pub fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .expect("a current-thread runtime builds")
}

/// A daemon whose VM is running.
#[derive(Debug, Clone, Copy, Default)]
pub struct FuzzEngine;

impl Engine for FuzzEngine {
    fn system(&self) -> SystemState {
        SystemState {
            vm_state: "running".to_owned(),
            vm_error: None,
            kernel_version: Some("6.12.0-hafen".to_owned()),
            cpus: 4,
            memory_bytes: 4 << 30,
        }
    }
}

/// Image ID of the one image [`FuzzRuntime`] knows.
pub const IMAGE_ID: &str =
    "sha256:0a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f9";

/// `/etc/passwd` of the fake root file system.
pub const PASSWD: &str = "root:x:0:0:root:/root:/bin/sh\n\
    daemon:x:1:1:daemon:/usr/sbin:/usr/sbin/nologin\n\
    nobody:x:65534:65534:nobody:/nonexistent:/usr/sbin/nologin\n\
    app:x:1000:1000:App:/home/app:/bin/sh\n";

/// `/etc/group` of the fake root file system.
pub const GROUP: &str = "root:x:0:\ndaemon:x:1:\nwheel:x:10:root,app\napp:x:1000:\n\
    nogroup:x:65534:\n";

#[derive(Debug)]
struct Task {
    exit: watch::Sender<Option<Exit>>,
}

#[derive(Debug, Default)]
struct Inner {
    created: HashMap<String, CreateRequest>,
    tasks: HashMap<String, Task>,
    next_pid: u32,
}

/// An in-memory container runtime: every image reference names one alpine-like image; a task
/// runs until it gets a signal, then exits with `128 + signal`.
#[derive(Debug, Clone, Default)]
pub struct FuzzRuntime(Arc<Mutex<Inner>>);

impl FuzzRuntime {
    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn image_now(reference: &str) -> Option<Image> {
        (reference != "missing").then(|| Image {
            id: IMAGE_ID.to_owned(),
            config: ImageConfig {
                env: vec![
                    "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_owned(),
                ],
                cmd: Some(vec!["/bin/sh".to_owned()]),
                labels: [("org.example.image".to_owned(), "fuzz".to_owned())].into(),
                exposed_ports: [("80/tcp".to_owned(), serde_json::json!({}))].into(),
                ..ImageConfig::default()
            },
        })
    }

    fn start_now(&self, id: &str) -> Result<u32, RuntimeError> {
        let mut inner = self.inner();
        if !inner.created.contains_key(id) {
            return Err(RuntimeError::NotFound(format!("container {id} not found")));
        }
        if inner.tasks.contains_key(id) {
            return Err(RuntimeError::Failed(format!("task {id} already exists")));
        }
        inner.tasks.insert(
            id.to_owned(),
            Task {
                exit: watch::Sender::new(None),
            },
        );
        inner.next_pid += 1;
        Ok(1000 + inner.next_pid)
    }

    fn kill_now(&self, id: &str, signal: i32) -> Result<(), RuntimeError> {
        let inner = self.inner();
        let task = inner
            .tasks
            .get(id)
            .filter(|task| task.exit.borrow().is_none())
            .ok_or_else(|| RuntimeError::NotFound(format!("no running task for {id}")))?;
        task.exit.send_replace(Some(Exit {
            code: 128 + i64::from(signal),
            at: SystemTime::UNIX_EPOCH,
            oom_killed: false,
        }));
        Ok(())
    }
}

impl ContainerRuntime for FuzzRuntime {
    fn image(
        &self,
        reference: &str,
    ) -> impl Future<Output = Result<Option<Image>, RuntimeError>> + Send {
        std::future::ready(Ok(Self::image_now(reference)))
    }

    fn create(
        &self,
        request: CreateRequest,
    ) -> impl Future<Output = Result<(), RuntimeError>> + Send {
        // The spec must always be valid JSON for containerd; serializing proves it.
        serde_json::to_vec(&request.spec).expect("the OCI spec serializes");
        self.inner().created.insert(request.id.clone(), request);
        std::future::ready(Ok(()))
    }

    fn read_files(
        &self,
        _id: &str,
        paths: &[&str],
    ) -> impl Future<Output = Result<Vec<Option<Vec<u8>>>, RuntimeError>> + Send {
        let files = paths
            .iter()
            .map(|path| match *path {
                "/etc/passwd" => Some(PASSWD.as_bytes().to_vec()),
                "/etc/group" => Some(GROUP.as_bytes().to_vec()),
                _ => None,
            })
            .collect();
        std::future::ready(Ok(files))
    }

    fn start(
        &self,
        id: &str,
        _user: &ProcessUser,
    ) -> impl Future<Output = Result<u32, RuntimeError>> + Send {
        std::future::ready(self.start_now(id))
    }

    fn kill(&self, id: &str, signal: i32) -> impl Future<Output = Result<(), RuntimeError>> + Send {
        std::future::ready(self.kill_now(id, signal))
    }

    async fn wait(&self, id: &str) -> Result<Exit, RuntimeError> {
        let mut exit = self
            .inner()
            .tasks
            .get(id)
            .ok_or_else(|| RuntimeError::NotFound(format!("no task for {id}")))?
            .exit
            .subscribe();
        let exit = exit
            .wait_for(Option::is_some)
            .await
            .map_err(|_| RuntimeError::Failed("task deleted while running".to_owned()))?;
        (*exit).ok_or_else(|| RuntimeError::Failed("no exit".to_owned()))
    }

    fn delete_task(&self, id: &str) -> impl Future<Output = Result<(), RuntimeError>> + Send {
        let result = self
            .inner()
            .tasks
            .remove(id)
            .map(drop)
            .ok_or_else(|| RuntimeError::NotFound(format!("no task for {id}")));
        std::future::ready(result)
    }

    fn remove(&self, id: &str) -> impl Future<Output = Result<(), RuntimeError>> + Send {
        let mut inner = self.inner();
        assert!(
            !inner.tasks.contains_key(id),
            "the API removed container {id} with a task"
        );
        inner.created.remove(id);
        std::future::ready(Ok(()))
    }
}

/// An image store that knows no images but streams a plausible pull for every valid request
/// and reads an upload to its end for `load`.
#[derive(Debug, Clone, Copy, Default)]
pub struct FuzzImages;

const LAYER: &str = "application/vnd.oci.image.layer.v1.tar+gzip";
const LAYER_DIGEST: &str =
    "sha256:6e771e15690e2fabf2332d3a3b744495411d6e0b00b2aea64419b58b0066cf81";

impl ImageStore for FuzzImages {
    fn pull(&self, request: PullRequest) -> PullStream {
        let _ = request.auth.credentials();
        let reference: Reference = request.reference;
        let mut progress = PullProgress::new(reference);
        let mut messages = vec![progress.start()];
        for (event, done) in [("downloading", 10), ("complete", 0), ("extracted", 0)] {
            messages.extend(progress.event(&TransferEvent {
                event: event.to_owned(),
                media_type: LAYER.to_owned(),
                digest: LAYER_DIGEST.to_owned(),
                progress: done,
                total: 20,
            }));
        }
        messages.extend(progress.finish(false));
        stream(messages.into_iter().map(Ok).collect())
    }

    fn list(&self) -> impl Future<Output = Result<Vec<ImageSummary>, ImageError>> + Send {
        std::future::ready(Ok(Vec::new()))
    }

    fn inspect(&self, name: &str) -> impl Future<Output = Result<ImageInspect, ImageError>> + Send {
        std::future::ready(Err(ImageError::no_such_image(name)))
    }

    fn remove(
        &self,
        name: &str,
        _force: bool,
    ) -> impl Future<Output = Result<Vec<DeleteItem>, ImageError>> + Send {
        std::future::ready(Ok(vec![DeleteItem::Untagged(name.to_owned())]))
    }

    fn tag(
        &self,
        _source: &str,
        target: Reference,
    ) -> impl Future<Output = Result<(), ImageError>> + Send {
        let _ = target.familiar();
        std::future::ready(Ok(()))
    }

    fn load(&self, mut archive: Archive) -> PullStream {
        let mut bytes = 0;
        while let Ok(chunk) = archive.try_recv() {
            bytes += chunk.map_or(0, |chunk| chunk.len());
        }
        stream(vec![Ok(JsonMessage::stream(format!(
            "Loaded {bytes} bytes\n"
        )))])
    }
}

fn stream(messages: Vec<Result<JsonMessage, ImageError>>) -> PullStream {
    let (sender, receiver) = mpsc::channel(messages.len().max(1));
    for message in messages {
        let _ = sender.try_send(message);
    }
    receiver
}

/// How long the harness waits for a response body (on the paused clock).
pub const BODY_TIMEOUT: Duration = Duration::from_secs(60);

/// Guest-side fakes for `hafen_init::control::handle`.
pub mod guest {
    use std::io;

    use hafen_init::nftables;
    use hafen_init::ports::{Firewall, Mapping};
    use hafen_init::shares::{Mounter, Share};

    /// A firewall that renders every rule set the way the real one does, then accepts it.
    #[derive(Debug, Default)]
    pub struct RenderingFirewall;

    impl Firewall for RenderingFirewall {
        fn apply(&mut self, mappings: &[Mapping]) -> Result<(), String> {
            let _ = nftables::render(mappings);
            let (batch, _) = nftables::batch(mappings, 1);
            // The kernel answers a batch with netlink messages; parse our own as if it did.
            let _ = nftables::parse_replies(&batch);
            Ok(())
        }
    }

    /// A mounter that mounts nothing and succeeds.
    #[derive(Debug, Default)]
    pub struct NoMounter;

    impl Mounter for NoMounter {
        fn mount(&mut self, _share: &Share) -> io::Result<()> {
            Ok(())
        }
    }
}

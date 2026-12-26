//! Shared harness of the fuzz targets in `fuzz_targets/`: the input formats, an in-memory
//! container runtime and image store for the Docker API, and the fakes `hafen-init`'s control
//! handling needs.
//!
//! Every fake is deterministic and does no I/O, so a crash always points at the parser under
//! test, never at the harness.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use hafen_api_docker::containers::platform::Platform;
use hafen_api_docker::containers::runtime::{
    ContainerRuntime, CreateRequest, ExecProcess, Exit, Image, ImageConfig, Output, OutputStream,
    ProcessIo, RuntimeContainer, RuntimeError, Started, Stdio, TaskState,
};
use hafen_api_docker::containers::user::ProcessUser;
use hafen_api_docker::images::{
    Archive, Credentials, DeleteItem, ImageError, ImageInspect, ImageStore, ImageSummary,
    InspectOptions, JsonMessage, ListOptions, LoginRequest, PullProgress, PullRequest, PullStream,
    Reference, SaveRequest, SaveStream, TransferEvent,
};
use hafen_api_docker::volumes::runtime::{NewVolume, VolumeInfo, VolumeRuntime};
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
    /// The write end of the process's output; dropped when it exits, which ends the stream.
    output: Option<mpsc::Sender<Output>>,
    /// The read end of its stdin, if connected; kept so writes do not fail while it runs.
    stdin: Option<mpsc::Receiver<Bytes>>,
}

impl Task {
    fn exit(&mut self, code: i64) {
        self.output = None;
        self.stdin = None;
        self.exit.send_if_modified(|exit| {
            if exit.is_some() {
                return false;
            }
            *exit = Some(Exit {
                code,
                at: SystemTime::UNIX_EPOCH,
                oom_killed: false,
            });
            true
        });
    }
}

/// Most bytes of output a fake process writes, so every output stream is bounded.
const MAX_OUTPUT: usize = 4096;

/// A fake process for `args` with `stdio` connected: it writes its arguments once (to stdout,
/// or to stderr without a terminal for `warn`) and runs until it is killed.
fn spawn(args: &[String], stdio: Stdio) -> (Task, ProcessIo) {
    let (output, output_reader) = mpsc::channel(4);
    let (stdin_writer, stdin_reader) = if stdio.stdin {
        let (sender, receiver) = mpsc::channel(4);
        (Some(sender), Some(receiver))
    } else {
        (None, None)
    };
    let mut line = args.join(" ");
    line.truncate(line.floor_char_boundary(MAX_OUTPUT));
    line.push('\n');
    let stream = if !stdio.terminal && args.first().is_some_and(|arg| arg == "warn") {
        OutputStream::Stderr
    } else {
        OutputStream::Stdout
    };
    let _ = output.try_send(Output {
        stream,
        data: Bytes::from(line),
    });
    let task = Task {
        exit: watch::Sender::new(None),
        output: Some(output),
        stdin: stdin_reader,
    };
    (
        task,
        ProcessIo {
            stdin: stdin_writer,
            output: output_reader,
        },
    )
}

#[derive(Debug, Default)]
struct Inner {
    created: HashMap<String, CreateRequest>,
    tasks: HashMap<String, Task>,
    /// Exec'd processes by exec ID, with their container.
    execs: HashMap<String, (String, Task)>,
    volumes: BTreeMap<String, VolumeInfo>,
    /// Volume directories that got a copy-up already.
    filled: BTreeSet<String>,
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
            platform: Platform::host(),
            source: None,
        })
    }

    fn start_now(&self, id: &str, stdio: Stdio) -> Result<Started, RuntimeError> {
        let mut inner = self.inner();
        let Some(created) = inner.created.get(id) else {
            return Err(RuntimeError::NotFound(format!("container {id} not found")));
        };
        if inner.tasks.contains_key(id) {
            return Err(RuntimeError::Failed(format!("task {id} already exists")));
        }
        let args: Vec<String> = created.spec["process"]["args"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|arg| arg.as_str().map(str::to_owned))
            .collect();
        let (task, io) = spawn(&args, stdio);
        inner.tasks.insert(id.to_owned(), task);
        inner.next_pid += 1;
        Ok(Started {
            pid: 1000 + inner.next_pid,
            io,
        })
    }

    fn exec_now(
        &self,
        id: &str,
        exec_id: &str,
        process: &ExecProcess,
        stdio: Stdio,
    ) -> Result<Started, RuntimeError> {
        let mut inner = self.inner();
        if !inner
            .tasks
            .get(id)
            .is_some_and(|task| task.exit.borrow().is_none())
        {
            return Err(RuntimeError::NotFound(format!("no running task for {id}")));
        }
        if inner.execs.contains_key(exec_id) {
            return Err(RuntimeError::Failed(format!(
                "exec {exec_id} already exists"
            )));
        }
        // An exec'd process writes its line and exits at once, so `wait_exec` never blocks.
        let (mut task, io) = spawn(&process.args, stdio);
        task.exit(0);
        inner
            .execs
            .insert(exec_id.to_owned(), (id.to_owned(), task));
        inner.next_pid += 1;
        Ok(Started {
            pid: 1000 + inner.next_pid,
            io,
        })
    }

    fn resize_now(&self, id: &str, exec_id: Option<&str>) -> Result<(), RuntimeError> {
        let inner = self.inner();
        let running = match exec_id {
            None => inner.tasks.contains_key(id),
            Some(exec_id) => inner
                .execs
                .get(exec_id)
                .is_some_and(|(container, _)| container == id),
        };
        if running {
            Ok(())
        } else {
            Err(RuntimeError::NotFound(format!(
                "no process to resize in {id}"
            )))
        }
    }

    fn kill_now(&self, id: &str, signal: i32) -> Result<(), RuntimeError> {
        let mut inner = self.inner();
        let task = inner
            .tasks
            .get_mut(id)
            .filter(|task| task.exit.borrow().is_none())
            .ok_or_else(|| RuntimeError::NotFound(format!("no running task for {id}")))?;
        task.exit(128 + i64::from(signal));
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
        _env: Option<&[String]>,
        stdio: Stdio,
    ) -> impl Future<Output = Result<Started, RuntimeError>> + Send {
        std::future::ready(self.start_now(id, stdio))
    }

    fn exec(
        &self,
        id: &str,
        exec_id: &str,
        process: ExecProcess,
        stdio: Stdio,
    ) -> impl Future<Output = Result<Started, RuntimeError>> + Send {
        std::future::ready(self.exec_now(id, exec_id, &process, stdio))
    }

    fn wait_exec(
        &self,
        id: &str,
        exec_id: &str,
    ) -> impl Future<Output = Result<Exit, RuntimeError>> + Send {
        let mut inner = self.inner();
        let result = match inner.execs.get(exec_id) {
            Some((container, _)) if container == id => inner
                .execs
                .remove(exec_id)
                .and_then(|(_, task)| *task.exit.borrow())
                .ok_or_else(|| RuntimeError::Failed(format!("exec {exec_id} has no exit"))),
            _ => Err(RuntimeError::NotFound(format!("no exec {exec_id} in {id}"))),
        };
        std::future::ready(result)
    }

    fn resize(
        &self,
        id: &str,
        exec_id: Option<&str>,
        _width: u32,
        _height: u32,
    ) -> impl Future<Output = Result<(), RuntimeError>> + Send {
        std::future::ready(self.resize_now(id, exec_id))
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
        inner.execs.retain(|_, (container, _)| container != id);
        std::future::ready(Ok(()))
    }

    fn list(&self) -> impl Future<Output = Result<Vec<RuntimeContainer>, RuntimeError>> + Send {
        let inner = self.inner();
        let mut listed: Vec<RuntimeContainer> = inner
            .created
            .keys()
            .map(|id| RuntimeContainer {
                id: id.clone(),
                task: inner.tasks.get(id).map(|task| match *task.exit.borrow() {
                    None => TaskState::Alive,
                    Some(exit) => TaskState::Exited {
                        code: exit.code,
                        at: exit.at,
                    },
                }),
            })
            .collect();
        listed.sort_by(|a, b| a.id.cmp(&b.id));
        std::future::ready(Ok(listed))
    }
}

/// Directories of the fake root file system that have content for a volume copy-up.
const COPY_UP_SOURCES: &[&str] = &["/etc", "/home/app", "/root", "/var/lib/app"];

impl VolumeRuntime for FuzzRuntime {
    fn create_volume(
        &self,
        volume: NewVolume,
    ) -> impl Future<Output = Result<VolumeInfo, RuntimeError>> + Send {
        let info = self
            .inner()
            .volumes
            .entry(volume.name.clone())
            .or_insert_with(|| VolumeInfo {
                mountpoint: format!("/var/lib/hafen/volumes/{}", volume.name),
                name: volume.name,
                driver: volume.driver,
                options: volume.options,
                labels: volume.labels,
                created: SystemTime::UNIX_EPOCH,
            })
            .clone();
        std::future::ready(Ok(info))
    }

    fn volume(
        &self,
        name: &str,
    ) -> impl Future<Output = Result<Option<VolumeInfo>, RuntimeError>> + Send {
        std::future::ready(Ok(self.inner().volumes.get(name).cloned()))
    }

    fn volumes(&self) -> impl Future<Output = Result<Vec<VolumeInfo>, RuntimeError>> + Send {
        std::future::ready(Ok(self.inner().volumes.values().cloned().collect()))
    }

    fn remove_volume(&self, name: &str) -> impl Future<Output = Result<(), RuntimeError>> + Send {
        let mut inner = self.inner();
        let result = match inner.volumes.remove(name) {
            Some(volume) => {
                inner.filled.remove(&volume.mountpoint);
                Ok(())
            }
            None => Err(RuntimeError::NotFound(format!("volume {name} not found"))),
        };
        std::future::ready(result)
    }

    fn copy_up(
        &self,
        id: &str,
        path: &str,
        target: &str,
    ) -> impl Future<Output = Result<bool, RuntimeError>> + Send {
        let mut inner = self.inner();
        let result = if inner.created.contains_key(id) {
            Ok(COPY_UP_SOURCES.contains(&path) && inner.filled.insert(target.to_owned()))
        } else {
            Err(RuntimeError::NotFound(format!("container {id} not found")))
        };
        std::future::ready(result)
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

    fn list(
        &self,
        _options: ListOptions,
    ) -> impl Future<Output = Result<Vec<ImageSummary>, ImageError>> + Send {
        std::future::ready(Ok(Vec::new()))
    }

    fn inspect(
        &self,
        name: &str,
        _options: InspectOptions,
    ) -> impl Future<Output = Result<ImageInspect, ImageError>> + Send {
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

    fn save(
        &self,
        request: SaveRequest,
    ) -> impl Future<Output = Result<SaveStream, ImageError>> + Send {
        // `missing` is unknown, as in `FuzzRuntime`; everything else saves as an empty archive
        // (a tar's end-of-archive marker).
        let result = if let Some(name) = request.names.iter().find(|name| *name == "missing") {
            Err(ImageError::no_such_image(name))
        } else {
            let (sender, receiver) = mpsc::channel(2);
            let _ = sender.try_send(Ok(Bytes::from_static(&[0; 1024])));
            Ok(receiver)
        };
        std::future::ready(result)
    }

    fn login(&self, request: LoginRequest) -> impl Future<Output = Result<(), ImageError>> + Send {
        // Any credentials are accepted, none are refused as a registry does.
        let result = match request.auth.credentials() {
            Credentials::None => Err(ImageError::Unauthorized(format!(
                "Get \"https://{}/v2/\": unauthorized: incorrect username or password",
                request.registry
            ))),
            _ => Ok(()),
        };
        std::future::ready(result)
    }
}

fn stream(messages: Vec<Result<JsonMessage, ImageError>>) -> PullStream {
    let (sender, receiver) = mpsc::channel(messages.len().max(1));
    for message in messages {
        let _ = sender.try_send(message);
    }
    receiver
}

/// A fresh log directory for one input. Only remove directories we created, even if a PID
/// is reused after a crash or several workers share a temporary directory.
#[derive(Debug)]
pub struct ContainersDir(PathBuf);

impl ContainersDir {
    #[must_use]
    pub fn new() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};

        static NEXT: AtomicU64 = AtomicU64::new(0);
        let temp = std::env::temp_dir();
        loop {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = temp.join(format!("hafen-fuzz-containers-{}-{n}", std::process::id()));
            match std::fs::create_dir(&dir) {
                Ok(()) => return Self(dir),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => panic!("cannot create {}: {e}", dir.display()),
            }
        }
    }

    #[must_use]
    pub fn path(&self) -> PathBuf {
        self.0.clone()
    }
}

impl Default for ContainersDir {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for ContainersDir {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0)
            .unwrap_or_else(|e| panic!("cannot remove {}: {e}", self.0.display()));
    }
}

/// How long the harness waits for a response body (on the paused clock).
pub const BODY_TIMEOUT: Duration = Duration::from_secs(60);

/// Guest-side fakes for `hafen_init::control::handle`.
pub mod guest {
    use std::io;

    use hafen_init::bridge::{Bridge, DefaultRoute, Endpoint, Files, NetSystem};
    use hafen_init::ports::{Firewall, Mapping};
    use hafen_init::shares::{Mounter, Share};
    use hafen_init::{dns, nftables, rtnetlink};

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

    /// The guest's networking without a kernel: every change is rendered into the netlink
    /// messages and nftables rule set the real one sends, then accepted. Nothing is applied.
    #[derive(Debug, Default)]
    pub struct RenderingNet {
        seq: u32,
    }

    impl RenderingNet {
        fn seq(&mut self) -> u32 {
            self.seq = self.seq.wrapping_add(1);
            self.seq
        }
    }

    impl NetSystem for RenderingNet {
        fn create_bridge(&mut self, bridge: &Bridge) -> Result<(), String> {
            let seq = self.seq();
            let _ = rtnetlink::new_bridge(seq, &bridge.name, bridge.mtu);
            let _ = rtnetlink::add_address(seq, 1, bridge.gateway, bridge.subnet.prefix);
            let _ = rtnetlink::set_up(seq, 1);
            Ok(())
        }

        fn delete_bridge(&mut self, name: &str) -> Result<(), String> {
            let _ = rtnetlink::delete_link(self.seq(), name);
            Ok(())
        }

        fn apply_rules(&mut self, bridges: &[Bridge]) -> Result<(), String> {
            let _ = nftables::render_networks(bridges);
            let (batch, _) = nftables::networks_batch(bridges, self.seq());
            // As with port mappings: parse our own batch as if the kernel had answered with it.
            let _ = nftables::parse_replies(&batch);
            Ok(())
        }

        fn create_namespace(&mut self, _id: &str) -> Result<(), String> {
            Ok(())
        }

        fn delete_namespace(&mut self, _id: &str) -> Result<(), String> {
            Ok(())
        }

        fn add_endpoint(
            &mut self,
            _id: &str,
            host_veth: &str,
            endpoint: &Endpoint,
            bridge: &Bridge,
        ) -> Result<(), String> {
            let seq = self.seq();
            let peer = rtnetlink::Peer {
                name: &endpoint.interface,
                mac: endpoint.mac,
                netns_fd: 3,
            };
            let _ = rtnetlink::new_veth(seq, host_veth, 1, bridge.mtu, peer);
            let _ = rtnetlink::add_address(seq, 2, endpoint.address, endpoint.prefix);
            Ok(())
        }

        fn remove_endpoint(&mut self, host_veth: &str) -> Result<(), String> {
            let _ = rtnetlink::delete_link(self.seq(), host_veth);
            Ok(())
        }

        fn set_default_route(
            &mut self,
            _id: &str,
            route: Option<&DefaultRoute>,
        ) -> Result<(), String> {
            let seq = self.seq();
            let _ = match route {
                Some(route) => rtnetlink::replace_default_route(seq, route.gateway, 2, route.mtu),
                None => rtnetlink::delete_default_route(seq),
            };
            Ok(())
        }

        fn write_files(&mut self, _id: &str, files: &Files) -> Result<(), String> {
            let _ = files.entries();
            Ok(())
        }

        fn remove_files(&mut self, _id: &str) -> Result<(), String> {
            Ok(())
        }

        fn start_dns(&mut self, _id: &str) -> Result<(), String> {
            Ok(())
        }

        fn stop_dns(&mut self, _id: &str) {}

        fn update_dns(&mut self, _table: dns::Table) {}
    }
}

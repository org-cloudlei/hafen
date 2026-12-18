//! The `run` path of the Docker API (`create`, `start`, `wait`, `rm`, as `docker run` and
//! `hafen bench` drive it) on [`ContainerdRuntime`], against a fake containerd, a fake guest
//! and a fake network driver that record every call with its start and end and answer after a
//! fixed delay (standing in for a vsock round trip plus the guest's work).
//!
//! Checks the calls each step makes (no image resolved twice per `create`), which ones overlap
//! (the sandbox with the process user at the start, the task's deletion with the sandbox's
//! removal at the exit, the container record with its snapshot at `rm`), and that exit codes,
//! output, failed starts, parallel runs, restarts and cleanup behave as before. The same path
//! on the real containerd and guest runs in `tests/containerd.rs` (VM, Mac only).
//!
//! `critical_path_with_slow_calls` prints the time of each step with a delay per call; it is a
//! model of the round trips, not a measurement of Hafen on a Mac (`bench/start-latency.md`).

use std::collections::HashMap;
use std::fmt::Write as _;
use std::net::Ipv4Addr;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use hafen_api_docker::containerd::{ContainerdRuntime, Guest, Workdir};
use hafen_api_docker::networks::driver::{
    BridgeSpec, NetworkDriver, NetworkError, SandboxPaths, SandboxSpec, Uplink,
};
use hafen_api_docker::networks::ports::{PortBinding, PortRequest};
use hafen_api_docker::{Api, ApiRequest, Engine, SystemState};
use hafen_containerd::Containerd;
use hafen_containerd::services::containers::v1::containers_server::{Containers, ContainersServer};
use hafen_containerd::services::containers::v1::{
    Container, CreateContainerRequest, CreateContainerResponse, DeleteContainerRequest,
    GetContainerRequest, GetContainerResponse, ListContainerMessage, ListContainersRequest,
    ListContainersResponse, UpdateContainerRequest, UpdateContainerResponse,
};
use hafen_containerd::services::content::v1::content_server::{Content, ContentServer};
use hafen_containerd::services::content::v1::{
    AbortRequest, DeleteContentRequest, Info, InfoRequest, InfoResponse, ListContentRequest,
    ListContentResponse, ListStatusesRequest, ListStatusesResponse, ReadContentRequest,
    ReadContentResponse, StatusRequest, StatusResponse, UpdateRequest, UpdateResponse,
    WriteContentRequest, WriteContentResponse,
};
use hafen_containerd::services::images::v1::images_server::{Images, ImagesServer};
use hafen_containerd::services::images::v1::{
    CreateImageRequest, CreateImageResponse, DeleteImageRequest, GetImageRequest, GetImageResponse,
    Image, ListImagesRequest, ListImagesResponse, UpdateImageRequest, UpdateImageResponse,
};
use hafen_containerd::services::leases::v1::leases_server::{Leases, LeasesServer};
use hafen_containerd::services::leases::v1::{
    AddResourceRequest, CreateRequest, CreateResponse, DeleteRequest, DeleteResourceRequest, Lease,
    ListRequest, ListResourcesRequest, ListResourcesResponse, ListResponse,
};
use hafen_containerd::services::snapshots::v1::snapshots_server::{Snapshots, SnapshotsServer};
use hafen_containerd::services::snapshots::v1::{
    CleanupRequest, CommitSnapshotRequest, ListSnapshotsRequest, ListSnapshotsResponse,
    MountsRequest, MountsResponse, PrepareSnapshotRequest, PrepareSnapshotResponse,
    RemoveSnapshotRequest, StatSnapshotRequest, StatSnapshotResponse, UpdateSnapshotRequest,
    UpdateSnapshotResponse, UsageRequest, UsageResponse, ViewSnapshotRequest, ViewSnapshotResponse,
};
use hafen_containerd::services::tasks::v1::tasks_server::{Tasks, TasksServer};
use hafen_containerd::services::tasks::v1::{
    CheckpointTaskRequest, CheckpointTaskResponse, CloseIoRequest, CreateTaskRequest,
    CreateTaskResponse, DeleteProcessRequest, DeleteResponse, DeleteTaskRequest,
    ExecProcessRequest, GetRequest, GetResponse, KillRequest, ListPidsRequest, ListPidsResponse,
    ListTasksRequest, ListTasksResponse, MetricsRequest, MetricsResponse, PauseTaskRequest,
    ResizePtyRequest, ResumeTaskRequest, StartRequest, StartResponse, UpdateTaskRequest,
    WaitRequest, WaitResponse,
};
use hafen_containerd::types::{Descriptor, Mount};
use hafen_containerd::v1::types::{Process, Status as TaskStatus};
use hafen_guest_api::stdio::{STDOUT, encode as encode_chunk};
use hafen_guest_api::v1::{StdioOpen, StdioReady};
use hafen_guest_api::{HEADER_LEN, encode_frame};
use http_body_util::BodyExt as _;
use hyper::{Method, StatusCode};
use prost::Message as _;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Notify;
use tokio_stream::wrappers::UnixListenerStream;
use tonic::{Request, Response, Status, Streaming};

const IMAGE: &str = "docker.io/library/alpine:latest";
const CHAIN: &str = "sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
const SNAPSHOT_LABEL: &str = "containerd.io/gc.ref.snapshot.overlayfs";
/// The exit code a container's task exits with (a container label).
const EXIT_LABEL: &str = "test.exit";

fn digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .fold("sha256:".to_owned(), |mut id, b| {
            let _ = write!(id, "{b:02x}");
            id
        })
}

/// One recorded call: what, and when it ran.
#[derive(Debug, Clone)]
struct Call {
    name: String,
    began: Instant,
    ended: Instant,
}

/// A task of the fake containerd.
#[derive(Debug, Default)]
struct Task {
    pid: u32,
    stdout: String,
    exit: Option<u32>,
}

/// What the fakes have and what they were asked.
#[derive(Default)]
struct State {
    blobs: HashMap<String, Vec<u8>>,
    labels: HashMap<String, HashMap<String, String>>,
    images: Vec<Image>,
    containers: HashMap<String, Container>,
    snapshots: HashMap<String, String>,
    tasks: HashMap<String, Task>,
    /// The guest ends of open stdio connections, by stdout FIFO path.
    stdio: HashMap<String, UnixStream>,
    calls: Vec<Call>,
    /// Fail the next `ConfigureSandbox`, `ReadRootfsFiles` or `tasks.Create`.
    fail_sandbox: bool,
    fail_read: bool,
    fail_task: bool,
}

#[derive(Clone, Default)]
struct Fake {
    state: Arc<Mutex<State>>,
    exited: Arc<Notify>,
    delay: Duration,
    next: Arc<AtomicU64>,
}

impl Fake {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits for the delay and records the call `name`.
    async fn call(&self, name: impl Into<String>) {
        let began = Instant::now();
        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }
        let call = Call {
            name: name.into(),
            began,
            ended: Instant::now(),
        };
        self.state().calls.push(call);
    }

    fn calls(&self) -> Vec<Call> {
        self.state().calls.clone()
    }

    fn names(&self) -> Vec<String> {
        self.calls().into_iter().map(|call| call.name).collect()
    }

    fn clear(&self) {
        self.state().calls.clear();
    }

    /// FIFOs whose host connection is still open (the guest removes the others).
    fn open_fifos(&self) -> usize {
        self.state()
            .stdio
            .values()
            .filter(|stream| !matches!(stream.try_read(&mut [0; 1]), Ok(0)))
            .count()
    }

    fn put_blob(&self, bytes: Vec<u8>, labels: HashMap<String, String>) -> String {
        let digest = digest(&bytes);
        let mut state = self.state();
        state.blobs.insert(digest.clone(), bytes);
        state.labels.insert(digest.clone(), labels);
        digest
    }

    /// An image like `alpine`: an index with an `arm64` and an `amd64` manifest (only the
    /// former present), unpacked.
    fn add_image(&self) {
        let config = json!({
            "architecture": "arm64",
            "variant": "v8",
            "os": "linux",
            "config": {
                "Env": ["PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"],
                "Cmd": ["/bin/sh"],
            },
            "rootfs": {"type": "layers", "diff_ids": [CHAIN]},
        });
        let config = self.put_blob(
            serde_json::to_vec(&config).expect("json"),
            HashMap::from([(SNAPSHOT_LABEL.to_owned(), CHAIN.to_owned())]),
        );
        let manifest = json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": config, "size": 1},
            "layers": [],
        });
        let manifest = self.put_blob(serde_json::to_vec(&manifest).expect("json"), HashMap::new());
        let index = json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.index.v1+json",
            "manifests": [
                {
                    "mediaType": "application/vnd.oci.image.manifest.v1+json",
                    "digest": digest(b"amd64 manifest, not pulled"),
                    "size": 1,
                    "platform": {"architecture": "amd64", "os": "linux"},
                },
                {
                    "mediaType": "application/vnd.oci.image.manifest.v1+json",
                    "digest": manifest,
                    "size": 1,
                    "platform": {"architecture": "arm64", "os": "linux", "variant": "v8"},
                },
            ],
        });
        let index = self.put_blob(serde_json::to_vec(&index).expect("json"), HashMap::new());
        self.state().images.push(Image {
            name: IMAGE.to_owned(),
            target: Some(Descriptor {
                media_type: "application/vnd.oci.image.index.v1+json".to_owned(),
                digest: index,
                size: 1,
                annotations: HashMap::new(),
            }),
            ..Image::default()
        });
    }
}

/// Calls the tests do not expect, as `tonic::async_trait` would expand them.
macro_rules! unimplemented_calls {
    ($($name:ident($request:ty) -> $response:ty;)*) => {
        $(
            fn $name<'life0, 'async_trait>(
                &'life0 self,
                _: Request<$request>,
            ) -> Pin<
                Box<
                    dyn std::future::Future<Output = Result<Response<$response>, Status>>
                        + Send
                        + 'async_trait,
                >,
            >
            where
                'life0: 'async_trait,
                Self: 'async_trait,
            {
                Box::pin(async { Err(Status::unimplemented(stringify!($name))) })
            }
        )*
    };
}

type BoxStream<T> = Pin<Box<dyn tokio_stream::Stream<Item = Result<T, Status>> + Send>>;

#[tonic::async_trait]
impl Images for Fake {
    async fn get(
        &self,
        request: Request<GetImageRequest>,
    ) -> Result<Response<GetImageResponse>, Status> {
        let name = request.into_inner().name;
        self.call("images.Get").await;
        let image = self
            .state()
            .images
            .iter()
            .find(|image| image.name == name)
            .cloned()
            .ok_or_else(|| Status::not_found(format!("image {name}: not found")))?;
        Ok(Response::new(GetImageResponse { image: Some(image) }))
    }
    async fn list(
        &self,
        _: Request<ListImagesRequest>,
    ) -> Result<Response<ListImagesResponse>, Status> {
        self.call("images.List").await;
        Ok(Response::new(ListImagesResponse {
            images: self.state().images.clone(),
        }))
    }
    unimplemented_calls! {
        create(CreateImageRequest) -> CreateImageResponse;
        update(UpdateImageRequest) -> UpdateImageResponse;
        delete(DeleteImageRequest) -> ();
    }
}

#[tonic::async_trait]
impl Content for Fake {
    type ListStream = BoxStream<ListContentResponse>;
    type ReadStream = BoxStream<ReadContentResponse>;
    type WriteStream = BoxStream<WriteContentResponse>;

    async fn info(&self, request: Request<InfoRequest>) -> Result<Response<InfoResponse>, Status> {
        let digest = request.into_inner().digest;
        self.call("content.Info").await;
        let state = self.state();
        let blob = state
            .blobs
            .get(&digest)
            .ok_or_else(|| Status::not_found(format!("content digest {digest}: not found")))?;
        Ok(Response::new(InfoResponse {
            info: Some(Info {
                digest: digest.clone(),
                size: i64::try_from(blob.len()).expect("size"),
                labels: state.labels.get(&digest).cloned().unwrap_or_default(),
                ..Info::default()
            }),
        }))
    }
    async fn read(
        &self,
        request: Request<ReadContentRequest>,
    ) -> Result<Response<Self::ReadStream>, Status> {
        let digest = request.into_inner().digest;
        self.call("content.Read").await;
        let data = self
            .state()
            .blobs
            .get(&digest)
            .cloned()
            .ok_or_else(|| Status::not_found(format!("content digest {digest}: not found")))?;
        let chunk = ReadContentResponse { offset: 0, data };
        Ok(Response::new(Box::pin(tokio_stream::iter([Ok(chunk)]))))
    }
    unimplemented_calls! {
        update(UpdateRequest) -> UpdateResponse;
        list(ListContentRequest) -> Self::ListStream;
        delete(DeleteContentRequest) -> ();
        status(StatusRequest) -> StatusResponse;
        list_statuses(ListStatusesRequest) -> ListStatusesResponse;
        abort(AbortRequest) -> ();
        write(Streaming<WriteContentRequest>) -> Self::WriteStream;
    }
}

#[tonic::async_trait]
impl Leases for Fake {
    async fn create(&self, _: Request<CreateRequest>) -> Result<Response<CreateResponse>, Status> {
        self.call("leases.Create").await;
        let id = format!("lease-{}", self.next.fetch_add(1, Ordering::Relaxed));
        Ok(Response::new(CreateResponse {
            lease: Some(Lease {
                id,
                ..Lease::default()
            }),
        }))
    }
    async fn delete(&self, _: Request<DeleteRequest>) -> Result<Response<()>, Status> {
        self.call("leases.Delete").await;
        Ok(Response::new(()))
    }
    unimplemented_calls! {
        list(ListRequest) -> ListResponse;
        add_resource(AddResourceRequest) -> ();
        delete_resource(DeleteResourceRequest) -> ();
        list_resources(ListResourcesRequest) -> ListResourcesResponse;
    }
}

fn mounts(key: &str) -> Vec<Mount> {
    vec![Mount {
        r#type: "overlay".to_owned(),
        source: "overlay".to_owned(),
        options: vec![
            "lowerdir=/fake/1/fs".to_owned(),
            format!("upperdir=/fake/{key}/fs"),
            format!("workdir=/fake/{key}/work"),
        ],
        ..Mount::default()
    }]
}

#[tonic::async_trait]
impl Snapshots for Fake {
    type ListStream = BoxStream<ListSnapshotsResponse>;

    async fn prepare(
        &self,
        request: Request<PrepareSnapshotRequest>,
    ) -> Result<Response<PrepareSnapshotResponse>, Status> {
        let request = request.into_inner();
        self.call("snapshots.Prepare").await;
        assert_eq!(request.parent, CHAIN, "on the image's unpacked layers");
        self.state()
            .snapshots
            .insert(request.key.clone(), request.parent);
        Ok(Response::new(PrepareSnapshotResponse {
            mounts: mounts(&request.key),
        }))
    }
    async fn mounts(
        &self,
        request: Request<MountsRequest>,
    ) -> Result<Response<MountsResponse>, Status> {
        let key = request.into_inner().key;
        self.call("snapshots.Mounts").await;
        if !self.state().snapshots.contains_key(&key) {
            return Err(Status::not_found(format!("snapshot {key} does not exist")));
        }
        Ok(Response::new(MountsResponse {
            mounts: mounts(&key),
        }))
    }
    async fn remove(
        &self,
        request: Request<RemoveSnapshotRequest>,
    ) -> Result<Response<()>, Status> {
        let key = request.into_inner().key;
        self.call("snapshots.Remove").await;
        self.state()
            .snapshots
            .remove(&key)
            .map(|_| Response::new(()))
            .ok_or_else(|| Status::not_found(format!("snapshot {key} does not exist")))
    }
    unimplemented_calls! {
        view(ViewSnapshotRequest) -> ViewSnapshotResponse;
        commit(CommitSnapshotRequest) -> ();
        stat(StatSnapshotRequest) -> StatSnapshotResponse;
        update(UpdateSnapshotRequest) -> UpdateSnapshotResponse;
        list(ListSnapshotsRequest) -> Self::ListStream;
        usage(UsageRequest) -> UsageResponse;
        cleanup(CleanupRequest) -> ();
    }
}

#[tonic::async_trait]
impl Containers for Fake {
    type ListStreamStream = BoxStream<ListContainerMessage>;

    async fn get(
        &self,
        request: Request<GetContainerRequest>,
    ) -> Result<Response<GetContainerResponse>, Status> {
        let id = request.into_inner().id;
        self.call("containers.Get").await;
        let container = self.state().containers.get(&id).cloned();
        container
            .map(|container| {
                Response::new(GetContainerResponse {
                    container: Some(container),
                })
            })
            .ok_or_else(|| Status::not_found(format!("container \"{id}\": not found")))
    }
    async fn list(
        &self,
        _: Request<ListContainersRequest>,
    ) -> Result<Response<ListContainersResponse>, Status> {
        self.call("containers.List").await;
        Ok(Response::new(ListContainersResponse {
            containers: self.state().containers.values().cloned().collect(),
        }))
    }
    async fn create(
        &self,
        request: Request<CreateContainerRequest>,
    ) -> Result<Response<CreateContainerResponse>, Status> {
        let container = request.into_inner().container.expect("a container");
        self.call("containers.Create").await;
        assert_eq!(container.image, IMAGE, "the stored image name");
        assert!(
            self.state().snapshots.contains_key(&container.snapshot_key),
            "the snapshot exists before the container"
        );
        self.state()
            .containers
            .insert(container.id.clone(), container.clone());
        Ok(Response::new(CreateContainerResponse {
            container: Some(container),
        }))
    }
    async fn update(
        &self,
        request: Request<UpdateContainerRequest>,
    ) -> Result<Response<UpdateContainerResponse>, Status> {
        let request = request.into_inner();
        let update = request.container.expect("a container");
        self.call("containers.Update").await;
        let mut state = self.state();
        let container = state
            .containers
            .get_mut(&update.id)
            .ok_or_else(|| Status::not_found("no such container"))?;
        assert_eq!(
            request.update_mask.map(|mask| mask.paths),
            Some(vec!["spec".to_owned()])
        );
        container.spec = update.spec;
        Ok(Response::new(UpdateContainerResponse {
            container: Some(container.clone()),
        }))
    }
    async fn delete(
        &self,
        request: Request<DeleteContainerRequest>,
    ) -> Result<Response<()>, Status> {
        let id = request.into_inner().id;
        self.call("containers.Delete").await;
        self.state()
            .containers
            .remove(&id)
            .map(|_| Response::new(()))
            .ok_or_else(|| Status::not_found(format!("container \"{id}\": not found")))
    }
    unimplemented_calls! {
        list_stream(ListContainersRequest) -> Self::ListStreamStream;
    }
}

#[tonic::async_trait]
impl Tasks for Fake {
    async fn create(
        &self,
        request: Request<CreateTaskRequest>,
    ) -> Result<Response<CreateTaskResponse>, Status> {
        let request = request.into_inner();
        self.call("tasks.Create").await;
        let mut state = self.state();
        if std::mem::take(&mut state.fail_task) {
            return Err(Status::unknown(
                "failed to create shim task: OCI runtime create failed",
            ));
        }
        assert_eq!(
            request.rootfs,
            mounts(&request.container_id),
            "the snapshot's mounts"
        );
        assert!(
            state.stdio.contains_key(&request.stdout),
            "the FIFOs exist before the task"
        );
        let spec: Value = serde_json::from_slice(
            &state.containers[&request.container_id]
                .spec
                .as_ref()
                .expect("spec")
                .value,
        )
        .expect("spec JSON");
        assert_eq!(
            spec["process"]["user"],
            json!({"uid": 0, "gid": 0, "additionalGids": [0, 1, 2]}),
            "the user from the image's /etc/passwd and /etc/group"
        );
        assert!(
            spec["process"]["env"]
                .as_array()
                .expect("env")
                .contains(&json!("HOME=/root"))
        );
        let pid = u32::try_from(self.next.fetch_add(1, Ordering::Relaxed)).expect("pid") + 100;
        let previous = state.tasks.insert(
            request.container_id.clone(),
            Task {
                pid,
                stdout: request.stdout,
                exit: None,
            },
        );
        assert!(previous.is_none(), "the last task was deleted");
        Ok(Response::new(CreateTaskResponse {
            container_id: request.container_id,
            pid,
        }))
    }
    async fn start(
        &self,
        request: Request<StartRequest>,
    ) -> Result<Response<StartResponse>, Status> {
        let id = request.into_inner().container_id;
        self.call("tasks.Start").await;
        let (pid, stream, code) = {
            let mut state = self.state();
            let code = state.containers[&id]
                .labels
                .get(EXIT_LABEL)
                .map_or(0, |code| code.parse().expect("exit code"));
            let task = state.tasks.get(&id).expect("a created task");
            let (pid, stdout) = (task.pid, task.stdout.clone());
            (pid, state.stdio.remove(&stdout).expect("FIFOs"), code)
        };
        // The process: writes one line, closes its output and exits.
        let fake = self.clone();
        tokio::spawn(async move {
            let mut stream = stream;
            let mut chunk = Vec::new();
            encode_chunk(
                STDOUT,
                format!("hello from {}\n", &id[..12]).as_bytes(),
                &mut chunk,
            );
            stream.write_all(&chunk).await.expect("output");
            drop(stream);
            if let Some(task) = fake.state().tasks.get_mut(&id) {
                task.exit = Some(code);
            }
            fake.exited.notify_waiters();
        });
        Ok(Response::new(StartResponse { pid }))
    }
    async fn wait(&self, request: Request<WaitRequest>) -> Result<Response<WaitResponse>, Status> {
        let id = request.into_inner().container_id;
        loop {
            let exited = self.exited.notified();
            let exit = match self.state().tasks.get(&id) {
                None => return Err(Status::not_found("no such task")),
                Some(task) => task.exit,
            };
            if let Some(code) = exit {
                self.call("tasks.Wait").await;
                return Ok(Response::new(WaitResponse {
                    exit_status: code,
                    exited_at: Some(prost_types::Timestamp::from(std::time::SystemTime::now())),
                }));
            }
            exited.await;
        }
    }
    async fn metrics(
        &self,
        _: Request<MetricsRequest>,
    ) -> Result<Response<MetricsResponse>, Status> {
        self.call("tasks.Metrics").await;
        Ok(Response::new(MetricsResponse::default()))
    }
    async fn delete(
        &self,
        request: Request<DeleteTaskRequest>,
    ) -> Result<Response<DeleteResponse>, Status> {
        let id = request.into_inner().container_id;
        self.call("tasks.Delete").await;
        let task = self
            .state()
            .tasks
            .remove(&id)
            .ok_or_else(|| Status::not_found("no such task"))?;
        Ok(Response::new(DeleteResponse {
            id,
            pid: task.pid,
            exit_status: task.exit.unwrap_or_default(),
            exited_at: None,
        }))
    }
    async fn list(
        &self,
        _: Request<ListTasksRequest>,
    ) -> Result<Response<ListTasksResponse>, Status> {
        self.call("tasks.List").await;
        let tasks = self
            .state()
            .tasks
            .iter()
            .map(|(id, task)| Process {
                container_id: id.clone(),
                pid: task.pid,
                status: if task.exit.is_some() {
                    TaskStatus::Stopped
                } else {
                    TaskStatus::Running
                } as i32,
                exit_status: task.exit.unwrap_or_default(),
                ..Process::default()
            })
            .collect();
        Ok(Response::new(ListTasksResponse { tasks }))
    }
    unimplemented_calls! {
        get(GetRequest) -> GetResponse;
        pause(PauseTaskRequest) -> ();
        resume(ResumeTaskRequest) -> ();
        delete_process(DeleteProcessRequest) -> DeleteResponse;
        kill(KillRequest) -> ();
        exec(ExecProcessRequest) -> ();
        resize_pty(ResizePtyRequest) -> ();
        close_io(CloseIoRequest) -> ();
        list_pids(ListPidsRequest) -> ListPidsResponse;
        checkpoint(CheckpointTaskRequest) -> CheckpointTaskResponse;
        update(UpdateTaskRequest) -> ();
    }
}

/// The guest: the image's `/etc/passwd` and `/etc/group`, FIFOs per process.
#[derive(Clone)]
struct FakeGuest(Fake);

impl Guest for FakeGuest {
    async fn read_rootfs_files(
        &self,
        mounts: Vec<Mount>,
        paths: Vec<String>,
    ) -> Result<Vec<Option<Vec<u8>>>, String> {
        self.0.call("guest.ReadRootfsFiles").await;
        assert_eq!(mounts.len(), 1);
        assert_eq!(paths, ["/etc/passwd", "/etc/group"]);
        if std::mem::take(&mut self.0.state().fail_read) {
            return Err("cannot mount the root file system".to_owned());
        }
        Ok(vec![
            Some(b"root:x:0:0:root:/root:/bin/sh\n".to_vec()),
            Some(b"root:x:0:root\nbin:x:1:root\ndaemon:x:2:root\n".to_vec()),
        ])
    }

    async fn connect_stdio(&self) -> Result<UnixStream, String> {
        self.0.call("guest.Stdio").await;
        let (host, mut guest) = UnixStream::pair().map_err(|error| error.to_string())?;
        let path = format!("/fifo/{}", self.0.next.fetch_add(1, Ordering::Relaxed));
        let fake = self.0.clone();
        tokio::spawn(async move {
            let mut header = [0; HEADER_LEN];
            if guest.read_exact(&mut header).await.is_err() {
                return;
            }
            let mut payload = vec![0; u32::from_be_bytes(header) as usize];
            guest.read_exact(&mut payload).await.expect("StdioOpen");
            let open = StdioOpen::decode(payload.as_slice()).expect("StdioOpen");
            assert!(!open.stdin && !open.terminal);
            let ready = StdioReady {
                stdout: format!("{path}/stdout"),
                stderr: format!("{path}/stderr"),
                ..StdioReady::default()
            };
            guest
                .write_all(&encode_frame(&ready).expect("frame"))
                .await
                .expect("StdioReady");
            fake.state().stdio.insert(ready.stdout, guest);
        });
        Ok(host)
    }

    fn copy_up(
        &self,
        _: Vec<Mount>,
        _: String,
        _: String,
    ) -> impl std::future::Future<Output = Result<bool, String>> + Send {
        std::future::ready(Err("no volumes here".to_owned()))
    }

    async fn make_workdir(&self, _: Vec<Mount>, _: String) -> Result<Workdir, String> {
        self.0.call("guest.MakeWorkdir").await;
        Ok(Workdir::Exists)
    }
}

/// The guest's networking: sandboxes in memory.
#[derive(Clone)]
struct FakeNet(Fake, Arc<Mutex<HashMap<String, SandboxSpec>>>);

impl FakeNet {
    fn sandboxes(&self) -> usize {
        self.1.lock().expect("lock").len()
    }
}

impl NetworkDriver for FakeNet {
    fn paths(&self, id: &str) -> Option<SandboxPaths> {
        Some(SandboxPaths {
            netns: format!("/run/hafen/netns/{id}"),
            hostname: format!("/run/hafen/containers/{id}/hostname"),
            hosts: format!("/run/hafen/containers/{id}/hosts"),
            resolv_conf: format!("/run/hafen/containers/{id}/resolv.conf"),
        })
    }

    async fn uplink(&self) -> Result<Uplink, NetworkError> {
        self.0.call("guest.GetInfo").await;
        Ok(Uplink::default())
    }

    async fn configure_networks(&self, _: Vec<BridgeSpec>) -> Result<(), NetworkError> {
        self.0.call("guest.ConfigureNetworks").await;
        Ok(())
    }

    async fn configure_sandbox(&self, sandbox: SandboxSpec) -> Result<(), NetworkError> {
        self.0.call("guest.ConfigureSandbox").await;
        if std::mem::take(&mut self.0.state().fail_sandbox) {
            return Err(NetworkError("the kernel says no".to_owned()));
        }
        self.1
            .lock()
            .expect("lock")
            .insert(sandbox.id.clone(), sandbox);
        Ok(())
    }

    async fn remove_sandbox(&self, id: &str) -> Result<(), NetworkError> {
        self.0.call("guest.RemoveSandbox").await;
        self.1.lock().expect("lock").remove(id);
        Ok(())
    }

    fn publish(
        &self,
        _: &str,
        _: Ipv4Addr,
        _: Vec<PortRequest>,
    ) -> impl std::future::Future<Output = Result<Vec<PortBinding>, NetworkError>> + Send {
        std::future::ready(Err(NetworkError("no published ports here".to_owned())))
    }

    fn unpublish(
        &self,
        _: &str,
    ) -> impl std::future::Future<Output = Result<(), NetworkError>> + Send {
        std::future::ready(Ok(()))
    }
}

struct Running;

impl Engine for Running {
    fn system(&self) -> SystemState {
        SystemState {
            vm_state: "running".to_owned(),
            ..SystemState::default()
        }
    }
}

type TestApi = Api<Running, ContainerdRuntime<FakeGuest>, hafen_api_docker::NoImageStore, FakeNet>;

struct Setup {
    fake: Fake,
    net: FakeNet,
    api: Arc<TestApi>,
    socket: std::path::PathBuf,
    dir: std::path::PathBuf,
}

impl Drop for Setup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.socket);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn setup(name: &str, delay: Duration) -> Setup {
    let fake = Fake {
        delay,
        ..Fake::default()
    };
    fake.add_image();
    let socket = std::env::temp_dir().join(format!("hafen-run-{name}-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket).expect("bind");
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(ImagesServer::new(fake.clone()))
            .add_service(ContentServer::new(fake.clone()))
            .add_service(LeasesServer::new(fake.clone()))
            .add_service(SnapshotsServer::new(fake.clone()))
            .add_service(ContainersServer::new(fake.clone()))
            .add_service(TasksServer::new(fake.clone()))
            .serve_with_incoming(UnixListenerStream::new(listener)),
    );
    let path = socket.clone();
    let containerd = Containerd::lazy(move || UnixStream::connect(path.clone()));
    let dir = std::env::temp_dir().join(format!("hafen-run-{name}-{}", std::process::id()));
    let net = FakeNet(fake.clone(), Arc::default());
    let api = Arc::new(
        Api::with_network(
            hafen_core::host::Host::detect(),
            Running,
            ContainerdRuntime::new(containerd, FakeGuest(fake.clone())),
            net.clone(),
        )
        .with_containers_dir(dir.clone()),
    );
    Setup {
        fake,
        net,
        api,
        socket,
        dir,
    }
}

async fn call(api: &TestApi, request: ApiRequest) -> (StatusCode, Value) {
    let response = api.handle(request).await;
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("infallible")
        .to_bytes();
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or_else(|_| json!(String::from_utf8_lossy(&bytes)))
    };
    (status, body)
}

async fn create(api: &TestApi, body: Value) -> String {
    let (status, body) = call(
        api,
        ApiRequest::new(Method::POST, "/containers/create").json(&body),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["Id"].as_str().expect("ID").to_owned()
}

async fn start(api: &TestApi, id: &str) -> (StatusCode, Value) {
    call(
        api,
        ApiRequest::new(Method::POST, &format!("/containers/{id}/start")),
    )
    .await
}

async fn wait(api: &TestApi, id: &str) -> Value {
    let (status, body) = call(
        api,
        ApiRequest::new(
            Method::POST,
            &format!("/containers/{id}/wait?condition=not-running"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

async fn remove(api: &TestApi, id: &str) {
    let (status, body) = call(
        api,
        ApiRequest::new(Method::DELETE, &format!("/containers/{id}?force=1")),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
}

async fn inspect(api: &TestApi, id: &str) -> Value {
    let (status, body) = call(
        api,
        ApiRequest::new(Method::GET, &format!("/containers/{id}/json")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

fn run_body(exit: u32) -> Value {
    json!({"Image": "alpine", "Cmd": ["true"], "Labels": {EXIT_LABEL: exit.to_string()}})
}

/// Whether the last calls named `a` and `b` ran at the same time.
fn overlapped(calls: &[Call], a: &str, b: &str) -> bool {
    let find = |name: &str| {
        calls
            .iter()
            .rev()
            .find(|call| call.name == name)
            .unwrap_or_else(|| panic!("no call {name} in {calls:?}"))
            .clone()
    };
    let (a, b) = (find(a), find(b));
    a.began < b.ended && b.began < a.ended
}

#[tokio::test]
async fn run_makes_each_call_once() {
    let setup = setup("calls", Duration::ZERO);
    let api = &setup.api;
    // Containers created before need nothing from the runtime: warm the connection.
    let warm = create(api, run_body(0)).await;
    remove(api, &warm).await;
    setup.fake.clear();

    let id = create(api, run_body(3)).await;
    assert_eq!(
        setup.fake.names(),
        [
            // The image: its name, index, manifest and config, once.
            "images.Get",
            "content.Read",
            "content.Read",
            "content.Read",
            // Its unpacked layers, then the container's snapshot and record under a lease.
            "content.Info",
            "leases.Create",
            "snapshots.Prepare",
            "containers.Create",
            "leases.Delete",
        ]
    );
    setup.fake.clear();

    let (status, body) = start(api, &id).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let exit = wait(api, &id).await;
    assert_eq!(exit["StatusCode"], 3);
    let mut names = setup.fake.names();
    names.sort();
    let mut expected = [
        "guest.GetInfo",
        "guest.ConfigureNetworks",
        "guest.ConfigureSandbox",
        "snapshots.Mounts",
        "guest.ReadRootfsFiles",
        "containers.Get",
        "containers.Update",
        "snapshots.Mounts",
        "guest.Stdio",
        "tasks.Create",
        "tasks.Start",
        "tasks.Wait",
        "tasks.Metrics",
        "tasks.Delete",
        "guest.RemoveSandbox",
    ];
    expected.sort_unstable();
    assert_eq!(names, expected);

    let state = inspect(api, &id).await["State"].clone();
    assert_eq!(state["Status"], "exited");
    assert_eq!(state["ExitCode"], 3);
    let (status, logs) = call(
        api,
        ApiRequest::new(Method::GET, &format!("/containers/{id}/logs?stdout=1")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        logs.to_string()
            .contains(&format!("hello from {}", &id[..12])),
        "{logs}"
    );
    assert_eq!(setup.net.sandboxes(), 0, "the sandbox is gone");

    setup.fake.clear();
    remove(api, &id).await;
    let mut names = setup.fake.names();
    names.sort();
    assert_eq!(names, ["containers.Delete", "snapshots.Remove"]);
    assert!(setup.fake.state().containers.is_empty());
    assert!(setup.fake.state().snapshots.is_empty());
}

#[tokio::test]
async fn independent_steps_overlap() {
    // Long enough that two calls in a row cannot be mistaken for overlapping ones.
    let setup = setup("overlap", Duration::from_millis(40));
    let api = &setup.api;
    let id = create(api, run_body(0)).await;
    setup.fake.clear();
    let (status, body) = start(api, &id).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(wait(api, &id).await["StatusCode"], 0);
    let calls = setup.fake.calls();
    // Start: the sandbox while the user is read, the FIFOs while the spec is updated.
    let find = |name: &str| {
        calls
            .iter()
            .find(|call| call.name == name)
            .unwrap_or_else(|| panic!("no call {name}"))
    };
    let (network_began, network_ended) = (
        find("guest.GetInfo").began,
        find("guest.ConfigureSandbox").ended,
    );
    let user = find("guest.ReadRootfsFiles");
    assert!(
        user.began < network_ended && network_began < user.ended,
        "the user is read while the sandbox is set up"
    );
    assert!(overlapped(&calls, "guest.Stdio", "containers.Get"));
    // But the task only once all of them are done.
    let create = calls
        .iter()
        .find(|call| call.name == "tasks.Create")
        .expect("tasks.Create");
    for call in calls.iter().filter(|call| call.began < create.began) {
        assert!(
            call.ended <= create.began,
            "{} ended before the task",
            call.name
        );
    }
    // Exit: the task's deletion with the sandbox's removal.
    assert!(overlapped(&calls, "tasks.Delete", "guest.RemoveSandbox"));
    setup.fake.clear();
    remove(api, &id).await;
    assert!(overlapped(
        &setup.fake.calls(),
        "containers.Delete",
        "snapshots.Remove"
    ));
}

#[tokio::test]
async fn failed_starts_clean_up() {
    let setup = setup("failures", Duration::ZERO);
    let api = &setup.api;

    // The sandbox fails: no task, no FIFOs left open, the network error is reported.
    let id = create(api, run_body(0)).await;
    setup.fake.state().fail_sandbox = true;
    let (status, body) = start(api, &id).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert!(body.to_string().contains("the kernel says no"), "{body}");
    assert!(setup.fake.state().tasks.is_empty());
    assert_eq!(setup.net.sandboxes(), 0);
    let state = inspect(api, &id).await["State"].clone();
    assert_eq!(state["Status"], "created");
    assert_eq!(state["ExitCode"], 128);

    // The sandbox and the user both fail: the sandbox's error wins, as in Moby.
    setup.fake.state().fail_sandbox = true;
    setup.fake.state().fail_read = true;
    let (_, body) = start(api, &id).await;
    assert!(body.to_string().contains("the kernel says no"), "{body}");

    // Only the user fails: its error, and the sandbox is removed again.
    setup.fake.state().fail_read = true;
    let (status, body) = start(api, &id).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert!(
        body.to_string()
            .contains("cannot read the container's users"),
        "{body}"
    );
    assert_eq!(setup.net.sandboxes(), 0);
    assert!(setup.fake.state().tasks.is_empty());

    // The task cannot be created: the FIFOs and the sandbox go.
    setup.fake.state().fail_task = true;
    let (status, body) = start(api, &id).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert!(
        body.to_string().contains("OCI runtime create failed"),
        "{body}"
    );
    assert_eq!(setup.net.sandboxes(), 0);
    assert_eq!(setup.fake.open_fifos(), 0, "no FIFOs left");

    // Then it starts, and again after its exit (as `docker start` and restart policies do).
    for run in 0..2 {
        let (status, body) = start(api, &id).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "run {run}: {body}");
        assert_eq!(wait(api, &id).await["StatusCode"], 0);
    }
    let state = inspect(api, &id).await["State"].clone();
    assert_eq!(state["Status"], "exited");
    assert_eq!(state["Error"], "");
    remove(api, &id).await;
    assert!(setup.fake.state().containers.is_empty());
}

#[tokio::test]
async fn parallel_runs_keep_their_exits() {
    let setup = setup("parallel", Duration::from_millis(1));
    let api = &setup.api;
    let runs = (0..12_u32).map(|n| {
        let api = Arc::clone(api);
        tokio::spawn(async move {
            let id = create(&api, run_body(n)).await;
            let (status, body) = start(&api, &id).await;
            assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
            let exit = wait(&api, &id).await;
            remove(&api, &id).await;
            (n, exit["StatusCode"].as_u64().expect("code"))
        })
    });
    for run in runs.collect::<Vec<_>>() {
        let (n, code) = run.await.expect("run");
        assert_eq!(code, u64::from(n));
    }
    let state = setup.fake.state();
    assert!(state.containers.is_empty() && state.snapshots.is_empty() && state.tasks.is_empty());
    drop(state);
    assert_eq!(setup.fake.open_fifos(), 0);
    assert_eq!(setup.net.sandboxes(), 0);
}

/// `docker run --rm` through the API: `AutoRemove`, waited for with `condition=removed`.
#[tokio::test]
async fn auto_remove_ends_the_wait() {
    let setup = setup("rm", Duration::ZERO);
    let api = &setup.api;
    let mut body = run_body(7);
    body["HostConfig"] = json!({"AutoRemove": true});
    let id = create(api, body).await;
    let waiter = {
        let api = Arc::clone(api);
        let id = id.clone();
        tokio::spawn(async move {
            call(
                &api,
                ApiRequest::new(
                    Method::POST,
                    &format!("/containers/{id}/wait?condition=removed"),
                ),
            )
            .await
        })
    };
    tokio::task::yield_now().await;
    let (status, body) = start(api, &id).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, exit) = waiter.await.expect("wait");
    assert_eq!(status, StatusCode::OK);
    assert_eq!(exit["StatusCode"], 7);
    let state = setup.fake.state();
    assert!(state.containers.is_empty() && state.snapshots.is_empty() && state.tasks.is_empty());
}

/// The time of each step when every call takes `DELAY`, against the calls it made: their
/// number and how many of them lay on the critical path. A model of the round trips, printed
/// for `bench/start-latency.md`; not a measurement of Hafen.
#[tokio::test]
async fn critical_path_with_slow_calls() {
    const DELAY: Duration = Duration::from_millis(10);
    let setup = setup("critical", DELAY);
    let api = &setup.api;
    let warm = create(api, run_body(0)).await;
    remove(api, &warm).await;
    setup.fake.clear();

    let mut marks = vec![("begin", Instant::now())];
    let id = create(api, run_body(0)).await;
    marks.push(("create", Instant::now()));
    let (status, _) = start(api, &id).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    marks.push(("start", Instant::now()));
    wait(api, &id).await;
    marks.push(("wait", Instant::now()));
    remove(api, &id).await;
    marks.push(("rm", Instant::now()));

    let calls = setup.fake.calls();
    let in_calls = |d: Duration| d.as_secs_f64() / DELAY.as_secs_f64();
    let mut report = format!("critical path, every call {DELAY:?}:");
    for pair in marks.windows(2) {
        let ((_, from), (step, to)) = (pair[0], pair[1]);
        let made = calls
            .iter()
            .filter(|call| call.began >= from && call.ended <= to)
            .count();
        let _ = write!(
            report,
            " {step} {made} calls in {:.1} call times;",
            in_calls(to - from)
        );
    }
    let run = marks[3].1 - marks[0].1;
    let _ = write!(
        report,
        " run (create to wait) {:.1} call times",
        in_calls(run)
    );
    println!("{report}");
    assert_eq!(calls.len(), 9 + 15 + 2, "{calls:?}");
}

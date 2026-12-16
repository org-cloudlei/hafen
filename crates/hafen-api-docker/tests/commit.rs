//! `docker commit` on [`ContainerdImages`] against a fake containerd that records every call:
//! the pause around the diff (and none for a paused or stopped container or `pause=false`), the
//! layer, snapshot, config, manifest and image record it writes, and the cleanup and resume
//! when a step fails. The real services run in `tests/containerd/commits.rs` (VM, Mac only).

use std::collections::HashMap;
use std::fmt::Write as _;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};

use hafen_api_docker::ImageStore as _;
use hafen_api_docker::containerd::images::ContainerdImages;
use hafen_api_docker::images::CommitRequest;
use hafen_api_docker::images::commit::{EMPTY_LAYER, PARENT_LABEL};
use hafen_api_docker::images::import::changes::ContainerConfig;
use hafen_api_docker::images::{ImageError, Reference};
use hafen_containerd::Containerd;
use hafen_containerd::services::content::v1::content_server::{Content, ContentServer};
use hafen_containerd::services::content::v1::{
    AbortRequest, DeleteContentRequest, Info, InfoRequest, InfoResponse, ListContentRequest,
    ListContentResponse, ListStatusesRequest, ListStatusesResponse, ReadContentRequest,
    ReadContentResponse, StatusRequest, StatusResponse, UpdateRequest, UpdateResponse, WriteAction,
    WriteContentRequest, WriteContentResponse,
};
use hafen_containerd::services::diff::v1::diff_server::{Diff, DiffServer};
use hafen_containerd::services::diff::v1::{
    ApplyRequest, ApplyResponse, DiffRequest, DiffResponse,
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
    CleanupRequest, CommitSnapshotRequest, Info as SnapshotInfo, Kind, ListSnapshotsRequest,
    ListSnapshotsResponse, MountsRequest, MountsResponse, PrepareSnapshotRequest,
    PrepareSnapshotResponse, RemoveSnapshotRequest, StatSnapshotRequest, StatSnapshotResponse,
    UpdateSnapshotRequest, UpdateSnapshotResponse, UsageRequest, UsageResponse,
    ViewSnapshotRequest, ViewSnapshotResponse,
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
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;
use tokio_stream::wrappers::{ReceiverStream, UnixListenerStream};
use tonic::{Request, Response, Status, Streaming};

const CONTAINER: &str = "c0ffee00c0ffee00c0ffee00c0ffee00c0ffee00c0ffee00c0ffee00c0ffee00";
const PARENT_CHAIN: &str =
    "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const DIFF_ID: &str = "sha256:dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
const LAYER: &[u8] = b"gzip of the container's changes";
const SNAPSHOTTER_LABEL: &str = "containerd.io/gc.ref.snapshot.overlayfs";

fn digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .fold("sha256:".to_owned(), |mut id, b| {
            let _ = write!(id, "{b:02x}");
            id
        })
}

/// What the fake containerd has and what it was asked.
#[derive(Default)]
struct State {
    blobs: HashMap<String, Vec<u8>>,
    labels: HashMap<String, HashMap<String, String>>,
    images: Vec<Image>,
    /// Snapshots by key: parent, kind.
    snapshots: HashMap<String, (String, Kind)>,
    task: Option<TaskStatus>,
    /// Calls in order (`pause`, `view <parent>`, `diff`, `remove <key>`, ...).
    calls: Vec<String>,
    leases: Vec<String>,
    /// The diff's uncompressed digest.
    diff_id: String,
    fail_diff: bool,
    fail_apply: bool,
}

#[derive(Clone, Default)]
struct Fake(Arc<Mutex<State>>);

impl Fake {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn log(&self, call: impl Into<String>) {
        self.state().calls.push(call.into());
    }

    fn calls(&self) -> Vec<String> {
        self.state().calls.clone()
    }

    fn put_blob(&self, bytes: Vec<u8>, labels: HashMap<String, String>) -> String {
        let digest = digest(&bytes);
        let mut state = self.state();
        state.blobs.insert(digest.clone(), bytes);
        state
            .labels
            .entry(digest.clone())
            .or_default()
            .extend(labels);
        digest
    }

    fn json(&self, digest: &str) -> Value {
        serde_json::from_slice(&self.state().blobs[digest]).expect("JSON blob")
    }

    fn content_labels(&self, digest: &str) -> HashMap<String, String> {
        self.state().labels.get(digest).cloned().unwrap_or_default()
    }
}

/// Calls the tests do not expect, as `tonic::async_trait` would expand them (the attribute
/// does not see into macros).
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
impl Tasks for Fake {
    async fn get(&self, request: Request<GetRequest>) -> Result<Response<GetResponse>, Status> {
        let id = request.into_inner().container_id;
        let status = self
            .state()
            .task
            .ok_or_else(|| Status::not_found("no task"))?;
        Ok(Response::new(GetResponse {
            process: Some(Process {
                container_id: id,
                status: status as i32,
                ..Process::default()
            }),
        }))
    }
    async fn pause(&self, _: Request<PauseTaskRequest>) -> Result<Response<()>, Status> {
        self.log("pause");
        self.state().task = Some(TaskStatus::Paused);
        Ok(Response::new(()))
    }
    async fn resume(&self, _: Request<ResumeTaskRequest>) -> Result<Response<()>, Status> {
        self.log("resume");
        self.state().task = Some(TaskStatus::Running);
        Ok(Response::new(()))
    }
    unimplemented_calls! {
        create(CreateTaskRequest) -> CreateTaskResponse;
        start(StartRequest) -> StartResponse;
        delete(DeleteTaskRequest) -> DeleteResponse;
        delete_process(DeleteProcessRequest) -> DeleteResponse;
        list(ListTasksRequest) -> ListTasksResponse;
        kill(KillRequest) -> ();
        exec(ExecProcessRequest) -> ();
        resize_pty(ResizePtyRequest) -> ();
        close_io(CloseIoRequest) -> ();
        list_pids(ListPidsRequest) -> ListPidsResponse;
        checkpoint(CheckpointTaskRequest) -> CheckpointTaskResponse;
        update(UpdateTaskRequest) -> ();
        metrics(MetricsRequest) -> MetricsResponse;
        wait(WaitRequest) -> WaitResponse;
    }
}

fn mounts(key: &str) -> Vec<Mount> {
    vec![Mount {
        r#type: "bind".to_owned(),
        source: format!("/fake/{key}"),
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
        self.log(format!("prepare {}", request.parent));
        self.state()
            .snapshots
            .insert(request.key.clone(), (request.parent, Kind::Active));
        Ok(Response::new(PrepareSnapshotResponse {
            mounts: mounts(&request.key),
        }))
    }
    async fn view(
        &self,
        request: Request<ViewSnapshotRequest>,
    ) -> Result<Response<ViewSnapshotResponse>, Status> {
        let request = request.into_inner();
        self.log(format!("view {}", request.parent));
        self.state()
            .snapshots
            .insert(request.key.clone(), (request.parent, Kind::View));
        Ok(Response::new(ViewSnapshotResponse {
            mounts: mounts(&request.key),
        }))
    }
    async fn mounts(
        &self,
        request: Request<MountsRequest>,
    ) -> Result<Response<MountsResponse>, Status> {
        let key = request.into_inner().key;
        self.log(format!("mounts {key}"));
        Ok(Response::new(MountsResponse {
            mounts: mounts(&key),
        }))
    }
    async fn commit(
        &self,
        request: Request<CommitSnapshotRequest>,
    ) -> Result<Response<()>, Status> {
        let request = request.into_inner();
        self.log(format!("commit {}", request.name));
        let mut state = self.state();
        let (parent, _) = state
            .snapshots
            .remove(&request.key)
            .ok_or_else(|| Status::not_found("no such snapshot"))?;
        state
            .snapshots
            .insert(request.name, (parent, Kind::Committed));
        Ok(Response::new(()))
    }
    async fn remove(
        &self,
        request: Request<RemoveSnapshotRequest>,
    ) -> Result<Response<()>, Status> {
        let key = request.into_inner().key;
        self.state().snapshots.remove(&key);
        self.log("remove");
        Ok(Response::new(()))
    }
    async fn stat(
        &self,
        request: Request<StatSnapshotRequest>,
    ) -> Result<Response<StatSnapshotResponse>, Status> {
        let key = request.into_inner().key;
        let (parent, kind) = self
            .state()
            .snapshots
            .get(&key)
            .cloned()
            .ok_or_else(|| Status::not_found(format!("snapshot {key} does not exist")))?;
        Ok(Response::new(StatSnapshotResponse {
            info: Some(SnapshotInfo {
                name: key,
                parent,
                kind: kind as i32,
                ..SnapshotInfo::default()
            }),
        }))
    }
    unimplemented_calls! {
        update(UpdateSnapshotRequest) -> UpdateSnapshotResponse;
        list(ListSnapshotsRequest) -> Self::ListStream;
        usage(UsageRequest) -> UsageResponse;
        cleanup(CleanupRequest) -> ();
    }
}

#[tonic::async_trait]
impl Diff for Fake {
    async fn diff(&self, request: Request<DiffRequest>) -> Result<Response<DiffResponse>, Status> {
        let request = request.into_inner();
        assert_eq!(request.left.len(), 1, "one mount of the parent's view");
        assert_eq!(request.right, mounts(CONTAINER), "the container's mounts");
        self.log("diff");
        if self.state().fail_diff {
            return Err(Status::internal("walk failed"));
        }
        let diff_id = self.state().diff_id.clone();
        let digest = self.put_blob(
            LAYER.to_vec(),
            HashMap::from([("containerd.io/uncompressed".to_owned(), diff_id)]),
        );
        Ok(Response::new(DiffResponse {
            diff: Some(Descriptor {
                media_type: request.media_type,
                digest,
                size: i64::try_from(LAYER.len()).expect("size"),
                annotations: HashMap::new(),
            }),
        }))
    }
    async fn apply(
        &self,
        request: Request<ApplyRequest>,
    ) -> Result<Response<ApplyResponse>, Status> {
        let request = request.into_inner();
        self.log("apply");
        assert_eq!(
            request.diff.map(|d| d.digest),
            Some(digest(LAYER)),
            "applies the new layer"
        );
        if self.state().fail_apply {
            return Err(Status::internal("no space left on device"));
        }
        Ok(Response::new(ApplyResponse {
            applied: Some(Descriptor {
                digest: DIFF_ID.to_owned(),
                ..Descriptor::default()
            }),
        }))
    }
}

#[tonic::async_trait]
impl Content for Fake {
    type ListStream = BoxStream<ListContentResponse>;
    type ReadStream = BoxStream<ReadContentResponse>;
    type WriteStream = BoxStream<WriteContentResponse>;

    async fn info(&self, request: Request<InfoRequest>) -> Result<Response<InfoResponse>, Status> {
        let digest = request.into_inner().digest;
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
        let data = self
            .state()
            .blobs
            .get(&digest)
            .cloned()
            .ok_or_else(|| Status::not_found(format!("content digest {digest}: not found")))?;
        let chunk = ReadContentResponse { offset: 0, data };
        Ok(Response::new(Box::pin(tokio_stream::iter([Ok(chunk)]))))
    }
    async fn write(
        &self,
        request: Request<Streaming<WriteContentRequest>>,
    ) -> Result<Response<Self::WriteStream>, Status> {
        let mut inbound = request.into_inner();
        let (sender, receiver) = mpsc::channel(16);
        let fake = self.clone();
        tokio::spawn(async move {
            let mut data = Vec::new();
            while let Ok(Some(message)) = inbound.message().await {
                let action = message.action;
                if action == WriteAction::Write as i32 {
                    data.extend_from_slice(&message.data);
                }
                if action == WriteAction::Commit as i32 {
                    fake.put_blob(data.clone(), message.labels);
                }
                let response = WriteContentResponse {
                    action,
                    offset: i64::try_from(data.len()).expect("size"),
                    total: i64::try_from(data.len()).expect("size"),
                    digest: digest(&data),
                    ..WriteContentResponse::default()
                };
                if sender.send(Ok(response)).await.is_err() {
                    return;
                }
            }
        });
        Ok(Response::new(Box::pin(ReceiverStream::new(receiver))))
    }
    unimplemented_calls! {
        update(UpdateRequest) -> UpdateResponse;
        list(ListContentRequest) -> Self::ListStream;
        delete(DeleteContentRequest) -> ();
        status(StatusRequest) -> StatusResponse;
        list_statuses(ListStatusesRequest) -> ListStatusesResponse;
        abort(AbortRequest) -> ();
    }
}

#[tonic::async_trait]
impl Images for Fake {
    async fn get(
        &self,
        request: Request<GetImageRequest>,
    ) -> Result<Response<GetImageResponse>, Status> {
        let name = request.into_inner().name;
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
        Ok(Response::new(ListImagesResponse {
            images: self.state().images.clone(),
        }))
    }
    async fn create(
        &self,
        request: Request<CreateImageRequest>,
    ) -> Result<Response<CreateImageResponse>, Status> {
        let image = request.into_inner().image.expect("an image");
        self.log(format!("image {}", image.name));
        self.state().images.push(image.clone());
        Ok(Response::new(CreateImageResponse { image: Some(image) }))
    }
    unimplemented_calls! {
        update(UpdateImageRequest) -> UpdateImageResponse;
        delete(DeleteImageRequest) -> ();
    }
}

#[tonic::async_trait]
impl Leases for Fake {
    async fn create(&self, _: Request<CreateRequest>) -> Result<Response<CreateResponse>, Status> {
        let mut state = self.state();
        let id = format!("lease-{}", state.calls.len());
        state.leases.push(id.clone());
        drop(state);
        Ok(Response::new(CreateResponse {
            lease: Some(Lease {
                id,
                ..Lease::default()
            }),
        }))
    }
    async fn delete(&self, request: Request<DeleteRequest>) -> Result<Response<()>, Status> {
        let id = request.into_inner().id;
        self.state().leases.retain(|lease| *lease != id);
        Ok(Response::new(()))
    }
    unimplemented_calls! {
        list(ListRequest) -> ListResponse;
        add_resource(AddResourceRequest) -> ();
        delete_resource(DeleteResourceRequest) -> ();
        list_resources(ListResourcesRequest) -> ListResourcesResponse;
    }
}

struct Setup {
    fake: Fake,
    images: ContainerdImages,
    parent: String,
    parent_layer: Value,
    socket: std::path::PathBuf,
}

impl Drop for Setup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.socket);
    }
}

/// A busybox-like parent image (one layer) and a container snapshot on it.
fn setup(name: &str, task: Option<TaskStatus>) -> Setup {
    let fake = Fake::default();
    let parent_config = json!({
        "architecture": "arm64",
        "variant": "v8",
        "os": "linux",
        "config": {"Cmd": ["sh"]},
        "rootfs": {"type": "layers", "diff_ids": [PARENT_CHAIN]},
        "history": [{"created": "2024-01-01T00:00:00Z", "created_by": "BusyBox"}],
    });
    let config = fake.put_blob(
        serde_json::to_vec(&parent_config).expect("json"),
        HashMap::from([(SNAPSHOTTER_LABEL.to_owned(), PARENT_CHAIN.to_owned())]),
    );
    let parent_layer = json!({
        "mediaType": "application/vnd.docker.image.rootfs.diff.tar.gzip",
        "digest": digest(b"busybox layer"),
        "size": 13,
    });
    let manifest = json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": config, "size": 1},
        "layers": [parent_layer],
    });
    let manifest = fake.put_blob(serde_json::to_vec(&manifest).expect("json"), HashMap::new());
    {
        let mut state = fake.state();
        state.images.push(Image {
            name: "docker.io/library/busybox:latest".to_owned(),
            target: Some(Descriptor {
                media_type: "application/vnd.oci.image.manifest.v1+json".to_owned(),
                digest: manifest.clone(),
                size: 1,
                annotations: HashMap::new(),
            }),
            ..Image::default()
        });
        state.snapshots.insert(
            CONTAINER.to_owned(),
            (PARENT_CHAIN.to_owned(), Kind::Active),
        );
        state.task = task;
        DIFF_ID.clone_into(&mut state.diff_id);
    }

    let socket =
        std::env::temp_dir().join(format!("hafen-commit-{name}-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket).expect("bind");
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(TasksServer::new(fake.clone()))
            .add_service(SnapshotsServer::new(fake.clone()))
            .add_service(DiffServer::new(fake.clone()))
            .add_service(ContentServer::new(fake.clone()))
            .add_service(ImagesServer::new(fake.clone()))
            .add_service(LeasesServer::new(fake.clone()))
            .serve_with_incoming(UnixListenerStream::new(listener)),
    );
    let path = socket.clone();
    let containerd = Containerd::lazy(move || UnixStream::connect(path.clone()));
    Setup {
        images: ContainerdImages::new(containerd, Vec::new()),
        fake,
        parent: manifest,
        parent_layer,
        socket,
    }
}

fn request(setup: &Setup, pause: bool, reference: Option<&str>) -> CommitRequest {
    CommitRequest {
        container: CONTAINER.to_owned(),
        image: setup.parent.clone(),
        reference: reference.map(|r| Reference::parse(r).expect("reference")),
        pause,
        author: "me".to_owned(),
        comment: "snapshot".to_owned(),
        created_by: "sh".to_owned(),
        config: ContainerConfig {
            cmd: vec!["sh".to_owned()],
            ..ContainerConfig::default()
        },
    }
}

fn chain(parent: &str, diff_id: &str) -> String {
    digest(format!("{parent} {diff_id}").as_bytes())
}

#[tokio::test]
async fn commits_a_running_container_paused() {
    let setup = setup("running", Some(TaskStatus::Running));
    let id = setup
        .images
        .commit(request(&setup, true, Some("snap:1")))
        .await
        .expect("committed");
    let fake = &setup.fake;
    let new_chain = chain(PARENT_CHAIN, DIFF_ID);
    let calls = fake.calls();
    assert_eq!(
        calls,
        [
            "pause".to_owned(),
            format!("mounts {CONTAINER}"),
            format!("view {PARENT_CHAIN}"),
            "diff".to_owned(),
            "remove".to_owned(),
            format!("prepare {PARENT_CHAIN}"),
            "apply".to_owned(),
            format!("commit {new_chain}"),
            "image docker.io/library/snap:1".to_owned(),
            "resume".to_owned(),
        ]
    );
    let state = fake.state();
    assert!(state.leases.is_empty(), "the lease is deleted");
    assert_eq!(state.task, Some(TaskStatus::Running));
    // Only the container's snapshot, the parent's chain and the new one are left.
    assert!(
        state
            .snapshots
            .keys()
            .all(|key| key == CONTAINER || key == &new_chain),
        "{:?}",
        state.snapshots
    );
    let image = state.images.last().cloned().expect("the image");
    drop(state);
    assert_eq!(image.labels[PARENT_LABEL], setup.parent);
    assert_eq!(
        image.target.as_ref().map(|t| t.digest.as_str()),
        Some(id.as_str())
    );

    let manifest = fake.json(&id);
    assert_eq!(
        manifest["layers"],
        json!([
            setup.parent_layer,
            {"mediaType": "application/vnd.oci.image.layer.v1.tar+gzip", "digest": digest(LAYER), "size": LAYER.len()},
        ])
    );
    let labels = fake.content_labels(&id);
    let config_digest = manifest["config"]["digest"]
        .as_str()
        .expect("config")
        .to_owned();
    assert_eq!(labels["containerd.io/gc.ref.content.config"], config_digest);
    assert_eq!(
        labels["containerd.io/gc.ref.content.l.0"],
        setup.parent_layer["digest"]
    );
    assert_eq!(labels["containerd.io/gc.ref.content.l.1"], digest(LAYER));
    assert_eq!(
        fake.content_labels(&config_digest)[SNAPSHOTTER_LABEL],
        new_chain
    );
    let config = fake.json(&config_digest);
    assert_eq!(config["rootfs"]["diff_ids"], json!([PARENT_CHAIN, DIFF_ID]));
    assert_eq!(config["history"][1]["comment"], "snapshot");
    assert_eq!(config["history"][1]["author"], "me");
    assert_eq!(config["author"], "me");
    assert!(config.get("variant").is_none());
    assert_eq!(config["config"], json!({"Cmd": ["sh"]}));
}

#[tokio::test]
async fn paused_stopped_and_unpaused_commits_do_not_pause() {
    for (name, task, pause) in [
        ("paused", Some(TaskStatus::Paused), true),
        ("stopped", None, true),
        ("exited", Some(TaskStatus::Stopped), true),
        ("nopause", Some(TaskStatus::Running), false),
    ] {
        let setup = setup(name, task);
        setup
            .images
            .commit(request(&setup, pause, None))
            .await
            .expect("committed");
        let calls = setup.fake.calls();
        assert!(
            !calls.iter().any(|c| c == "pause" || c == "resume"),
            "{name}: {calls:?}"
        );
        // A paused container stays paused.
        assert_eq!(setup.fake.state().task, task, "{name}");
        // Without a name the image is dangling.
        let image = setup.fake.state().images.last().cloned().expect("image");
        assert!(
            image.name.starts_with("moby-dangling@sha256:"),
            "{name}: {}",
            image.name
        );
    }
}

#[tokio::test]
async fn an_unchanged_container_adds_no_layer() {
    let setup = setup("empty", None);
    setup.fake.state().diff_id = EMPTY_LAYER.to_owned();
    let id = setup
        .images
        .commit(request(&setup, true, None))
        .await
        .expect("committed");
    let calls = setup.fake.calls();
    assert!(
        !calls
            .iter()
            .any(|c| c == "apply" || c.starts_with("prepare")),
        "{calls:?}"
    );
    let manifest = setup.fake.json(&id);
    assert_eq!(manifest["layers"], json!([setup.parent_layer]));
    let config_digest = manifest["config"]["digest"]
        .as_str()
        .expect("config")
        .to_owned();
    assert_eq!(
        setup.fake.content_labels(&config_digest)[SNAPSHOTTER_LABEL],
        PARENT_CHAIN
    );
    let config = setup.fake.json(&config_digest);
    assert_eq!(config["rootfs"]["diff_ids"], json!([PARENT_CHAIN]));
    assert_eq!(config["history"][1]["empty_layer"], true);
}

#[tokio::test]
async fn failures_resume_the_container_and_clean_up() {
    // The diff fails: the views go, the container runs again, nothing is named.
    let setup = setup("faildiff", Some(TaskStatus::Running));
    setup.fake.state().fail_diff = true;
    let error = setup
        .images
        .commit(request(&setup, true, Some("snap:1")))
        .await
        .expect_err("the diff fails");
    assert!(
        matches!(&error, ImageError::Internal(m) if m.contains("failed to export layer")),
        "{error}"
    );
    let calls = setup.fake.calls();
    assert_eq!(calls.first().map(String::as_str), Some("pause"));
    assert_eq!(calls.last().map(String::as_str), Some("resume"));
    assert!(calls.contains(&"remove".to_owned()), "{calls:?}");
    {
        let state = setup.fake.state();
        assert_eq!(state.leases.len(), 0, "{:?}", state.leases);
        assert_eq!(state.images.len(), 1, "only the parent");
        assert_eq!(state.task, Some(TaskStatus::Running));
        assert_eq!(
            state.snapshots.len(),
            1,
            "only the container's: {:?}",
            state.snapshots
        );
    }

    // Applying the layer fails: the unfinished snapshot is removed as well.
    let setup = setup_failing_apply();
    let error = setup
        .images
        .commit(request(&setup, true, None))
        .await
        .expect_err("the apply fails");
    assert!(
        error.to_string().contains("failed to apply diff"),
        "{error}"
    );
    let calls = setup.fake.calls();
    assert_eq!(calls.last().map(String::as_str), Some("resume"));
    {
        let state = setup.fake.state();
        assert_eq!(state.leases.len(), 0, "{:?}", state.leases);
        assert_eq!(
            state.snapshots.len(),
            1,
            "only the container's: {:?}",
            state.snapshots
        );
        assert_eq!(state.images.len(), 1, "only the parent");
    }

    // The container's snapshot is gone (e.g. a new data disk): a clear error, no pause left.
    let setup = setup_without_snapshot();
    let error = setup
        .images
        .commit(request(&setup, true, None))
        .await
        .expect_err("no snapshot");
    assert!(
        error.to_string().contains("is missing in the runtime"),
        "{error}"
    );
    assert_eq!(setup.fake.state().task, Some(TaskStatus::Running));

    // The parent image is gone.
    let setup = setup_without_parent();
    let error = setup
        .images
        .commit(request(&setup, true, None))
        .await
        .expect_err("no parent");
    assert_eq!(error, ImageError::no_such_image(&setup.parent));
    assert_eq!(setup.fake.state().task, Some(TaskStatus::Running));
}

fn setup_failing_apply() -> Setup {
    let setup = setup("failapply", Some(TaskStatus::Running));
    setup.fake.state().fail_apply = true;
    setup
}

fn setup_without_snapshot() -> Setup {
    let setup = setup("nosnapshot", Some(TaskStatus::Running));
    setup.fake.state().snapshots.clear();
    setup
}

fn setup_without_parent() -> Setup {
    let setup = setup("noparent", Some(TaskStatus::Running));
    setup.fake.state().images.clear();
    setup
}

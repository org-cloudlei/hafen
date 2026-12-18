//! The image endpoints on containerd in a real VM: boots the rootfs with the NAT network, then
//! drives [`Api::handle`] with [`ContainerdImages`]: `docker load` of the self-test image,
//! list (with unpacked sizes and Moby's filters), inspect (by name and id prefix, with
//! manifests and by platform), `docker save` by digest, id, tag, repository and platform,
//! `docker save` → `rmi` → `load` round trip, tag, the `rmi` conflicts (several names, a
//! container using it), removal by repository digest and removal; `docker load` of a partially
//! saved index with attestations and its broken variants ([`partial_index`], #122); then
//! `docker pull --all-tags` from a registry this test serves on the host (Basic auth, paginated
//! tag list, over the guest's `REGISTRY_PORT` relay and containerd), and `docker login` to it and
//! to a second one that sends clients to a token server of its own (credentials go to the token
//! server only); then `docker pull` and `docker pull --all-tags` from Docker Hub and a
//! `docker login` there with wrong credentials (skipped with `HAFEN_TEST_NO_PULL=1`, e.g.
//! offline). A successful Docker Hub login is checked only with a test account given in
//! `HAFEN_TEST_HUB_USERNAME` and `HAFEN_TEST_HUB_TOKEN` (an access token; never printed).
//!
//! Opt-in: needs a kernel, the rootfs with its self-test image and the virtualization
//! entitlement, so it is `#[ignore]`d. Run it with `cargo xtask vm-test` (after
//! `cargo xtask rootfs`), which sets `HAFEN_TEST_KERNEL`, `HAFEN_TEST_ROOTFS` and
//! `HAFEN_TEST_IMAGE` and signs the test binary.

#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

#[path = "support/partial_index.rs"]
mod partial_index;

use std::collections::HashMap;
use std::convert::Infallible;
use std::env;
use std::fmt::Write as _;
use std::io;
use std::net::IpAddr;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hafen_api_docker::containerd::images::ContainerdImages;
use hafen_api_docker::containerd::{ContainerdRuntime, Guest};
use hafen_api_docker::registry::{self, Connection, Dialer, Target};
use hafen_api_docker::{Api, ApiRequest, Engine, SystemState, Upload};
use hafen_containerd::Containerd;
use hafen_guest_api::client::{AttemptError, ControlClient, RetryPolicy};
use hafen_guest_api::v1::ShutdownAction;
use hafen_guest_api::{CONTAINERD_PORT, CONTROL_PORT, REGISTRY_PORT};
use hafen_vmm::vz::{VzHypervisor, VzVm};
use hafen_vmm::{
    BootConfig, ConsoleOutput, GuestRoot, Hypervisor, KernelCmdline, Network, StopReason,
    VirtualMachine, VmConfig, VmState, VmmError,
};
use http_body_util::{BodyExt as _, Full};
use hyper::body::Bytes;
use hyper::{Method, StatusCode};
use serde_json::{Value, json};
use tokio::sync::mpsc;

const BOOT_TIMEOUT: Duration = Duration::from_secs(30);
const CONTAINERD_TIMEOUT: Duration = Duration::from_secs(15);
const STOP_TIMEOUT: Duration = Duration::from_secs(30);
const NETWORK_TIMEOUT: Duration = Duration::from_secs(20);
/// Name of the image in the self-test tar (`io.containerd.image.name`).
const IMAGE: &str = "hafen.test/selftest:1";

fn env_path(name: &str) -> PathBuf {
    let Some(path) = env::var_os(name) else {
        panic!("{name} is not set; run this test via `cargo xtask vm-test`")
    };
    PathBuf::from(path)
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

/// Containers here never start, so nothing reads their root file systems.
struct NoFiles;

impl Guest for NoFiles {
    fn read_rootfs_files(
        &self,
        _mounts: Vec<hafen_containerd::types::Mount>,
        _paths: Vec<String>,
    ) -> impl std::future::Future<Output = Result<Vec<Option<Vec<u8>>>, String>> + Send {
        std::future::ready(Err("not needed by the image test".to_owned()))
    }

    fn connect_stdio(
        &self,
    ) -> impl std::future::Future<Output = Result<tokio::net::UnixStream, String>> + Send {
        std::future::ready(Err("not needed by the image test".to_owned()))
    }

    fn copy_up(
        &self,
        _mounts: Vec<hafen_containerd::types::Mount>,
        _path: String,
        _target: String,
    ) -> impl std::future::Future<Output = Result<bool, String>> + Send {
        std::future::ready(Err("not needed by the image test".to_owned()))
    }

    fn make_workdir(
        &self,
        _mounts: Vec<hafen_containerd::types::Mount>,
        _path: String,
    ) -> impl std::future::Future<Output = Result<hafen_api_docker::containerd::Workdir, String>> + Send
    {
        std::future::ready(Err("not needed by the image test".to_owned()))
    }
}

type TestApi = Api<Running, ContainerdRuntime<NoFiles>, ContainerdImages>;

/// A containerd connection through the VM's vsock, as `hafend` dials it.
fn containerd(vm: Arc<VzVm>) -> Containerd {
    Containerd::lazy(move || {
        let vm = Arc::clone(&vm);
        async move {
            let stream = tokio::task::spawn_blocking(move || vm.connect_vsock(CONTAINERD_PORT))
                .await
                .map_err(io::Error::other)?
                .map_err(io::Error::other)?;
            let socket = std::os::unix::net::UnixStream::from(OwnedFd::from(stream));
            socket.set_nonblocking(true)?;
            tokio::net::UnixStream::from_std(socket)
        }
    })
}

/// The production boot from the rootfs with the NAT network, the console in `console`.
fn vm_config(console: &std::path::Path) -> VmConfig {
    let mut boot = BootConfig::new(env_path("HAFEN_TEST_KERNEL"));
    boot.cmdline = KernelCmdline::guest_defaults();
    let mut config = VmConfig {
        memory_mib: 1024,
        console: ConsoleOutput::File(console.to_owned()),
        network: Network::Nat { mac: None },
        ..VmConfig::new(boot)
    };
    GuestRoot::Erofs(env_path("HAFEN_TEST_ROOTFS")).apply(&mut config);
    config
}

/// Status and body; a streamed body comes back as text.
async fn call_text(api: &TestApi, request: ApiRequest) -> (StatusCode, String) {
    let response = api.handle(request).await;
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("infallible")
        .to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

async fn call(api: &TestApi, method: Method, target: &str) -> (StatusCode, Value) {
    let (status, text) = call_text(api, ApiRequest::new(method, target)).await;
    let body = if text.is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&text).unwrap_or_else(|_| panic!("JSON: {text}"))
    };
    (status, body)
}

/// `POST /images/load` with `tar`, sent in chunks as the server reads a request body.
async fn load(api: &TestApi, tar: Vec<u8>) -> (StatusCode, String) {
    let (sender, receiver) = mpsc::channel(4);
    tokio::spawn(async move {
        for chunk in tar.chunks(64 << 10) {
            if sender
                .send(Ok(Bytes::copy_from_slice(chunk)))
                .await
                .is_err()
            {
                return;
            }
        }
    });
    let mut request = ApiRequest::new(Method::POST, "/v1.51/images/load?quiet=1");
    request.content_type = Some("application/x-tar".to_owned());
    request.upload = Some(Upload::new(receiver));
    call_text(api, request).await
}

/// The local record is stored by tag alone. Both forms of digest pin must work offline.
async fn pinned_images(api: &TestApi, id: &str) {
    for reference in [format!("hafen.test/selftest@{id}"), format!("{IMAGE}@{id}")] {
        let (status, body) = call(api, Method::GET, &format!("/images/{reference}/json")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["Id"], id);
    }
    let (status, _) = call(
        api,
        Method::GET,
        &format!("/images/hafen.test/unrelated@{id}/json"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, body) = call(
        api,
        Method::POST,
        &format!("/images/{IMAGE}@{id}/tag?repo=local/pinned&tag=test"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, copy) = call(api, Method::GET, "/images/local/pinned:test/json").await;
    assert_eq!(status, StatusCode::OK, "{copy}");
    assert_eq!(copy["Id"], id);
    let (status, _) = call(api, Method::DELETE, "/images/local/pinned:test").await;
    assert_eq!(status, StatusCode::OK);
}

/// `GET /images/json?filters=…` as `docker images` sends it.
fn filtered(filters: &Value) -> String {
    let mut target = String::from("/v1.51/images/json?filters=");
    for byte in filters.to_string().bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
            target.push(char::from(byte));
        } else {
            let _ = write!(target, "%{byte:02X}");
        }
    }
    target
}

/// `docker images REPO`, `-q` with tags, patterns and the other filters, with the image under
/// two repositories (`hafen.test/selftest:1`, `me/copy:v1`).
async fn list_filters(api: &TestApi, id: &str) {
    let list = |filters: Value| async move {
        let (status, list) = call(api, Method::GET, &filtered(&filters)).await;
        assert_eq!(status, StatusCode::OK, "{filters}: {list}");
        list
    };
    let all = list(json!({})).await;
    assert_eq!(all[0]["RepoTags"], json!([IMAGE, "me/copy:v1"]), "{all}");
    for (pattern, tags) in [
        ("me/copy", json!(["me/copy:v1"])),
        ("me/copy:v1", json!(["me/copy:v1"])),
        ("hafen.test/selftest", json!([IMAGE])),
        ("*/*", json!([IMAGE, "me/copy:v1"])),
        ("hafen.test/*:1", json!([IMAGE])),
    ] {
        let found = list(json!({"reference": [pattern]})).await;
        assert_eq!(
            found.as_array().map(Vec::len),
            Some(1),
            "{pattern}: {found}"
        );
        assert_eq!(found[0]["Id"], id, "{pattern}");
        assert_eq!(found[0]["RepoTags"], tags, "{pattern}");
    }
    let both = list(json!({"reference": ["me/copy:v1", "hafen.test/selftest:1"]})).await;
    assert_eq!(both[0]["RepoTags"], json!([IMAGE, "me/copy:v1"]), "{both}");
    for none in [
        json!({"reference": ["me/copy:v2"]}),
        json!({"reference": ["copy"]}),
        json!({"dangling": ["true"]}),
        json!({"label": ["hafen.no-such-label"]}),
        json!({"until": ["1970-01-02T00:00:00Z"]}),
    ] {
        assert_eq!(list(none.clone()).await, json!([]), "{none}");
    }
    // The self-test OCI config deliberately has no creation time. Moby's setupFilters
    // ignores such a bound. The import exercise checks strict bounds with a dated image.
    for filter in ["before", "since"] {
        assert_eq!(list(json!({(filter): [IMAGE]})).await, all, "{filter}");
    }
    assert_eq!(list(json!({"dangling": ["false"]})).await[0]["Id"], id);
    let (status, body) = call(api, Method::GET, &filtered(&json!({"FOO": ["1"]}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["message"], "invalid filter 'FOO'");
    let (status, body) = call(
        api,
        Method::GET,
        &filtered(&json!({"since": ["no/such:image"]})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

/// `docker rmi REPO@DIGEST` of a repository that is one of several names of the image only
/// removes that repository's names.
async fn remove_by_digest(api: &TestApi, id: &str) {
    let (status, body) = call(
        api,
        Method::POST,
        &format!("/images/{IMAGE}/tag?repo=me/pinned&tag=v1"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = call(api, Method::DELETE, &format!("/images/me/pinned@{id}")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!([{"Untagged": "me/pinned:v1"}]));
    let (status, body) = call(api, Method::GET, &format!("/images/{IMAGE}/json")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = call(api, Method::DELETE, &format!("/images/me/pinned@{id}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = call(api, Method::DELETE, "/images/%20").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["message"], "image name cannot be blank");
}

/// `docker image inspect` with `manifests` and `--platform`.
async fn inspect_options(api: &TestApi, id: &str) {
    let (status, inspect) = call(
        api,
        Method::GET,
        &format!("/v1.51/images/{IMAGE}/json?manifests=1"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{inspect}");
    let manifests = inspect["Manifests"].as_array().expect("Manifests");
    assert!(
        manifests
            .iter()
            .any(|m| m["Kind"] == "image" && m["Available"] == true),
        "{inspect}"
    );
    let arm64 = "platform=%7B%22os%22%3A%22linux%22%2C%22architecture%22%3A%22arm64%22%7D";
    let (status, native) = call(
        api,
        Method::GET,
        &format!("/v1.51/images/{IMAGE}/json?{arm64}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{native}");
    assert_eq!(native["Architecture"], "arm64");
    assert!(native["Descriptor"]["digest"].is_string(), "{native}");
    let (status, old) = call(api, Method::GET, &format!("/v1.47/images/{IMAGE}/json")).await;
    assert_eq!(status, StatusCode::OK, "{old}");
    assert!(old.get("Descriptor").is_none(), "{old}");
    assert_eq!(old["Id"], id);
    let windows = "platform=%7B%22os%22%3A%22windows%22%2C%22architecture%22%3A%22amd64%22%7D";
    let (status, body) = call(
        api,
        Method::GET,
        &format!("/v1.51/images/{IMAGE}/json?{windows}"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert!(
        body["message"]
            .as_str()
            .is_some_and(|m| m.contains("does not provide the specified platform (windows/amd64)")),
        "{body}"
    );
    let (status, body) = call(
        api,
        Method::GET,
        &format!("/v1.51/images/{IMAGE}/json?manifests=1&{arm64}"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

/// `docker history`: newest first, the id and tags on the newest entry only.
async fn history(api: &TestApi, id: &str) {
    let (status, body) = call(api, Method::GET, &format!("/v1.51/images/{IMAGE}/history")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let items = body.as_array().expect("history");
    assert_eq!(items.len(), 2, "{body}");
    assert_eq!(items[0]["Id"], id, "{body}");
    assert_eq!(items[0]["Tags"], json!([IMAGE]), "{body}");
    assert_eq!(items[0]["CreatedBy"], "CMD /bin/sh", "{body}");
    assert_eq!(items[0]["Size"], 0, "{body}");
    assert_eq!(items[1]["Id"], "<missing>", "{body}");
    assert!(items[1]["Tags"].is_null(), "{body}");
    assert_eq!(items[1]["CreatedBy"], "ADD rootfs.tar /", "{body}");
    assert!(items[1]["Size"].as_i64() > Some(0), "{body}");
    let (status, body) = call(api, Method::GET, "/v1.51/images/no-such-image/history").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

/// Load, list, inspect, tag and every `rmi` case, on the self-test image.
async fn local_images(api: &TestApi, tar: Vec<u8>) {
    let loaded = Instant::now();
    let (status, output) = load(api, tar).await;
    assert_eq!(status, StatusCode::OK, "{output}");
    assert!(
        output.contains(&format!("Loaded image: {IMAGE}")),
        "{output}"
    );
    eprintln!("loaded {IMAGE} in {:?}", loaded.elapsed());

    let (status, list) = call(api, Method::GET, "/images/json?manifests=1").await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let images = list.as_array().expect("array");
    assert_eq!(images.len(), 1, "{list}");
    assert_eq!(images[0]["RepoTags"], json!([IMAGE]));
    let id = images[0]["Id"].as_str().expect("Id").to_owned();
    assert!(id.starts_with("sha256:"), "{id}");
    // Listed: content plus unpacked size, as Docker's containerd image store reports it.
    let size = images[0]["Size"].as_i64().expect("Size");
    let manifest = &images[0]["Manifests"][0];
    let unpacked = manifest["ImageData"]["Size"]["Unpacked"]
        .as_i64()
        .expect("Unpacked");
    let content = manifest["Size"]["Content"].as_i64().expect("Content");
    assert!(unpacked > 0, "not unpacked: {list}");
    assert_eq!(size, content + unpacked, "{list}");
    assert_eq!(manifest["Size"]["Total"], size, "{list}");

    let (status, inspect) = call(api, Method::GET, &format!("/images/{IMAGE}/json")).await;
    assert_eq!(status, StatusCode::OK, "{inspect}");
    assert_eq!(inspect["Id"], id.as_str());
    assert_eq!(inspect["Os"], "linux");
    assert_eq!(inspect["Architecture"], "arm64");
    assert!(
        inspect["Size"].as_i64().expect("Size") >= content,
        "{inspect}"
    );
    let layers = inspect["RootFS"]["Layers"].as_array().expect("layers");
    assert_ne!(layers.len(), 0, "{inspect}");
    assert_eq!(inspect["Descriptor"]["digest"], id.as_str(), "{inspect}");
    assert!(inspect.get("Manifests").is_none(), "{inspect}");

    inspect_options(api, &id).await;
    history(api, &id).await;
    pinned_images(api, &id).await;
    save_selections(api, &id).await;
    save_round_trip(api, &id).await;

    // A second name; the image is then found by an id prefix with both names.
    let (status, body) = call(
        api,
        Method::POST,
        &format!("/images/{IMAGE}/tag?repo=me/copy&tag=v1"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let short = &id["sha256:".len().."sha256:".len() + 12];
    let (status, inspect) = call(api, Method::GET, &format!("/images/{short}/json")).await;
    assert_eq!(status, StatusCode::OK, "{inspect}");
    assert_eq!(
        inspect["RepoTags"],
        json!(["hafen.test/selftest:1", "me/copy:v1"])
    );
    let (status, body) = call(api, Method::DELETE, &format!("/images/{short}")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    list_filters(api, &id).await;
    remove_by_digest(api, &id).await;

    // A container keeps the image's last name from being removed, but not another one.
    let (status, body) = call_text(
        api,
        ApiRequest::new(Method::POST, "/containers/create?name=user")
            .json(&json!({"Image": "me/copy:v1", "Cmd": ["true"]})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = call(api, Method::DELETE, "/images/me/copy:v1").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!([{"Untagged": "me/copy:v1"}]));
    let (status, body) = call(api, Method::DELETE, &format!("/images/{IMAGE}")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        body["message"]
            .as_str()
            .is_some_and(|m| m.contains("container")),
        "{body}"
    );
    let (status, _) = call(api, Method::DELETE, "/containers/user").await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, body) = call(api, Method::DELETE, &format!("/images/{IMAGE}")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body[0], json!({"Untagged": IMAGE}));
    assert_eq!(
        body.as_array().expect("array").last(),
        Some(&json!({"Deleted": id}))
    );

    let (_, list) = call(api, Method::GET, "/images/json").await;
    assert_eq!(list, json!([]));
    let (status, body) = call(api, Method::GET, &format!("/images/{IMAGE}/json")).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["message"], format!("No such image: {IMAGE}"));
}

/// The entry names and the `manifest.json` of a tar (ustar, as the server writes it).
fn tar_entries(tar: &[u8]) -> (Vec<String>, Value) {
    let mut names = Vec::new();
    let mut manifest = Value::Null;
    let mut at = 0;
    while at + 512 <= tar.len() && tar[at..at + 512].iter().any(|&b| b != 0) {
        let header = &tar[at..at + 512];
        let name = String::from_utf8_lossy(&header[..100])
            .trim_end_matches('\0')
            .to_owned();
        let size = usize::from_str_radix(&String::from_utf8_lossy(&header[124..135]), 8)
            .expect("octal size");
        let contents = &tar[at + 512..at + 512 + size];
        if name == "manifest.json" {
            manifest = serde_json::from_slice(contents).expect("manifest.json");
        }
        names.push(name);
        at += 512 + size.div_ceil(512) * 512;
    }
    (names, manifest)
}

/// `GET target`: the status and the whole body (a tar, or an error as JSON).
async fn save(api: &TestApi, target: &str) -> (StatusCode, Vec<u8>) {
    let response = api.handle(ApiRequest::new(Method::GET, target)).await;
    let status = response.status();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("complete archive")
        .to_bytes()
        .to_vec();
    (status, body)
}

/// The `index.json` of a saved archive.
fn saved_index(tar: &[u8]) -> Value {
    let files = tar_files(tar);
    serde_json::from_slice(files.get("index.json").expect("index.json")).expect("index.json")
}

/// How names select images, as Moby's `TestSaveOCI` and `TestSavePlatform` check it: a
/// digested reference and an id save the image without a name ([`save_repository`],
/// [`save_platform`] for the rest).
async fn save_selections(api: &TestApi, id: &str) {
    let (status, inspect) = call(api, Method::GET, &format!("/images/{IMAGE}/json")).await;
    assert_eq!(status, StatusCode::OK, "{inspect}");
    let digested = inspect["RepoDigests"][0]
        .as_str()
        .expect("a repository digest")
        .to_owned();
    for name in [digested.as_str(), id] {
        let (status, tar) = save(api, &format!("/v1.51/images/get?names={name}")).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "{name}: {}",
            String::from_utf8_lossy(&tar)
        );
        let index = saved_index(&tar);
        let manifests = index["manifests"].as_array().expect("manifests");
        assert_eq!(manifests.len(), 1, "{name}: {index}");
        assert_eq!(manifests[0]["digest"], id, "{name}: {index}");
        assert!(manifests[0].get("annotations").is_none(), "{name}: {index}");
        let (_, manifest) = tar_entries(&tar);
        assert_eq!(manifest[0]["RepoTags"], Value::Null, "{name}: {manifest}");
    }

    save_repository(api).await;
    save_platform(api).await;
}

/// The repository's name saves every tag, a tag only itself.
async fn save_repository(api: &TestApi) {
    let (status, body) = call(
        api,
        Method::POST,
        &format!("/images/{IMAGE}/tag?repo=hafen.test/selftest&tag=2"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, tar) = save(api, "/v1.51/images/get?names=hafen.test/selftest").await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&tar));
    let index = saved_index(&tar);
    let mut tags: Vec<&str> = index["manifests"]
        .as_array()
        .expect("manifests")
        .iter()
        .map(|m| {
            m["annotations"]["org.opencontainers.image.ref.name"]
                .as_str()
                .expect("tag")
        })
        .collect();
    tags.sort_unstable();
    assert_eq!(tags, ["1", "2"], "{index}");
    let (_, manifest) = tar_entries(&tar);
    assert_eq!(
        manifest[0]["RepoTags"],
        json!(["hafen.test/selftest:1", "hafen.test/selftest:2"]),
        "{manifest}"
    );
    let (status, tar) = save(api, &format!("/v1.51/images/{IMAGE}/get")).await;
    assert_eq!(status, StatusCode::OK);
    let index = saved_index(&tar);
    assert_eq!(
        index["manifests"][0]["annotations"],
        json!({
            "io.containerd.image.name": "hafen.test/selftest:1",
            "org.opencontainers.image.ref.name": "1",
        }),
        "{index}"
    );
    assert_eq!(
        index["manifests"].as_array().map(Vec::len),
        Some(1),
        "{index}"
    );
    let (status, body) = call(api, Method::DELETE, "/images/hafen.test/selftest:2").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = save(api, "/v1.51/images/get?names=hafen.test/no-such-repository").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// One platform saves that platform's manifest; a missing one is a 404, two are a 400.
async fn save_platform(api: &TestApi) {
    // Platforms are JSON, URL-encoded as the Go client sends them.
    let arm64 = "%7B%22architecture%22%3A%22arm64%22%2C%22os%22%3A%22linux%22%7D";
    let amd64 = "%7B%22architecture%22%3A%22amd64%22%2C%22os%22%3A%22linux%22%7D";
    let (status, tar) = save(
        api,
        &format!("/v1.51/images/get?names={IMAGE}&platform={arm64}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&tar));
    let index = saved_index(&tar);
    let media_type = index["manifests"][0]["mediaType"].as_str().expect("type");
    assert!(
        !media_type.contains("index") && !media_type.contains("list"),
        "the platform's manifest, not the index: {index}"
    );
    let (names, manifest) = tar_entries(&tar);
    assert_eq!(manifest[0]["RepoTags"], json!([IMAGE]), "{manifest}");
    for layer in manifest[0]["Layers"].as_array().expect("layers") {
        assert!(names.contains(&layer.as_str().expect("path").to_owned()));
    }
    let (status, body) = save(
        api,
        &format!("/v1.51/images/get?names={IMAGE}&platform={amd64}"),
    )
    .await;
    let body = String::from_utf8_lossy(&body);
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert!(
        body.contains("does not provide the specified platform (linux/amd64)"),
        "{body}"
    );
    let (status, body) = save(
        api,
        &format!("/v1.51/images/get?names={IMAGE}&platform={amd64}&platform={arm64}"),
    )
    .await;
    let body = String::from_utf8_lossy(&body);
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body.contains("multiple platform parameters not supported"),
        "{body}"
    );
}

/// `docker save` → `docker rmi` → `docker load` gives back the same image.
async fn save_round_trip(api: &TestApi, id: &str) {
    // To the nanosecond: the other save tests run just before.
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("after the epoch");
    let since = format!("{}.{:09}", since.as_secs(), since.subsec_nanos());
    let saved = Instant::now();
    let response = api
        .handle(ApiRequest::new(
            Method::GET,
            &format!("/v1.51/images/{IMAGE}/get"),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .map(hyper::http::HeaderValue::as_bytes),
        Some(&b"application/x-tar"[..])
    );
    let tar = response
        .into_body()
        .collect()
        .await
        .expect("complete archive")
        .to_bytes()
        .to_vec();
    eprintln!("saved {} bytes in {:?}", tar.len(), saved.elapsed());
    let (names, manifest) = tar_entries(&tar);
    assert!(names.contains(&"index.json".to_owned()), "{names:?}");
    assert!(names.contains(&"oci-layout".to_owned()), "{names:?}");
    assert_eq!(manifest[0]["RepoTags"], json!([IMAGE]), "{manifest}");
    for layer in manifest[0]["Layers"].as_array().expect("layers") {
        assert!(
            names.contains(&layer.as_str().expect("path").to_owned()),
            "{layer} missing in {names:?}"
        );
    }

    let (status, body) = call(api, Method::GET, "/images/get?names=hafen-no-such-image").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    let (status, body) = call(api, Method::DELETE, &format!("/images/{IMAGE}")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, output) = load(api, tar).await;
    assert_eq!(status, StatusCode::OK, "{output}");
    assert!(
        output.contains(&format!("Loaded image: {IMAGE}")),
        "{output}"
    );
    let (status, inspect) = call(api, Method::GET, &format!("/images/{IMAGE}/json")).await;
    assert_eq!(status, StatusCode::OK, "{inspect}");
    assert_eq!(inspect["Id"], id, "the round trip keeps the image id");

    // TestEventsImageLoad: `save` and `load` name the image by its ID, as Moby does.
    let until = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("after the epoch")
        .as_secs()
        + 1;
    // filters={"type":["image"],"event":["save","load"]}
    let target = format!(
        "/v1.51/events?since={since}&until={until}&filters=%7B%22type%22%3A%5B%22image%22%5D%2C\
         %22event%22%3A%5B%22save%22%2C%22load%22%5D%7D"
    );
    let (status, events) = call_text(api, ApiRequest::new(Method::GET, &target)).await;
    assert_eq!(status, StatusCode::OK, "{events}");
    let events: Vec<(String, String, String)> = events
        .lines()
        .map(|line| {
            let event: Value = serde_json::from_str(line).expect("JSON event");
            (
                event["Action"].as_str().expect("Action").to_owned(),
                event["Actor"]["ID"].as_str().expect("ID").to_owned(),
                event["Actor"]["Attributes"]["name"]
                    .as_str()
                    .expect("name")
                    .to_owned(),
            )
        })
        .collect();
    assert_eq!(
        events,
        [
            ("save".to_owned(), id.to_owned(), id.to_owned()),
            ("load".to_owned(), id.to_owned(), id.to_owned()),
        ]
    );
}

/// `docker login` to Docker Hub with wrong credentials is refused with Docker's message.
async fn login_refused(api: &TestApi) {
    let request = ApiRequest::new(Method::POST, "/v1.51/auth").json(&json!({
        "username": "hafen-test-no-such-user",
        "password": test_secret(),
        "serveraddress": "https://index.docker.io/v1/",
    }));
    let (status, body) = call_text(api, request).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert!(
        body.contains("unauthorized: incorrect username or password"),
        "{body}"
    );
}

/// `docker pull` from Docker Hub: progress, the up-to-date check and an unknown repository.
async fn pull(api: &TestApi) {
    let pulled = Instant::now();
    let target = "/v1.51/images/create?fromImage=hello-world&tag=latest";
    let (status, output) = call_text(api, ApiRequest::new(Method::POST, target)).await;
    assert_eq!(status, StatusCode::OK, "{output}");
    assert!(
        output.contains("Status: Downloaded newer image for hello-world:latest"),
        "{output}"
    );
    assert!(output.contains("Pull complete"), "{output}");
    eprintln!("pulled hello-world in {:?}", pulled.elapsed());
    let (status, output) = call_text(api, ApiRequest::new(Method::POST, target)).await;
    assert_eq!(status, StatusCode::OK, "{output}");
    assert!(
        output.contains("Status: Image is up to date for hello-world:latest"),
        "{output}"
    );
    let (status, body) = call(api, Method::GET, "/images/hello-world/json").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["Architecture"], "arm64");

    // A pull keeps Docker Hub's original multi-platform index but only the guest's
    // platform. A save/load round trip must keep the ID despite the absent variants.
    let (status, tar) = save(api, "/v1.51/images/hello-world:latest/get").await;
    assert_eq!(status, StatusCode::OK);
    let id = &body["Id"];
    assert_eq!(&saved_index(&tar)["manifests"][0]["digest"], id);
    let (status, deleted) = call(api, Method::DELETE, "/images/hello-world:latest").await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    let (status, output) = load(api, tar).await;
    assert_eq!(status, StatusCode::OK, "{output}");
    assert!(
        output.contains("Loaded image: hello-world:latest"),
        "{output}"
    );
    let (status, loaded) = call(api, Method::GET, "/images/hello-world/json").await;
    assert_eq!(status, StatusCode::OK, "{loaded}");
    assert_eq!(&loaded["Id"], id);

    let (status, output) = call_text(
        api,
        ApiRequest::new(
            Method::POST,
            "/images/create?fromImage=hafen-no-such-image&tag=latest",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{output}");
    assert!(output.contains("pull access denied"), "{output}");
}

/// Registry connections through the VM's `REGISTRY_PORT`, as `hafend` dials them.
struct VsockDialer(Arc<VzVm>);

impl Dialer for VsockDialer {
    fn dial(
        &self,
        target: Target,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Connection, String>> + Send + '_>>
    {
        let vm = Arc::clone(&self.0);
        Box::pin(async move {
            let stream = tokio::task::spawn_blocking(move || vm.connect_vsock(REGISTRY_PORT))
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())?;
            let socket = std::os::unix::net::UnixStream::from(OwnedFd::from(stream));
            socket.set_nonblocking(true).map_err(|e| e.to_string())?;
            let stream = tokio::net::UnixStream::from_std(socket).map_err(|e| e.to_string())?;
            let stream = registry::guest_handshake(stream, &target).await?;
            Ok(Box::new(stream) as Connection)
        })
    }
}

/// Every file of a tar (ustar), by name.
fn tar_files(tar: &[u8]) -> HashMap<String, Vec<u8>> {
    let mut files = HashMap::new();
    let mut at = 0;
    while at + 512 <= tar.len() && tar[at..at + 512].iter().any(|&b| b != 0) {
        let header = &tar[at..at + 512];
        let name = String::from_utf8_lossy(&header[..100])
            .trim_end_matches('\0')
            .to_owned();
        let size = usize::from_str_radix(&String::from_utf8_lossy(&header[124..135]), 8)
            .expect("octal size");
        files.insert(name, tar[at + 512..at + 512 + size].to_vec());
        at += 512 + size.div_ceil(512) * 512;
    }
    files
}

const REGISTRY_USER: &str = "hafen";
const REGISTRY_REPOSITORY: &str = "hafen/selftest";

/// Generate fresh credentials per test process, including for unsuccessful attempts.
fn test_secret() -> String {
    hafen_api_docker::containers::names::random_id().expect("generate test credentials")
}

fn registry_password() -> &'static str {
    static PASSWORD: std::sync::LazyLock<String> = std::sync::LazyLock::new(test_secret);
    &PASSWORD
}

/// The token the test token server issues for the right credentials.
fn registry_token() -> &'static str {
    static TOKEN: std::sync::LazyLock<String> = std::sync::LazyLock::new(test_secret);
    &TOKEN
}

/// How the test registry authenticates clients.
enum Scheme {
    /// `registry:2` with htpasswd: Basic auth on every request.
    Basic,
    /// Distribution's token auth: `Bearer` tokens from the token server at this realm, which
    /// is another origin (port) than the registry's.
    Bearer(String),
}

/// `Basic` for the test registry's user.
fn basic_credentials() -> String {
    use base64::Engine as _;
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD
            .encode(format!("{REGISTRY_USER}:{}", registry_password()))
    )
}

/// A private registry like `registry:2`, authenticating as its [`Scheme`] says, with the
/// self-test image under two tags, and a tag list that pages one tag at a time.
struct LocalRegistry {
    scheme: Scheme,
    blobs: HashMap<String, Vec<u8>>,
    manifest: String,
    seen: Mutex<Vec<String>>,
    /// Every `Authorization` header it was sent.
    authorizations: Mutex<Vec<String>>,
}

impl LocalRegistry {
    fn seen(&self) -> Vec<String> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn authorizations(&self) -> Vec<String> {
        self.authorizations
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn respond(&self, method: &Method, path: &str, authorization: Option<&str>) -> Response {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(format!("{method} {path}"));
        if let Some(authorization) = authorization {
            self.authorizations
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(authorization.to_owned());
        }
        let (expected, challenge) = match &self.scheme {
            Scheme::Basic => (basic_credentials(), "Basic realm=\"hafen-test\"".to_owned()),
            Scheme::Bearer(realm) => (
                format!("Bearer {}", registry_token()),
                format!("Bearer realm=\"{realm}\",service=\"hafen-test\""),
            ),
        };
        if authorization != Some(expected.as_str()) {
            return reply(
                StatusCode::UNAUTHORIZED,
                &[("www-authenticate", challenge)],
                br#"{"errors":[{"code":"UNAUTHORIZED","message":"authentication required"}]}"#
                    .to_vec(),
            );
        }
        let json = ("content-type", "application/json".to_owned());
        let prefix = format!("/v2/{REGISTRY_REPOSITORY}/");
        let Some(rest) = path.strip_prefix(&prefix) else {
            return if path == "/v2/" {
                reply(StatusCode::OK, &[json], b"{}".to_vec())
            } else {
                not_found()
            };
        };
        match rest {
            "tags/list" => reply(
                StatusCode::OK,
                &[
                    json,
                    (
                        "link",
                        format!("</v2/{REGISTRY_REPOSITORY}/tags/list?last=1&n=1>; rel=\"next\""),
                    ),
                ],
                format!(r#"{{"name":"{REGISTRY_REPOSITORY}","tags":["1"]}}"#).into_bytes(),
            ),
            "tags/list?last=1&n=1" => reply(
                StatusCode::OK,
                &[json],
                format!(r#"{{"name":"{REGISTRY_REPOSITORY}","tags":["2"]}}"#).into_bytes(),
            ),
            _ => {
                let (kind, name) = rest.split_once('/').unwrap_or((rest, ""));
                let digest = match kind {
                    "manifests" if name == "1" || name == "2" || name == self.manifest => {
                        self.manifest.as_str()
                    }
                    "blobs" => name,
                    _ => return not_found(),
                };
                let Some(blob) = self.blobs.get(digest) else {
                    return not_found();
                };
                let media_type = if kind == "manifests" {
                    "application/vnd.oci.image.manifest.v1+json"
                } else {
                    "application/octet-stream"
                };
                let headers = [
                    ("content-type", media_type.to_owned()),
                    ("docker-content-digest", digest.to_owned()),
                    ("content-length", blob.len().to_string()),
                ];
                let body = if method == Method::HEAD {
                    Vec::new()
                } else {
                    blob.clone()
                };
                reply(StatusCode::OK, &headers, body)
            }
        }
    }
}

type Response = hyper::Response<Full<Bytes>>;

fn reply(status: StatusCode, headers: &[(&'static str, String)], body: Vec<u8>) -> Response {
    let mut response = hyper::Response::new(Full::new(Bytes::from(body)));
    *response.status_mut() = status;
    for (name, value) in headers {
        response
            .headers_mut()
            .insert(*name, value.parse().expect("header value"));
    }
    response
}

fn not_found() -> Response {
    reply(
        StatusCode::NOT_FOUND,
        &[],
        br#"{"errors":[{"code":"NAME_UNKNOWN","message":"repository name not known to registry"}]}"#
            .to_vec(),
    )
}

/// Serves [`LocalRegistry`] with the blobs of the self-test archive on `address` (the host's
/// side of VZ's NAT, so only the VM reaches it); returns the port.
async fn serve_registry(address: IpAddr, tar: &[u8], scheme: Scheme) -> (u16, Arc<LocalRegistry>) {
    let files = tar_files(tar);
    let index: Value = serde_json::from_slice(&files["index.json"]).expect("index.json");
    let manifest = index["manifests"][0]["digest"]
        .as_str()
        .expect("manifest digest")
        .to_owned();
    let blobs = files
        .into_iter()
        .filter_map(|(name, bytes)| {
            let hex = name.strip_prefix("blobs/sha256/")?;
            (!hex.is_empty()).then(|| (format!("sha256:{hex}"), bytes))
        })
        .collect();
    let registry = Arc::new(LocalRegistry {
        scheme,
        blobs,
        manifest,
        seen: Mutex::default(),
        authorizations: Mutex::default(),
    });
    let listener = tokio::net::TcpListener::bind((address, 0))
        .await
        .expect("bind the test registry");
    let port = listener.local_addr().expect("address").port();
    let serving = Arc::clone(&registry);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let registry = Arc::clone(&serving);
            tokio::spawn(async move {
                let service = hyper::service::service_fn(move |request| {
                    let registry = Arc::clone(&registry);
                    async move {
                        let request: hyper::Request<hyper::body::Incoming> = request;
                        let path = request
                            .uri()
                            .path_and_query()
                            .map_or("/", hyper::http::uri::PathAndQuery::as_str);
                        let authorization = request
                            .headers()
                            .get("authorization")
                            .and_then(|v| v.to_str().ok());
                        Ok::<_, Infallible>(registry.respond(request.method(), path, authorization))
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    (port, registry)
}

/// A token server for [`Scheme::Bearer`]: issues [`registry_token`] for the test user's
/// credentials, sent as containerd sends them (an `OAuth2` password grant in a `POST` form, or
/// `Basic` on a `GET`), and answers `401` otherwise.
#[derive(Default)]
struct TokenServer {
    /// `(method, whether the right credentials came with it)` of every request.
    requests: Mutex<Vec<(String, bool)>>,
}

impl TokenServer {
    fn requests(&self) -> Vec<(String, bool)> {
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn respond(&self, method: &Method, authorization: Option<&str>, form: &str) -> Response {
        let field = |name: &str| {
            form.split('&')
                .find_map(|pair| pair.strip_prefix(name)?.strip_prefix('='))
                .unwrap_or_default()
        };
        let accepted = if method == Method::POST {
            field("username") == REGISTRY_USER && field("password") == registry_password()
        } else {
            authorization == Some(basic_credentials().as_str())
        };
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((method.to_string(), accepted));
        if !accepted {
            return reply(
                StatusCode::UNAUTHORIZED,
                &[("content-type", "application/json".to_owned())],
                br#"{"errors":[{"code":"UNAUTHORIZED","message":"authentication required"}]}"#
                    .to_vec(),
            );
        }
        reply(
            StatusCode::OK,
            &[("content-type", "application/json".to_owned())],
            format!(
                r#"{{"token":"{token}","access_token":"{token}","expires_in":300}}"#,
                token = registry_token()
            )
            .into_bytes(),
        )
    }
}

/// Serves a [`TokenServer`] on `address`; returns the port.
async fn serve_tokens(address: IpAddr) -> (u16, Arc<TokenServer>) {
    let server = Arc::new(TokenServer::default());
    let listener = tokio::net::TcpListener::bind((address, 0))
        .await
        .expect("bind the token server");
    let port = listener.local_addr().expect("address").port();
    let serving = Arc::clone(&server);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let server = Arc::clone(&serving);
            tokio::spawn(async move {
                let service = hyper::service::service_fn(move |request| {
                    let server = Arc::clone(&server);
                    async move {
                        let request: hyper::Request<hyper::body::Incoming> = request;
                        let method = request.method().clone();
                        let authorization = request
                            .headers()
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned);
                        let form = request.into_body().collect().await.map_or_else(
                            |_| String::new(),
                            |body| String::from_utf8_lossy(&body.to_bytes()).into_owned(),
                        );
                        Ok::<_, Infallible>(server.respond(
                            &method,
                            authorization.as_deref(),
                            &form,
                        ))
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    (port, server)
}

/// `POST /auth` as `docker login` sends it.
async fn login(api: &TestApi, username: &str, password: &str, server: &str) -> (StatusCode, Value) {
    let request = ApiRequest::new(Method::POST, "/v1.51/auth").json(&json!({
        "username": username,
        "password": password,
        "serveraddress": server,
    }));
    let (status, text) = call_text(api, request).await;
    let body = serde_json::from_str(&text).unwrap_or(Value::String(text));
    (status, body)
}

/// No login leaves its probe's image record behind.
async fn no_login_probe_left(api: &TestApi) {
    let (status, list) = call(
        api,
        Method::GET,
        &filtered(&json!({"reference": ["hafen.internal/*"]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list, json!([]), "a login probe was left behind");
}

/// `docker login` to the Basic registry: accepted, then refused with Docker's message.
async fn login_basic(api: &TestApi, registry: &str) {
    let (status, body) = login(api, REGISTRY_USER, registry_password(), registry).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["Status"], "Login Succeeded");
    let (status, body) = login(api, REGISTRY_USER, &test_secret(), registry).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(
        body["message"],
        format!("login attempt to http://{registry}/v2/ failed with status: 401 Unauthorized")
    );
    no_login_probe_left(api).await;
}

/// `docker login` to the token-auth registry: the credentials go to its token server only, the
/// registry sees nothing but the token.
async fn login_bearer(api: &TestApi, registry: &str, local: &LocalRegistry, tokens: &TokenServer) {
    let (status, body) = login(api, REGISTRY_USER, registry_password(), registry).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["Status"], "Login Succeeded");
    assert!(
        tokens.requests().iter().any(|(_, accepted)| *accepted),
        "the token server never saw the credentials: {:?}",
        tokens.requests()
    );
    let (status, body) = login(api, REGISTRY_USER, &test_secret(), registry).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(
        body["message"],
        format!("Get \"http://{registry}/v2/\": unauthorized: incorrect username or password")
    );
    let sent = local.authorizations();
    assert!(
        sent.iter()
            .all(|a| a == &format!("Bearer {}", registry_token())),
        "the registry got more than the token: {:?}",
        sent.iter()
            .map(|a| a.split(' ').next().unwrap_or_default())
            .collect::<Vec<_>>()
    );
    assert!(
        sent.iter().all(|a| !a.contains(registry_password())),
        "the password reached the registry"
    );
    no_login_probe_left(api).await;
}

/// `docker login` to Docker Hub with a test account from the environment, if one is given:
/// `HAFEN_TEST_HUB_USERNAME` and `HAFEN_TEST_HUB_TOKEN` (an access token of an account that
/// exists for this check; never a personal one). Neither value is printed.
async fn login_hub(api: &TestApi) {
    let (Ok(username), Ok(token)) = (
        env::var("HAFEN_TEST_HUB_USERNAME"),
        env::var("HAFEN_TEST_HUB_TOKEN"),
    ) else {
        eprintln!(
            "HAFEN_TEST_HUB_USERNAME/HAFEN_TEST_HUB_TOKEN not set: a successful Docker Hub login \
             is not checked"
        );
        return;
    };
    let (status, body) = login(api, &username, &token, "https://index.docker.io/v1/").await;
    let message = body["message"]
        .as_str()
        .unwrap_or_default()
        .replace(&token, "***");
    assert_eq!(
        status,
        StatusCode::OK,
        "Docker Hub refused the test account: {message}"
    );
    assert_eq!(body["Status"], "Login Succeeded");
    no_login_probe_left(api).await;
    eprintln!("logged in to Docker Hub with the test account");
}

/// `POST /images/create` for every tag of `repository`, with `X-Registry-Auth` for `auth`.
fn pull_all(repository: &str, auth: Option<(&str, &str, &str)>) -> ApiRequest {
    use base64::Engine as _;
    let mut request = ApiRequest::new(
        Method::POST,
        &format!("/v1.51/images/create?fromImage={repository}"),
    );
    if let Some((username, password, server)) = auth {
        let header = base64::engine::general_purpose::URL_SAFE.encode(
            json!({"username": username, "password": password, "serveraddress": server})
                .to_string(),
        );
        request
            .headers
            .insert("x-registry-auth", header.parse().expect("header value"));
    }
    request
}

/// `docker pull --all-tags` from the local registry: refused without the right password,
/// then both tags over two pages of the tag list.
async fn all_tags_local(api: &TestApi, registry: &str, local: &LocalRegistry) {
    let repository = format!("{registry}/{REGISTRY_REPOSITORY}");
    let (status, output) = call_text(
        api,
        pull_all(&repository, Some((REGISTRY_USER, &test_secret(), registry))),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{output}");
    assert!(output.contains("pull access denied"), "{output}");
    assert!(
        local.seen().iter().all(|s| !s.contains("/manifests/")),
        "nothing pulled with a wrong password: {:?}",
        local.seen()
    );

    let pulled = Instant::now();
    let (status, output) = call_text(
        api,
        pull_all(
            &repository,
            Some((REGISTRY_USER, registry_password(), registry)),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{output}");
    eprintln!(
        "pulled all tags of {repository} in {:?}:\n{output}",
        pulled.elapsed()
    );
    assert!(!output.contains("errorDetail"), "{output}");
    for tag in ["1", "2"] {
        assert!(
            output.contains(&format!(
                r#"{{"status":"Pulling from {REGISTRY_REPOSITORY}","id":"{tag}"}}"#
            )),
            "{output}"
        );
        assert!(
            output.contains(&format!(
                "Status: Downloaded newer image for {repository}:{tag}"
            )),
            "{output}"
        );
        let (status, body) = call(
            api,
            Method::GET,
            &format!("/images/{repository}:{tag}/json"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["Architecture"], "arm64");
    }
    let seen = local.seen();
    assert!(
        seen.contains(&format!(
            "GET /v2/{REGISTRY_REPOSITORY}/tags/list?last=1&n=1"
        )),
        "second page not fetched: {seen:?}"
    );

    for tag in ["1", "2"] {
        let (status, body) =
            call(api, Method::DELETE, &format!("/images/{repository}:{tag}")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
}

/// `docker pull --all-tags --platform linux/amd64 tianon/true` from Docker Hub: a repository
/// with a handful of tags of a few hundred bytes each (most only for amd64), anonymous token.
async fn all_tags_hub(api: &TestApi) {
    let pulled = Instant::now();
    let mut request = pull_all("tianon/true", None);
    request.query = Some("fromImage=tianon%2Ftrue&platform=linux%2Famd64".to_owned());
    let (status, output) = call_text(api, request).await;
    assert_eq!(status, StatusCode::OK, "{output}");
    eprintln!("pulled all tags of tianon/true in {:?}", pulled.elapsed());
    assert!(!output.contains("errorDetail"), "{output}");
    let pulled: Vec<&str> = output
        .lines()
        .filter_map(|line| line.split("Downloaded newer image for ").nth(1))
        .map(|rest| rest.trim_end_matches(['"', '}', '\r']))
        .collect();
    for tag in ["latest", "multiarch", "oci", "yolo", "yoloci"] {
        assert!(
            pulled.contains(&format!("tianon/true:{tag}").as_str()),
            "{tag} missing in {pulled:?}\n{output}"
        );
    }
    // Not inspected: `inspect` resolves the guest's platform (arm64), which these tags lack.
}

/// The pulls from registries: the local one always, Docker Hub unless `HAFEN_TEST_NO_PULL`.
async fn registries(
    api: &TestApi,
    vm: &Arc<VzVm>,
    containerd: &Containerd,
    gateway: IpAddr,
    tar: &[u8],
) {
    let (port, local) = serve_registry(gateway, tar, Scheme::Basic).await;
    let local_name = format!("{gateway}:{port}");
    let (token_port, tokens) = serve_tokens(gateway).await;
    let realm = format!("http://{gateway}:{token_port}/token");
    let (bearer_port, bearer) = serve_registry(gateway, tar, Scheme::Bearer(realm)).await;
    let bearer_name = format!("{gateway}:{bearer_port}");
    let registry_api = Api::new(
        hafen_core::host::Host::detect(),
        Running,
        ContainerdRuntime::new(containerd.clone(), NoFiles),
    )
    .with_images(
        ContainerdImages::new(
            containerd.clone(),
            vec![local_name.clone(), bearer_name.clone()],
        )
        .with_registry(VsockDialer(Arc::clone(vm))),
    );
    all_tags_local(&registry_api, &local_name, &local).await;
    login_basic(&registry_api, &local_name).await;
    login_bearer(&registry_api, &bearer_name, &bearer, &tokens).await;

    if env::var_os("HAFEN_TEST_NO_PULL").is_some() {
        eprintln!("HAFEN_TEST_NO_PULL is set: not pulling from Docker Hub");
    } else {
        pull(api).await;
        all_tags_hub(&registry_api).await;
        login_refused(api).await;
        login_hub(api).await;
    }
}

#[tokio::test]
#[ignore = "boots a real VM: needs a kernel, the rootfs and the entitlement (cargo xtask vm-test)"]
async fn manages_docker_images_on_containerd() {
    let console = env::temp_dir().join(format!("hafen-images-{}.log", std::process::id()));
    let config = vm_config(&console);
    let tar = std::fs::read(env_path("HAFEN_TEST_IMAGE")).expect("read the self-test image");
    let console_log = || std::fs::read_to_string(&console).unwrap_or_default();

    let vm = Arc::new(
        VzHypervisor::new()
            .expect("Virtualization.framework")
            .create_vm(&config)
            .expect("create VM"),
    );
    vm.start().expect("start");
    let booted = Instant::now();

    let control_vm = Arc::clone(&vm);
    let control = tokio::task::spawn_blocking(move || {
        let policy = RetryPolicy {
            timeout: BOOT_TIMEOUT,
            ..RetryPolicy::default()
        };
        ControlClient::connect(&policy, || match control_vm.connect_vsock(CONTROL_PORT) {
            Ok(stream) => Ok(stream),
            Err(error @ VmmError::Backend { .. }) if control_vm.state() == VmState::Running => {
                Err(AttemptError::retry(error))
            }
            Err(error) => Err(AttemptError::fatal(error)),
        })
    })
    .await
    .expect("join")
    .unwrap_or_else(|error| panic!("no control connection: {error:?}\n{}", console_log()));

    let containerd = containerd(Arc::clone(&vm));
    loop {
        match containerd.version().await {
            Ok(_) => break,
            Err(status) if booted.elapsed() < CONTAINERD_TIMEOUT => {
                eprintln!("containerd not ready: {status}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(status) => panic!("containerd does not answer: {status}\n{}", console_log()),
        }
    }

    let api = Api::new(
        hafen_core::host::Host::detect(),
        Running,
        ContainerdRuntime::new(containerd.clone(), NoFiles),
    )
    .with_images(ContainerdImages::new(containerd.clone(), Vec::new()));

    local_images(&api, tar.clone()).await;
    // A partially saved index with attestations (#122), in namespaces of its own; unpacked.
    partial_index::check(&containerd, "hafen-test-122", true).await;

    // Registries are reached once hafen-init has leased an address and written the DNS
    // configuration.
    while !console_log().contains("network configured") {
        assert!(
            booted.elapsed() < NETWORK_TIMEOUT,
            "no network after {NETWORK_TIMEOUT:?}\n{}",
            console_log()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let (control, info) = tokio::task::spawn_blocking(move || {
        let mut control = control;
        let info = control.get_info();
        (control, info)
    })
    .await
    .expect("join");
    let gateway: IpAddr = info
        .expect("GetInfo")
        .uplink
        .expect("uplink")
        .gateway
        .parse()
        .expect("gateway address");
    registries(&api, &vm, &containerd, gateway, &tar).await;

    tokio::task::spawn_blocking(move || {
        control
            .shutdown(ShutdownAction::PowerOff, Duration::from_secs(10))
            .expect("shutdown");
    })
    .await
    .expect("join");
    let stop_vm = Arc::clone(&vm);
    let reason = tokio::task::spawn_blocking(move || stop_vm.wait_for_stop(Some(STOP_TIMEOUT)))
        .await
        .expect("join")
        .unwrap_or_else(|e| panic!("{e}\n{}", console_log()));
    assert_eq!(reason, StopReason::Guest, "{}", console_log());
    let _ = std::fs::remove_file(&console);
}

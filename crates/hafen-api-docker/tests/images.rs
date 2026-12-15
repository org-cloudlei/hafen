//! The image endpoints on containerd in a real VM: boots the rootfs with the NAT network, then
//! drives [`Api::handle`] with [`ContainerdImages`]: `docker load` of the self-test image,
//! list (with unpacked sizes), inspect (by name and id prefix), `docker save` → `rmi` → `load`
//! round trip, tag, the `rmi` conflicts (several names, a container using it) and removal; then
//! `docker pull` from Docker Hub and a `docker login` there with wrong credentials (both skipped
//! with `HAFEN_TEST_NO_PULL=1`, e.g. offline).
//!
//! Opt-in: needs a kernel, the rootfs with its self-test image and the virtualization
//! entitlement, so it is `#[ignore]`d. Run it with `cargo xtask vm-test` (after
//! `cargo xtask rootfs`), which sets `HAFEN_TEST_KERNEL`, `HAFEN_TEST_ROOTFS` and
//! `HAFEN_TEST_IMAGE` and signs the test binary.

#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

use std::env;
use std::io;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use hafen_api_docker::containerd::images::ContainerdImages;
use hafen_api_docker::containerd::{ContainerdRuntime, Guest};
use hafen_api_docker::{Api, ApiRequest, Engine, SystemState, Upload};
use hafen_containerd::Containerd;
use hafen_guest_api::client::{AttemptError, ControlClient, RetryPolicy};
use hafen_guest_api::v1::ShutdownAction;
use hafen_guest_api::{CONTAINERD_PORT, CONTROL_PORT};
use hafen_vmm::vz::{VzHypervisor, VzVm};
use hafen_vmm::{
    BootConfig, ConsoleOutput, GuestRoot, Hypervisor, KernelCmdline, Network, StopReason,
    VirtualMachine, VmConfig, VmState, VmmError,
};
use http_body_util::BodyExt as _;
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

    let (status, list) = call(api, Method::GET, "/images/json").await;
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

    pinned_images(api, &id).await;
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

/// `docker save` → `docker rmi` → `docker load` gives back the same image.
async fn save_round_trip(api: &TestApi, id: &str) {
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
}

/// `docker login` to Docker Hub with wrong credentials is refused with Docker's message.
async fn login_refused(api: &TestApi) {
    let request = ApiRequest::new(Method::POST, "/v1.51/auth").json(&json!({
        "username": "hafen-test-no-such-user",
        "password": "wrong",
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

    local_images(&api, tar).await;
    if env::var_os("HAFEN_TEST_NO_PULL").is_some() {
        eprintln!("HAFEN_TEST_NO_PULL is set: not pulling from Docker Hub");
    } else {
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
        pull(&api).await;
        login_refused(&api).await;
    }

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

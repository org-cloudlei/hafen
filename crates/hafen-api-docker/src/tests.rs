use std::time::{Duration, UNIX_EPOCH};

use http_body_util::BodyExt as _;
use serde_json::{Value, json};

use super::*;
use crate::containers::fake::FakeRuntime;

struct FakeEngine(SystemState);

impl Engine for FakeEngine {
    fn system(&self) -> SystemState {
        self.0.clone()
    }
}

fn host() -> Host {
    Host {
        os: "macos".to_owned(),
        arch: "aarch64".to_owned(),
        macos_version: hafen_core::host::MacosVersion::parse("15.2"),
        model: Some("Mac15,6".to_owned()),
        chip: Some("Apple M3 Pro".to_owned()),
        cpus: Some(12),
        memory_bytes: Some(36 << 30),
    }
}

fn running() -> SystemState {
    SystemState {
        vm_state: "running".to_owned(),
        vm_error: None,
        kernel_version: Some("6.12.8-hafen".to_owned()),
        cpus: 2,
        memory_bytes: 1 << 30,
    }
}

fn api(state: SystemState) -> Api<FakeEngine, FakeRuntime> {
    Api::new(host(), FakeEngine(state), FakeRuntime::default())
}

async fn handle(api: &Api<FakeEngine, FakeRuntime>, method: Method, path: &str) -> ApiResponse {
    api.handle(ApiRequest::new(method, path)).await
}

async fn body(response: ApiResponse) -> Bytes {
    response
        .into_body()
        .collect()
        .await
        .expect("infallible")
        .to_bytes()
}

async fn json_body(response: ApiResponse) -> Value {
    serde_json::from_slice(&body(response).await).expect("JSON body")
}

fn header<'a>(response: &'a ApiResponse, name: &str) -> &'a str {
    response
        .headers()
        .get(name)
        .unwrap_or_else(|| panic!("no {name} header"))
        .to_str()
        .expect("ASCII header")
}

#[tokio::test]
async fn ping_answers_ok_with_the_negotiation_headers() {
    let api = api(running());
    for path in ["/_ping", "/v1.47/_ping", "/v1.51/_ping", "/v1.44/_ping"] {
        let response = handle(&api, Method::GET, path).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        assert_eq!(header(&response, "api-version"), "1.51");
        assert_eq!(header(&response, "docker-experimental"), "false");
        assert_eq!(header(&response, "ostype"), "linux");
        assert_eq!(header(&response, "swarm"), "inactive");
        assert_eq!(
            header(&response, "cache-control"),
            "no-cache, no-store, must-revalidate"
        );
        assert!(header(&response, "server").starts_with("Hafen/"));
        assert_eq!(body(response).await, "OK");
    }
}

#[tokio::test]
async fn ping_head_has_headers_but_no_body() {
    let response = handle(&api(running()), Method::HEAD, "/_ping").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "api-version"), "1.51");
    assert_eq!(header(&response, "content-length"), "0");
    assert!(body(response).await.is_empty());
}

#[tokio::test]
async fn rejects_a_too_new_version_in_docker_format() {
    let response = handle(&api(running()), Method::GET, "/v1.99/version").await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(header(&response, "content-type"), "application/json");
    // The negotiation header is there even on errors, so a client can retry with it.
    assert_eq!(header(&response, "api-version"), "1.51");
    assert_eq!(
        json_body(response).await,
        json!({"message": "client version 1.99 is too new. Maximum supported API version is 1.51"})
    );
}

#[tokio::test]
async fn rejects_a_too_old_version() {
    let response = handle(&api(running()), Method::GET, "/v1.12/_ping").await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let message = json_body(response).await["message"]
        .as_str()
        .expect("message")
        .to_owned();
    assert!(
        message.starts_with("client version 1.12 is too old"),
        "{message}"
    );
}

#[tokio::test]
async fn unknown_endpoints_are_docker_style_404() {
    let api = api(running());
    for path in [
        "/containers",
        "/containers/json/",
        "/v1.47/swarm",
        "/v1/info",
        "/",
        "/_pingx",
    ] {
        let response = handle(&api, Method::GET, path).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
        assert_eq!(header(&response, "content-type"), "application/json");
        assert_eq!(
            json_body(response).await,
            json!({"message": "page not found"})
        );
    }
}

/// Moby's `TestAPIOptionsRoute`: OPTIONS succeeds on any path, after the version check.
#[tokio::test]
async fn options_succeed_on_any_path() {
    let api = api(running());
    for path in ["/", "/v1.51/containers/json", "/v1.47/swarm"] {
        let response = handle(&api, Method::OPTIONS, path).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
    }
    let response = handle(&api, Method::OPTIONS, "/v1.1/info").await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn wrong_methods_are_rejected() {
    let response = handle(&api(running()), Method::POST, "/v1.47/info").await;
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(header(&response, "allow"), "GET");
    assert!(json_body(response).await["message"].is_string());
}

#[tokio::test]
async fn version_has_the_moby_shape() {
    let response = handle(&api(running()), Method::GET, "/v1.47/version").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "content-type"), "application/json");
    let version = hafen_core::VERSION;
    assert_eq!(
        json_body(response).await,
        json!({
            "Platform": {"Name": format!("Hafen {version}")},
            "Components": [{
                "Name": "Engine",
                "Version": version,
                "Details": {
                    "ApiVersion": "1.51",
                    "Arch": "arm64",
                    "BuildTime": "",
                    "Experimental": "false",
                    "GitCommit": "",
                    "GoVersion": "",
                    "KernelVersion": "6.12.8-hafen",
                    "MinAPIVersion": "1.44",
                    "Os": "linux",
                },
            }],
            "Version": version,
            "ApiVersion": "1.51",
            "MinAPIVersion": "1.44",
            "GitCommit": "",
            "GoVersion": "",
            "Os": "linux",
            "Arch": "arm64",
            "KernelVersion": "6.12.8-hafen",
            "Experimental": false,
            "BuildTime": "",
        })
    );
}

#[tokio::test]
async fn version_without_a_running_guest_has_no_kernel() {
    let state = SystemState {
        vm_state: "disabled".to_owned(),
        ..SystemState::default()
    };
    let version = api(state).version();
    assert_eq!(version.kernel_version, "");
}

#[tokio::test]
async fn info_has_the_moby_shape() {
    let now = UNIX_EPOCH + Duration::new(1_797_327_000, 250_000_000);
    let info = serde_json::to_value(
        api(running())
            .with_engine_id("0b9e6d8e-5c1f-4c7a-9a3e-2f4d6b8a1c3e".to_owned())
            .info(now),
    )
    .expect("JSON");
    let version = hafen_core::VERSION;
    assert_eq!(
        info,
        json!({
            "ID": "0b9e6d8e-5c1f-4c7a-9a3e-2f4d6b8a1c3e",
            "Containers": 0,
            "ContainersRunning": 0,
            "ContainersPaused": 0,
            "ContainersStopped": 0,
            "Images": 0,
            "Driver": "overlayfs",
            "DriverStatus": [["driver-type", "io.containerd.snapshotter.v1"]],
            "Plugins": {"Volume": [], "Network": [], "Authorization": [], "Log": []},
            "MemoryLimit": false,
            "SwapLimit": false,
            "CpuCfsPeriod": false,
            "CpuCfsQuota": false,
            "CPUShares": false,
            "CPUSet": false,
            "PidsLimit": false,
            "IPv4Forwarding": true,
            "Debug": false,
            "NFd": 0,
            "OomKillDisable": false,
            "NGoroutines": 0,
            "SystemTime": "2026-12-15T09:30:00.25Z",
            "LoggingDriver": "json-file",
            "CgroupDriver": "",
            "CgroupVersion": "",
            "NEventsListener": 0,
            "KernelVersion": "6.12.8-hafen",
            "OperatingSystem": "Hafen",
            "OSVersion": version,
            "OSType": "linux",
            "Architecture": "aarch64",
            "IndexServerAddress": "https://index.docker.io/v1/",
            "RegistryConfig": {
                "InsecureRegistryCIDRs": ["::1/128", "127.0.0.0/8"],
                "IndexConfigs": {
                    "docker.io": {
                        "Name": "docker.io",
                        "Mirrors": [],
                        "Secure": true,
                        "Official": true,
                    },
                },
                "Mirrors": [],
            },
            "NCPU": 2,
            "MemTotal": 1_073_741_824,
            "GenericResources": null,
            "DockerRootDir": "",
            "HttpProxy": "",
            "HttpsProxy": "",
            "NoProxy": "",
            "Name": "hafen",
            "Labels": [
                "com.hafen.vm.state=running",
                "com.hafen.host.macos=15.2",
                "com.hafen.host.chip=Apple M3 Pro",
            ],
            "ExperimentalBuild": false,
            "ServerVersion": version,
            "Runtimes": {"runc": {"path": "youki"}},
            "DefaultRuntime": "runc",
            "Swarm": {
                "NodeID": "",
                "NodeAddr": "",
                "LocalNodeState": "inactive",
                "ControlAvailable": false,
                "Error": "",
                "RemoteManagers": null,
            },
            "LiveRestoreEnabled": false,
            "Isolation": "",
            "InitBinary": "",
            "ContainerdCommit": {"ID": ""},
            "RuncCommit": {"ID": ""},
            "InitCommit": {"ID": ""},
            "SecurityOptions": ["name=seccomp,profile=builtin", "name=cgroupns"],
            "CDISpecDirs": [],
            "Warnings": [],
        })
    );
}

#[tokio::test]
async fn info_warns_when_the_vm_is_not_running() {
    let state = SystemState {
        vm_state: "failed".to_owned(),
        vm_error: Some("kernel /x/Image: not found".to_owned()),
        ..SystemState::default()
    };
    let response = handle(&api(state), Method::GET, "/info").await;
    assert_eq!(response.status(), StatusCode::OK);
    let info = json_body(response).await;
    assert_eq!(
        info["Warnings"],
        json!([
            "WARNING: the Hafen VM is failed; containers cannot run (kernel /x/Image: not found)"
        ])
    );
    assert_eq!(info["KernelVersion"], "");
    assert_eq!(info["NCPU"], 0);
    assert!(
        info["Labels"]
            .as_array()
            .expect("labels")
            .contains(&json!("com.hafen.vm.state=failed"))
    );
}

#[tokio::test]
async fn image_list_filters_are_checked_before_the_store() {
    let api = api(running());
    let response = handle(&api, Method::GET, "/v1.51/images/json?all=1").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_body(response).await, json!([]));
    for (filters, message) in [
        ("%7B%22FOO%22%3A%5B%22123%22%5D%7D", "invalid filter 'FOO'"),
        (
            "%7B%22dangling%22%3A%5B%22invalid%22%5D%7D",
            "invalid filter 'dangling=[invalid]'",
        ),
    ] {
        let path = format!("/v1.51/images/json?filters={filters}");
        let response = handle(&api, Method::GET, &path).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}");
        assert_eq!(json_body(response).await, json!({ "message": message }));
    }
}

#[tokio::test]
async fn removing_a_blank_image_name_is_refused() {
    let response = handle(&api(running()), Method::DELETE, "/v1.51/images/%20").await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        json_body(response).await,
        json!({"message": "image name cannot be blank"})
    );
}

/// Moby's `getInfo` and `TestInfoLegacyFields`: fields of older API versions, and an engine
/// ID that is never empty.
#[tokio::test]
async fn info_adds_the_fields_of_older_versions() {
    let api = api(running());
    let new = json_body(handle(&api, Method::GET, "/v1.51/info").await).await;
    assert!(new.get("BridgeNfIptables").is_none(), "{new}");
    assert!(new["RuncCommit"].get("Expected").is_none());
    assert_eq!(new["ID"].as_str().map(str::len), Some(36), "{new}");
    let old = json_body(handle(&api, Method::GET, "/v1.46/info").await).await;
    assert_eq!(old["BridgeNfIptables"], false);
    assert_eq!(old["BridgeNfIp6tables"], false);
    assert_eq!(old["RuncCommit"], json!({"ID": "", "Expected": ""}));
    assert!(old["RegistryConfig"]["AllowNondistributableArtifactsCIDRs"].is_null());
    assert!(
        old["RegistryConfig"]
            .as_object()
            .is_some_and(|r| r.contains_key("AllowNondistributableArtifactsHostnames"))
    );
    assert_eq!(old["ID"], new["ID"], "one engine");
    let v149 = json_body(handle(&api, Method::GET, "/v1.49/info").await).await;
    assert_eq!(v149["BridgeNfIptables"], false);
    assert!(v149["RuncCommit"].get("Expected").is_none());
}

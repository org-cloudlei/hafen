use std::future::Future as _;
use std::time::{Duration, UNIX_EPOCH};

use http_body_util::BodyExt as _;
use serde_json::{Value, json};

use super::*;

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

fn api(state: SystemState) -> Api<FakeEngine> {
    Api::new(host(), FakeEngine(state))
}

fn body(response: ApiResponse) -> Bytes {
    // `Full` is ready at once; no runtime needed.
    let collected = response.into_body().collect();
    let mut collected = std::pin::pin!(collected);
    let waker = std::task::Waker::noop();
    match collected
        .as_mut()
        .poll(&mut std::task::Context::from_waker(waker))
    {
        std::task::Poll::Ready(Ok(body)) => body.to_bytes(),
        other => panic!("body not ready: {other:?}"),
    }
}

fn json_body(response: ApiResponse) -> Value {
    serde_json::from_slice(&body(response)).expect("JSON body")
}

fn header<'a>(response: &'a ApiResponse, name: &str) -> &'a str {
    response
        .headers()
        .get(name)
        .unwrap_or_else(|| panic!("no {name} header"))
        .to_str()
        .expect("ASCII header")
}

#[test]
fn ping_answers_ok_with_the_negotiation_headers() {
    let api = api(running());
    for path in ["/_ping", "/v1.47/_ping", "/v1.51/_ping", "/v1.44/_ping"] {
        let response = api.handle(&Method::GET, path);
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
        assert_eq!(body(response), "OK");
    }
}

#[test]
fn ping_head_has_headers_but_no_body() {
    let response = api(running()).handle(&Method::HEAD, "/_ping");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "api-version"), "1.51");
    assert_eq!(header(&response, "content-length"), "0");
    assert!(body(response).is_empty());
}

#[test]
fn rejects_a_too_new_version_in_docker_format() {
    let response = api(running()).handle(&Method::GET, "/v1.99/version");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(header(&response, "content-type"), "application/json");
    // The negotiation header is there even on errors, so a client can retry with it.
    assert_eq!(header(&response, "api-version"), "1.51");
    assert_eq!(
        json_body(response),
        json!({"message": "client version 1.99 is too new. Maximum supported API version is 1.51"})
    );
}

#[test]
fn rejects_a_too_old_version() {
    let response = api(running()).handle(&Method::GET, "/v1.12/_ping");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let message = json_body(response)["message"]
        .as_str()
        .expect("message")
        .to_owned();
    assert!(
        message.starts_with("client version 1.12 is too old"),
        "{message}"
    );
}

#[test]
fn unknown_endpoints_are_docker_style_404() {
    let api = api(running());
    for path in [
        "/containers/json",
        "/v1.47/images/json",
        "/v1/info",
        "/",
        "/_pingx",
    ] {
        let response = api.handle(&Method::GET, path);
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
        assert_eq!(header(&response, "content-type"), "application/json");
        assert_eq!(json_body(response), json!({"message": "page not found"}));
    }
}

#[test]
fn wrong_methods_are_rejected() {
    let response = api(running()).handle(&Method::POST, "/v1.47/info");
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(header(&response, "allow"), "GET");
    assert!(json_body(response)["message"].is_string());
}

#[test]
fn version_has_the_moby_shape() {
    let response = api(running()).handle(&Method::GET, "/v1.47/version");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "content-type"), "application/json");
    let version = hafen_core::VERSION;
    assert_eq!(
        json_body(response),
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

#[test]
fn version_without_a_running_guest_has_no_kernel() {
    let state = SystemState {
        vm_state: "disabled".to_owned(),
        ..SystemState::default()
    };
    let version = api(state).version();
    assert_eq!(version.kernel_version, "");
}

#[test]
fn info_has_the_moby_shape() {
    let now = UNIX_EPOCH + Duration::new(1_797_327_000, 250_000_000);
    let info = serde_json::to_value(api(running()).info(now)).expect("JSON");
    let version = hafen_core::VERSION;
    assert_eq!(
        info,
        json!({
            "ID": "",
            "Containers": 0,
            "ContainersRunning": 0,
            "ContainersPaused": 0,
            "ContainersStopped": 0,
            "Images": 0,
            "Driver": "",
            "DriverStatus": [],
            "Plugins": {"Volume": [], "Network": [], "Authorization": [], "Log": []},
            "MemoryLimit": false,
            "SwapLimit": false,
            "CpuCfsPeriod": false,
            "CpuCfsQuota": false,
            "CPUShares": false,
            "CPUSet": false,
            "PidsLimit": false,
            "IPv4Forwarding": false,
            "Debug": false,
            "NFd": 0,
            "OomKillDisable": false,
            "NGoroutines": 0,
            "SystemTime": "2026-12-15T09:30:00.25Z",
            "LoggingDriver": "",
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
            "Runtimes": {},
            "DefaultRuntime": "",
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
            "SecurityOptions": [],
            "CDISpecDirs": [],
            "Warnings": [],
        })
    );
}

#[test]
fn info_warns_when_the_vm_is_not_running() {
    let state = SystemState {
        vm_state: "failed".to_owned(),
        vm_error: Some("kernel /x/Image: not found".to_owned()),
        ..SystemState::default()
    };
    let response = api(state).handle(&Method::GET, "/info");
    assert_eq!(response.status(), StatusCode::OK);
    let info = json_body(response);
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

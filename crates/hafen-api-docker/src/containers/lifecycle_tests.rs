//! Container lifecycle endpoints as Moby's integration tests check them, through
//! [`Api::handle`] on the [`FakeRuntime`]: `POST /containers/create` (request bodies, host
//! config validation, image references and platforms) and requests the client cancels.

use std::time::Duration;

use hafen_core::events::{EventFilter, Window};
use http_body_util::BodyExt as _;
use hyper::body::Bytes;
use hyper::{Method, StatusCode};
use serde_json::{Value, json};

use super::fake::{FakeRuntime, IMAGE_ID, ScratchDir};
use crate::{Api, ApiRequest, Engine, SystemState};

struct Running;

impl Engine for Running {
    fn system(&self) -> SystemState {
        SystemState {
            vm_state: "running".to_owned(),
            ..SystemState::default()
        }
    }
}

struct Harness {
    api: Api<Running, FakeRuntime>,
    runtime: FakeRuntime,
    _dir: ScratchDir,
}

fn harness() -> Harness {
    let dir = ScratchDir::new();
    let runtime = FakeRuntime::default();
    Harness {
        api: Api::new(hafen_core::host::Host::detect(), Running, runtime.clone())
            .with_containers_dir(dir.path().to_owned()),
        runtime,
        _dir: dir,
    }
}

impl Harness {
    async fn call(&self, request: ApiRequest) -> (StatusCode, Value) {
        let response = self.api.handle(request).await;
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
            serde_json::from_slice(&bytes).expect("JSON body")
        };
        (status, body)
    }

    async fn create(&self, query: &str, body: &Value) -> (StatusCode, Value) {
        self.call(ApiRequest::new(Method::POST, &format!("/containers/create{query}")).json(body))
            .await
    }

    async fn inspect(&self, reference: &str) -> Value {
        let (status, body) = self
            .call(ApiRequest::new(
                Method::GET,
                &format!("/containers/{reference}/json"),
            ))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    /// Creates and starts a container running `cmd` (see [`FakeRuntime`]); returns its ID.
    async fn run(&self, name: &str, cmd: &[&str]) -> String {
        let (status, body) = self
            .create(
                &format!("?name={name}"),
                &json!({"Image": "alpine", "Cmd": cmd}),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let id = body["Id"].as_str().expect("Id").to_owned();
        let (status, body) = self
            .call(ApiRequest::new(
                Method::POST,
                &format!("/containers/{id}/start"),
            ))
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        id
    }

    /// Sends a request and gives up on it after `after`, as a client that cancels it.
    async fn cancel(&self, target: &str, after: Duration) {
        let request = self.api.handle(ApiRequest::new(Method::POST, target));
        assert!(
            tokio::time::timeout(after, request).await.is_err(),
            "{target} answered before it was cancelled"
        );
    }

    async fn raw(
        &self,
        target: &str,
        content_type: &str,
        body: &'static str,
    ) -> (StatusCode, Value) {
        let mut request = ApiRequest::new(Method::POST, target);
        request.content_type = Some(content_type.to_owned());
        request.body = Bytes::from_static(body.as_bytes());
        self.call(request).await
    }
}

fn message(body: &Value) -> &str {
    body["message"].as_str().expect("error message")
}

/// Moby's `TestContainerInvalidJSON`, for the endpoints of this crate's container API.
#[tokio::test]
async fn invalid_bodies_are_rejected_with_moby_messages() {
    let h = harness();
    let id = {
        let (status, body) = h.create("", &json!({"Image": "alpine"})).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        body["Id"].as_str().expect("Id").to_owned()
    };
    for target in [
        "/commit".to_owned(),
        "/containers/create".to_owned(),
        "/containers/foobar/exec".to_owned(),
        "/containers/foobar/update".to_owned(),
        format!("/containers/{id}/update"),
        "/exec/foobar/start".to_owned(),
    ] {
        let (status, body) = h.raw(&target, "text/plain", "{}").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{target}: {body}");
        assert_eq!(
            message(&body),
            "unsupported Content-Type header (text/plain): must be 'application/json'"
        );

        let (status, body) = h.raw(&target, "application/json", "{invalid json").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{target}: {body}");
        assert_eq!(
            message(&body),
            "invalid JSON: invalid character 'i' looking for beginning of object key string",
            "{target}"
        );

        let (status, body) = h
            .raw(&target, "application/json", "{} trailing content")
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{target}: {body}");
        assert_eq!(message(&body), "unexpected content after JSON", "{target}");

        // An empty body is never a server error (Moby's `ReadJSON` accepts it).
        let (status, body) = h.raw(&target, "application/json", "").await;
        assert!(!status.is_server_error(), "{target}: {status} {body}");
    }
    let (status, body) = h.raw("/containers/create", "application/json", "").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        message(&body),
        "invalid JSON: got EOF while reading request body"
    );
}

/// Moby's `TestCreateInvalidHostConfig` and the resource checks of the API suite.
#[tokio::test]
async fn invalid_host_configs_are_rejected_before_the_image_lookup() {
    let h = harness();
    for (host_config, expected) in [
        (json!({"IpcMode": "invalid"}), "invalid IPC mode: invalid"),
        (json!({"PidMode": "invalid"}), "invalid PID mode: invalid"),
        (
            json!({"PidMode": "container"}),
            "invalid PID mode: container",
        ),
        (json!({"UTSMode": "invalid"}), "invalid UTS mode: invalid"),
        (
            json!({"Annotations": {"": "a"}}),
            "invalid Annotations: the empty string is not permitted as an annotation key",
        ),
        (
            json!({"CpuShares": -1}),
            "invalid CPU shares (-1): value must be a positive integer",
        ),
        (json!({"ShmSize": -1}), "SHM size can not be less than 0"),
        (
            json!({"OomScoreAdj": 1001}),
            "Invalid value 1001, range for oom score adj is [-1000, 1000]",
        ),
        (json!({"Memory": 1}), "Minimum memory limit allowed is 6MB"),
    ] {
        // `nosuchimage`: the host config is checked first, as in Moby.
        let (status, body) = h
            .create(
                "",
                &json!({"Image": "nosuchimage", "HostConfig": host_config}),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(message(&body), expected);
    }
}

/// Moby's `adaptContainerSettings` defaults, as `TestPostContainersCreateShmSizeOmitted` and
/// inspect see them.
#[tokio::test]
async fn inspect_shows_moby_host_config_defaults() {
    let h = harness();
    let (status, body) = h.create("", &json!({"Image": "alpine"})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = body["Id"].as_str().expect("Id");
    let (_, inspect) = h
        .call(ApiRequest::new(
            Method::GET,
            &format!("/containers/{id}/json"),
        ))
        .await;
    assert_eq!(inspect["HostConfig"]["ShmSize"], 67_108_864);
    assert_eq!(inspect["HostConfig"]["IpcMode"], "private");
    assert_eq!(inspect["HostConfig"]["CgroupnsMode"], "private");

    let (status, body) = h
        .create(
            "",
            &json!({"Image": "alpine", "HostConfig": {"ShmSize": 1_048_576, "IpcMode": "none"}}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = body["Id"].as_str().expect("Id");
    let (_, inspect) = h
        .call(ApiRequest::new(
            Method::GET,
            &format!("/containers/{id}/json"),
        ))
        .await;
    assert_eq!(inspect["HostConfig"]["ShmSize"], 1_048_576);
    assert_eq!(inspect["HostConfig"]["IpcMode"], "none");
}

/// Moby's `TestCreateByImageID`.
#[tokio::test]
async fn images_are_found_by_id_and_malformed_references_are_invalid() {
    let h = harness();
    let hex = IMAGE_ID.trim_start_matches("sha256:");
    for image in [IMAGE_ID, hex, &hex[..12]] {
        let (status, body) = h.create("", &json!({"Image": image})).await;
        assert_eq!(status, StatusCode::CREATED, "{image}: {body}");
    }
    let (status, body) = h
        .create("", &json!({"Image": format!("busybox:{IMAGE_ID}")}))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(message(&body), "invalid reference format");

    let (status, body) = h
        .create("", &json!({"Image": format!("busybox:{hex}")}))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(message(&body), format!("No such image: busybox:{hex}"));

    let (status, body) = h.create("", &json!({"Image": "Busybox"})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

/// Moby's `TestCreateDifferentPlatform` and `TestCreatePlatformSpecificImageNoPlatform`.
#[tokio::test]
async fn platforms_are_matched_strictly_when_requested() {
    let h = harness();
    let busybox = json!({"Image": "busybox:latest"});
    for platform in [
        "linux/arm64",
        "linux/arm64/v8",
        "linux/aarch64",
        "arm64",
        "linux",
    ] {
        let (status, body) = h.create(&format!("?platform={platform}"), &busybox).await;
        assert_eq!(status, StatusCode::CREATED, "{platform}: {body}");
        assert_eq!(body["Warnings"], json!([]), "{platform}");
    }
    for (platform, shown) in [
        ("linuxDifferentOS/arm64/v8", "linuxdifferentos/arm64/v8"),
        ("linux/arm64DifferentArch", "linux/arm64differentarch"),
        ("linux/amd64", "linux/amd64"),
        ("windows/arm64", "windows/arm64"),
    ] {
        let (status, body) = h.create(&format!("?platform={platform}"), &busybox).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{platform}: {body}");
        assert_eq!(
            message(&body),
            format!(
                "image with reference busybox:latest was found but does not provide the \
                 specified platform ({shown})"
            )
        );
    }
    // A missing image stays "No such image".
    let (status, body) = h
        .create("?platform=linux/arm64", &json!({"Image": "nosuchimage"}))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(message(&body), "No such image: nosuchimage:latest");

    for platform in ["linux/*", "nonsense", "linux/arm64/v8/x"] {
        let (status, body) = h.create(&format!("?platform={platform}"), &busybox).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{platform}: {body}");
    }

    // Without a platform, an image for another architecture is used, with Moby's warning.
    let (status, body) = h.create("", &json!({"Image": "amd64-only"})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(
        body["Warnings"],
        json!([
            "The requested image's platform (linux/amd64) does not match the detected host \
             platform (linux/arm64/v8) and no specific platform was requested"
        ])
    );
    let (status, body) = h
        .create("?platform=linux/amd64", &json!({"Image": "amd64-only"}))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["Warnings"], json!([]));
}

/// Moby's `TestStopContainerWithTimeoutCancel`: a stop the client cancels keeps the container
/// running until its timeout, then kills it.
#[tokio::test(start_paused = true)]
async fn a_cancelled_stop_still_kills_after_its_timeout() {
    let h = harness();
    h.run("stubborn", &["ignore-term"]).await;
    h.cancel("/containers/stubborn/stop?t=3", Duration::from_secs(1))
        .await;
    assert_eq!(h.inspect("stubborn").await["State"]["Running"], true);

    tokio::time::sleep(Duration::from_secs(3)).await;
    let state = &h.inspect("stubborn").await["State"];
    assert_eq!(state["Running"], false, "{state}");
    assert_eq!(state["ExitCode"], 128 + 9);
}

/// Moby's `TestContainerRestartWithCancelledRequest`: the restart finishes (stop, kill, start)
/// after the client gave up.
#[tokio::test(start_paused = true)]
async fn a_cancelled_restart_still_starts_the_container_again() {
    let h = harness();
    let id = h.run("stubborn", &["ignore-term"]).await;
    let (_, mut events) = h
        .api
        .events()
        .subscribe(EventFilter::default(), Window::default());
    h.cancel(
        "/containers/stubborn/restart?t=1",
        Duration::from_millis(100),
    )
    .await;

    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(h.runtime.starts(&id), 2);
    assert_eq!(h.inspect("stubborn").await["State"]["Running"], true);
    let mut actions = Vec::new();
    while let Ok(Some(event)) = tokio::time::timeout(Duration::from_millis(1), events.next()).await
    {
        actions.push(event.action);
    }
    assert!(actions.iter().any(|a| a == "restart"), "{actions:?}");
}

/// A removal the client cancels still completes.
#[tokio::test(start_paused = true)]
async fn a_cancelled_forced_removal_completes() {
    let h = harness();
    h.run("stubborn", &["ignore-term"]).await;
    let request = h.api.handle(ApiRequest::new(
        Method::DELETE,
        "/containers/stubborn?force=1",
    ));
    drop(request);
    // Not polled at all: nothing happened.
    assert_eq!(h.inspect("stubborn").await["State"]["Running"], true);

    let request = h.api.handle(ApiRequest::new(
        Method::DELETE,
        "/containers/stubborn?force=1",
    ));
    let _ = tokio::time::timeout(Duration::from_millis(1), request).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let (status, _) = h
        .call(ApiRequest::new(Method::GET, "/containers/stubborn/json"))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// `docker ps -s` and `docker inspect -s` report the runtime's sizes (Moby's
/// `TestPsListContainersSize`); without `size` they are absent.
#[tokio::test]
async fn sizes_come_from_the_runtime() {
    use super::fake::{FAKE_IMAGE_SIZE, FAKE_RW_SIZE};
    let h = harness();
    let id = h.run("web", &["sleep", "60"]).await;
    let (_, list) = h
        .call(ApiRequest::new(Method::GET, "/containers/json?size=1"))
        .await;
    assert_eq!(list[0]["SizeRw"], FAKE_RW_SIZE);
    assert_eq!(list[0]["SizeRootFs"], FAKE_RW_SIZE + FAKE_IMAGE_SIZE);
    let (_, list) = h
        .call(ApiRequest::new(Method::GET, "/containers/json"))
        .await;
    assert!(list[0].get("SizeRw").is_none(), "{list}");

    let (_, inspect) = h
        .call(ApiRequest::new(
            Method::GET,
            &format!("/containers/{id}/json?size=1"),
        ))
        .await;
    assert_eq!(inspect["SizeRw"], FAKE_RW_SIZE);
    assert_eq!(inspect["SizeRootFs"], FAKE_RW_SIZE + FAKE_IMAGE_SIZE);
    assert!(h.inspect(&id).await.get("SizeRw").is_none());
}

/// Moby's `TestCreateLinkToNonExistingContainer` and `TestContainerAPICreateEmptyConfig`, and
/// the port checks of `TestContainerAPIBadPort` and `TestContainerAPIInvalidPortSyntax`.
#[tokio::test]
async fn links_ports_and_empty_configs_are_checked_like_moby() {
    let h = harness();
    let (status, body) = h
        .create(
            "",
            &json!({"Image": "busybox", "HostConfig": {"Links": ["no-such-container"]}}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        message(&body),
        "could not get container for no-such-container: No such container: no-such-container"
    );

    // The Go client sends `&container.Config{}` with its empty fields: a config without a
    // command. A body without any config field has no config at all (`TestAPIErrorJSON`).
    let (status, body) = h
        .create(
            "",
            &json!({"Hostname": "", "Image": "", "Cmd": null, "HostConfig": {}}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(message(&body), "no command specified");
    for empty in [
        json!({}),
        json!({"HostConfig": {}, "NetworkingConfig": null, "Bogus": 1}),
    ] {
        let (status, body) = h.create("", &empty).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{empty}");
        assert_eq!(
            message(&body),
            "config cannot be empty in order to create a container"
        );
    }
    let (status, body) = h.create("", &json!({"image": "busybox"})).await;
    assert_ne!(
        message(&body),
        "config cannot be empty in order to create a container",
        "Go matches field names without regard to case ({status})"
    );

    let (status, body) = h
        .create(
            "",
            &json!({"Image": "busybox", "HostConfig": {
                "PortBindings": {"8080/tcp": [{"HostIp": "", "HostPort": "aa80"}]}}}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(message(&body), "invalid port specification: \"aa80\"");

    let (status, body) = h
        .create(
            "",
            &json!({"Image": "busybox", "HostConfig": {
                "NetworkMode": "default", "PortBindings": {"19039;1230": [{}]}}}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(message(&body).contains("invalid port"), "{body}");

    let (status, body) = h
        .create(
            "",
            &json!({"Image": "busybox", "Hostname": "h",
                    "HostConfig": {"NetworkMode": "container:web"}}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        message(&body),
        "conflicting options: hostname and the network mode"
    );
}

/// Moby's `TestRunModeIpcContainerNotExists` and friends: `container:<name>` IPC and PID modes
/// are checked when the container starts, never as a 404 at create (the CLI would pull).
#[tokio::test]
async fn shared_ipc_and_pid_namespaces_are_checked_at_start() {
    // Moby's TestPIDModeContainer, TestRunModeIpcContainerNotExists and
    // TestRunModePIDContainerNotExists.
    let h = harness();
    let start = |reference: String| {
        let request = ApiRequest::new(Method::POST, &format!("/containers/{reference}/start"));
        h.call(request)
    };
    // A missing container is refused at create, as a bad request (not a missing image).
    for field in ["IpcMode", "PidMode"] {
        let (status, body) = h
            .create(
                "",
                &json!({"Image": "alpine", "Cmd": ["top"],
                        "HostConfig": {field: "container:abcd1234"}}),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(message(&body), "No such container: abcd1234");
    }
    let (status, body) = h
        .create("?name=donor", &json!({"Image": "alpine", "Cmd": ["top"]}))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let donor = body["Id"].as_str().expect("Id").to_owned();
    for (name, field) in [("pid-user", "PidMode"), ("ipc-user", "IpcMode")] {
        let (status, body) = h
            .create(
                &format!("?name={name}"),
                &json!({"Image": "alpine", "Cmd": ["top"],
                        "HostConfig": {field: "container:donor"}}),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        // Stored by ID, so renaming the donor keeps the link.
        assert_eq!(
            h.inspect(name).await["HostConfig"][field],
            format!("container:{donor}")
        );
    }
    // The donor's state is checked at start; failures there are system errors.
    let (status, body) = start("pid-user".to_owned()).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(
        message(&body),
        format!("failed to join PID namespace: container {donor} is not running")
    );
    let (status, body) = start("donor".to_owned()).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, body) = start("pid-user".to_owned()).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    // A donor removed after the create.
    let (status, body) = h
        .call(ApiRequest::new(
            Method::DELETE,
            &format!("/containers/{donor}?force=1"),
        ))
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, body) = start("ipc-user".to_owned()).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(
        message(&body),
        format!("failed to join IPC namespace: No such container: {donor}")
    );
}

/// `docker container prune`: what is not running goes (Moby's `ContainersPrune`); `prune` is
/// a container route of its own, not a container named `prune`.
#[tokio::test]
async fn prune_removes_containers_that_are_not_running() {
    let h = harness();
    let running = h.run("running", &["top"]).await;
    let (status, body) = h
        .create(
            "?name=labelled",
            &json!({"Image": "alpine", "Cmd": ["top"], "Labels": {"keep": "yes"}}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = h
        .create("?name=stopped", &json!({"Image": "alpine", "Cmd": ["top"]}))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let stopped = body["Id"].as_str().expect("Id").to_owned();

    let (status, body) = h
        .call(ApiRequest::new(
            Method::POST,
            "/containers/prune?filters=%7B%22status%22%3A%5B%22exited%22%5D%7D",
        ))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(message(&body), "invalid filter 'status'");

    let (status, body) = h
        .call(ApiRequest::new(
            Method::POST,
            "/v1.51/containers/prune?filters=%7B%22label!%22%3A%5B%22keep%3Dyes%22%5D%7D",
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["ContainersDeleted"], json!([stopped]));
    assert!(body["SpaceReclaimed"].is_u64(), "{body}");
    h.inspect(&running).await;
    h.inspect("labelled").await;

    let (status, body) = h
        .call(ApiRequest::new(Method::POST, "/containers/prune"))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["ContainersDeleted"].as_array().map(Vec::len), Some(1));
    let (status, body) = h
        .call(ApiRequest::new(Method::POST, "/containers/prune"))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        json!({"ContainersDeleted": null, "SpaceReclaimed": 0})
    );
    h.inspect(&running).await;
}

/// `docker diff`: the runtime's changes as Moby encodes them.
#[tokio::test]
async fn changes_come_from_the_runtime() {
    let h = harness();
    let id = h.run("diffed", &["top"]).await;
    let (status, body) = h
        .call(ApiRequest::new(
            Method::GET,
            &format!("/containers/{id}/changes"),
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        json!([{"Path": "/foo", "Kind": 1}, {"Path": "/foo/bar", "Kind": 1}])
    );
    let (status, body) = h
        .call(ApiRequest::new(Method::GET, "/containers/missing/changes"))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(message(&body), "No such container: missing");
    let (status, _) = h
        .call(ApiRequest::new(
            Method::POST,
            &format!("/containers/{id}/changes"),
        ))
        .await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
}

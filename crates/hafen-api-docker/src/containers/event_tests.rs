//! The events of existing operations as `GET /events` reports them, end to end through
//! [`Api::handle`] on the fake runtime and network driver: the scenarios of Moby's
//! `DockerCLIEventSuite` (attach, resize, volume and network lifecycles, several networks) and
//! `TestEventsVolumeCreate`.

use std::fmt::Write as _;
use std::time::SystemTime;

use hafen_core::events::unix_nanos;
use http_body_util::BodyExt as _;
use hyper::{Method, StatusCode};
use serde_json::{Value, json};

use super::fake::FakeRuntime;
use crate::networks::fake::FakeNetwork;
use crate::{Api, ApiRequest, ApiResponse, Engine, SystemState};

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
    api: Api<Running, FakeRuntime, crate::NoImageStore, FakeNetwork>,
    since: i64,
}

fn harness() -> Harness {
    Harness {
        api: Api::with_network(
            hafen_core::host::Host::detect(),
            Running,
            FakeRuntime::default(),
            FakeNetwork::default(),
        ),
        since: unix_nanos(SystemTime::now()),
    }
}

/// `filters` as a query value (`{"type":["volume"]}` percent-encoded).
fn encode(filters: &Value) -> String {
    let mut encoded = String::new();
    for byte in filters.to_string().bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

/// `seconds.nanoseconds`, as the `docker` CLI sends `since` and `until`.
fn timestamp(nanos: i64) -> String {
    format!(
        "{}.{:09}",
        nanos.div_euclid(1_000_000_000),
        nanos.rem_euclid(1_000_000_000)
    )
}

async fn body_bytes(response: ApiResponse) -> Vec<u8> {
    response
        .into_body()
        .collect()
        .await
        .expect("infallible")
        .to_bytes()
        .to_vec()
}

impl Harness {
    async fn call(&self, request: ApiRequest) -> (StatusCode, Value) {
        let response = self.api.handle(request).await;
        let status = response.status();
        let bytes = body_bytes(response).await;
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).expect("JSON body")
        };
        (status, body)
    }

    async fn ok(&self, method: Method, target: &str, body: Option<Value>) -> Value {
        let mut request = ApiRequest::new(method, target);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let (status, body) = self.call(request).await;
        assert!(status.is_success(), "{target}: {status} {body}");
        body
    }

    async fn create(&self, name: &str, body: Value) -> String {
        let created = self
            .ok(
                Method::POST,
                &format!("/v1.51/containers/create?name={name}"),
                Some(body),
            )
            .await;
        created["Id"].as_str().expect("Id").to_owned()
    }

    async fn start(&self, reference: &str) {
        self.ok(
            Method::POST,
            &format!("/containers/{reference}/start"),
            None,
        )
        .await;
    }

    async fn wait(&self, reference: &str) {
        self.ok(Method::POST, &format!("/containers/{reference}/wait"), None)
            .await;
    }

    /// The events since the harness was made until now that `filters` selects, as
    /// `docker events --since … --until …` reads them.
    async fn events(&self, filters: &Value) -> Vec<Value> {
        let until = unix_nanos(SystemTime::now());
        let target = format!(
            "/v1.51/events?since={}&until={}&filters={}",
            timestamp(self.since),
            timestamp(until),
            encode(filters)
        );
        let response = self.api.handle(ApiRequest::new(Method::GET, &target)).await;
        assert_eq!(response.status(), StatusCode::OK);
        String::from_utf8(body_bytes(response).await)
            .expect("UTF-8")
            .lines()
            .map(|line| serde_json::from_str(line).expect("JSON line"))
            .collect()
    }
}

fn actions(events: &[Value]) -> Vec<&str> {
    events
        .iter()
        .map(|event| event["Action"].as_str().expect("Action"))
        .collect()
}

#[tokio::test]
async fn a_foreground_run_attaches_before_it_starts() {
    // `docker run --rm busybox true`: TestEventsContainerEvents, TestEventsTimestampFormats.
    let h = harness();
    let id = h
        .create(
            "events-test",
            json!({"Image": "busybox", "Cmd": ["true"], "AttachStdout": true,
                   "HostConfig": {"AutoRemove": true}}),
        )
        .await;
    let attached = h
        .api
        .handle(ApiRequest::new(
            Method::POST,
            &format!("/containers/{id}/attach?stream=1&stdout=1&stderr=1"),
        ))
        .await;
    assert_eq!(attached.status(), StatusCode::OK);
    h.start(&id).await;
    body_bytes(attached).await;
    let mut events = Vec::new();
    for _ in 0..100 {
        events = h
            .events(&json!({"container": ["events-test"], "type": ["container"]}))
            .await;
        if actions(&events).contains(&"destroy") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(
        actions(&events),
        ["create", "attach", "start", "die", "destroy"]
    );
    let attach = &events[1];
    assert_eq!(attach["Actor"]["ID"], id.as_str());
    assert_eq!(attach["Actor"]["Attributes"]["name"], "events-test");
    assert_eq!(attach["Actor"]["Attributes"]["image"], "busybox");
    assert_eq!(attach["status"], "attach");
}

#[tokio::test]
async fn a_container_filter_selects_only_its_own_events() {
    // TestEventsFilterContainer: create, attach, start, die by name and by ID, no network or
    // volume events of the same run.
    let h = harness();
    let id = h
        .create(
            "container_1",
            json!({"Image": "busybox", "Cmd": ["true"], "Volumes": {"/data": {}}}),
        )
        .await;
    let attached = h
        .api
        .handle(ApiRequest::new(
            Method::POST,
            &format!("/containers/{id}/attach?stream=1&stdout=1"),
        ))
        .await;
    h.start(&id).await;
    body_bytes(attached).await;
    h.wait(&id).await;
    for reference in ["container_1", id.as_str()] {
        let events = h.events(&json!({"container": [reference]})).await;
        assert_eq!(actions(&events), ["create", "attach", "start", "die"]);
        assert!(events.iter().all(|e| e["Actor"]["ID"] == id.as_str()));
    }
}

#[tokio::test]
async fn resize_publishes_the_new_size() {
    // TestEventsResize.
    let h = harness();
    let id = h
        .create(
            "resized",
            json!({"Image": "busybox", "Cmd": ["sleep", "60"], "Tty": true}),
        )
        .await;
    h.start(&id).await;
    h.ok(
        Method::POST,
        &format!("/containers/{id}/resize?h=80&w=24"),
        None,
    )
    .await;
    let events = h
        .events(&json!({"container": [id], "event": ["resize"]}))
        .await;
    assert_eq!(actions(&events), ["resize"]);
    let attributes = &events[0]["Actor"]["Attributes"];
    assert_eq!(attributes["height"], "80");
    assert_eq!(attributes["width"], "24");
    assert_eq!(attributes["name"], "resized");

    // A failed resize publishes nothing.
    let stopped = h
        .create("stopped", json!({"Image": "busybox", "Cmd": ["true"]}))
        .await;
    let (status, _) = h
        .call(ApiRequest::new(
            Method::POST,
            &format!("/containers/{stopped}/resize?h=80&w=24"),
        ))
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let events = h.events(&json!({"event": ["resize"]})).await;
    assert_eq!(events.len(), 1);
}

#[tokio::test]
async fn a_volume_is_created_mounted_unmounted_and_destroyed() {
    // TestVolumeEvents, TestEventsFilterVolumeID, TestEventsVolumeCreate.
    let h = harness();
    h.ok(
        Method::POST,
        "/volumes/create",
        Some(json!({"Name": "test-event-volume-local"})),
    )
    .await;
    let id = h
        .create(
            "test-volume-container",
            json!({"Image": "busybox", "Cmd": ["true"],
                   "HostConfig": {"Binds": ["test-event-volume-local:/foo"]}}),
        )
        .await;
    // Another container on the same volume creates nothing.
    h.create(
        "second",
        json!({"Image": "busybox", "HostConfig": {"Mounts": [
            {"Type": "volume", "Source": "test-event-volume-local", "Target": "/tmp/foo"}
        ]}}),
    )
    .await;
    let created = h
        .events(&json!({"type": ["volume"], "event": ["create"],
                        "volume": ["test-event-volume-local"]}))
        .await;
    assert_eq!(created.len(), 1, "{created:?}");
    assert_eq!(
        created[0]["Actor"]["Attributes"],
        json!({"driver": "local"})
    );

    h.start(&id).await;
    h.wait(&id).await;
    h.ok(
        Method::DELETE,
        "/containers/test-volume-container?force=1",
        None,
    )
    .await;
    h.ok(Method::DELETE, "/containers/second", None).await;
    h.ok(Method::DELETE, "/volumes/test-event-volume-local", None)
        .await;

    let events = h
        .events(&json!({"volume": ["test-event-volume-local"]}))
        .await;
    assert_eq!(actions(&events), ["create", "mount", "unmount", "destroy"]);
    assert!(events.iter().all(|e| e["Type"] == "volume"
        && e["Actor"]["ID"] == "test-event-volume-local"
        && e.get("status").is_none()));
    assert_eq!(
        events[1]["Actor"]["Attributes"],
        json!({"driver": "local", "container": id, "destination": "/foo",
               "read/write": "true", "propagation": ""})
    );
    assert_eq!(
        events[2]["Actor"]["Attributes"],
        json!({"driver": "local", "container": id})
    );
    assert_eq!(events[3]["Actor"]["Attributes"], json!({"driver": "local"}));
}

#[tokio::test]
async fn anonymous_volumes_and_prune_publish_their_events() {
    let h = harness();
    let id = h
        .create(
            "anonymous",
            json!({"Image": "busybox", "Cmd": ["true"], "Volumes": {"/data": {}}}),
        )
        .await;
    h.ok(Method::DELETE, &format!("/containers/{id}?v=1"), None)
        .await;
    h.ok(Method::POST, "/volumes/create", Some(json!({}))).await;
    let pruned = h.ok(Method::POST, "/volumes/prune", None).await;
    let pruned_name = pruned["VolumesDeleted"][0].as_str().expect("pruned");

    let events = h.events(&json!({"type": ["volume"]})).await;
    assert_eq!(
        actions(&events),
        ["create", "destroy", "create", "destroy", "prune"]
    );
    assert_eq!(events[0]["Actor"]["ID"], events[1]["Actor"]["ID"]);
    assert_eq!(events[3]["Actor"]["ID"], pruned_name);
    assert_eq!(events[4]["Actor"]["ID"], "");
    assert_eq!(events[4]["Actor"]["Attributes"], json!({"reclaimed": "0"}));
}

#[tokio::test]
async fn a_network_is_created_connected_disconnected_and_destroyed() {
    // TestNetworkEvents, TestEventsFilterNetworkID, TestEventsFilterVolumeAndNetworkType.
    let h = harness();
    let created = h
        .ok(
            Method::POST,
            "/networks/create",
            Some(json!({"Name": "test-event-network-local"})),
        )
        .await;
    let network = created["Id"].as_str().expect("Id").to_owned();
    h.ok(
        Method::POST,
        "/volumes/create",
        Some(json!({"Name": "test-event-volume-type"})),
    )
    .await;
    let by_name = h
        .events(&json!({"network": ["test-event-network-local"]}))
        .await;
    assert_eq!(actions(&by_name), ["create"]);
    assert_eq!(
        by_name[0]["Actor"]["Attributes"],
        json!({"name": "test-event-network-local", "type": "bridge"})
    );
    let both = h.events(&json!({"type": ["volume", "network"]})).await;
    assert_eq!(actions(&both), ["create", "create"]);

    let id = h
        .create(
            "test-network-container",
            json!({"Image": "busybox", "Cmd": ["true"],
                   "HostConfig": {"NetworkMode": "test-event-network-local"}}),
        )
        .await;
    h.start(&id).await;
    h.wait(&id).await;
    h.ok(
        Method::DELETE,
        "/containers/test-network-container?force=1",
        None,
    )
    .await;
    h.ok(Method::DELETE, "/networks/test-event-network-local", None)
        .await;

    let events = h.events(&json!({"network": [&network]})).await;
    assert_eq!(
        actions(&events),
        ["create", "connect", "disconnect", "destroy"]
    );
    for event in &events[1..3] {
        assert_eq!(
            event["Actor"]["Attributes"],
            json!({"name": "test-event-network-local", "type": "bridge", "container": id})
        );
    }
    // The container's own events stay apart from its network's.
    let container = h.events(&json!({"container": [&id]})).await;
    assert_eq!(actions(&container), ["create", "start", "die", "destroy"]);
}

#[tokio::test]
async fn a_stop_disconnects_every_network() {
    // TestEventsContainerWithMultiNetwork.
    let h = harness();
    for name in ["test-event-network-local-1", "test-event-network-local-2"] {
        h.ok(
            Method::POST,
            "/networks/create",
            Some(json!({"Name": name})),
        )
        .await;
    }
    let id = h
        .create(
            "test-network-container",
            json!({"Image": "busybox", "Cmd": ["sleep", "60"], "Tty": true,
                   "HostConfig": {"NetworkMode": "test-event-network-local-1"}}),
        )
        .await;
    h.start(&id).await;
    h.ok(
        Method::POST,
        "/networks/test-event-network-local-2/connect",
        Some(json!({"Container": "test-network-container"})),
    )
    .await;
    let connected = h
        .events(&json!({"type": ["network"], "event": ["connect"]}))
        .await;
    assert_eq!(connected.len(), 2, "start and the live connect");

    h.ok(
        Method::POST,
        "/containers/test-network-container/stop?t=1",
        None,
    )
    .await;
    let disconnected = h
        .events(&json!({"type": ["network"], "event": ["disconnect"]}))
        .await;
    let mut names: Vec<&str> = disconnected
        .iter()
        .map(|e| e["Actor"]["Attributes"]["name"].as_str().expect("name"))
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        ["test-event-network-local-1", "test-event-network-local-2"]
    );

    // Connecting or disconnecting a stopped container only changes its configuration.
    h.ok(
        Method::POST,
        "/networks/test-event-network-local-2/disconnect",
        Some(json!({"Container": "test-network-container"})),
    )
    .await;
    h.ok(
        Method::POST,
        "/networks/test-event-network-local-2/connect",
        Some(json!({"Container": "test-network-container"})),
    )
    .await;
    let all = h.events(&json!({"type": ["network"]})).await;
    assert_eq!(
        actions(&all),
        [
            "create",
            "create",
            "connect",
            "connect",
            "disconnect",
            "disconnect"
        ]
    );
}

#[tokio::test]
async fn the_default_network_and_host_mode_connect_too() {
    let h = harness();
    let bridge = h
        .create("plain", json!({"Image": "busybox", "Cmd": ["true"]}))
        .await;
    let host = h
        .create(
            "host",
            json!({"Image": "busybox", "Cmd": ["true"], "HostConfig": {"NetworkMode": "host"}}),
        )
        .await;
    for id in [&bridge, &host] {
        h.start(id).await;
        h.wait(id).await;
    }
    let events = h.events(&json!({"type": ["network"]})).await;
    let seen: Vec<(&str, &str, &str)> = events
        .iter()
        .map(|e| {
            let attributes = &e["Actor"]["Attributes"];
            (
                e["Action"].as_str().expect("Action"),
                attributes["name"].as_str().expect("name"),
                attributes["container"].as_str().expect("container"),
            )
        })
        .collect();
    assert_eq!(
        seen,
        [
            ("connect", "bridge", bridge.as_str()),
            ("disconnect", "bridge", bridge.as_str()),
            ("connect", "host", host.as_str()),
            ("disconnect", "host", host.as_str()),
        ]
    );
    assert_eq!(events[2]["Actor"]["Attributes"]["type"], "host");
}

#[tokio::test]
async fn network_prune_publishes_destroy_and_prune() {
    let h = harness();
    let created = h
        .ok(
            Method::POST,
            "/networks/create",
            Some(json!({"Name": "unused"})),
        )
        .await;
    let pruned = h.ok(Method::POST, "/networks/prune", None).await;
    assert_eq!(pruned["NetworksDeleted"], json!(["unused"]));
    let events = h.events(&json!({"type": ["network"]})).await;
    assert_eq!(actions(&events), ["create", "destroy", "prune"]);
    assert_eq!(events[1]["Actor"]["ID"], created["Id"]);
    assert_eq!(events[2]["Actor"]["ID"], "");
    assert_eq!(events[2]["Actor"]["Attributes"], json!({"reclaimed": "0"}));
}

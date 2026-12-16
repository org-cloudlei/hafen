//! `GET /containers/{id}/stats` end to end through [`Api::handle`], on the fake runtime and
//! network, with tokio's clock paused: every round of the collector is one second of virtual
//! time, so the tests see exactly how often it samples.

use std::time::Duration;

use http_body_util::BodyExt as _;
use hyper::{Method, StatusCode};
use serde_json::{Value, json};

use super::NetworkTarget;
use crate::containers::fake::FakeRuntime;
use crate::networks::fake::FakeNetwork;
use crate::{Api, ApiRequest, ApiResponse, Engine, NoImageStore, SystemState};

/// The VM's memory in the tests (`/info`'s `MemTotal`).
const MEMORY: u64 = 2 * 1024 * 1024 * 1024;

struct Running;

impl Engine for Running {
    fn system(&self) -> SystemState {
        SystemState {
            vm_state: "running".to_owned(),
            memory_bytes: MEMORY,
            cpus: 2,
            ..SystemState::default()
        }
    }
}

struct Harness {
    api: Api<Running, FakeRuntime, NoImageStore, FakeNetwork>,
    runtime: FakeRuntime,
}

fn harness() -> Harness {
    let runtime = FakeRuntime::default();
    Harness {
        api: Api::with_network(
            hafen_core::host::Host::detect(),
            Running,
            runtime.clone(),
            FakeNetwork::default(),
        ),
        runtime,
    }
}

impl Harness {
    async fn request(&self, method: Method, target: &str, body: Option<Value>) -> ApiResponse {
        let mut request = ApiRequest::new(method, target);
        if let Some(body) = body {
            request = request.json(&body);
        }
        self.api.handle(request).await
    }

    /// Creates and starts container `name` with `body`; returns its ID.
    async fn run(&self, name: &str, body: Value) -> String {
        let response = self
            .request(
                Method::POST,
                &format!("/v1.51/containers/create?name={name}"),
                Some(body),
            )
            .await;
        assert_eq!(response.status(), StatusCode::CREATED);
        let id = json_body(response).await["Id"]
            .as_str()
            .expect("Id")
            .to_owned();
        let response = self
            .request(Method::POST, &format!("/containers/{id}/start"), None)
            .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        id
    }

    async fn stats(&self, target: &str) -> ApiResponse {
        self.request(Method::GET, target, None).await
    }

    fn collector(&self) -> (Vec<(String, usize)>, bool) {
        self.api.containers.stats.snapshot()
    }
}

fn sleeper() -> Value {
    json!({"Image": "busybox", "Cmd": ["sleep", "1000"]})
}

async fn json_body(response: ApiResponse) -> Value {
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    serde_json::from_slice(&bytes).expect("JSON body")
}

/// The whole body, split into its JSON lines.
async fn lines(response: ApiResponse) -> Vec<Value> {
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    let text = String::from_utf8(bytes.to_vec()).expect("UTF-8");
    assert!(
        text.ends_with('\n'),
        "every sample ends with a newline: {text:?}"
    );
    text.lines()
        .map(|line| serde_json::from_str(line).expect("JSON line"))
        .collect()
}

/// The next sample of a streamed body.
async fn next(body: &mut crate::ApiBody) -> Option<Value> {
    let frame = body.frame().await?.expect("frame");
    let data = frame.into_data().expect("data");
    assert!(data.ends_with(b"\n"));
    Some(serde_json::from_slice(&data).expect("JSON sample"))
}

fn content_type(response: &ApiResponse) -> &str {
    response.headers()["content-type"].to_str().expect("ASCII")
}

/// Moby's empty sample (a container without a running task), as `json.Encoder` writes it.
fn empty_sample(name: &str, id: &str) -> Value {
    let cpu = json!({
        "cpu_usage": {"total_usage": 0, "usage_in_kernelmode": 0, "usage_in_usermode": 0},
        "throttling_data": {"periods": 0, "throttled_periods": 0, "throttled_time": 0}
    });
    json!({
        "name": name,
        "id": id,
        "read": "0001-01-01T00:00:00Z",
        "preread": "0001-01-01T00:00:00Z",
        "pids_stats": {},
        "blkio_stats": {
            "io_service_bytes_recursive": null,
            "io_serviced_recursive": null,
            "io_queue_recursive": null,
            "io_service_time_recursive": null,
            "io_wait_time_recursive": null,
            "io_merged_recursive": null,
            "io_time_recursive": null,
            "sectors_recursive": null
        },
        "num_procs": 0,
        "storage_stats": {},
        "cpu_stats": cpu,
        "precpu_stats": cpu,
        "memory_stats": {}
    })
}

#[tokio::test(start_paused = true)]
async fn missing_containers_are_not_found() {
    let h = harness();
    for target in [
        "/containers/nonexistent/stats",
        "/containers/nonexistent/stats?stream=false",
        "/containers/nonexistent/stats?stream=false&one-shot=true",
    ] {
        let response = h.stats(target).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{target}");
        assert_eq!(
            json_body(response).await,
            json!({"message": "No such container: nonexistent"})
        );
    }
    assert_eq!(h.collector(), (vec![], false));
}

#[tokio::test(start_paused = true)]
async fn stream_and_one_shot_together_are_invalid() {
    let h = harness();
    let id = h.run("both", sleeper()).await;
    for target in [
        format!("/containers/{id}/stats?one-shot=1"),
        format!("/containers/{id}/stats?stream=1&one-shot=1"),
    ] {
        let response = h.stats(&target).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{target}");
        assert_eq!(
            json_body(response).await,
            json!({"message": "cannot have stream=true and one-shot=true"})
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_stopped_container_answers_at_once_with_an_empty_sample() {
    let h = harness();
    let response = h
        .request(
            Method::POST,
            "/v1.51/containers/create?name=stopped",
            Some(json!({"Image": "busybox", "Cmd": ["ps"]})),
        )
        .await;
    let id = json_body(response).await["Id"]
        .as_str()
        .expect("Id")
        .to_owned();
    for query in ["stream=false", "stream=0&one-shot=1", "stream="] {
        let started = tokio::time::Instant::now();
        let response = h.stats(&format!("/containers/stopped/stats?{query}")).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(content_type(&response), "application/json");
        assert_eq!(
            lines(response).await,
            [empty_sample("/stopped", &id)],
            "{query}"
        );
        assert_eq!(started.elapsed(), Duration::ZERO, "{query}");
    }
    assert!(h.runtime.stats_rounds().is_empty(), "nothing sampled");
    assert_eq!(h.collector(), (vec![], false));
}

#[tokio::test(start_paused = true)]
async fn one_shot_samples_once_without_a_previous_sample() {
    let h = harness();
    let id = h.run("web", sleeper()).await;
    let started = tokio::time::Instant::now();
    let response = h
        .stats("/containers/web/stats?stream=false&one-shot=true")
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(content_type(&response), "application/json");
    let samples = lines(response).await;
    assert_eq!(
        started.elapsed(),
        Duration::ZERO,
        "no waiting for a second sample"
    );
    assert_eq!(samples.len(), 1);
    let sample = &samples[0];
    assert_eq!(sample["name"], "/web");
    assert_eq!(sample["id"], id.as_str());
    assert_eq!(sample["read"], "2027-01-15T08:00:01Z");
    assert_eq!(sample["preread"], "0001-01-01T00:00:00Z");
    assert_eq!(sample["cpu_stats"]["cpu_usage"]["total_usage"], 1_000_000);
    assert_eq!(sample["cpu_stats"]["system_cpu_usage"], 10_000_000);
    assert_eq!(sample["cpu_stats"]["online_cpus"], 2);
    assert_eq!(
        sample["precpu_stats"],
        empty_sample("", "")["precpu_stats"],
        "one-shot has no previous sample"
    );
    assert_eq!(
        sample["memory_stats"],
        json!({"usage": 4096, "stats": {"inactive_file": 1024}, "limit": MEMORY}),
        "memory.max is clamped to the VM's memory"
    );
    assert_eq!(sample["pids_stats"], json!({"current": 1}));
    // The default bridge gives the container eth0; the fake guest reports rx_bytes = pid.
    let networks = sample["networks"].as_object().expect("networks");
    assert_eq!(networks.keys().collect::<Vec<_>>(), ["eth0"]);
    let eth0 = &networks["eth0"];
    for key in [
        "rx_bytes",
        "rx_dropped",
        "rx_errors",
        "rx_packets",
        "tx_bytes",
        "tx_dropped",
        "tx_errors",
        "tx_packets",
    ] {
        assert!(eth0.get(key).is_some(), "{key} in {eth0}");
    }
    let targets = h.runtime.guest_rounds();
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0][0].interfaces, ["eth0"]);
    assert_eq!(eth0["rx_bytes"], u64::from(targets[0][0].pid));
    assert_eq!(
        h.collector(),
        (vec![], false),
        "one-shot needs no collector"
    );
}

#[tokio::test(start_paused = true)]
async fn without_streaming_the_second_sample_is_sent_with_the_first_as_previous() {
    let h = harness();
    let id = h.run("app", sleeper()).await;
    let started = tokio::time::Instant::now();
    let response = h.stats("/containers/app/stats?stream=false").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(content_type(&response), "application/json");
    let samples = lines(response).await;
    assert_eq!(samples.len(), 1, "exactly one sample");
    assert_eq!(
        started.elapsed(),
        Duration::from_secs(1),
        "two rounds, one interval"
    );
    let sample = &samples[0];
    assert_eq!(sample["id"], id.as_str());
    assert_eq!(sample["read"], "2027-01-15T08:00:02Z");
    assert_eq!(sample["preread"], "2027-01-15T08:00:01Z");
    assert_eq!(sample["cpu_stats"]["cpu_usage"]["total_usage"], 2_000_000);
    assert_eq!(
        sample["precpu_stats"]["cpu_usage"]["total_usage"],
        1_000_000
    );
    assert_eq!(sample["precpu_stats"]["system_cpu_usage"], 10_000_000);
    assert_eq!(sample["cpu_stats"]["system_cpu_usage"], 20_000_000);
    // The request is gone: the collector finishes its sleep, finds nobody, and stops.
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(h.collector(), (vec![], false));
    assert_eq!(
        h.runtime.stats_rounds().len(),
        2,
        "no sampling without subscribers"
    );
}

#[tokio::test(start_paused = true)]
async fn a_stream_sends_every_round_until_the_client_goes_away() {
    let h = harness();
    let id = h.run("live", sleeper()).await;
    let response = h.stats(&format!("/containers/{id}/stats")).await;
    assert_eq!(response.status(), StatusCode::OK);
    // No type of its own, as Go sniffs Moby's empty first flush.
    assert_eq!(content_type(&response), "text/plain; charset=utf-8");
    let mut body = response.into_body();
    let started = tokio::time::Instant::now();
    let first = next(&mut body).await.expect("first");
    assert_eq!(first["name"], "/live");
    assert_eq!(first["preread"], "0001-01-01T00:00:00Z");
    assert_eq!(first["precpu_stats"]["cpu_usage"]["total_usage"], 0);
    let second = next(&mut body).await.expect("second");
    let third = next(&mut body).await.expect("third");
    assert_eq!(second["precpu_stats"], first["cpu_stats"]);
    assert_eq!(second["preread"], first["read"]);
    assert_eq!(third["precpu_stats"], second["cpu_stats"]);
    assert_eq!(
        started.elapsed(),
        Duration::from_secs(2),
        "one round per second"
    );
    assert_eq!(h.collector(), (vec![(id.clone(), 1)], true));

    drop(body);
    tokio::task::yield_now().await;
    assert_eq!(h.collector(), (vec![], true), "unsubscribed at once");
    // The collector wakes once more from its sleep, finds nobody and stops.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(h.collector(), (vec![], false), "collector stopped");
    let rounds = h.runtime.stats_rounds().len();
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!(h.runtime.stats_rounds().len(), rounds, "idle: no sampling");
}

#[tokio::test(start_paused = true)]
async fn removing_the_container_ends_its_streams() {
    let h = harness();
    let id = h.run("gone", sleeper()).await;
    let streamed = h.stats("/containers/gone/stats").await;
    let waiting = h.stats("/containers/gone/stats?stream=false").await;
    let mut body = streamed.into_body();
    assert!(next(&mut body).await.is_some());

    let response = h.request(Method::DELETE, "/containers/gone", None).await;
    assert_eq!(
        response.status(),
        StatusCode::CONFLICT,
        "running: rm without -f fails"
    );
    assert!(next(&mut body).await.is_some(), "still streaming");

    let response = h
        .request(Method::DELETE, "/containers/gone?force=1", None)
        .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert!(next(&mut body).await.is_none(), "the stream ends");
    // The waiting request got its sample before the removal (two rounds passed).
    assert_eq!(lines(waiting).await.len(), 1);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(h.collector(), (vec![], false));
    assert!(
        h.runtime.stats_rounds().iter().flatten().all(|i| i == &id),
        "only the watched container was sampled"
    );
}

#[tokio::test(start_paused = true)]
async fn a_removal_before_the_second_sample_ends_the_request_without_one() {
    let h = harness();
    h.run("brief", sleeper()).await;
    let waiting = h.stats("/containers/brief/stats?stream=false").await;
    tokio::task::yield_now().await;
    let response = h
        .request(Method::DELETE, "/containers/brief?force=1", None)
        .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let bytes = waiting
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    assert!(bytes.is_empty(), "{bytes:?}");
}

#[tokio::test(start_paused = true)]
async fn one_round_samples_every_watched_container_together() {
    let h = harness();
    let a = h.run("aa", sleeper()).await;
    let b = h.run("bb", sleeper()).await;
    let mut first = h.stats("/containers/aa/stats").await.into_body();
    let mut second = h.stats("/containers/bb/stats").await.into_body();
    let mut third = h.stats("/containers/aa/stats").await.into_body();
    for _ in 0..3 {
        assert!(next(&mut first).await.is_some());
        assert!(next(&mut second).await.is_some());
        assert!(next(&mut third).await.is_some());
    }
    assert_eq!(
        h.collector(),
        (sorted(vec![(a.clone(), 2), (b.clone(), 1)]), true)
    );
    let rounds = h.runtime.stats_rounds();
    // The first request started the collector before the others subscribed.
    let mut last = rounds.last().expect("rounds").clone();
    last.sort();
    assert_eq!(last, sorted(vec![a, b]));
    assert_eq!(
        rounds.len(),
        h.runtime.guest_rounds().len(),
        "one guest call per round"
    );
}

fn sorted<T: Ord>(mut items: Vec<T>) -> Vec<T> {
    items.sort();
    items
}

#[tokio::test(start_paused = true)]
async fn a_stream_of_a_stopped_container_sends_empty_samples() {
    let h = harness();
    let id = h.run("halted", sleeper()).await;
    let response = h
        .request(Method::POST, "/containers/halted/stop?t=0", None)
        .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let mut body = h.stats("/containers/halted/stats").await.into_body();
    let started = tokio::time::Instant::now();
    for _ in 0..3 {
        let sample = next(&mut body).await.expect("sample");
        assert_eq!(sample, empty_sample("/halted", &id));
    }
    assert_eq!(started.elapsed(), Duration::from_secs(2));
    assert!(h.runtime.stats_rounds().is_empty(), "no task to ask for");
}

#[tokio::test(start_paused = true)]
async fn networks_follow_the_containers_endpoints() {
    let h = harness();
    let owner = h.run("owner", sleeper()).await;
    h.run(
        "joined",
        json!({"Image": "busybox", "Cmd": ["sleep", "1"],
               "HostConfig": {"NetworkMode": format!("container:{owner}")}}),
    )
    .await;
    h.run(
        "isolated",
        json!({"Image": "busybox", "Cmd": ["sleep", "1"], "HostConfig": {"NetworkMode": "none"}}),
    )
    .await;
    h.run(
        "disabled",
        json!({"Image": "busybox", "Cmd": ["sleep", "1"], "NetworkDisabled": true}),
    )
    .await;
    let one_shot = |name: &str| format!("/containers/{name}/stats?stream=0&one-shot=1");

    let joined = json_body(h.stats(&one_shot("joined")).await).await;
    assert_eq!(
        joined["networks"].as_object().expect("networks").len(),
        1,
        "the owner's eth0: {joined}"
    );
    let targets = h.runtime.guest_rounds();
    let NetworkTarget { pid, interfaces } = &targets[0][0];
    assert_eq!(interfaces, &["eth0"]);
    assert_eq!(joined["networks"]["eth0"]["rx_bytes"], u64::from(*pid));

    for name in ["isolated", "disabled"] {
        let sample = json_body(h.stats(&one_shot(name)).await).await;
        assert!(sample.get("networks").is_none(), "{name}: {sample}");
        assert!(sample["cpu_stats"]["system_cpu_usage"].is_u64(), "{name}");
    }
    let targets = h.runtime.guest_rounds();
    assert!(
        targets[1..].iter().all(Vec::is_empty),
        "no namespace to read: {targets:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_guest_without_read_stats_still_reports_the_cgroup() {
    let h = harness();
    h.run("old", sleeper()).await;
    h.runtime.set_guest_stats(Ok(false));
    let sample = json_body(
        h.stats("/containers/old/stats?stream=false&one-shot=true")
            .await,
    )
    .await;
    assert_eq!(sample["cpu_stats"]["cpu_usage"]["total_usage"], 1_000_000);
    assert!(sample["cpu_stats"].get("system_cpu_usage").is_none());
    assert!(sample["cpu_stats"].get("online_cpus").is_none());
    assert!(sample.get("networks").is_none());
    assert_eq!(sample["memory_stats"]["usage"], 4096);
}

#[tokio::test(start_paused = true)]
async fn guest_failures_fail_one_shot_and_empty_the_streamed_sample() {
    let h = harness();
    let id = h.run("broken", sleeper()).await;
    h.runtime
        .set_guest_stats(Err("cannot reach the guest".to_owned()));
    let response = h
        .stats("/containers/broken/stats?stream=false&one-shot=true")
        .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        json_body(response).await,
        json!({"message": "cannot reach the guest"})
    );
    let mut body = h.stats("/containers/broken/stats").await.into_body();
    assert_eq!(
        next(&mut body).await.expect("sample"),
        empty_sample("/broken", &id),
        "Moby publishes an empty sample when collecting fails"
    );
}

#[tokio::test(start_paused = true)]
async fn a_renamed_container_reports_its_new_name() {
    let h = harness();
    h.run("before", sleeper()).await;
    let mut body = h.stats("/containers/before/stats").await.into_body();
    assert_eq!(next(&mut body).await.expect("sample")["name"], "/before");
    let response = h
        .request(Method::POST, "/containers/before/rename?name=after", None)
        .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert_eq!(next(&mut body).await.expect("sample")["name"], "/after");
}

#[tokio::test(start_paused = true)]
async fn a_slow_client_skips_samples_instead_of_buffering_them() {
    let h = harness();
    h.run("slow", sleeper()).await;
    let mut body = h.stats("/containers/slow/stats").await.into_body();
    let first = next(&mut body).await.expect("first");
    // The client reads nothing for a minute.
    tokio::time::sleep(Duration::from_secs(60)).await;
    let later = next(&mut body).await.expect("later");
    let total = |sample: &Value| {
        sample["cpu_stats"]["cpu_usage"]["total_usage"]
            .as_u64()
            .expect("total")
    };
    // At most the channel's sample and the backlog wait; everything older was dropped.
    assert!(total(&later) - total(&first) <= 4_000_000, "{later}");
    let newest = next(&mut body).await.expect("newest");
    assert!(total(&newest) > total(&later));
}

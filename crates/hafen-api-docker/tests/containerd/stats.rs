//! `docker stats` in the VM: cgroup v2 statistics from containerd (`tasks.Metrics`, read by the
//! runc shim with youki), the guest's CPU time and the container's interface counters
//! (`ReadStats`). Mirrors Moby's `TestStats`, `TestAPIStatsNoStreamGetCpu` (on cgroup v2, which
//! Moby skips), `TestAPIStatsNetworkStats` and `TestGetStoppedContainerStats`.

use std::time::{Duration, Instant};

use http_body_util::BodyExt as _;
use hyper::{Method, StatusCode};
use serde_json::{Value, json};

use super::{MEMORY_BYTES, TestApi, call, create, post};
use hafen_api_docker::ApiRequest;

const LIMIT: u64 = 64 * 1024 * 1024;

/// The samples of one stats request, each a JSON line.
async fn samples(api: &TestApi, target: &str) -> Vec<Value> {
    let response = api.handle(ApiRequest::new(Method::GET, target)).await;
    assert_eq!(response.status(), StatusCode::OK, "{target}");
    assert_eq!(response.headers()["content-type"], "application/json");
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    let text = String::from_utf8(bytes.to_vec()).expect("UTF-8");
    text.lines()
        .map(|line| serde_json::from_str(line).expect("JSON sample"))
        .collect()
}

fn number(value: &Value, pointer: &str) -> u64 {
    value
        .pointer(pointer)
        .and_then(Value::as_u64)
        .unwrap_or_else(|| panic!("{pointer} in {value}"))
}

async fn remove(api: &TestApi, name: &str) {
    let (status, body) = call(
        api,
        ApiRequest::new(Method::DELETE, &format!("/containers/{name}?force=1")),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "rm {name}: {body}");
}

pub(super) async fn stats(api: &TestApi) {
    // Sends a few packets through the bridge's gateway (its ARP request at least, also without
    // egress), writes a file, then keeps a CPU busy.
    let script = "ping -c 2 -W 1 1.1.1.1; dd if=/dev/urandom of=/tmp/data bs=64k count=64; \
                  while :; do :; done";
    create(
        api,
        "busy",
        json!({"Cmd": ["sh", "-c", script], "HostConfig": {"Memory": LIMIT}}),
    )
    .await;
    assert_eq!(
        post(api, "/containers/busy/start").await.0,
        StatusCode::NO_CONTENT
    );
    // Let ping and dd finish.
    tokio::time::sleep(Duration::from_secs(3)).await;

    // One-shot: one sample, now, without a previous one.
    let started = Instant::now();
    let one = samples(api, "/containers/busy/stats?stream=false&one-shot=true").await;
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(one.len(), 1);
    let one = &one[0];
    assert_eq!(one["name"], "/busy");
    assert_ne!(one["read"], "0001-01-01T00:00:00Z", "{one}");
    assert_eq!(one["preread"], "0001-01-01T00:00:00Z");
    assert_eq!(one["precpu_stats"]["cpu_usage"]["total_usage"], 0);
    assert_eq!(number(one, "/memory_stats/limit"), LIMIT, "{one}");
    let usage = number(one, "/memory_stats/usage");
    assert!(usage > 0 && usage <= LIMIT, "{one}");
    assert!(number(one, "/memory_stats/stats/inactive_file") <= usage);
    assert!(number(one, "/pids_stats/current") >= 1, "{one}");
    assert!(number(one, "/cpu_stats/cpu_usage/total_usage") > 0, "{one}");
    assert!(number(one, "/cpu_stats/system_cpu_usage") > 0, "{one}");
    assert!(number(one, "/cpu_stats/online_cpus") >= 1, "{one}");
    let networks = one["networks"].as_object().expect("networks");
    assert_eq!(networks.keys().collect::<Vec<_>>(), ["eth0"], "{one}");
    assert!(
        number(one, "/networks/eth0/tx_packets") >= 1,
        "ARP and ping: {one}"
    );
    assert!(number(one, "/networks/eth0/tx_bytes") > 0, "{one}");

    // Without streaming: the second sample, with the first as the previous one; a busy loop
    // makes the CPU delta positive (the CPU percentage `docker stats` shows).
    let started = Instant::now();
    let two = samples(api, "/containers/busy/stats?stream=false").await;
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(900) && elapsed < Duration::from_secs(5),
        "{elapsed:?}"
    );
    assert_eq!(two.len(), 1);
    let two = &two[0];
    let cpu_delta = number(two, "/cpu_stats/cpu_usage/total_usage")
        - number(two, "/precpu_stats/cpu_usage/total_usage");
    let system_delta =
        number(two, "/cpu_stats/system_cpu_usage") - number(two, "/precpu_stats/system_cpu_usage");
    assert!(cpu_delta > 0 && system_delta > 0, "{two}");
    // Docker's CPU percentage, cpu_delta / system_delta * online_cpus * 100, above 50 %.
    let online = number(two, "/cpu_stats/online_cpus");
    assert!(
        u128::from(cpu_delta) * u128::from(online) * 100 > u128::from(system_delta) * 50,
        "a busy loop uses a CPU: {two}"
    );
    assert_ne!(two["preread"], "0001-01-01T00:00:00Z");
    remove(api, "busy").await;

    // Without a memory limit the limit is the VM's memory, as `/info` reports it.
    create(api, "free", json!({"Cmd": ["sleep", "60"]})).await;
    assert_eq!(
        post(api, "/containers/free/start").await.0,
        StatusCode::NO_CONTENT
    );
    let one = samples(api, "/containers/free/stats?stream=false&one-shot=true").await;
    assert_eq!(number(&one[0], "/memory_stats/limit"), MEMORY_BYTES);
    remove(api, "free").await;

    // A created container answers at once, with an empty sample.
    create(api, "idle", json!({"Cmd": ["ps"]})).await;
    let started = Instant::now();
    let empty = samples(api, "/containers/idle/stats?stream=false").await;
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(empty[0]["read"], "0001-01-01T00:00:00Z");
    assert_eq!(empty[0]["memory_stats"], json!({}));
    remove(api, "idle").await;

    // Network disabled: no networks.
    create(
        api,
        "offline",
        json!({"Cmd": ["sleep", "60"], "NetworkDisabled": true}),
    )
    .await;
    assert_eq!(
        post(api, "/containers/offline/start").await.0,
        StatusCode::NO_CONTENT
    );
    let one = samples(api, "/containers/offline/stats?stream=false&one-shot=true").await;
    assert!(one[0].get("networks").is_none(), "{}", one[0]);
    assert!(number(&one[0], "/memory_stats/usage") > 0);
    remove(api, "offline").await;
}

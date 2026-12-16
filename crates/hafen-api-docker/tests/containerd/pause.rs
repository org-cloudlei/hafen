//! `docker pause` in the VM: containerd's `tasks.Pause` freezes the container's cgroup (youki, the
//! cgroup v2 freezer), so a paused process makes no progress; `unpause` lets it go on; a stop
//! thaws the frozen task after its signal, so the process's own `SIGTERM` handler runs; `rm -f`
//! removes a paused container; and nothing can be exec'd while it is frozen. Mirrors Moby's
//! `TestPause`, `TestPauseStopPausedContainer` and `TestExecPausedContainer`.

use std::time::Duration;

use hyper::{Method, StatusCode};
use serde_json::json;

use super::{TestApi, call, create, inspect, post, raw_body};
use hafen_api_docker::ApiRequest;

/// How many `tick` lines the container logged so far.
async fn ticks(api: &TestApi, name: &str) -> usize {
    let log = raw_body(api, &format!("/containers/{name}/logs?stdout=1")).await;
    String::from_utf8_lossy(&log).matches("tick").count()
}

pub(super) async fn pause_and_unpause(api: &TestApi) {
    create(
        api,
        "ticker",
        json!({
            "StopSignal": "SIGTERM",
            "Cmd": ["/bin/sh", "-c", concat!(
                "trap 'exit 7' TERM; trap 'echo notified' USR1; ",
                "while true; do echo tick; sleep 0.1; done",
            )],
        }),
    )
    .await;
    let (status, body) = post(api, "/containers/ticker/start").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(ticks(api, "ticker").await > 0, "the ticker runs");

    let (status, body) = post(api, "/containers/ticker/pause").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "pause: {body}");
    let state = inspect(api, "ticker").await["State"].clone();
    assert_eq!(state["Status"], "paused", "{state}");
    assert_eq!(state["Paused"], true);
    assert_eq!(state["Running"], true);
    // Frozen: no progress (a line already on its way may still arrive).
    tokio::time::sleep(Duration::from_millis(300)).await;
    let frozen = ticks(api, "ticker").await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(ticks(api, "ticker").await, frozen, "a paused container ran");

    // Nothing runs inside a frozen container.
    let (status, body) = call(
        api,
        ApiRequest::new(Method::POST, "/containers/ticker/exec").json(&json!({"Cmd": ["true"]})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // A notification cannot make a frozen task run. The runtime must retain its paused
    // state, so an explicit unpause can deliver the pending signal.
    let (status, body) = post(api, "/containers/ticker/kill?signal=SIGUSR1").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "notify: {body}");
    assert_eq!(inspect(api, "ticker").await["State"]["Paused"], true);
    assert_eq!(ticks(api, "ticker").await, frozen);

    let (status, body) = post(api, "/containers/ticker/unpause").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "unpause: {body}");
    assert_eq!(inspect(api, "ticker").await["State"]["Status"], "running");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(ticks(api, "ticker").await > frozen, "unpause lets it run");

    let log = raw_body(api, "/containers/ticker/logs?stdout=1").await;
    assert!(String::from_utf8_lossy(&log).contains("notified"));

    // A stop thaws the frozen task after SIGTERM: the trap's exit code shows it arrived.
    let (status, body) = post(api, "/containers/ticker/pause").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, body) = post(api, "/containers/ticker/stop?t=5").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "stop: {body}");
    let state = inspect(api, "ticker").await["State"].clone();
    assert_eq!(state["Status"], "exited", "{state}");
    assert_eq!(state["Paused"], false);
    assert_eq!(state["ExitCode"], 7, "{state}");

    // `rm -f` removes a paused container.
    let (status, body) = post(api, "/containers/ticker/start").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, body) = post(api, "/containers/ticker/pause").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, body) = call(
        api,
        ApiRequest::new(Method::DELETE, "/containers/ticker?force=1"),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "rm -f: {body}");
}

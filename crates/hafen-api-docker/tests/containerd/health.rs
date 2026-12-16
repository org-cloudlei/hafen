//! Health checks in the VM: probes run as exec'd processes on containerd and youki with the
//! container's working directory, a container becomes healthy once its probe passes (what
//! Compose's `condition: service_healthy` waits for), a probe past its timeout is killed and
//! reported with its output, and a stopped container's check reads `unhealthy`. Mirrors Moby's
//! `TestHealthCheckWorkdir`, `TestHealthCheckProcessKilled` and the CLI health suite.

use std::time::{Duration, Instant};

use hyper::{Method, StatusCode};
use serde_json::{Value, json};

use super::{TestApi, call, create, inspect, post};
use hafen_api_docker::ApiRequest;

const MS: i64 = 1_000_000;

/// Polls the container's health until `done` holds for it, at most `timeout`.
async fn wait_for_health(
    api: &TestApi,
    name: &str,
    timeout: Duration,
    done: impl Fn(&Value) -> bool,
) -> Value {
    let started = Instant::now();
    loop {
        let body = inspect(api, name).await;
        let health = &body["State"]["Health"];
        if done(health) {
            return health.clone();
        }
        assert!(
            started.elapsed() < timeout,
            "{name}: health still {health} after {timeout:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn remove(api: &TestApi, name: &str) {
    let (status, body) = call(
        api,
        ApiRequest::new(Method::DELETE, &format!("/containers/{name}?force=1")),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "rm {name}: {body}");
}

pub(super) async fn healthchecks(api: &TestApi) {
    // Healthy once the main process is ready; the probe runs in the working directory.
    create(
        api,
        "healthy",
        json!({
            "Cmd": ["/bin/sh", "-c", "mkdir -p /srv/app; sleep 1; touch /srv/app/ready; exec sleep 60"],
            "WorkingDir": "/srv/app",
            "Healthcheck": {
                "Test": ["CMD-SHELL", "[ \"$PWD\" = /srv/app ] && test -f ready && echo ready"],
                "Interval": 200 * MS,
                "Retries": 30,
            },
        }),
    )
    .await;
    assert_eq!(inspect(api, "healthy").await["State"].get("Health"), None);
    let started = Instant::now();
    assert_eq!(
        post(api, "/containers/healthy/start").await.0,
        StatusCode::NO_CONTENT
    );
    let health = wait_for_health(api, "healthy", Duration::from_secs(30), |health| {
        health["Status"] == "healthy"
    })
    .await;
    eprintln!("healthy after {:?}", started.elapsed());
    let log = health["Log"].as_array().expect("log");
    let last = log.last().expect("a result");
    assert_eq!(last["ExitCode"], 0, "{health}");
    assert_eq!(last["Output"], "ready\n", "{health}");
    assert_eq!(health["FailingStreak"], 0);
    let (_, listed) = call(
        api,
        ApiRequest::new(
            Method::GET,
            "/containers/json?filters=%7B%22health%22%3A%5B%22healthy%22%5D%7D",
        ),
    )
    .await;
    assert_eq!(listed[0]["Names"][0], "/healthy", "{listed}");
    assert!(
        listed[0]["Status"]
            .as_str()
            .expect("status")
            .ends_with("(healthy)"),
        "{listed}"
    );

    // A stopped check reads unhealthy.
    assert_eq!(
        post(api, "/containers/healthy/stop?t=1").await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        inspect(api, "healthy").await["State"]["Health"]["Status"],
        "unhealthy"
    );
    remove(api, "healthy").await;

    // A probe past its timeout is killed; its output so far is kept.
    create(
        api,
        "stuck",
        json!({
            "Cmd": ["sleep", "60"],
            "Healthcheck": {
                "Test": ["CMD", "sh", "-c", "echo \"logs logs logs\"; sleep 60"],
                "Interval": 100 * MS,
                "Timeout": 500 * MS,
                "Retries": 1,
            },
        }),
    )
    .await;
    assert_eq!(
        post(api, "/containers/stuck/start").await.0,
        StatusCode::NO_CONTENT
    );
    let health = wait_for_health(api, "stuck", Duration::from_secs(30), |health| {
        health["Log"].as_array().is_some_and(|log| log.len() >= 2)
    })
    .await;
    assert_eq!(health["Status"], "unhealthy", "{health}");
    for result in health["Log"].as_array().expect("log") {
        assert_eq!(result["ExitCode"], -1, "{health}");
        assert_eq!(
            result["Output"], "Health check exceeded timeout (500ms): logs logs logs\n",
            "{health}"
        );
    }
    // Probes keep running one after another; the container is unaffected.
    let health = wait_for_health(api, "stuck", Duration::from_secs(30), |health| {
        health["Log"].as_array().is_some_and(|log| log.len() >= 4)
    })
    .await;
    assert_eq!(health["Status"], "unhealthy");
    assert_eq!(inspect(api, "stuck").await["State"]["Status"], "running");
    remove(api, "stuck").await;
}

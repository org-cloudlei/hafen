//! Health checks end to end through [`Api::handle`], on the [`FakeRuntime`] with paused time:
//! the cases of Moby's `integration/container/health_test.go`,
//! `TestCreateWithInvalidHealthcheckParams`, `TestPsListContainersFilterHealth` and the CLI health
//! suite, plus what Compose relies on (`depends_on: condition: service_healthy` reads
//! `State.Health.Status`).

use std::sync::Arc;
use std::time::Duration;

use hafen_core::events::{Event, EventFilter, Subscription, Window};
use hafen_core::state::Store;
use http_body_util::BodyExt as _;
use hyper::{Method, StatusCode};
use serde_json::{Value, json};

use super::fake::{FakeRuntime, ScratchDir};
use super::signal::SIGKILL;
use super::store::Stores;
use crate::networks::driver::NoNetwork;
use crate::{Api, ApiRequest, Engine, SystemState};

const MS: i64 = 1_000_000;
const SEC: i64 = 1_000_000_000;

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
    let runtime = FakeRuntime::default();
    let dir = ScratchDir::new();
    Harness {
        api: Api::new(hafen_core::host::Host::detect(), Running, runtime.clone())
            .with_containers_dir(dir.path().to_owned()),
        runtime,
        _dir: dir,
    }
}

async fn call(api: &Api<Running, FakeRuntime>, request: ApiRequest) -> (StatusCode, Value) {
    let response = api.handle(request).await;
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

impl Harness {
    async fn get(&self, target: &str) -> (StatusCode, Value) {
        call(&self.api, ApiRequest::new(Method::GET, target)).await
    }

    async fn post(&self, target: &str) -> (StatusCode, Value) {
        call(&self.api, ApiRequest::new(Method::POST, target)).await
    }

    async fn try_create(&self, name: &str, body: &Value) -> (StatusCode, Value) {
        call(
            &self.api,
            ApiRequest::new(
                Method::POST,
                &format!("/v1.51/containers/create?name={name}"),
            )
            .json(body),
        )
        .await
    }

    /// Creates and starts a container; returns its ID.
    async fn run(&self, name: &str, body: Value) -> String {
        let (status, response) = self.try_create(name, &body).await;
        assert_eq!(status, StatusCode::CREATED, "{response}");
        let id = response["Id"].as_str().expect("Id").to_owned();
        let (status, response) = self.post(&format!("/containers/{name}/start")).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{response}");
        id
    }

    async fn inspect(&self, name: &str) -> Value {
        let (status, body) = self.get(&format!("/containers/{name}/json")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    async fn health(&self, name: &str) -> Value {
        self.inspect(name).await["State"]["Health"].clone()
    }

    async fn status(&self, name: &str) -> String {
        self.health(name).await["Status"]
            .as_str()
            .unwrap_or("none")
            .to_owned()
    }

    /// Names of the containers `docker ps` lists with `filters` (a JSON object).
    async fn ps(&self, filters: &Value) -> (StatusCode, Value) {
        let encoded: String = filters
            .to_string()
            .bytes()
            .map(|b| match b {
                b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' => {
                    char::from(b).to_string()
                }
                other => format!("%{other:02X}"),
            })
            .collect();
        self.get(&format!("/containers/json?all=1&filters={encoded}"))
            .await
    }

    async fn ps_names(&self, filters: &Value) -> Vec<String> {
        let (status, body) = self.ps(filters).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let mut names: Vec<String> = body
            .as_array()
            .expect("list")
            .iter()
            .map(|c| c["Names"][0].as_str().expect("name").to_owned())
            .collect();
        names.sort();
        names
    }

    fn subscribe(&self) -> Subscription {
        self.api
            .events()
            .subscribe(EventFilter::default(), Window::default())
            .1
    }
}

/// A sleeping container with `health` as its check.
fn checked(health: &Value) -> Value {
    json!({"Image": "alpine", "Cmd": ["sleep", "inf"], "Healthcheck": health})
}

async fn sleep_ms(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

/// Events received so far.
async fn received(subscription: &mut Subscription) -> Vec<Event> {
    let mut events = Vec::new();
    while let Ok(Some(event)) =
        tokio::time::timeout(Duration::from_millis(1), subscription.next()).await
    {
        events.push(event);
    }
    events
}

fn health_events(events: &[Event]) -> Vec<String> {
    events
        .iter()
        .filter(|event| event.action.starts_with("health_status"))
        .map(|event| event.action.clone())
        .collect()
}

#[tokio::test]
async fn create_rejects_invalid_healthchecks_with_mobys_messages() {
    let h = harness();
    // `TestCreateWithInvalidHealthcheckParams`.
    let cases = [
        (
            json!({"Interval": -10 * MS, "Timeout": SEC, "Retries": 1000}),
            "Interval in Healthcheck cannot be less than 1ms",
        ),
        (
            json!({"Interval": 500_000, "Timeout": SEC, "Retries": 1000}),
            "Interval in Healthcheck cannot be less than 1ms",
        ),
        (
            json!({"Interval": SEC, "Timeout": -100 * MS, "Retries": 1000}),
            "Timeout in Healthcheck cannot be less than 1ms",
        ),
        (
            json!({"Interval": SEC, "Timeout": SEC, "Retries": -10}),
            "Retries in Healthcheck cannot be negative",
        ),
        (
            json!({"Interval": SEC, "Timeout": SEC, "Retries": 1000, "StartPeriod": 100_000}),
            "StartPeriod in Healthcheck cannot be less than 1ms",
        ),
        (
            json!({"Interval": SEC, "Timeout": SEC, "Retries": 1000, "StartInterval": 100_000}),
            "StartInterval in Healthcheck cannot be less than 1ms",
        ),
    ];
    for (health, message) in cases {
        let (status, body) = h
            .try_create("", &json!({"Image": "busybox", "Healthcheck": health}))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{health}: {body}");
        assert_eq!(body["message"], message);
    }
    let (status, body) = h
        .try_create(
            "",
            &json!({"Image": "busybox", "Healthcheck": {"Interval": "1s"}}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(h.ps_names(&json!({})).await, Vec::<String>::new());
}

#[tokio::test(start_paused = true)]
async fn a_passing_probe_makes_the_container_healthy() {
    let h = harness();
    h.runtime.set_check("ok", 0, "OK\n");
    let mut events = h.subscribe();
    let (status, _) = h
        .try_create(
            "web",
            &json!({
                "Image": "alpine", "Cmd": ["sleep", "inf"], "WorkingDir": "/foo", "Tty": true,
                "User": "nobody", "Env": ["A=1"],
                "Healthcheck": {"Test": ["CMD", "check", "ok"], "Interval": SEC},
            }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    // No health state before the first start (`docker ps` says `Created`).
    let created = h.inspect("web").await;
    assert_eq!(created["State"].get("Health"), None);
    assert_eq!(
        created["Config"]["Healthcheck"],
        json!({"Test": ["CMD", "check", "ok"], "Interval": SEC})
    );
    assert_eq!(h.ps_names(&json!({"health": ["none"]})).await, ["/web"]);

    h.runtime.set_file(
        "/etc/passwd",
        "root:x:0:0::/root:/bin/sh\nnobody:x:65534:65534::/nonexistent:/bin/false\n",
    );
    assert_eq!(
        h.post("/containers/web/start").await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        h.health("web").await,
        json!({"Status": "starting", "FailingStreak": 0, "Log": []})
    );
    let (_, list) = h.get("/containers/json").await;
    assert_eq!(
        list[0]["Status"],
        "Up Less than a second (health: starting)"
    );
    assert_eq!(h.ps_names(&json!({"health": ["starting"]})).await, ["/web"]);
    assert_eq!(
        h.runtime.exec_count(),
        0,
        "the first probe waits an interval"
    );

    sleep_ms(999).await;
    assert_eq!(h.runtime.exec_count(), 0);
    sleep_ms(2).await;
    assert_eq!(h.runtime.exec_count(), 1);
    let health = h.health("web").await;
    assert_eq!(health["Status"], "healthy", "{health}");
    assert_eq!(health["FailingStreak"], 0);
    assert_eq!(health["Log"][0]["ExitCode"], 0);
    assert_eq!(health["Log"][0]["Output"], "OK\n");
    assert!(
        health["Log"][0]["Start"].as_str().expect("Start")
            <= health["Log"][0]["End"].as_str().expect("End")
    );
    let (_, list) = h.get("/containers/json").await;
    // Wall-clock times do not advance with the paused clock; only the suffix is checked.
    assert!(
        list[0]["Status"]
            .as_str()
            .expect("status")
            .ends_with(" (healthy)"),
        "{list}"
    );
    assert_eq!(h.ps_names(&json!({"health": ["healthy"]})).await, ["/web"]);
    assert_eq!(
        h.ps_names(&json!({"health": ["none", "starting"]})).await,
        Vec::<String>::new()
    );

    // The probe runs like `docker exec` with the container's user, environment and working
    // directory, without a terminal (`TestHealthCheckWorkdir`).
    let probe = &h.runtime.exec_processes()[0];
    assert_eq!(probe.args, ["check", "ok"]);
    assert_eq!(probe.cwd, "/foo");
    assert_eq!(probe.user.uid, 65534);
    assert!(probe.env.contains(&"A=1".to_owned()), "{:?}", probe.env);
    assert!(probe.env.iter().any(|var| var.starts_with("PATH=")));
    assert!(!probe.terminal);
    assert!(!probe.privileged);

    let actions: Vec<String> = received(&mut events)
        .await
        .into_iter()
        .map(|event| event.action)
        .collect();
    assert_eq!(
        actions,
        [
            "create",
            "start",
            "exec_create: check ok",
            "exec_start: check ok",
            "exec_die",
            "health_status: healthy"
        ]
    );
    // Further passing probes change nothing but the log.
    sleep_ms(1000).await;
    assert_eq!(h.runtime.exec_count(), 2);
    assert_eq!(
        health_events(&received(&mut events).await),
        Vec::<String>::new()
    );
}

#[tokio::test(start_paused = true)]
async fn failures_in_a_row_make_it_unhealthy_and_one_pass_heals_it() {
    let h = harness();
    h.runtime.set_check("db", 1, "down\n");
    let events = h.subscribe();
    h.run(
        "db",
        checked(&json!({"Test": ["CMD-SHELL", "check db"], "Interval": SEC, "Retries": 3})),
    )
    .await;
    // `CMD-SHELL` runs in the shell.
    sleep_ms(1001).await;
    assert_eq!(
        h.runtime.exec_processes()[0].args,
        ["/bin/sh", "-c", "check db"]
    );
    drop(events);

    let h = harness();
    h.runtime.set_check("db", 1, "down\n");
    h.run(
        "db",
        checked(&json!({"Test": ["CMD", "check", "db"], "Interval": SEC, "Retries": 3})),
    )
    .await;
    let mut events = h.subscribe();
    sleep_ms(2001).await;
    let health = h.health("db").await;
    assert_eq!(health["Status"], "starting", "{health}");
    assert_eq!(health["FailingStreak"], 2);
    sleep_ms(1000).await;
    let health = h.health("db").await;
    assert_eq!(health["Status"], "unhealthy", "{health}");
    assert_eq!(health["FailingStreak"], 3);
    assert_eq!(health["Log"][2]["Output"], "down\n");
    assert_eq!(h.ps_names(&json!({"health": ["unhealthy"]})).await, ["/db"]);
    let (_, list) = h.get("/containers/json").await;
    assert!(
        list[0]["Status"]
            .as_str()
            .expect("status")
            .ends_with(" (unhealthy)"),
        "{list}"
    );
    // An unhealthy container keeps running and keeps being probed, as in Moby.
    sleep_ms(1000).await;
    assert_eq!(h.health("db").await["FailingStreak"], 4);
    assert_eq!(h.inspect("db").await["State"]["Status"], "running");

    h.runtime.set_check("db", 0, "");
    sleep_ms(1000).await;
    let health = h.health("db").await;
    assert_eq!(health["Status"], "healthy");
    assert_eq!(health["FailingStreak"], 0);
    // Five results are kept.
    assert_eq!(health["Log"].as_array().expect("log").len(), 5);
    assert_eq!(health["Log"][4]["ExitCode"], 0);
    assert_eq!(health["Log"][4]["Output"], "");

    assert_eq!(
        health_events(&received(&mut events).await),
        ["health_status: unhealthy", "health_status: healthy"]
    );
}

#[tokio::test]
async fn the_health_filter_is_validated() {
    let h = harness();
    let (status, body) = h.ps(&json!({"health": ["sick"]})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body["message"],
        "invalid filter 'health=sick': invalid value for health (sick): must be one of none, starting, healthy, unhealthy"
    );
}

#[tokio::test(start_paused = true)]
async fn the_start_interval_applies_until_healthy_within_the_start_period() {
    // `TestHealthStartInterval`: fails twice, then passes; 1 s apart while starting, then 30 s.
    let h = harness();
    h.runtime.set_check("slow", 1, "1");
    h.run(
        "slow",
        checked(&json!({
            "Test": ["CMD", "check", "slow"], "Interval": 30 * SEC,
            "StartInterval": SEC, "StartPeriod": 30 * SEC, "Retries": 1,
        })),
    )
    .await;
    sleep_ms(2001).await;
    let health = h.health("slow").await;
    assert_eq!(h.runtime.exec_count(), 2);
    // Failures within the start period do not count, even with one retry.
    assert_eq!(health["Status"], "starting", "{health}");
    assert_eq!(health["FailingStreak"], 0);
    h.runtime.set_check("slow", 0, "3");
    sleep_ms(1000).await;
    assert_eq!(h.status("slow").await, "healthy");
    assert_eq!(h.runtime.exec_count(), 3);
    // Healthy: the regular interval from now on.
    sleep_ms(29_000).await;
    assert_eq!(h.runtime.exec_count(), 3);
    sleep_ms(1001).await;
    assert_eq!(h.runtime.exec_count(), 4);
    assert_eq!(
        h.health("slow").await["Log"].as_array().expect("log").len(),
        4
    );
}

#[tokio::test(start_paused = true)]
async fn failures_after_the_start_period_count() {
    let h = harness();
    h.runtime.set_check("late", 1, "");
    h.run(
        "late",
        checked(&json!({
            "Test": ["CMD", "check", "late"], "Interval": SEC, "StartPeriod": 2500 * MS,
            "StartInterval": SEC, "Retries": 1,
        })),
    )
    .await;
    sleep_ms(2001).await;
    assert_eq!(h.status("late").await, "starting");
    sleep_ms(1000).await;
    assert_eq!(h.status("late").await, "unhealthy");
}

#[tokio::test(start_paused = true)]
async fn a_probe_past_its_timeout_is_killed() {
    // `TestHealthCheckProcessKilled`.
    let h = harness();
    h.run(
        "chatty",
        checked(&json!({
            "Test": ["CMD", "chatty", "logs", "logs", "logs"],
            "Interval": 100 * MS, "Timeout": 50 * MS, "Retries": 1,
        })),
    )
    .await;
    sleep_ms(151).await;
    let health = h.health("chatty").await;
    assert_eq!(health["Status"], "unhealthy", "{health}");
    assert_eq!(health["Log"][0]["ExitCode"], -1);
    assert_eq!(
        health["Log"][0]["Output"],
        "Health check exceeded timeout (50ms): logs logs logs\n"
    );
    let kills = h.runtime.exec_kills();
    assert_eq!(kills.len(), 1);
    assert_eq!(kills[0].1, SIGKILL);

    // The CLI health suite's timeout case: no output.
    h.run(
        "quiet",
        checked(&json!({"Test": ["CMD-SHELL", "sleep 5m"], "Interval": SEC, "Timeout": SEC})),
    )
    .await;
    sleep_ms(2001).await;
    let health = h.health("quiet").await;
    assert_eq!(
        health["Log"][0]["Output"],
        "Health check exceeded timeout (1s)"
    );
    assert_eq!(health["Log"][0]["ExitCode"], -1);
}

#[tokio::test(start_paused = true)]
async fn probes_that_cannot_run_fail() {
    let h = harness();
    h.run(
        "broken",
        checked(&json!({"Test": ["CMD", "missing"], "Interval": SEC, "Retries": 1})),
    )
    .await;
    h.run(
        "empty",
        checked(&json!({"Test": ["CMD"], "Interval": SEC, "Retries": 1})),
    )
    .await;
    sleep_ms(1001).await;
    let health = h.health("broken").await;
    assert_eq!(health["Status"], "unhealthy", "{health}");
    assert_eq!(health["Log"][0]["ExitCode"], -1);
    assert!(
        health["Log"][0]["Output"]
            .as_str()
            .expect("output")
            .contains("executable file not found"),
        "{health}"
    );
    let health = h.health("empty").await;
    assert_eq!(health["Status"], "unhealthy", "{health}");
    assert!(
        health["Log"][0]["Output"]
            .as_str()
            .expect("output")
            .contains("has no command")
    );
}

#[tokio::test(start_paused = true)]
async fn long_output_is_cut() {
    let h = harness();
    h.runtime.set_check("loud", 0, &"x".repeat(5000));
    h.run(
        "loud",
        checked(&json!({"Test": ["CMD", "check", "loud"], "Interval": SEC})),
    )
    .await;
    sleep_ms(1001).await;
    let output = h.health("loud").await["Log"][0]["Output"]
        .as_str()
        .expect("output")
        .to_owned();
    assert_eq!(output.len(), 4096 + 3);
    assert!(output.ends_with("x..."));
}

#[tokio::test(start_paused = true)]
async fn stop_restart_and_remove_end_the_probes() {
    let h = harness();
    h.runtime.set_check("ok", 0, "fine");
    let id = h
        .run(
            "web",
            checked(&json!({"Test": ["CMD", "check", "ok"], "Interval": SEC})),
        )
        .await;
    sleep_ms(1001).await;
    assert_eq!(h.status("web").await, "healthy");

    // A stopped check is reported as unhealthy; no more probes.
    assert_eq!(
        h.post("/containers/web/stop").await.0,
        StatusCode::NO_CONTENT
    );
    let health = h.health("web").await;
    assert_eq!(health["Status"], "unhealthy");
    assert_eq!(health["Log"].as_array().expect("log").len(), 1);
    let (_, list) = h.get("/containers/json?all=1").await;
    assert!(
        list[0]["Status"]
            .as_str()
            .expect("status")
            .starts_with("Exited"),
        "{list}"
    );
    let probes = h.runtime.exec_count();
    sleep_ms(3_600_000).await;
    assert_eq!(h.runtime.exec_count(), probes, "no probes while stopped");

    // A restart begins again at `starting`, with the old results.
    assert_eq!(
        h.post("/containers/web/restart").await.0,
        StatusCode::NO_CONTENT
    );
    let health = h.health("web").await;
    assert_eq!(health["Status"], "starting");
    assert_eq!(health["FailingStreak"], 0);
    assert_eq!(health["Log"].as_array().expect("log").len(), 1);
    sleep_ms(1001).await;
    assert_eq!(h.status("web").await, "healthy");
    assert_eq!(h.runtime.exec_count(), probes + 1, "one monitor per run");

    // An exit of its own stops the probes too.
    h.runtime.exit(&id, 0);
    sleep_ms(1).await;
    assert_eq!(h.status("web").await, "unhealthy");
    let probes = h.runtime.exec_count();
    sleep_ms(10_000).await;
    assert_eq!(h.runtime.exec_count(), probes);

    // Removal of a running container.
    assert_eq!(
        h.post("/containers/web/start").await.0,
        StatusCode::NO_CONTENT
    );
    let (status, _) = call(
        &h.api,
        ApiRequest::new(Method::DELETE, "/containers/web?force=1"),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let probes = h.runtime.exec_count();
    sleep_ms(10_000).await;
    assert_eq!(h.runtime.exec_count(), probes);
}

#[tokio::test(start_paused = true)]
async fn a_signal_that_does_not_stop_the_container_keeps_the_probes() {
    // `TestHealthKillContainer`: `docker kill -s SIGUSR1` must not end the checks.
    let h = harness();
    h.runtime.set_check("flip", 0, "");
    h.run(
        "flip",
        json!({
            "Image": "alpine", "Cmd": ["ignore-term"],
            "Healthcheck": {"Test": ["CMD", "check", "flip"], "Interval": SEC, "Retries": 1},
        }),
    )
    .await;
    sleep_ms(1001).await;
    assert_eq!(h.status("flip").await, "healthy");
    assert_eq!(
        h.post("/containers/flip/kill?signal=SIGUSR1").await.0,
        StatusCode::NO_CONTENT
    );
    h.runtime.set_check("flip", 1, "");
    sleep_ms(1000).await;
    assert_eq!(h.status("flip").await, "unhealthy");
    h.runtime.set_check("flip", 0, "");
    sleep_ms(1000).await;
    assert_eq!(h.status("flip").await, "healthy");
}

#[tokio::test(start_paused = true)]
async fn the_restart_policy_restarts_the_checks() {
    let h = harness();
    h.runtime.set_check("ok", 0, "");
    let id = h
        .run(
            "svc",
            json!({
                "Image": "alpine", "Cmd": ["sleep", "inf"],
                "Healthcheck": {"Test": ["CMD", "check", "ok"], "Interval": SEC},
                "HostConfig": {"RestartPolicy": {"Name": "always"}},
            }),
        )
        .await;
    sleep_ms(1001).await;
    assert_eq!(h.status("svc").await, "healthy");
    h.runtime.exit(&id, 1);
    sleep_ms(1).await;
    assert_eq!(h.status("svc").await, "unhealthy");
    sleep_ms(100).await;
    assert_eq!(h.inspect("svc").await["State"]["Status"], "running");
    assert_eq!(h.status("svc").await, "starting");
    sleep_ms(1000).await;
    assert_eq!(h.status("svc").await, "healthy");
}

#[tokio::test(start_paused = true)]
async fn no_check_means_no_probes_and_no_health() {
    let h = harness();
    h.runtime.set_check("image", 0, "");
    h.run("plain", json!({"Image": "alpine", "Cmd": ["sleep", "inf"]}))
        .await;
    // `--no-healthcheck` on an image with a check (`TestPsListContainersFilterHealth`).
    h.run(
        "disabled",
        json!({"Image": "checked", "Cmd": ["sleep", "inf"], "Healthcheck": {"Test": ["NONE"]}}),
    )
    .await;
    h.run(
        "unknown",
        checked(&json!({"Test": ["HTTP", "/health"], "Interval": SEC})),
    )
    .await;
    h.run("empty", checked(&json!({"Interval": SEC}))).await;
    sleep_ms(3_600_000).await;
    assert_eq!(h.runtime.exec_count(), 0, "nothing runs without a probe");
    for name in ["plain", "disabled", "unknown", "empty"] {
        assert_eq!(h.inspect(name).await["State"].get("Health"), None, "{name}");
    }
    assert_eq!(
        h.ps_names(&json!({"health": ["none"]})).await,
        ["/disabled", "/empty", "/plain", "/unknown"]
    );
    let (_, list) = h.get("/containers/json").await;
    assert!(
        list.as_array()
            .expect("list")
            .iter()
            .all(|c| !c["Status"].as_str().expect("status").contains('(')),
        "{list}"
    );
}

#[tokio::test(start_paused = true)]
async fn the_image_check_is_inherited() {
    let h = harness();
    h.runtime.set_check("image", 1, "nope");
    h.run(
        "inherits",
        json!({"Image": "checked", "Cmd": ["sleep", "inf"]}),
    )
    .await;
    assert_eq!(
        h.inspect("inherits").await["Config"]["Healthcheck"],
        json!({"Test": ["CMD", "check", "image"], "Interval": 2 * SEC, "Retries": 2})
    );
    // The client's fields win; the rest comes from the image.
    h.run(
        "overrides",
        json!({"Image": "checked", "Cmd": ["sleep", "inf"], "Healthcheck": {"Interval": SEC}}),
    )
    .await;
    assert_eq!(
        h.inspect("overrides").await["Config"]["Healthcheck"],
        json!({"Test": ["CMD", "check", "image"], "Interval": SEC, "Retries": 2})
    );
    sleep_ms(2001).await;
    assert_eq!(h.health("overrides").await["FailingStreak"], 2);
    assert_eq!(h.status("overrides").await, "unhealthy");
    let inherited = h.health("inherits").await;
    assert_eq!(inherited["FailingStreak"], 1, "{inherited}");
    sleep_ms(2000).await;
    assert_eq!(h.status("inherits").await, "unhealthy");
}

#[tokio::test(start_paused = true)]
async fn health_is_kept_across_a_daemon_restart() {
    let dir = ScratchDir::new();
    let store = Arc::new(Store::open_in_memory().expect("store"));
    let runtime = FakeRuntime::default();
    runtime.set_check("ok", 0, "fine");
    let daemon = |runtime: &FakeRuntime| {
        Api::with_state(
            hafen_core::host::Host::detect(),
            Running,
            runtime.clone(),
            NoNetwork,
            dir.path().to_owned(),
            Stores::database(Arc::clone(&store)),
            hafen_core::events::EventBus::new(),
        )
        .expect("load")
    };
    let api = daemon(&runtime);
    let (status, _) = call(
        &api,
        ApiRequest::new(Method::POST, "/containers/create?name=web").json(&checked(
            &json!({"Test": ["CMD", "check", "ok"], "Interval": SEC}),
        )),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    call(&api, ApiRequest::new(Method::POST, "/containers/web/start")).await;
    sleep_ms(1001).await;
    // Persisted with the next lifecycle change, here the restart policy update.
    let (status, _) = call(
        &api,
        ApiRequest::new(Method::POST, "/containers/web/update")
            .json(&json!({"RestartPolicy": {"Name": "no"}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    drop(api);

    // The VM stopped with the daemon: the container is exited, its check stopped.
    let api = daemon(&FakeRuntime::default());
    let (_, body) = call(&api, ApiRequest::new(Method::GET, "/containers/web/json")).await;
    let health = &body["State"]["Health"];
    assert_eq!(body["State"]["Status"], "exited");
    assert_eq!(health["Status"], "unhealthy", "{body}");
    assert_eq!(health["Log"][0]["Output"], "fine");
    assert_eq!(health["Log"][0]["ExitCode"], 0);
}

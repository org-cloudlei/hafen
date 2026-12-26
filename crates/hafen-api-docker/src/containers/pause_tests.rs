//! `docker pause` and `docker unpause` end to end through [`Api::handle`], on the
//! [`FakeRuntime`] (a frozen task holds back every signal but `SIGKILL`): the cases of Moby's
//! `TestPause`, `TestPauseStopPausedContainer`, `TestInspectStatus`,
//! `TestPsListContainersFilterStatus`, `TestExecPausedContainer`, `TestStartPausedContainer`,
//! `TestAttachPausedContainer` and `TestInfoDisplaysPausedContainers`, plus the rest of the
//! lifecycle while paused.

use std::sync::Arc;
use std::time::Duration;

use hafen_core::events::{EventFilter, Subscription, Window};
use hafen_core::state::Store;
use http_body_util::BodyExt as _;
use hyper::{Method, StatusCode};
use serde_json::{Value, json};

use super::fake::{FakeRuntime, ScratchDir};
use super::store::Stores;
use crate::networks::driver::NoNetwork;
use crate::{Api, ApiRequest, Engine, SystemState};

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

type TestApi = Api<Running, FakeRuntime>;

struct Harness {
    api: TestApi,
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

async fn call(api: &TestApi, request: ApiRequest) -> (StatusCode, Value) {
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

    async fn post_json(&self, target: &str, body: &Value) -> (StatusCode, Value) {
        call(&self.api, ApiRequest::new(Method::POST, target).json(body)).await
    }

    async fn delete(&self, target: &str) -> (StatusCode, Value) {
        call(&self.api, ApiRequest::new(Method::DELETE, target)).await
    }

    /// Creates and starts a container; returns its ID.
    async fn run(&self, name: &str, body: Value) -> String {
        let (status, response) = self
            .post_json(&format!("/v1.51/containers/create?name={name}"), &body)
            .await;
        assert_eq!(status, StatusCode::CREATED, "{response}");
        let id = response["Id"].as_str().expect("Id").to_owned();
        let (status, response) = self.post(&format!("/containers/{name}/start")).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{response}");
        id
    }

    async fn sleeper(&self, name: &str) -> String {
        self.run(name, json!({"Image": "busybox", "Cmd": ["sleep", "inf"]}))
            .await
    }

    async fn pause(&self, name: &str) {
        let (status, body) = self.post(&format!("/containers/{name}/pause")).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "pause {name}: {body}");
    }

    async fn unpause(&self, name: &str) {
        let (status, body) = self.post(&format!("/containers/{name}/unpause")).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "unpause {name}: {body}");
    }

    async fn state(&self, name: &str) -> Value {
        let (status, body) = self.get(&format!("/containers/{name}/json")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["State"].clone()
    }

    /// `docker ps -q` with `query` (already encoded): the names, sorted.
    async fn ps(&self, query: &str) -> Vec<String> {
        let (status, body) = self.get(&format!("/containers/json{query}")).await;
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

/// `filters={"status":[status]}`, encoded.
fn status_filter(status: &str) -> String {
    format!("filters=%7B%22status%22%3A%5B%22{status}%22%5D%7D")
}

fn message(body: &Value) -> &str {
    body["message"].as_str().expect("error message")
}

async fn sleep_ms(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

/// The actions of the container events received so far, without probes' exec events.
async fn actions(subscription: &mut Subscription) -> Vec<String> {
    let mut actions = Vec::new();
    while let Ok(Some(event)) =
        tokio::time::timeout(Duration::from_millis(1), subscription.next()).await
    {
        if !event.action.starts_with("exec_") {
            actions.push(event.action.clone());
        }
    }
    actions
}

#[tokio::test(start_paused = true)]
async fn pause_and_unpause_freeze_the_task_and_report_it() {
    // `TestPause`, `TestInspectStatus`.
    let h = harness();
    let id = h.sleeper("web").await;
    let state = h.state("web").await;
    assert_eq!(state["Status"], "running");
    let mut events = h.subscribe();

    h.pause("web").await;
    assert!(h.runtime.is_paused(&id));
    let state = h.state("web").await;
    assert_eq!(state["Status"], "paused", "{state}");
    assert_eq!(state["Running"], true);
    assert_eq!(state["Paused"], true);
    assert_eq!(state["Restarting"], false);
    assert!(state["Pid"].as_u64().expect("Pid") > 0);
    let (_, list) = h.get("/containers/json").await;
    assert_eq!(list[0]["State"], "paused");
    assert_eq!(list[0]["Status"], "Up Less than a second (Paused)");
    let (_, info) = h.get("/info").await;
    assert_eq!(
        (
            &info["ContainersRunning"],
            &info["ContainersPaused"],
            &info["ContainersStopped"]
        ),
        (&json!(0), &json!(1), &json!(0)),
        "{info}"
    );

    h.unpause("web").await;
    assert!(!h.runtime.is_paused(&id));
    let state = h.state("web").await;
    assert_eq!(state["Status"], "running");
    assert_eq!(state["Paused"], false);
    let (_, info) = h.get("/info").await;
    assert_eq!(info["ContainersRunning"], 1);
    assert_eq!(info["ContainersPaused"], 0);
    assert_eq!(
        h.runtime.freezes(),
        [(id.clone(), true), (id.clone(), false)]
    );

    // Exactly these two, with Moby's attributes.
    let received: Vec<_> = {
        let mut received = Vec::new();
        while let Ok(Some(event)) =
            tokio::time::timeout(Duration::from_millis(1), events.next()).await
        {
            received.push(event);
        }
        received
    };
    let names: Vec<&str> = received.iter().map(|e| e.action.as_str()).collect();
    assert_eq!(names, ["pause", "unpause"]);
    assert_eq!(received[0].actor_id, id);
    assert_eq!(received[0].attributes["name"], "web");
    assert_eq!(received[0].attributes["image"], "busybox");

    // `TestInspectStatus` ends with a stop.
    let (status, _) = h.post("/containers/web/stop").await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(h.state("web").await["Status"], "exited");
}

#[tokio::test(start_paused = true)]
async fn ps_filters_and_lists_paused_containers() {
    // `TestPsListContainersFilterStatus`.
    let h = harness();
    h.run("first", json!({"Image": "busybox", "Cmd": ["true"]}))
        .await;
    sleep_ms(1).await;
    h.sleeper("second").await;
    h.sleeper("paused").await;
    h.pause("paused").await;

    assert_eq!(
        h.ps(&format!("?{}", status_filter("exited"))).await,
        ["/first"]
    );
    assert_eq!(
        h.ps(&format!("?all=1&{}", status_filter("running"))).await,
        ["/second"]
    );
    assert_eq!(
        h.ps(&format!("?{}", status_filter("paused"))).await,
        ["/paused"]
    );
    // A paused container is running: `docker ps` without `-a` lists it.
    assert_eq!(h.ps("").await, ["/paused", "/second"]);

    let (status, body) = h
        .get(&format!(
            "/containers/json?all=1&{}",
            status_filter("rubbish")
        ))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        message(&body).starts_with("invalid filter 'status=rubbish'"),
        "{body}"
    );

    h.unpause("paused").await;
    assert_eq!(
        h.ps(&format!("?{}", status_filter("paused"))).await,
        Vec::<String>::new()
    );
}

#[tokio::test(start_paused = true)]
async fn invalid_transitions_answer_as_moby_does() {
    let h = harness();
    let (status, body) = h.post("/containers/missing/pause").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(message(&body), "No such container: missing");
    let (status, _) = h.post("/containers/missing/unpause").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = h.get("/containers/x/pause").await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);

    // Not running.
    let (status, body) = h
        .post_json(
            "/containers/create?name=new",
            &json!({"Image": "busybox", "Cmd": ["sleep", "inf"]}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let new = body["Id"].as_str().expect("Id").to_owned();
    let (status, body) = h.post("/containers/new/pause").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(message(&body), format!("container {new} is not running"));
    let (status, body) = h.post("/containers/new/unpause").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(message(&body), format!("Container {new} is not paused"));

    // Running but not paused; already paused.
    let id = h.sleeper("web").await;
    let (status, body) = h.post("/containers/web/unpause").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(message(&body), format!("Container {id} is not paused"));
    h.pause("web").await;
    let (status, body) = h.post("/containers/web/pause").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(message(&body), format!("Container {id} is already paused"));

    // `TestStartPausedContainer`.
    let (status, body) = h.post("/containers/web/start").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        message(&body),
        "cannot start a paused container, try unpause instead"
    );
    // `rm` without force.
    let (status, body) = h.delete("/containers/web").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        message(&body),
        "cannot remove container \"/web\": container is paused and must be unpaused first"
    );
    // `TestAttachPausedContainer` (the CLI checks first; the daemon refuses too).
    // Moby writes an attach error onto the hijacked connection: plain text, not JSON.
    let response = h
        .api
        .handle(ApiRequest::new(
            Method::POST,
            "/containers/web/attach?stream=1&stdout=1",
        ))
        .await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let text = response
        .into_body()
        .collect()
        .await
        .expect("infallible")
        .to_bytes();
    assert_eq!(
        &text[..],
        b"container web is paused, unpause the container before attach\r\n"
    );
    // Still paused, untouched.
    assert_eq!(h.state("web").await["Status"], "paused");
    assert!(h.runtime.is_paused(&id));

    // Restarting.
    h.run(
        "crasher",
        json!({"Image": "busybox", "Cmd": ["exit", "1"],
               "HostConfig": {"RestartPolicy": {"Name": "always"}}}),
    )
    .await;
    sleep_ms(1).await;
    let crasher = h.state("crasher").await;
    assert_eq!(crasher["Status"], "restarting", "{crasher}");
    let (status, body) = h.post("/containers/crasher/pause").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        message(&body).ends_with("is restarting, wait until the container is running"),
        "{body}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_failed_freeze_changes_nothing() {
    let h = harness();
    let id = h.sleeper("web").await;
    let mut events = h.subscribe();
    h.runtime.fail_next_freeze(&id, "freezer: device busy");
    let (status, body) = h.post("/containers/web/pause").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        message(&body),
        format!("cannot pause container {id}: freezer: device busy")
    );
    assert_eq!(h.state("web").await["Paused"], false);

    h.pause("web").await;
    h.runtime.fail_next_freeze(&id, "thaw failed");
    let (status, body) = h.post("/containers/web/unpause").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        message(&body),
        format!("Cannot unpause container {id}: thaw failed")
    );
    assert_eq!(h.state("web").await["Paused"], true);
    assert_eq!(actions(&mut events).await, ["pause"]);
}

#[tokio::test(start_paused = true)]
async fn exec_is_refused_while_paused() {
    // `TestExecPausedContainer`.
    let h = harness();
    let id = h.sleeper("web").await;
    // Created before the pause, started while paused.
    let (status, body) = h
        .post_json("/containers/web/exec", &json!({"Cmd": ["true"]}))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let exec = body["Id"].as_str().expect("Id").to_owned();
    h.pause("web").await;

    let (status, body) = h
        .post_json(&format!("/containers/{id}/exec"), &json!({"Cmd": ["true"]}))
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        message(&body),
        format!("Container {id} is paused, unpause the container before exec")
    );
    let (status, body) = h
        .post_json(&format!("/exec/{exec}/start"), &json!({"Detach": true}))
        .await;
    assert!(
        status.is_server_error() || status.is_client_error(),
        "{status}"
    );
    assert!(
        message(&body).contains(&format!(
            "Container {id} is paused, unpause the container before exec"
        )),
        "{body}"
    );
    assert_eq!(h.runtime.exec_count(), 0);

    h.unpause("web").await;
    let (status, body) = h
        .post_json("/containers/web/exec", &json!({"Cmd": ["true"]}))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

#[tokio::test(start_paused = true)]
async fn stop_thaws_a_paused_container_so_the_signal_arrives() {
    // `TestPauseStopPausedContainer`.
    let h = harness();
    let id = h.sleeper("web").await;
    h.pause("web").await;
    let mut events = h.subscribe();

    let (status, body) = h.post("/containers/web/stop").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let state = h.state("web").await;
    assert_eq!(state["Status"], "exited", "{state}");
    assert_eq!(state["Paused"], false);
    assert_eq!(state["Running"], false);
    // SIGTERM, held back by the freezer until the thaw.
    assert_eq!(state["ExitCode"], 143);
    assert_eq!(h.runtime.freezes(), [(id.clone(), true), (id, false)]);
    assert_eq!(
        actions(&mut events).await,
        ["kill", "unpause", "die", "stop"]
    );
}

#[tokio::test(start_paused = true)]
async fn kill_thaws_only_for_signals_that_end_the_container() {
    let h = harness();
    // A container with a stop signal of its own: other signals are only notifications.
    let id = h
        .run(
            "web",
            json!({"Image": "busybox", "Cmd": ["sleep", "inf"], "StopSignal": "SIGINT"}),
        )
        .await;
    h.pause("web").await;
    let (status, _) = h.post("/containers/web/kill?signal=SIGHUP").await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    sleep_ms(1).await;
    assert_eq!(h.state("web").await["Status"], "paused");
    assert!(h.runtime.is_paused(&id));

    // `SIGKILL` ends a frozen task at once, and the thaw follows as in Moby.
    let (status, _) = h.post("/containers/web/kill").await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let state = h.state("web").await;
    assert_eq!(state["Status"], "exited", "{state}");
    assert_eq!(state["Paused"], false);
    assert_eq!(state["ExitCode"], 137);

    // The stop signal thaws, too.
    let id = h
        .run(
            "int",
            json!({"Image": "busybox", "Cmd": ["sleep", "inf"], "StopSignal": "SIGINT"}),
        )
        .await;
    h.pause("int").await;
    let (status, _) = h.post("/containers/int/kill?signal=SIGINT").await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    sleep_ms(1).await;
    let state = h.state("int").await;
    assert_eq!(state["Status"], "exited", "{state}");
    assert_eq!(state["ExitCode"], 130);
    assert_eq!(h.runtime.freezes().last(), Some(&(id, false)));
}

#[tokio::test(start_paused = true)]
async fn restart_and_forced_removal_work_while_paused() {
    let h = harness();
    let id = h.sleeper("web").await;
    h.pause("web").await;
    let (status, body) = h.post("/containers/web/restart").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let state = h.state("web").await;
    assert_eq!(state["Status"], "running", "{state}");
    assert_eq!(state["Paused"], false);
    assert!(!h.runtime.is_paused(&id));

    h.pause("web").await;
    let (status, body) = h.delete("/containers/web?force=1").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, _) = h.get("/containers/web/json").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(h.runtime.removed(), [id]);
}

#[tokio::test(start_paused = true)]
async fn an_exit_while_paused_clears_the_pause() {
    let h = harness();
    let id = h.sleeper("web").await;
    h.pause("web").await;
    h.runtime.exit(&id, 3);
    sleep_ms(1).await;
    let state = h.state("web").await;
    assert_eq!(state["Status"], "exited", "{state}");
    assert_eq!(state["Paused"], false);
    assert_eq!(state["ExitCode"], 3);
    let (status, _) = h.post("/containers/web/unpause").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    // It starts again like any stopped container.
    let (status, _) = h.post("/containers/web/start").await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(h.state("web").await["Status"], "running");
}

#[tokio::test(start_paused = true)]
async fn probes_are_suspended_while_paused() {
    let h = harness();
    h.runtime.set_check("ok", 0, "fine");
    h.run(
        "web",
        json!({"Image": "busybox", "Cmd": ["sleep", "inf"],
               "Healthcheck": {"Test": ["CMD", "check", "ok"], "Interval": SEC}}),
    )
    .await;
    sleep_ms(1001).await;
    assert_eq!(h.runtime.exec_count(), 1);
    assert_eq!(h.state("web").await["Health"]["Status"], "healthy");
    let mut events = h.subscribe();

    // Mid-interval: the pause cancels the pending probe and the check reads `unhealthy`
    // (Moby's `CloseMonitorChannel`), without a `health_status` event.
    sleep_ms(500).await;
    h.pause("web").await;
    assert_eq!(h.state("web").await["Health"]["Status"], "unhealthy");
    let (_, list) = h.get("/containers/json").await;
    assert!(
        list[0]["Status"]
            .as_str()
            .expect("status")
            .ends_with(" (Paused)"),
        "{list}"
    );
    sleep_ms(5000).await;
    assert_eq!(h.runtime.exec_count(), 1, "no probes while paused");

    // A full interval after the unpause, the next probe heals it.
    h.unpause("web").await;
    sleep_ms(999).await;
    assert_eq!(h.runtime.exec_count(), 1);
    sleep_ms(2).await;
    assert_eq!(h.runtime.exec_count(), 2);
    assert_eq!(h.state("web").await["Health"]["Status"], "healthy");
    assert_eq!(
        actions(&mut events).await,
        ["pause", "unpause", "health_status: healthy"]
    );

    // Pause and unpause within one interval: the interval starts again, one monitor only.
    sleep_ms(300).await;
    h.pause("web").await;
    h.unpause("web").await;
    sleep_ms(999).await;
    assert_eq!(h.runtime.exec_count(), 2);
    sleep_ms(2).await;
    assert_eq!(h.runtime.exec_count(), 3);
    sleep_ms(1000).await;
    assert_eq!(h.runtime.exec_count(), 4);
}

#[tokio::test(start_paused = true)]
async fn a_paused_container_is_lost_with_the_daemon() {
    let dir = ScratchDir::new();
    let store = Arc::new(Store::open_in_memory().expect("store"));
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
    let api = daemon(&FakeRuntime::default());
    let (status, _) = call(
        &api,
        ApiRequest::new(Method::POST, "/containers/create?name=web")
            .json(&json!({"Image": "busybox", "Cmd": ["sleep", "inf"]})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    call(&api, ApiRequest::new(Method::POST, "/containers/web/start")).await;
    let (status, _) = call(&api, ApiRequest::new(Method::POST, "/containers/web/pause")).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    // Stored with the pause.
    let rows = store.containers().expect("rows");
    assert!(
        rows[0].state.contains("\"Paused\":true"),
        "{}",
        rows[0].state
    );
    drop(api);

    // The task went with the VM: exited (255), no longer paused.
    let api = daemon(&FakeRuntime::default());
    let (_, body) = call(&api, ApiRequest::new(Method::GET, "/containers/web/json")).await;
    let state = &body["State"];
    assert_eq!(state["Status"], "exited", "{body}");
    assert_eq!(state["Paused"], false);
    assert_eq!(state["ExitCode"], 255);
    let rows = store.containers().expect("rows");
    assert!(!rows[0].state.contains("Paused"), "{}", rows[0].state);
}

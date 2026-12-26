//! Containers across restarts of the daemon (a [`ContainerStore`] shared by two [`Api`]s) and
//! the events of their lifecycle, on the [`FakeRuntime`].

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use hafen_core::events::{Event, EventBus, EventFilter, Window, unix_nanos};
use hafen_core::state::{ContainerRow, Store};
use http_body_util::BodyExt as _;
use hyper::{Method, StatusCode};
use serde_json::{Value, json};

use super::fake::{FakeRuntime, IMAGE_ID, ScratchDir};
use super::runtime::CreateRequest;
use super::store::Stores;
use crate::networks::driver::NoNetwork;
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

type TestApi = Api<Running, FakeRuntime>;

/// A daemon on `store` and `runtime`, with its containers' logs in `dir`.
fn daemon(dir: &ScratchDir, store: &Arc<Store>, runtime: &FakeRuntime) -> TestApi {
    Api::with_state(
        hafen_core::host::Host::detect(),
        Running,
        runtime.clone(),
        NoNetwork,
        dir.path().to_owned(),
        Stores::database(Arc::clone(store)),
        EventBus::new(),
    )
    .expect("load the stored containers")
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

async fn post(api: &TestApi, target: &str) -> (StatusCode, Value) {
    call(api, ApiRequest::new(Method::POST, target)).await
}

async fn create(api: &TestApi, name: &str, body: Value) -> String {
    let (status, response) = call(
        api,
        ApiRequest::new(Method::POST, &format!("/containers/create?name={name}")).json(&body),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{response}");
    response["Id"].as_str().expect("Id").to_owned()
}

async fn run(api: &TestApi, name: &str, cmd: &[&str]) -> String {
    let id = create(api, name, json!({"Image": "alpine", "Cmd": cmd})).await;
    let (status, body) = post(api, &format!("/containers/{id}/start")).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    id
}

async fn inspect(api: &TestApi, name: &str) -> Value {
    let (status, body) = call(
        api,
        ApiRequest::new(Method::GET, &format!("/containers/{name}/json")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

async fn list_all(api: &TestApi) -> Vec<(String, String)> {
    let (status, body) = call(api, ApiRequest::new(Method::GET, "/containers/json?all=1")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut list: Vec<(String, String)> = body
        .as_array()
        .expect("list")
        .iter()
        .map(|c| {
            (
                c["Names"][0].as_str().expect("name").to_owned(),
                c["State"].as_str().expect("state").to_owned(),
            )
        })
        .collect();
    list.sort();
    list
}

fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
    list.iter()
        .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
        .collect()
}

#[tokio::test]
async fn containers_and_their_state_survive_a_restart() {
    let dir = ScratchDir::new();
    let store = Arc::new(Store::open_in_memory().expect("store"));
    let before = FakeRuntime::default();
    let api = daemon(&dir, &store, &before);
    let web = create(
        &api,
        "web",
        json!({"Image": "alpine", "Cmd": ["sleep", "60"], "Labels": {"app": "web"}, "HostConfig": {"Memory": 8_388_608}}),
    )
    .await;
    let job = run(&api, "job", &["sleep", "60"]).await;
    let done = run(&api, "done", &["exit", "3"]).await;
    post(&api, &format!("/containers/{done}/wait")).await;
    let stopped = run(&api, "stopped", &["sleep", "60"]).await;
    post(&api, &format!("/containers/{stopped}/stop")).await;
    let removed = create(&api, "removed", json!({"Image": "alpine"})).await;
    call(
        &api,
        ApiRequest::new(Method::DELETE, &format!("/containers/{removed}")),
    )
    .await;
    let web_before = inspect(&api, "web").await;
    let done_before = inspect(&api, "done").await;
    // The daemon goes away without a word (its runtime with it).
    drop(api);

    let after = FakeRuntime::default();
    let api = daemon(&dir, &store, &after);
    assert_eq!(
        list_all(&api).await,
        pairs(&[
            ("/done", "exited"),
            ("/job", "exited"),
            ("/stopped", "exited"),
            ("/web", "created"),
        ])
    );
    // Configuration and state as they were.
    assert_eq!(inspect(&api, "web").await, web_before);
    assert_eq!(inspect(&api, &web).await["Config"]["Labels"]["app"], "web");
    assert_eq!(inspect(&api, "done").await, done_before);
    assert_eq!(inspect(&api, "done").await["State"]["ExitCode"], 3);
    assert_eq!(inspect(&api, "stopped").await["State"]["ExitCode"], 143);
    // The task of `job` was lost with the daemon: exited with Moby's 255, not running.
    let job_state = &inspect(&api, &job).await["State"];
    assert_eq!(job_state["Status"], "exited");
    assert_eq!(job_state["Running"], false);
    assert_eq!(job_state["ExitCode"], 255);
    assert_eq!(job_state["Pid"], 0);
    assert_ne!(job_state["FinishedAt"], "0001-01-01T00:00:00Z");
    // The names are still taken.
    let (status, _) = call(
        &api,
        ApiRequest::new(Method::POST, "/containers/create?name=web")
            .json(&json!({"Image": "alpine"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    // And the lost state was written back.
    drop(api);
    let api = daemon(&dir, &store, &after);
    assert_eq!(inspect(&api, &job).await["State"]["ExitCode"], 255);
    let (_, info) = call(&api, ApiRequest::new(Method::GET, "/info")).await;
    assert_eq!(info["Containers"], 4);
    assert_eq!(info["ContainersRunning"], 0);
}

/// Moby's `restore` registers the links again: names and inspect are as before, also for a
/// parent that was renamed and a link removed with `rm --link` (which Moby does not store).
#[tokio::test]
async fn legacy_links_survive_a_restart() {
    let dir = ScratchDir::new();
    let store = Arc::new(Store::open_in_memory().expect("store"));
    let runtime = FakeRuntime::default();
    let api = daemon(&dir, &store, &runtime);
    let sleep = |links: &[&str]| json!({"Image": "alpine", "Cmd": ["sleep", "60"], "HostConfig": {"Links": links}});
    create(&api, "db", sleep(&[])).await;
    create(&api, "cache", sleep(&[])).await;
    create(&api, "web", sleep(&["db:store", "cache"])).await;
    let (status, body) = post(&api, "/containers/web/rename?name=site").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, body) = call(
        &api,
        ApiRequest::new(Method::DELETE, "/containers/site/cache?link=1"),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(
        inspect(&api, "site").await["HostConfig"]["Links"],
        json!(["/db:/site/store"])
    );
    drop(api);

    let api = daemon(&dir, &store, &FakeRuntime::default());
    assert_eq!(
        inspect(&api, "site").await["HostConfig"]["Links"],
        json!(["/cache:/site/cache", "/db:/site/store"])
    );
    assert_eq!(inspect(&api, "site/store").await["Name"], "/db");
    let (status, body) = call(&api, ApiRequest::new(Method::GET, "/containers/json?all=1")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut names: Vec<Value> = body
        .as_array()
        .expect("list")
        .iter()
        .map(|c| c["Names"].clone())
        .collect();
    names.sort_by_key(Value::to_string);
    assert_eq!(
        names,
        [
            json!(["/cache", "/site/cache"]),
            json!(["/db", "/site/store"]),
            json!(["/site"])
        ]
    );
}

#[tokio::test]
async fn a_container_the_runtime_lost_is_created_again_on_start() {
    let dir = ScratchDir::new();
    let store = Arc::new(Store::open_in_memory().expect("store"));
    let api = daemon(&dir, &store, &FakeRuntime::default());
    let id = run(&api, "web", &["sleep", "60"]).await;
    drop(api);

    // A new VM without the old containerd state.
    let runtime = FakeRuntime::default();
    let api = daemon(&dir, &store, &runtime);
    let report = api.reconcile().await.expect("reconcile");
    assert_eq!(report.missing, std::slice::from_ref(&id));
    assert!(runtime.created(&id).is_none());

    let (status, body) = post(&api, "/containers/web/start").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let created = runtime.created(&id).expect("created again");
    assert_eq!(created.image.id, IMAGE_ID);
    assert_eq!(created.spec["process"]["args"], json!(["sleep", "60"]));
    let state = &inspect(&api, "web").await["State"];
    assert_eq!(state["Status"], "running");
    assert_eq!(state["ExitCode"], 0);
    assert_eq!(state["Error"], "");
    assert_eq!(
        api.reconcile().await.expect("reconcile").missing,
        Vec::<String>::new()
    );
}

#[tokio::test]
async fn reconcile_cleans_up_exited_tasks_and_reports_strangers() {
    let dir = ScratchDir::new();
    let store = Arc::new(Store::open_in_memory().expect("store"));
    let api = daemon(&dir, &store, &FakeRuntime::default());
    let id = create(&api, "web", json!({"Image": "alpine"})).await;
    drop(api);

    let runtime = FakeRuntime::default();
    let request = |id: &str| CreateRequest {
        id: id.to_owned(),
        image: super::runtime::Image {
            id: IMAGE_ID.to_owned(),
            config: super::runtime::ImageConfig::default(),
            platform: super::platform::Platform::host(),
            source: None,
        },
        image_reference: "alpine".to_owned(),
        spec: json!({"process": {"args": ["sleep", "60"]}}),
        labels: std::collections::BTreeMap::new(),
    };
    // Known, with a task that exited while the daemon was gone; and one the daemon never made.
    runtime.adopt(request(&id), Some(0));
    let stranger = "f".repeat(64);
    runtime.adopt(request(&stranger), None);

    let api = daemon(&dir, &store, &runtime);
    let report = api.reconcile().await.expect("reconcile");
    assert_eq!(report.tasks_deleted, std::slice::from_ref(&id));
    assert_eq!(report.unknown, std::slice::from_ref(&stranger));
    assert_eq!(report.missing, Vec::<String>::new());
    assert!(!runtime.has_task(&id), "the exited task is gone");
    assert!(
        runtime.created(&stranger).is_some(),
        "strangers are left alone"
    );
    // So it starts.
    let (status, body) = post(&api, "/containers/web/start").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
}

/// What a runtime that kept its state across a restart of the daemon knows of container `id`.
fn runtime_record(id: &str) -> CreateRequest {
    CreateRequest {
        id: id.to_owned(),
        image: super::runtime::Image {
            id: IMAGE_ID.to_owned(),
            config: super::runtime::ImageConfig::default(),
            platform: super::platform::Platform::host(),
            source: None,
        },
        image_reference: "alpine".to_owned(),
        spec: json!({"process": {"args": ["sleep", "60"]}}),
        labels: std::collections::BTreeMap::new(),
    }
}

/// Creates and starts an `AutoRemove` container (`docker run --rm`) that keeps running.
async fn run_rm(api: &TestApi, name: &str, body: Value) -> String {
    let id = create(api, name, body).await;
    let (status, response) = post(api, &format!("/containers/{id}/start")).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{response}");
    id
}

/// The containers of [`reconcile_removes_started_auto_remove_containers_the_daemon_lost`],
/// as a first daemon leaves them when it goes away while they run.
struct Lost {
    rm: String,
    fresh: String,
    unrun: String,
    plain: String,
    stray: String,
    gone: String,
    named: String,
    anonymous: String,
}

async fn lose_containers(dir: &ScratchDir, store: &Arc<Store>, before: &FakeRuntime) -> Lost {
    let api = daemon(dir, store, before);
    let rm_body = json!({"Image": "alpine", "Cmd": ["sleep", "60"], "Volumes": {"/scratch": {}},
                         "HostConfig": {"AutoRemove": true, "Binds": ["keep:/keep"]}});
    let rm = run_rm(&api, "continuity", rm_body).await;
    let mounts = inspect(&api, &rm).await["Mounts"].clone();
    let volume = |named: bool| {
        mounts
            .as_array()
            .expect("mounts")
            .iter()
            .find(|m| (m["Name"] == "keep") == named)
            .and_then(|m| m["Name"].as_str())
            .expect("volume")
            .to_owned()
    };
    let (named, anonymous) = (volume(true), volume(false));
    let rm_only = json!({"Image": "alpine", "HostConfig": {"AutoRemove": true}});
    let fresh = create(&api, "fresh", rm_only.clone()).await;
    // Never started, and dead after a failed `docker rm`: it has not run, so it is kept.
    let unrun = create(&api, "unrun", rm_only).await;
    before.fail_next_remove(&unrun, "the VM is not running");
    let (status, _) = call(
        &api,
        ApiRequest::new(Method::DELETE, &format!("/containers/{unrun}")),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(inspect(&api, &unrun).await["State"]["Status"], "dead");
    let plain = run(&api, "plain", &["sleep", "60"]).await;
    let rm_sleep =
        json!({"Image": "alpine", "Cmd": ["sleep", "60"], "HostConfig": {"AutoRemove": true}});
    let stray = run_rm(&api, "stray", rm_sleep.clone()).await;
    let gone = run_rm(&api, "gone", rm_sleep).await;
    Lost {
        rm,
        fresh,
        unrun,
        plain,
        stray,
        gone,
        named,
        anonymous,
    }
}

/// Creates the volumes `names` in `runtime`, as a data disk keeps them.
async fn keep_volumes(runtime: &FakeRuntime, names: [&String; 2]) {
    for name in names {
        crate::volumes::runtime::VolumeRuntime::create_volume(
            runtime,
            crate::volumes::runtime::NewVolume {
                name: name.clone(),
                driver: "local".to_owned(),
                options: std::collections::BTreeMap::new(),
                labels: std::collections::BTreeMap::new(),
            },
        )
        .await
        .expect("volume");
    }
}

/// `docker run --rm` running when the daemon stops (SIGTERM, or lost with the VM): its removal
/// did not happen. Once the VM is back with the same containerd state, reconcile removes it,
/// with its anonymous volume but not its named one, and frees its name. Kept: an `AutoRemove`
/// container that was only created, a started one without `AutoRemove`, one whose task is
/// still alive in the runtime, and one the runtime does not list.
#[tokio::test]
async fn reconcile_removes_started_auto_remove_containers_the_daemon_lost() {
    let dir = ScratchDir::new();
    let store = Arc::new(Store::open_in_memory().expect("store"));
    // Kept until the end: dropping it would end the first daemon's waits on its tasks.
    let before = FakeRuntime::default();
    let Lost {
        rm,
        fresh,
        unrun,
        plain,
        stray,
        gone,
        named,
        anonymous,
    } = lose_containers(&dir, &store, &before).await;

    // The VM kept containerd's state (a data disk) but not the tasks, except `stray`'s; it
    // does not have `gone` at all.
    let after = FakeRuntime::default();
    for id in [&rm, &fresh, &unrun, &plain] {
        after.adopt(runtime_record(id), None);
    }
    after.adopt_alive(runtime_record(&stray));
    keep_volumes(&after, [&named, &anonymous]).await;
    let api = daemon(&dir, &store, &after);
    assert_eq!(
        list_all(&api).await,
        pairs(&[
            ("/continuity", "exited"),
            ("/fresh", "created"),
            ("/gone", "exited"),
            ("/plain", "exited"),
            ("/stray", "exited"),
            ("/unrun", "dead"),
        ]),
        "before the VM is back, nothing is removed"
    );

    let report = api.reconcile().await.expect("reconcile");
    assert_eq!(report.auto_removed, std::slice::from_ref(&rm));
    assert_eq!(report.stray_tasks, std::slice::from_ref(&stray));
    assert_eq!(report.missing, std::slice::from_ref(&gone));
    assert_eq!(after.removed(), std::slice::from_ref(&rm));
    assert_eq!(
        list_all(&api).await,
        pairs(&[
            ("/fresh", "created"),
            ("/gone", "exited"),
            ("/plain", "exited"),
            ("/stray", "exited"),
            ("/unrun", "dead"),
        ])
    );
    assert!(after.has_volume(&named), "a named volume stays");
    assert!(
        !after.has_volume(&anonymous),
        "the anonymous volume went with it"
    );
    let (status, _) = call(
        &api,
        ApiRequest::new(Method::GET, &format!("/containers/{rm}/json")),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // Its name is free again.
    create(&api, "continuity", json!({"Image": "alpine"})).await;
    // Retry-safe: a second reconcile removes nothing more.
    let again = api.reconcile().await.expect("reconcile");
    assert_eq!(again.auto_removed, Vec::<String>::new());
    assert_eq!(after.removed(), std::slice::from_ref(&rm));
    // And the removal is stored: the next daemon does not have it either.
    drop(api);
    let api = daemon(&dir, &store, &after);
    let listed: Vec<String> = list_all(&api)
        .await
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    assert_eq!(
        listed,
        [
            "/continuity",
            "/fresh",
            "/gone",
            "/plain",
            "/stray",
            "/unrun"
        ]
        .map(str::to_owned)
    );
    assert_ne!(inspect(&api, "continuity").await["Id"], rm, "the new one");
}

/// The VM stops under a running daemon: the `--rm` container's task is lost and its removal
/// fails ("the VM is not running"), which leaves it dead. Reconcile, once the VM is back,
/// tries again until the removal succeeds.
#[tokio::test]
async fn reconcile_retries_a_failed_auto_remove() {
    let dir = ScratchDir::new();
    let store = Arc::new(Store::open_in_memory().expect("store"));
    let runtime = FakeRuntime::default();
    let api = daemon(&dir, &store, &runtime);
    let id = run_rm(
        &api,
        "continuity",
        json!({"Image": "alpine", "Cmd": ["sleep", "60"],
                                               "HostConfig": {"AutoRemove": true}}),
    )
    .await;
    runtime.fail_next_remove(&id, "the VM is not running");
    runtime.lose(&id);
    let started = std::time::Instant::now();
    while inspect(&api, &id).await["State"]["Status"] != "dead" {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the auto-remove did not fail"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // The first attempt after the VM is back fails too; the container stays.
    runtime.fail_next_remove(&id, "the VM is not running");
    let report = api.reconcile().await.expect("reconcile");
    assert_eq!(report.auto_removed, Vec::<String>::new());
    assert_eq!(inspect(&api, &id).await["State"]["Status"], "dead");
    let report = api.reconcile().await.expect("reconcile");
    assert_eq!(report.auto_removed, std::slice::from_ref(&id));
    assert_eq!(runtime.removed(), std::slice::from_ref(&id));
    let (status, _) = call(
        &api,
        ApiRequest::new(Method::GET, &format!("/containers/{id}/json")),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// A lost `--rm` container started again before the reconcile is running then, and stays; it is
/// removed by its own exit, as any `--rm` container.
#[tokio::test]
async fn reconcile_keeps_an_auto_remove_container_started_again() {
    let dir = ScratchDir::new();
    let store = Arc::new(Store::open_in_memory().expect("store"));
    let api = daemon(&dir, &store, &FakeRuntime::default());
    let id = run_rm(
        &api,
        "continuity",
        json!({"Image": "alpine", "Cmd": ["sleep", "60"],
                                               "HostConfig": {"AutoRemove": true}}),
    )
    .await;
    drop(api);

    let runtime = FakeRuntime::default();
    runtime.adopt(runtime_record(&id), None);
    let api = daemon(&dir, &store, &runtime);
    let (status, body) = post(&api, &format!("/containers/{id}/start")).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let report = api.reconcile().await.expect("reconcile");
    assert_eq!(report.auto_removed, Vec::<String>::new());
    assert_eq!(inspect(&api, &id).await["State"]["Status"], "running");
    runtime.exit(&id, 0);
    let (status, _) = post(&api, &format!("/containers/{id}/wait?condition=removed")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(runtime.removed(), std::slice::from_ref(&id));
}

#[tokio::test]
async fn unreadable_rows_are_skipped() {
    let dir = ScratchDir::new();
    let store = Arc::new(Store::open_in_memory().expect("store"));
    store
        .put_container(&ContainerRow {
            id: "a".repeat(64),
            name: "/broken".to_owned(),
            created_nanos: 0,
            config: "{}".to_owned(),
            state: "{}".to_owned(),
        })
        .expect("put");
    let api = daemon(&dir, &store, &FakeRuntime::default());
    create(&api, "web", json!({"Image": "alpine"})).await;
    assert_eq!(list_all(&api).await, pairs(&[("/web", "created")]));
}

/// Every event published so far, by action.
fn actions(events: &[Event]) -> Vec<&str> {
    events.iter().map(|e| e.action.as_str()).collect()
}

async fn drain(subscription: &mut hafen_core::events::Subscription) -> Vec<Event> {
    let mut events = Vec::new();
    while let Ok(Some(event)) =
        tokio::time::timeout(Duration::from_millis(50), subscription.next()).await
    {
        events.push(event);
    }
    events
}

#[tokio::test]
async fn the_lifecycle_is_published_as_events() {
    let dir = ScratchDir::new();
    let store = Arc::new(Store::open_in_memory().expect("store"));
    let runtime = FakeRuntime::default();
    let api = daemon(&dir, &store, &runtime);
    let (_, mut subscription) = api
        .events()
        .subscribe(EventFilter::default(), Window::default());

    let id = create(
        &api,
        "web",
        json!({"Image": "alpine", "Cmd": ["sleep", "60"], "Labels": {"app": "web"}}),
    )
    .await;
    post(&api, "/containers/web/start").await;
    post(&api, "/containers/web/stop").await;
    post(&api, "/containers/web/restart").await;
    post(&api, "/containers/web/kill?signal=SIGKILL").await;
    call(&api, ApiRequest::new(Method::DELETE, "/containers/web")).await;
    run(&api, "oom", &["oom"]).await;
    post(&api, "/containers/oom/wait").await;

    let events = drain(&mut subscription).await;
    assert_eq!(
        actions(&events),
        [
            "create", "start", "kill", "die", "stop", "start", "restart", "kill", "die", "destroy",
            "create", "start", "oom", "die",
        ]
    );
    let create = &events[0];
    assert_eq!(create.kind.as_str(), "container");
    assert_eq!(create.actor_id, id);
    assert_eq!(create.attributes["name"], "web");
    assert_eq!(create.attributes["image"], "alpine");
    assert_eq!(create.attributes["app"], "web");
    assert_eq!(create.scope, "local");
    assert_eq!(events[2].attributes["signal"], "15");
    assert_eq!(events[3].attributes["exitCode"], "143");
    assert_eq!(events[3].attributes["execDuration"], "0");
    assert_eq!(events[7].attributes["signal"], "9");
    assert_eq!(events[8].attributes["exitCode"], "137");
    assert_eq!(events[13].attributes["exitCode"], "137");
    assert!(
        events.windows(2).all(|w| w[0].time_nano <= w[1].time_nano),
        "in order"
    );
}

#[tokio::test]
async fn the_events_endpoint_replays_and_filters() {
    let dir = ScratchDir::new();
    let api = daemon(
        &dir,
        &Arc::new(Store::open_in_memory().expect("store")),
        &FakeRuntime::default(),
    );
    let start = unix_nanos(SystemTime::now());
    run(&api, "web", &["sleep", "60"]).await;
    run(&api, "db", &["sleep", "60"]).await;
    let until = unix_nanos(SystemTime::now());
    let target = format!(
        "/v1.51/events?since={}.{:09}&until={}.{:09}&filters={}",
        start / 1_000_000_000,
        start % 1_000_000_000,
        until / 1_000_000_000,
        until % 1_000_000_000,
        "%7B%22container%22%3A%5B%22web%22%5D%2C%22event%22%3A%5B%22start%22%5D%7D"
    );
    let response = api.handle(ApiRequest::new(Method::GET, &target)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("infallible")
        .to_bytes();
    let lines: Vec<Value> = String::from_utf8_lossy(&bytes)
        .lines()
        .map(|line| serde_json::from_str(line).expect("JSON line"))
        .collect();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0]["Action"], "start");
    assert_eq!(lines[0]["Actor"]["Attributes"]["name"], "web");
    assert_eq!(lines[0]["status"], "start");
    assert_eq!(lines[0]["from"], "alpine");

    let (_, info) = call(&api, ApiRequest::new(Method::GET, "/info")).await;
    assert_eq!(info["NEventsListener"], 0);
    let (_, _subscription) = api
        .events()
        .subscribe(EventFilter::default(), Window::default());
    let (_, info) = call(&api, ApiRequest::new(Method::GET, "/info")).await;
    assert_eq!(info["NEventsListener"], 1);
}

async fn create_with(api: &TestApi, name: &str, cmd: &[&str], host_config: Value) -> String {
    create(
        api,
        name,
        json!({"Image": "alpine", "Cmd": cmd, "HostConfig": host_config}),
    )
    .await
}

#[tokio::test]
async fn restart_policies_bring_containers_back_at_boot() {
    let dir = ScratchDir::new();
    let store = Arc::new(Store::open_in_memory().expect("store"));
    let api = daemon(&dir, &store, &FakeRuntime::default());
    let always = create_with(
        &api,
        "always",
        &["sleep", "60"],
        json!({"RestartPolicy": {"Name": "always"}}),
    )
    .await;
    let stopped = create_with(
        &api,
        "stopped",
        &["sleep", "60"],
        json!({"RestartPolicy": {"Name": "unless-stopped"}}),
    )
    .await;
    let updated = run(&api, "updated", &["sleep", "60"]).await;
    let plain = run(&api, "plain", &["sleep", "60"]).await;
    for id in [&always, &stopped] {
        assert_eq!(
            post(&api, &format!("/containers/{id}/start")).await.0,
            StatusCode::NO_CONTENT
        );
    }
    // Stopped by hand: `unless-stopped` keeps it stopped, also after a restart of the daemon.
    post(&api, "/containers/stopped/stop?t=0").await;
    // The policy changed after create: the stored state has the new one.
    let (status, body) = call(
        &api,
        ApiRequest::new(Method::POST, "/containers/updated/update")
            .json(&json!({"RestartPolicy": {"Name": "always"}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    drop(api);

    let runtime = FakeRuntime::default();
    let api = daemon(&dir, &store, &runtime);
    assert_eq!(
        inspect(&api, "updated").await["HostConfig"]["RestartPolicy"]["Name"],
        "always"
    );
    api.reconcile().await.expect("reconcile");
    let mut started = api.start_at_boot().await;
    started.sort();
    let mut expected = vec![always.clone(), updated.clone()];
    expected.sort();
    assert_eq!(started, expected);
    assert!(runtime.has_task(&always) && runtime.has_task(&updated));
    assert!(!runtime.has_task(&stopped) && !runtime.has_task(&plain));
    assert_eq!(
        list_all(&api).await,
        pairs(&[
            ("/always", "running"),
            ("/plain", "exited"),
            ("/stopped", "exited"),
            ("/updated", "running"),
        ])
    );
}

#[tokio::test]
async fn volumes_stay_in_use_and_logs_readable_after_a_restart() {
    let dir = ScratchDir::new();
    let store = Arc::new(Store::open_in_memory().expect("store"));
    // The same runtime again: the volumes are on the guest's data disk.
    let runtime = FakeRuntime::default();
    let api = daemon(&dir, &store, &runtime);
    create_with(&api, "db", &["true"], json!({"Binds": ["data:/data"]})).await;
    let before = inspect(&api, "db").await;
    drop(api);

    let api = daemon(&dir, &store, &runtime);
    assert!(runtime.has_volume("data"));
    let db = inspect(&api, "db").await;
    assert_eq!(db["Mounts"], before["Mounts"]);
    assert_eq!(db["LogPath"], before["LogPath"]);
    let (status, body) = call(&api, ApiRequest::new(Method::DELETE, "/volumes/data")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (status, _) = call(
        &api,
        ApiRequest::new(Method::GET, "/containers/db/logs?stdout=1"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    call(&api, ApiRequest::new(Method::DELETE, "/containers/db")).await;
    let (status, body) = call(&api, ApiRequest::new(Method::DELETE, "/volumes/data")).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
}

#[tokio::test]
async fn exec_and_update_publish_their_events() {
    let dir = ScratchDir::new();
    let api = daemon(
        &dir,
        &Arc::new(Store::open_in_memory().expect("store")),
        &FakeRuntime::default(),
    );
    let id = run(&api, "web", &["sleep", "60"]).await;
    let (_, mut subscription) = api
        .events()
        .subscribe(EventFilter::default(), Window::default());
    let (status, body) = call(
        &api,
        ApiRequest::new(Method::POST, "/containers/web/exec")
            .json(&json!({"Cmd": ["sh", "-c", "date"]})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let exec = body["Id"].as_str().expect("Id").to_owned();
    call(
        &api,
        ApiRequest::new(Method::POST, "/containers/web/update")
            .json(&json!({"RestartPolicy": {"Name": "always"}})),
    )
    .await;
    let events = drain(&mut subscription).await;
    let actions: Vec<&str> = events.iter().map(|e| e.action.as_str()).collect();
    assert_eq!(actions, ["exec_create: sh -c date", "update"]);
    assert!(events.iter().all(|e| e.actor_id == id));
    assert_eq!(events[0].attributes["execID"], exec);
    assert_eq!(events[0].attributes["name"], "web");
}

type NetApi = Api<Running, FakeRuntime, crate::NoImageStore, crate::networks::fake::FakeNetwork>;

/// A daemon with container networking on `store`.
fn networked(dir: &ScratchDir, store: &Arc<Store>) -> NetApi {
    Api::with_state(
        hafen_core::host::Host::detect(),
        Running,
        FakeRuntime::default(),
        crate::networks::fake::FakeNetwork::default(),
        dir.path().to_owned(),
        Stores::database(Arc::clone(store)),
        EventBus::new(),
    )
    .expect("load the stored containers and networks")
}

async fn net_call(
    api: &NetApi,
    method: Method,
    target: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = ApiRequest::new(method, target);
    if let Some(body) = body {
        request = request.json(&body);
    }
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

/// Network name → (ID, subnet).
async fn network_ids(api: &NetApi) -> Vec<(String, String, String)> {
    let (status, list) = net_call(api, Method::GET, "/networks", None).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let mut networks: Vec<(String, String, String)> = list
        .as_array()
        .expect("list")
        .iter()
        .map(|n| {
            (
                n["Name"].as_str().expect("Name").to_owned(),
                n["Id"].as_str().expect("Id").to_owned(),
                n["IPAM"]["Config"][0]["Subnet"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            )
        })
        .collect();
    networks.sort();
    networks
}

/// Networks `app` and `spare` (`gone` was removed again) and container `db` on both, with an
/// alias on `app`.
async fn set_up_networks(api: &NetApi) {
    for name in ["app", "spare", "gone"] {
        let labels = if name == "spare" {
            json!({})
        } else {
            json!({"team": "web"})
        };
        let (status, body) = net_call(
            api,
            Method::POST,
            "/networks/create",
            Some(json!({"Name": name, "Labels": labels})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    let (status, body) = net_call(api, Method::DELETE, "/networks/gone", None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, body) = net_call(
        api,
        Method::POST,
        "/containers/create?name=db",
        Some(json!({
            "Image": "alpine",
            "Cmd": ["sleep", "60"],
            "HostConfig": {"NetworkMode": "app"},
            "NetworkingConfig": {"EndpointsConfig": {"app": {"Aliases": ["database"]}}},
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = net_call(
        api,
        Method::POST,
        "/networks/spare/connect",
        Some(json!({"Container": "db"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn networks_and_container_attachments_survive_a_restart() {
    let dir = ScratchDir::new();
    let store = Arc::new(Store::open_in_memory().expect("store"));
    let api = networked(&dir, &store);
    set_up_networks(&api).await;
    let networks = network_ids(&api).await;
    let (_, before) = net_call(&api, Method::GET, "/containers/db/json", None).await;
    drop(api);

    let api = networked(&dir, &store);
    // The same networks with the same IDs and subnets, the predefined ones included.
    assert_eq!(network_ids(&api).await, networks);
    assert_eq!(
        networks.iter().map(|n| n.0.as_str()).collect::<Vec<_>>(),
        ["app", "bridge", "host", "none", "spare"]
    );
    let (_, after) = net_call(&api, Method::GET, "/containers/db/json", None).await;
    assert_eq!(
        after["NetworkSettings"]["Networks"],
        before["NetworkSettings"]["Networks"]
    );
    assert_eq!(after["HostConfig"]["NetworkMode"], "app");
    // A new network gets a subnet none of the stored ones has.
    let (status, body) = net_call(
        &api,
        Method::POST,
        "/networks/create",
        Some(json!({"Name": "fresh"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let fresh = network_ids(&api).await;
    let subnet = &fresh.iter().find(|n| n.0 == "fresh").expect("fresh").2;
    assert!(networks.iter().all(|n| &n.2 != subnet), "{subnet}");
    // The container starts on its stored networks.
    let (status, body) = net_call(&api, Method::POST, "/containers/db/start", None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (_, running) = net_call(&api, Method::GET, "/containers/db/json", None).await;
    for network in ["app", "spare"] {
        assert_ne!(
            running["NetworkSettings"]["Networks"][network]["IPAddress"], "",
            "{running}"
        );
    }
    // Disconnecting is stored too.
    net_call(&api, Method::POST, "/containers/db/stop?t=0", None).await;
    let (status, body) = net_call(
        &api,
        Method::POST,
        "/networks/spare/disconnect",
        Some(json!({"Container": "db"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = net_call(
        &api,
        Method::POST,
        "/networks/prune?filters=%7B%22label%21%22%3A%5B%22team%22%5D%7D",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    drop(api);

    let api = networked(&dir, &store);
    let (_, db) = net_call(&api, Method::GET, "/containers/db/json", None).await;
    let attached: Vec<&String> = db["NetworkSettings"]["Networks"]
        .as_object()
        .expect("networks")
        .keys()
        .collect();
    assert_eq!(attached, ["app"]);
    assert_eq!(
        network_ids(&api)
            .await
            .iter()
            .map(|n| n.0.as_str())
            .collect::<Vec<_>>(),
        ["app", "bridge", "host", "none"]
    );
}

/// `docker rename` is stored (the name survives a restart, the old one is free) and published
/// as Moby's `rename` event with `oldName`.
#[tokio::test]
async fn renames_are_stored_and_published() {
    let dir = ScratchDir::new();
    let store = Arc::new(Store::open_in_memory().expect("store"));
    let api = daemon(&dir, &store, &FakeRuntime::default());
    let id = run(&api, "web", &["sleep", "60"]).await;
    let (_, mut subscription) = api
        .events()
        .subscribe(EventFilter::default(), Window::default());
    let (status, body) = post(&api, "/containers/web/rename?name=api").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let events = drain(&mut subscription).await;
    assert_eq!(actions(&events), ["rename"]);
    assert_eq!(events[0].actor_id, id);
    assert_eq!(events[0].attributes["name"], "api");
    assert_eq!(events[0].attributes["oldName"], "/web");
    assert_eq!(events[0].attributes["image"], "alpine");
    assert_eq!(
        store.container(&id).expect("read").expect("stored").name,
        "/api"
    );
    drop(api);

    let api = daemon(&dir, &store, &FakeRuntime::default());
    assert_eq!(list_all(&api).await, pairs(&[("/api", "exited")]));
    assert_eq!(inspect(&api, "api").await["Id"], id);
    create(&api, "web", json!({"Image": "alpine"})).await;
    let (status, _) = post(&api, "/containers/api/start").await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

/// If the store refuses the new name, the container keeps its old one, in memory and stored.
#[tokio::test]
async fn a_rename_the_store_refuses_is_rolled_back() {
    let dir = ScratchDir::new();
    let store = Arc::new(Store::open_in_memory().expect("store"));
    // A row the daemon cannot read still holds its name in the database.
    store
        .put_container(&ContainerRow {
            id: "a".repeat(64),
            name: "/broken".to_owned(),
            created_nanos: 0,
            config: "{}".to_owned(),
            state: "{}".to_owned(),
        })
        .expect("put");
    let api = daemon(&dir, &store, &FakeRuntime::default());
    let id = create(&api, "web", json!({"Image": "alpine"})).await;
    let (_, mut subscription) = api
        .events()
        .subscribe(EventFilter::default(), Window::default());
    let (status, body) = post(&api, "/containers/web/rename?name=broken").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(actions(&drain(&mut subscription).await), Vec::<&str>::new());
    assert_eq!(inspect(&api, "web").await["Id"], id);
    assert_eq!(list_all(&api).await, pairs(&[("/web", "created")]));
    assert_eq!(
        store.container(&id).expect("read").expect("stored").name,
        "/web"
    );
    // Neither name is left reserved by the failed attempt.
    let (status, body) = call(
        &api,
        ApiRequest::new(Method::POST, "/containers/create?name=web")
            .json(&json!({"Image": "alpine"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (status, body) = post(&api, "/containers/web/rename?name=api").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
}

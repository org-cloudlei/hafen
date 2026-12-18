//! The container endpoints end to end through [`Api::handle`], on the [`FakeRuntime`].

use http_body_util::BodyExt as _;
use hyper::{Method, StatusCode};
use serde_json::{Value, json};

use super::fake::{FakeRuntime, IMAGE_ID, ScratchDir};
use super::user::ProcessUser;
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
    let runtime = FakeRuntime::default();
    let dir = ScratchDir::new();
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

    async fn get(&self, target: &str) -> (StatusCode, Value) {
        self.call(ApiRequest::new(Method::GET, target)).await
    }

    async fn post(&self, target: &str) -> (StatusCode, Value) {
        self.call(ApiRequest::new(Method::POST, target)).await
    }

    async fn delete(&self, target: &str) -> (StatusCode, Value) {
        self.call(ApiRequest::new(Method::DELETE, target)).await
    }

    /// Creates a container and returns its ID.
    async fn create(&self, name: &str, body: Value) -> String {
        let target = if name.is_empty() {
            "/v1.47/containers/create".to_owned()
        } else {
            format!("/v1.47/containers/create?name={name}")
        };
        let (status, response) = self
            .call(ApiRequest::new(Method::POST, &target).json(&body))
            .await;
        assert_eq!(status, StatusCode::CREATED, "{response}");
        response["Id"].as_str().expect("Id").to_owned()
    }

    async fn run(&self, name: &str, cmd: &[&str]) -> String {
        let id = self
            .create(name, json!({"Image": "alpine", "Cmd": cmd}))
            .await;
        assert_eq!(
            self.post(&format!("/containers/{id}/start")).await.0,
            StatusCode::NO_CONTENT
        );
        id
    }

    async fn inspect(&self, reference: &str) -> Value {
        let (status, body) = self.get(&format!("/containers/{reference}/json")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    /// `POST /containers/{id}/wait` until it returns.
    async fn wait(&self, reference: &str, condition: &str) -> (StatusCode, Value) {
        self.post(&format!(
            "/containers/{reference}/wait?condition={condition}"
        ))
        .await
    }

    async fn names(&self, query: &str) -> Vec<String> {
        let (status, body) = self.get(&format!("/containers/json{query}")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body.as_array()
            .expect("list")
            .iter()
            .map(|c| c["Names"][0].as_str().expect("name").to_owned())
            .collect()
    }
}

fn message(body: &Value) -> &str {
    body["message"].as_str().expect("error message")
}

#[tokio::test]
async fn create_and_inspect() {
    let h = harness();
    let (status, body) = h
        .call(
            ApiRequest::new(Method::POST, "/v1.47/containers/create?name=web").json(&json!({
                "Image": "alpine",
                "Cmd": ["sleep", "60"],
                "Env": ["A=1"],
                "Labels": {"app": "web"},
                "HostConfig": {"Memory": 0},
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["Warnings"], json!([]));
    let id = body["Id"].as_str().expect("Id");
    assert_eq!(id.len(), 64);

    let inspect = h.inspect("web").await;
    assert_eq!(inspect["Id"], id);
    assert_eq!(inspect["Name"], "/web");
    assert_eq!(inspect["Path"], "sleep");
    assert_eq!(inspect["Args"], json!(["60"]));
    assert_eq!(inspect["Image"], IMAGE_ID);
    assert_eq!(inspect["Driver"], "overlayfs");
    assert_eq!(inspect["Platform"], "linux");
    assert_eq!(inspect["RestartCount"], 0);
    assert_eq!(
        inspect["State"],
        json!({
            "Status": "created", "Running": false, "Paused": false, "Restarting": false,
            "OOMKilled": false, "Dead": false, "Pid": 0, "ExitCode": 0, "Error": "",
            "StartedAt": "0001-01-01T00:00:00Z", "FinishedAt": "0001-01-01T00:00:00Z",
        })
    );
    let config = &inspect["Config"];
    assert_eq!(config["Image"], "alpine");
    assert_eq!(config["Hostname"], &id[..12]);
    assert_eq!(config["Cmd"], json!(["sleep", "60"]));
    assert_eq!(config["Entrypoint"], Value::Null);
    assert_eq!(
        config["Env"],
        json!([
            "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
            "A=1"
        ])
    );
    assert_eq!(
        config["Labels"],
        json!({"app": "web", "org.example.image": "fake"})
    );
    let host = &inspect["HostConfig"];
    assert_eq!(
        host["RestartPolicy"],
        json!({"Name": "no", "MaximumRetryCount": 0})
    );
    assert_eq!(host["NetworkMode"], "bridge");
    assert!(inspect["Created"].as_str().expect("Created").ends_with('Z'));

    let created = h.runtime.created(id).expect("created in the runtime");
    assert_eq!(created.image_reference, "alpine");
    assert_eq!(created.image.id, IMAGE_ID);
    assert_eq!(created.spec["process"]["args"], json!(["sleep", "60"]));
    assert_eq!(created.spec["hostname"], &id[..12]);
    assert!(!h.runtime.has_task(id));
}

#[tokio::test]
async fn names_are_unique_and_checked() {
    let h = harness();
    let id = h.create("web", json!({"Image": "alpine"})).await;
    let request = || {
        ApiRequest::new(Method::POST, "/containers/create?name=web")
            .json(&json!({"Image": "alpine"}))
    };
    let (status, body) = h.call(request()).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        message(&body),
        format!(
            "Conflict. The container name \"/web\" is already in use by container \"{id}\". You \
             have to remove (or rename) that container to be able to reuse that name."
        )
    );

    let (status, body) = h
        .call(
            ApiRequest::new(Method::POST, "/containers/create?name=-bad")
                .json(&json!({"Image": "alpine"})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        message(&body),
        "Invalid container name (-bad), only [a-zA-Z0-9][a-zA-Z0-9_.-] are allowed"
    );

    // Generated names are Docker-style, and the name is free again after `rm`.
    let other = h.create("", json!({"Image": "alpine"})).await;
    let name = h.inspect(&other).await["Name"]
        .as_str()
        .expect("name")
        .to_owned();
    assert!(name.starts_with('/') && name.contains('_'), "{name}");
    assert_eq!(h.delete("/containers/web").await.0, StatusCode::NO_CONTENT);
    assert_eq!(h.call(request()).await.0, StatusCode::CREATED);
}

#[tokio::test]
async fn create_errors_match_moby() {
    let h = harness();
    let create = |body: Value| ApiRequest::new(Method::POST, "/containers/create").json(&body);

    let (status, body) = h.call(create(json!({"Image": "nope"}))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(message(&body), "No such image: nope:latest");

    let (status, body) = h
        .call(ApiRequest::new(Method::POST, "/containers/create"))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        message(&body),
        "invalid JSON: got EOF while reading request body"
    );

    let mut text = create(json!({"Image": "alpine"}));
    text.content_type = Some("text/plain".to_owned());
    let (status, body) = h.call(text).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        message(&body),
        "unsupported Content-Type header (text/plain): must be 'application/json'"
    );

    let mut broken = create(json!({}));
    broken.body = "{".into();
    assert_eq!(h.call(broken).await.0, StatusCode::BAD_REQUEST);

    let (status, body) = h
        .call(create(
            json!({"Image": "alpine", "Cmd": [], "Entrypoint": [""]}),
        ))
        .await;
    // `Entrypoint: [""]` clears the image's entrypoint; the empty Cmd falls back to the image's.
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let (status, body) = h
        .call(create(json!({
            "Image": "alpine",
            "HostConfig": {"AutoRemove": true, "RestartPolicy": {"Name": "always"}},
        })))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        message(&body),
        "can't create 'AutoRemove' container with restart policy"
    );

    let (status, body) = h
        .call(create(
            json!({"Image": "alpine", "HostConfig": {"Binds": ["/src:/app"]}}),
        ))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    let (status, _) = h
        .call(
            ApiRequest::new(Method::POST, "/containers/create?platform=windows/amd64")
                .json(&json!({"Image": "alpine"})),
        )
        .await;
    // Moby with containerd's image store: the image lacks that platform.
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn create_warns_about_what_is_ignored() {
    let h = harness();
    let (status, body) = h
        .call(
            ApiRequest::new(Method::POST, "/containers/create").json(&json!({
                "Image": "alpine",
                "HostConfig": {
                    "PortBindings": {"80/tcp": [{"HostPort": "8080"}]},
                    "RestartPolicy": {"Name": "unless-stopped"},
                },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    // Only the ports; the restart policy is applied.
    assert_eq!(body["Warnings"].as_array().expect("warnings").len(), 1);
}

#[tokio::test]
async fn users_are_resolved_from_the_containers_files_at_every_start() {
    let h = harness();
    h.runtime.set_file(
        "/etc/passwd",
        "root:x:0:0:root:/root:/bin/sh\nnode:x:1000:1000::/home/node:/bin/sh\n",
    );
    h.runtime.set_file(
        "/etc/group",
        "root:x:0:root\nnode:x:1000:\nusers:x:100:node\n",
    );
    let user = |uid, gid, additional_gids: &[u32], home: &str| ProcessUser {
        uid,
        gid,
        additional_gids: additional_gids.to_vec(),
        home: home.to_owned(),
    };
    for (spec, group_add, expected) in [
        ("", json!(null), user(0, 0, &[0], "/root")),
        (
            "node",
            json!(null),
            user(1000, 1000, &[1000, 100], "/home/node"),
        ),
        (
            "node:root",
            json!(["users", "7"]),
            user(1000, 0, &[0, 100, 7], "/home/node"),
        ),
        ("4242", json!(null), user(4242, 0, &[0], "/")),
    ] {
        let id = h
            .create(
                "",
                json!({"Image": "alpine", "User": spec, "HostConfig": {"GroupAdd": group_add}}),
            )
            .await;
        assert_eq!(
            h.post(&format!("/containers/{id}/start")).await.0,
            StatusCode::NO_CONTENT
        );
        assert_eq!(h.runtime.started_as(&id), Some(expected), "{spec}");
        // Config.User stays as given.
        assert_eq!(h.inspect(&id).await["Config"]["User"], spec);
    }

    // An unknown user fails the start (not the create), as in Docker.
    let id = h
        .create("nobody", json!({"Image": "alpine", "User": "nobody"}))
        .await;
    let (status, body) = h.post("/containers/nobody/start").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body["message"],
        "unable to find user nobody: no matching entries in passwd file"
    );
    let state = &h.inspect(&id).await["State"];
    assert_eq!(state["Status"], "created");
    assert_eq!(state["ExitCode"], 128);
    assert!(!h.runtime.has_task(&id));
}

#[tokio::test]
async fn oom_kills_are_reported_until_the_next_start() {
    let h = harness();
    h.create("hog", json!({"Image": "alpine", "Cmd": ["oom"]}))
        .await;
    h.post("/containers/hog/start").await;
    assert_eq!(
        h.wait("hog", "not-running").await.1,
        json!({"StatusCode": 137})
    );
    let state = &h.inspect("hog").await["State"];
    assert_eq!(state["OOMKilled"], true);
    assert_eq!(state["ExitCode"], 137);
    assert_eq!(state["Status"], "exited");

    // A normal exit clears it.
    h.run("fine", &["true"]).await;
    h.wait("fine", "not-running").await;
    assert_eq!(h.inspect("fine").await["State"]["OOMKilled"], false);
}

#[tokio::test]
async fn containers_are_found_by_id_name_and_prefix() {
    let h = harness();
    let id = h.create("web", json!({"Image": "alpine"})).await;
    for reference in [id.as_str(), &id[..12], &id[..3], "web"] {
        assert_eq!(h.inspect(reference).await["Id"], id, "{reference}");
    }
    let (status, body) = h.get("/containers/nope/json").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(message(&body), "No such container: nope");
    for target in [
        "/containers/nope/start",
        "/containers/nope/stop",
        "/containers/nope/kill",
        "/containers/nope/wait",
    ] {
        assert_eq!(h.post(target).await.0, StatusCode::NOT_FOUND, "{target}");
    }
    assert_eq!(h.delete("/containers/nope").await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn start_stop_and_restart() {
    let h = harness();
    let id = h
        .create("web", json!({"Image": "alpine", "Cmd": ["sleep", "60"]}))
        .await;
    assert_eq!(
        h.post("/containers/web/start").await.0,
        StatusCode::NO_CONTENT
    );
    let state = &h.inspect("web").await["State"];
    assert_eq!(state["Status"], "running");
    assert_eq!(state["Running"], true);
    assert!(state["Pid"].as_u64().expect("pid") > 0);
    assert_ne!(state["StartedAt"], "0001-01-01T00:00:00Z");
    assert!(h.runtime.has_task(&id));

    // Starting a running container is a no-op (304, empty body).
    assert_eq!(
        h.post("/containers/web/start").await,
        (StatusCode::NOT_MODIFIED, Value::Null)
    );

    assert_eq!(
        h.post("/containers/web/stop").await.0,
        StatusCode::NO_CONTENT
    );
    let state = &h.inspect("web").await["State"];
    assert_eq!(state["Status"], "exited");
    assert_eq!(state["ExitCode"], 128 + 15);
    assert_eq!(state["Pid"], 0);
    assert_ne!(state["FinishedAt"], "0001-01-01T00:00:00Z");
    assert!(!h.runtime.has_task(&id), "exited task deleted");
    assert_eq!(
        h.post("/containers/web/stop").await.0,
        StatusCode::NOT_MODIFIED
    );

    // Restart works from both states.
    assert_eq!(
        h.post("/containers/web/restart").await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(h.inspect("web").await["State"]["Status"], "running");
    assert_eq!(
        h.post("/containers/web/restart?t=0").await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(h.inspect("web").await["State"]["Status"], "running");

    // A custom stop signal.
    assert_eq!(
        h.post("/containers/web/stop?signal=SIGINT").await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(h.inspect("web").await["State"]["ExitCode"], 128 + 2);
    let (status, body) = h.post("/containers/web/stop?signal=NOPE").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(message(&body), "Invalid signal: NOPE");
}

#[tokio::test(start_paused = true)]
async fn stop_kills_after_the_timeout() {
    let h = harness();
    h.run("stubborn", &["ignore-term"]).await;
    let started = tokio::time::Instant::now();
    assert_eq!(
        h.post("/containers/stubborn/stop?t=3").await.0,
        StatusCode::NO_CONTENT
    );
    assert!(started.elapsed() >= std::time::Duration::from_secs(3));
    assert_eq!(h.inspect("stubborn").await["State"]["ExitCode"], 128 + 9);

    // The container's StopTimeout is the default; the request's `t` overrides it.
    let id = h
        .create(
            "slow",
            json!({"Image": "alpine", "Cmd": ["ignore-term"], "StopTimeout": 7}),
        )
        .await;
    assert_eq!(
        h.post(&format!("/containers/{id}/start")).await.0,
        StatusCode::NO_CONTENT
    );
    let started = tokio::time::Instant::now();
    assert_eq!(
        h.post("/containers/slow/stop").await.0,
        StatusCode::NO_CONTENT
    );
    assert!(started.elapsed() >= std::time::Duration::from_secs(7));
}

#[tokio::test]
async fn kill() {
    let h = harness();
    let id = h
        .create("web", json!({"Image": "alpine", "Cmd": ["sleep", "60"]}))
        .await;
    let (status, body) = h.post("/containers/web/kill").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        message(&body),
        format!("Cannot kill container: web: Container {id} is not running")
    );

    h.post("/containers/web/start").await;
    let (status, body) = h.post("/containers/web/kill?signal=BOGUS").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(message(&body), "Invalid signal: BOGUS");

    // `SIGKILL` (the default) returns once the container has exited.
    assert_eq!(
        h.post("/containers/web/kill").await.0,
        StatusCode::NO_CONTENT
    );
    let state = &h.inspect("web").await["State"];
    assert_eq!(state["Status"], "exited");
    assert_eq!(state["ExitCode"], 137);

    // Other signals are only sent.
    h.post("/containers/web/start").await;
    assert_eq!(
        h.post("/containers/web/kill?signal=HUP").await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        h.wait("web", "not-running").await.1,
        json!({"StatusCode": 129})
    );
}

#[tokio::test]
async fn remove() {
    let h = harness();
    let id = h.run("web", &["sleep", "60"]).await;
    let (status, body) = h.delete("/containers/web").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        message(&body),
        "cannot remove container \"/web\": container is running: stop the container before \
         removing or force remove"
    );
    assert_eq!(h.inspect("web").await["State"]["Running"], true);

    assert_eq!(
        h.delete("/containers/web?force=1&v=1").await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(h.runtime.removed(), std::slice::from_ref(&id));
    assert_eq!(
        h.get(&format!("/containers/{id}/json")).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(h.delete("/containers/web").await.0, StatusCode::NOT_FOUND);

    // Created and exited containers go without force.
    let created = h.create("", json!({"Image": "alpine"})).await;
    assert_eq!(
        h.delete(&format!("/containers/{created}")).await.0,
        StatusCode::NO_CONTENT
    );
}

#[tokio::test]
async fn wait_conditions() {
    let h = harness();
    let id = h
        .create("web", json!({"Image": "alpine", "Cmd": ["sleep", "60"]}))
        .await;

    // A container that is not running returns at once.
    assert_eq!(
        h.wait("web", "").await,
        (StatusCode::OK, json!({"StatusCode": 0}))
    );
    let (status, body) = h.wait("web", "sometime").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(message(&body), "invalid condition: \"sometime\"");

    // `next-exit` registered before the start sees the first exit.
    let next_exit = {
        let response = h
            .api
            .handle(ApiRequest::new(
                Method::POST,
                "/containers/web/wait?condition=next-exit",
            ))
            .await;
        // Headers come before the container exits.
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-type"], "application/json");
        tokio::spawn(response.into_body().collect())
    };
    h.post("/containers/web/start").await;
    let not_running = tokio::spawn({
        let response = h
            .api
            .handle(ApiRequest::new(Method::POST, "/containers/web/wait"))
            .await;
        response.into_body().collect()
    });
    h.runtime.exit(&id, 3);
    let body = |collected: http_body_util::Collected<_>| -> Value {
        serde_json::from_slice(&collected.to_bytes()).expect("JSON")
    };
    assert_eq!(
        body(next_exit.await.expect("task").expect("body")),
        json!({"StatusCode": 3})
    );
    assert_eq!(
        body(not_running.await.expect("task").expect("body")),
        json!({"StatusCode": 3})
    );

    // `removed` waits for the removal.
    let removed = tokio::spawn({
        let response = h
            .api
            .handle(ApiRequest::new(
                Method::POST,
                "/containers/web/wait?condition=removed",
            ))
            .await;
        response.into_body().collect()
    });
    tokio::task::yield_now().await;
    assert!(!removed.is_finished());
    h.delete("/containers/web").await;
    assert_eq!(
        body(removed.await.expect("task").expect("body")),
        json!({"StatusCode": 3})
    );
}

#[tokio::test]
async fn failed_start_keeps_the_container_created() {
    let h = harness();
    h.create("broken", json!({"Image": "alpine", "Cmd": ["missing"]}))
        .await;
    let (status, body) = h.post("/containers/broken/start").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        message(&body).contains("executable file not found"),
        "{body}"
    );
    let state = &h.inspect("broken").await["State"];
    assert_eq!(state["Status"], "created");
    assert_eq!(state["ExitCode"], 127);
    assert!(
        state["Error"]
            .as_str()
            .expect("error")
            .contains("not found")
    );
    let (_, list) = h.get("/containers/json?all=1").await;
    assert_eq!(list[0]["Status"], "Created");
    assert_eq!(
        h.wait("broken", "not-running").await.1,
        json!({"StatusCode": 127, "Error": {"Message": state["Error"]}})
    );
}

#[tokio::test]
async fn auto_remove() {
    let h = harness();
    let id = h
        .create(
            "once",
            json!({"Image": "alpine", "Cmd": ["true"], "HostConfig": {"AutoRemove": true}}),
        )
        .await;
    let removed = tokio::spawn({
        let response = h
            .api
            .handle(ApiRequest::new(
                Method::POST,
                "/containers/once/wait?condition=removed",
            ))
            .await;
        response.into_body().collect()
    });
    h.post("/containers/once/start").await;
    removed.await.expect("task").expect("body");
    assert_eq!(h.runtime.removed(), [id]);
    assert_eq!(
        h.get("/containers/once/json").await.0,
        StatusCode::NOT_FOUND
    );
}

/// Bound on waits that a broken cleanup would leave hanging.
const HANG: std::time::Duration = std::time::Duration::from_secs(5);

/// `POST /containers/{reference}/wait`, registered now and collected later.
async fn spawn_wait(
    h: &Harness,
    reference: &str,
    condition: &str,
) -> tokio::task::JoinHandle<Value> {
    let response = h
        .api
        .handle(ApiRequest::new(
            Method::POST,
            &format!("/containers/{reference}/wait?condition={condition}"),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    tokio::spawn(async move {
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("infallible")
            .to_bytes();
        serde_json::from_slice(&bytes).expect("JSON body")
    })
}

#[tokio::test]
async fn failed_start_with_auto_remove_removes_the_container() {
    // `docker run --rm busybox commandNotFound` (Moby's
    // `TestRunContainerWithRmFlagCannotStartContainer`): the CLI waits for the removal.
    let h = harness();
    let id = h
        .create(
            "sparkles",
            json!({"Image": "alpine", "Cmd": ["missing"], "HostConfig": {"AutoRemove": true}}),
        )
        .await;
    let removed = spawn_wait(&h, "sparkles", "removed").await;
    let (status, body) = h.post("/containers/sparkles/start").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        message(&body).contains("executable file not found"),
        "{body}"
    );
    let waited = tokio::time::timeout(HANG, removed)
        .await
        .expect("the removal ends the wait")
        .expect("task");
    assert_eq!(waited["StatusCode"], 127);
    assert_eq!(waited["Error"]["Message"], message(&body));
    assert_eq!(h.runtime.removed(), [id]);
    assert_eq!(
        h.get("/containers/sparkles/json").await.0,
        StatusCode::NOT_FOUND
    );
    // The name is free again.
    h.create("sparkles", json!({"Image": "alpine"})).await;
}

#[tokio::test]
async fn failed_starts_get_mobys_exit_codes() {
    let h = harness();
    for (cmd, status, code) in [
        ("missing", StatusCode::BAD_REQUEST, 127),
        ("noexec", StatusCode::BAD_REQUEST, 126),
    ] {
        h.create(cmd, json!({"Image": "alpine", "Cmd": [cmd]}))
            .await;
        let (got, body) = h.post(&format!("/containers/{cmd}/start")).await;
        assert_eq!(got, status, "{body}");
        let state = &h.inspect(cmd).await["State"];
        assert_eq!(state["ExitCode"], code, "{cmd}");
        assert_eq!(state["Status"], "created");
        assert_eq!(state["Error"].as_str(), Some(message(&body)));
    }
    let id = h
        .create("other", json!({"Image": "alpine", "Cmd": ["true"]}))
        .await;
    h.runtime
        .fail_next_start(&id, "failed to mount the root file system");
    let (status, _) = h.post("/containers/other/start").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(h.inspect("other").await["State"]["ExitCode"], 128);
}

#[tokio::test]
async fn failed_start_keeps_the_last_run_and_can_be_retried() {
    let h = harness();
    let id = h.run("job", &["exit", "3"]).await;
    assert_eq!(h.wait("job", "not-running").await.1["StatusCode"], 3);
    // A `next-exit` waiter is not woken by a failed start (as in Moby).
    let mut next = spawn_wait(&h, "job", "next-exit").await;
    h.runtime
        .fail_next_start(&id, "failed to mount the root file system");
    let (status, body) = h.post("/containers/job/start").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let state = &h.inspect("job").await["State"];
    assert_eq!(state["Status"], "exited");
    // Moby keeps an earlier nonzero exit code.
    assert_eq!(state["ExitCode"], 3);
    assert_eq!(state["Error"].as_str(), Some(message(&body)));
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), &mut next)
            .await
            .is_err()
    );

    // The next start works and clears the error.
    let (status, _) = h.post("/containers/job/start").await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let waited = tokio::time::timeout(HANG, next)
        .await
        .expect("the exit ends the wait")
        .expect("task");
    assert_eq!(waited, json!({"StatusCode": 3}));
    assert_eq!(h.inspect("job").await["State"]["Error"], "");
}

#[tokio::test]
async fn early_start_failure_removes_an_auto_remove_container() {
    // The user is resolved before the runtime starts anything.
    let h = harness();
    h.runtime
        .set_file("/etc/passwd", "root:x:0:0:root:/root:/bin/sh\n");
    let id = h
        .create(
            "nobody",
            json!({"Image": "alpine", "Cmd": ["true"], "User": "nobody2",
                   "HostConfig": {"AutoRemove": true}}),
        )
        .await;
    let removed = spawn_wait(&h, "nobody", "removed").await;
    let (status, body) = h.post("/containers/nobody/start").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        message(&body).contains("unable to find user nobody2"),
        "{body}"
    );
    let waited = tokio::time::timeout(HANG, removed)
        .await
        .expect("the removal ends the wait")
        .expect("task");
    assert_eq!(waited["StatusCode"], 128);
    assert_eq!(h.runtime.starts(&id), 0);
    assert_eq!(h.runtime.removed(), [id]);
}

#[tokio::test]
async fn list_and_filters() {
    let h = harness();
    h.create(
        "created",
        json!({"Image": "alpine", "Labels": {"tier": "db"}}),
    )
    .await;
    h.run("running", &["sleep", "60"]).await;
    let exited = h.run("exited", &["exit", "2"]).await;
    h.wait(&exited, "not-running").await;
    h.run("ok", &["true"]).await;
    h.wait("ok", "not-running").await;

    assert_eq!(h.names("").await, ["/running"]);
    assert_eq!(
        h.names("?all=1").await,
        ["/ok", "/exited", "/running", "/created"]
    );
    assert_eq!(h.names("?limit=2").await, ["/ok", "/exited"]);
    let filter = |f: &str| format!("?filters={f}");
    assert_eq!(
        h.names(&filter(r#"{"status":["exited"]}"#)).await,
        ["/ok", "/exited"]
    );
    assert_eq!(
        h.names(&filter(r#"{"exited":["2"]}"#)).await,
        Vec::<String>::new()
    );
    assert_eq!(
        h.names(&format!("?all=1&{}", &filter(r#"{"exited":["2"]}"#)[1..]))
            .await,
        ["/exited"]
    );
    assert_eq!(
        h.names(&filter(r#"{"status":["created"],"label":["tier=db"]}"#))
            .await,
        ["/created"]
    );
    assert_eq!(
        h.names(&format!("?all=1&{}", &filter(r#"{"name":["^/ex"]}"#)[1..]))
            .await,
        ["/exited"]
    );
    assert_eq!(
        h.names(&format!(
            "?all=1&{}",
            &filter(&format!(r#"{{"id":["{}"]}}"#, &exited[..10]))[1..]
        ))
        .await,
        ["/exited"]
    );
    assert_eq!(
        h.names(&format!(
            "?all=1&{}",
            &filter(r#"{"before":["exited"]}"#)[1..]
        ))
        .await,
        ["/running", "/created"]
    );
    assert_eq!(
        h.names(&format!(
            "?all=1&{}",
            &filter(r#"{"since":["running"]}"#)[1..]
        ))
        .await,
        ["/ok", "/exited"]
    );
    assert_eq!(
        h.names(&format!(
            "?all=1&{}",
            &filter(r#"{"ancestor":["alpine"]}"#)[1..]
        ))
        .await
        .len(),
        4
    );

    let (status, body) = h
        .get(&format!(
            "/containers/json{}",
            filter(r#"{"status":["up"]}"#)
        ))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(message(&body), "invalid filter 'status=up'");
    let (status, body) = h
        .get(&format!(
            "/containers/json{}",
            filter(r#"{"colour":["red"]}"#)
        ))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(message(&body), "invalid filter 'colour'");
    let (status, _) = h
        .get(&format!(
            "/containers/json{}",
            filter(r#"{"since":["nope"]}"#)
        ))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn list_entries_have_the_moby_shape() {
    let h = harness();
    let id = h.run("web", &["sleep", "60"]).await;
    let (_, list) = h.get("/containers/json?size=1").await;
    let entry = &list[0];
    let created = entry["Created"].as_u64().expect("Created");
    assert_eq!(
        entry,
        &json!({
            "Id": id,
            "Names": ["/web"],
            "Image": "alpine",
            "ImageID": IMAGE_ID,
            "Command": "sleep 60",
            "Created": created,
            "Ports": [],
            "Labels": {"org.example.image": "fake"},
            "State": "running",
            "Status": "Up Less than a second",
            "HostConfig": {"NetworkMode": "bridge"},
            "NetworkSettings": {"Networks": {}},
            "Mounts": [],
            "SizeRw": super::fake::FAKE_RW_SIZE,
            "SizeRootFs": super::fake::FAKE_RW_SIZE + super::fake::FAKE_IMAGE_SIZE,
        })
    );
    h.post("/containers/web/stop").await;
    let (_, list) = h.get("/containers/json?all=true").await;
    assert_eq!(list[0]["Status"], "Exited (143) Less than a second ago");
}

/// Moby's `TestContainerList_Annotations`: list entries carry `HostConfig.Annotations` from API
/// 1.46 on, older requests get none; inspect and Hafen's own view are not affected.
#[tokio::test]
async fn list_entries_carry_annotations_from_api_1_46() {
    let h = harness();
    let annotations = json!({"foo": "bar", "io.kubernetes.docker.type": "container"});
    let id = h
        .create(
            "annotated",
            json!({"Image": "alpine", "HostConfig": {"Annotations": annotations}}),
        )
        .await;
    h.create(
        "empty",
        json!({"Image": "alpine", "HostConfig": {"Annotations": {}}}),
    )
    .await;
    h.create("plain", json!({"Image": "alpine"})).await;
    let host_config = |list: &Value, name: &str| {
        list.as_array()
            .expect("list")
            .iter()
            .find(|c| c["Names"][0] == name)
            .map(|c| c["HostConfig"].clone())
            .expect("listed")
    };
    for (prefix, expected) in [
        ("/v1.44", None),
        ("/v1.45", None),
        ("/v1.46", Some(&annotations)),
        ("/v1.51", Some(&annotations)),
        ("", Some(&annotations)),
    ] {
        let (status, list) = h
            .get(&format!(
                "{prefix}/containers/json?all=1&filters={{\"id\":[\"{id}\"]}}"
            ))
            .await;
        assert_eq!(status, StatusCode::OK, "{list}");
        assert_eq!(list.as_array().map(Vec::len), Some(1), "{prefix}: {list}");
        let mut want = json!({"NetworkMode": "bridge"});
        if let Some(annotations) = expected {
            want["Annotations"] = annotations.clone();
        }
        assert_eq!(host_config(&list, "/annotated"), want, "{prefix}");

        // Empty or missing annotations are left out (`omitempty`).
        let (_, list) = h.get(&format!("{prefix}/containers/json?all=1")).await;
        for name in ["/empty", "/plain"] {
            assert_eq!(
                host_config(&list, name),
                json!({"NetworkMode": "bridge"}),
                "{prefix} {name}"
            );
        }
    }
    let (_, inspect) = h.get("/v1.44/containers/annotated/json").await;
    assert_eq!(inspect["HostConfig"]["Annotations"], annotations);
    assert_eq!(
        h.api
            .container_summaries(true)
            .iter()
            .filter(|summary| summary.name == "annotated")
            .count(),
        1
    );
}

#[tokio::test]
async fn info_counts_containers() {
    let h = harness();
    h.create("one", json!({"Image": "alpine"})).await;
    h.run("two", &["sleep", "60"]).await;
    let (_, info) = h.get("/info").await;
    assert_eq!(info["Containers"], 2);
    assert_eq!(info["ContainersRunning"], 1);
    assert_eq!(info["ContainersStopped"], 1);
    assert_eq!(info["ContainersPaused"], 0);
}

#[tokio::test]
async fn wrong_methods_and_unknown_actions() {
    let h = harness();
    let (status, _) = h.get("/containers/create").await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    let (status, _) = h.post("/containers/json").await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    let (status, _) = h.post("/containers/x/pause/now").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn security_options_shape_the_spec() {
    let h = harness();
    let spec = |id: &str| h.runtime.created(id).expect("created").spec;

    // Docker's default profile unless told otherwise; `SecurityOpt` comes back as sent.
    let id = h.create("", json!({"Image": "alpine"})).await;
    let seccomp = &spec(&id)["linux"]["seccomp"];
    assert_eq!(seccomp["defaultAction"], "SCMP_ACT_ERRNO");
    assert_eq!(
        seccomp["architectures"],
        json!(["SCMP_ARCH_AARCH64", "SCMP_ARCH_ARM"])
    );
    assert_eq!(spec(&id)["process"]["noNewPrivileges"], false);
    assert_eq!(
        h.inspect(&id).await["HostConfig"]["SecurityOpt"],
        Value::Null
    );

    for (security_opt, privileged) in [(json!(["seccomp=unconfined"]), false), (json!(null), true)]
    {
        let id = h
            .create(
                "",
                json!({"Image": "alpine", "HostConfig": {
                    "SecurityOpt": security_opt, "Privileged": privileged,
                }}),
            )
            .await;
        assert!(
            spec(&id)["linux"].get("seccomp").is_none(),
            "{security_opt} privileged={privileged}"
        );
    }

    // A profile file as the CLI sends it (its content), and `no-new-privileges`.
    let profile = r#"{"defaultAction":"SCMP_ACT_ALLOW","syscalls":[{"names":["keyctl"],"action":"SCMP_ACT_ERRNO"}]}"#;
    let options = json!([format!("seccomp={profile}"), "no-new-privileges"]);
    let id = h
        .create(
            "",
            json!({"Image": "alpine", "HostConfig": {"SecurityOpt": options}}),
        )
        .await;
    assert_eq!(
        spec(&id)["linux"]["seccomp"],
        json!({
            "defaultAction": "SCMP_ACT_ALLOW",
            "syscalls": [{"names": ["keyctl"], "action": "SCMP_ACT_ERRNO"}],
        })
    );
    assert_eq!(spec(&id)["process"]["noNewPrivileges"], true);
    assert_eq!(h.inspect(&id).await["HostConfig"]["SecurityOpt"], options);

    // CAP_SYS_ADMIN unlocks `mount` in the default profile.
    let allows_mount = |spec: &Value| {
        spec["linux"]["seccomp"]["syscalls"]
            .as_array()
            .expect("syscalls")
            .iter()
            .any(|s| {
                s["names"]
                    .as_array()
                    .expect("names")
                    .contains(&json!("mount"))
            })
    };
    assert!(!allows_mount(&spec(&id_of(&h, json!({})).await)));
    assert!(allows_mount(&spec(
        &id_of(&h, json!({"CapAdd": ["SYS_ADMIN"]})).await
    )));
}

async fn id_of(h: &Harness, host_config: Value) -> String {
    h.create("", json!({"Image": "alpine", "HostConfig": host_config}))
        .await
}

#[tokio::test]
async fn invalid_security_options_are_rejected() {
    let h = harness();
    for (options, expected) in [
        (json!(["bogus"]), r#"invalid --security-opt 1: "bogus""#),
        (json!(["bogus=1"]), r#"invalid --security-opt 2: "bogus=1""#),
        (
            json!([
                r#"seccomp={"defaultAction":"SCMP_ACT_ERRNO","architectures":["SCMP_ARCH_AARCH64"],"archMap":[{"architecture":"SCMP_ARCH_AARCH64"}]}"#
            ]),
            "both 'architectures' and 'archMap' are specified in the seccomp profile, use either 'architectures' or 'archMap'",
        ),
        (
            json!(["seccomp=/no/such/file.json"]),
            "Decoding seccomp profile failed: ",
        ),
    ] {
        let (status, body) = h
            .call(
                ApiRequest::new(Method::POST, "/containers/create?name=bad").json(&json!({
                    "Image": "alpine",
                    "HostConfig": {"SecurityOpt": options},
                })),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{options}");
        assert!(message(&body).starts_with(expected), "{}", message(&body));
    }
    // Nothing was created, and the name is still free.
    assert_eq!(h.names("?all=1").await, Vec::<String>::new());
    h.create("bad", json!({"Image": "alpine"})).await;
}

/// Lets spawned tasks (exit monitors) run; advances the paused clock by 1 ms.
async fn settle() {
    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
}

async fn sleep_ms(ms: u64) {
    tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
}

impl Harness {
    /// Creates and starts a container with a restart policy.
    async fn run_with_policy(&self, name: &str, cmd: &[&str], policy: Value) -> String {
        let id = self
            .create(
                name,
                json!({"Image": "alpine", "Cmd": cmd, "HostConfig": {"RestartPolicy": policy}}),
            )
            .await;
        assert_eq!(
            self.post(&format!("/containers/{id}/start")).await.0,
            StatusCode::NO_CONTENT
        );
        id
    }

    /// `State.Status` and `RestartCount`.
    async fn restart_state(&self, reference: &str) -> (String, u64) {
        let inspect = self.inspect(reference).await;
        (
            inspect["State"]["Status"]
                .as_str()
                .expect("status")
                .to_owned(),
            inspect["RestartCount"].as_u64().expect("count"),
        )
    }

    async fn update(&self, reference: &str, body: Value) -> (StatusCode, Value) {
        self.call(
            ApiRequest::new(Method::POST, &format!("/containers/{reference}/update")).json(&body),
        )
        .await
    }
}

#[tokio::test(start_paused = true)]
async fn on_failure_restarts_with_back_off_up_to_the_limit() {
    let h = harness();
    let id = h
        .run_with_policy(
            "crash",
            &["exit", "3"],
            json!({"Name": "on-failure", "MaximumRetryCount": 2}),
        )
        .await;
    settle().await;
    let inspect = h.inspect("crash").await;
    assert_eq!(inspect["State"]["Status"], "restarting");
    assert_eq!(inspect["State"]["Restarting"], true);
    assert_eq!(
        inspect["State"]["Running"], true,
        "restarting counts as running"
    );
    assert_eq!(inspect["State"]["ExitCode"], 3);
    assert_eq!(inspect["State"]["Pid"], 0);
    assert_eq!(inspect["RestartCount"], 1);
    assert_eq!(h.runtime.starts(&id), 1);

    // 100 ms after the first exit: second run, which exits again; the delay doubles.
    sleep_ms(100).await;
    assert_eq!(h.runtime.starts(&id), 2);
    assert_eq!(h.restart_state("crash").await, ("restarting".to_owned(), 2));
    sleep_ms(150).await;
    assert_eq!(h.runtime.starts(&id), 2, "the second delay is 200 ms");
    sleep_ms(60).await;
    assert_eq!(h.runtime.starts(&id), 3);

    // The third exit is past the limit: exited for good.
    let inspect = h.inspect("crash").await;
    assert_eq!(inspect["State"]["Status"], "exited");
    assert_eq!(inspect["State"]["Restarting"], false);
    assert_eq!(inspect["State"]["Running"], false);
    assert_eq!(inspect["State"]["ExitCode"], 3);
    assert_eq!(inspect["RestartCount"], 2);
    sleep_ms(120_000).await;
    assert_eq!(h.runtime.starts(&id), 3);

    // A successful exit is no failure.
    let id = h
        .run_with_policy("ok", &["true"], json!({"Name": "on-failure"}))
        .await;
    sleep_ms(1000).await;
    assert_eq!(h.restart_state("ok").await, ("exited".to_owned(), 0));
    assert_eq!(h.runtime.starts(&id), 1);

    // A manual start resets the count.
    assert_eq!(
        h.post("/containers/crash/start").await.0,
        StatusCode::NO_CONTENT
    );
    settle().await;
    assert_eq!(h.restart_state("crash").await, ("restarting".to_owned(), 1));
}

#[tokio::test(start_paused = true)]
async fn back_off_resets_after_ten_seconds_of_running() {
    let h = harness();
    let id = h
        .run_with_policy("web", &["sleep", "inf"], json!({"Name": "always"}))
        .await;
    h.runtime.exit(&id, 0);
    settle().await;
    assert_eq!(h.restart_state("web").await, ("restarting".to_owned(), 1));
    sleep_ms(100).await;
    assert_eq!(h.restart_state("web").await, ("running".to_owned(), 1));

    // A short run: 200 ms next.
    h.runtime.exit(&id, 1);
    sleep_ms(150).await;
    assert_eq!(h.restart_state("web").await.0, "restarting");
    sleep_ms(60).await;
    assert_eq!(h.restart_state("web").await, ("running".to_owned(), 2));

    // Ten seconds of running: back to 100 ms.
    sleep_ms(10_000).await;
    h.runtime.exit(&id, 1);
    sleep_ms(110).await;
    assert_eq!(h.restart_state("web").await, ("running".to_owned(), 3));
}

#[tokio::test(start_paused = true)]
async fn stop_waits_for_cleanup_without_signalling_an_exited_task() {
    let h = harness();
    let id = h
        .run_with_policy("web", &["sleep", "inf"], json!({"Name": "always"}))
        .await;
    let output = h.runtime.hold_output(&id);
    h.runtime.exit(&id, 1);
    settle().await;
    // The monitor knows the process is gone, but cannot publish the exit until the
    // last output is logged. Its shim can already be closing at this point.
    h.runtime.fail_next_signal(&id, "ttrpc: closed");
    let stop = h.post("/containers/web/stop");
    tokio::pin!(stop);
    tokio::select! {
        result = &mut stop => panic!("stop returned before cleanup: {result:?}"),
        () = settle() => {}
    }
    drop(output);
    assert_eq!(stop.await.0, StatusCode::NO_CONTENT);
    sleep_ms(1000).await;
    assert_eq!(h.restart_state("web").await, ("exited".to_owned(), 0));
    assert_eq!(h.inspect("web").await["State"]["ExitCode"], 1);

    // No signal was attempted, so the injected error still applies to the next
    // run. The same failure on a live process must reach the caller.
    assert_eq!(
        h.post("/containers/web/start").await.0,
        StatusCode::NO_CONTENT
    );
    let (status, error) = h.post("/containers/web/stop").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(error["message"], "ttrpc: closed");
    assert_eq!(
        h.post("/containers/web/stop").await.0,
        StatusCode::NO_CONTENT
    );
}

#[tokio::test(start_paused = true)]
async fn stop_and_kill_disable_restarts_until_the_next_start() {
    let h = harness();
    let id = h
        .run_with_policy("web", &["sleep", "inf"], json!({"Name": "always"}))
        .await;
    // `docker stop` on a running container: no restart.
    assert_eq!(
        h.post("/containers/web/stop").await.0,
        StatusCode::NO_CONTENT
    );
    sleep_ms(120_000).await;
    assert_eq!(h.restart_state("web").await, ("exited".to_owned(), 0));
    assert_eq!(h.runtime.starts(&id), 1);

    // A start enables them again; a stop while a restart is pending cancels it.
    assert_eq!(
        h.post("/containers/web/start").await.0,
        StatusCode::NO_CONTENT
    );
    h.runtime.exit(&id, 1);
    settle().await;
    assert_eq!(h.restart_state("web").await.0, "restarting");
    assert_eq!(
        h.post("/containers/web/stop").await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(h.restart_state("web").await, ("exited".to_owned(), 1));
    sleep_ms(120_000).await;
    assert_eq!(
        h.runtime.starts(&id),
        2,
        "the pending restart was cancelled"
    );
    assert_eq!(
        h.post("/containers/web/stop").await.0,
        StatusCode::NOT_MODIFIED
    );

    // `docker kill` (SIGKILL) while restarting.
    h.post("/containers/web/start").await;
    h.runtime.exit(&id, 1);
    settle().await;
    assert_eq!(
        h.post("/containers/web/kill").await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(h.restart_state("web").await.0, "exited");
    sleep_ms(120_000).await;
    assert_eq!(h.runtime.starts(&id), 3);

    // `docker kill` of the running process.
    h.post("/containers/web/start").await;
    assert_eq!(
        h.post("/containers/web/kill").await.0,
        StatusCode::NO_CONTENT
    );
    sleep_ms(120_000).await;
    assert_eq!(h.restart_state("web").await, ("exited".to_owned(), 0));
    assert_eq!(h.inspect("web").await["State"]["ExitCode"], 137);
    assert_eq!(h.runtime.starts(&id), 4);

    // `docker restart` while restarting: started at once, count reset.
    h.post("/containers/web/start").await;
    h.runtime.exit(&id, 1);
    settle().await;
    assert_eq!(
        h.post("/containers/web/restart").await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(h.restart_state("web").await, ("running".to_owned(), 0));
    assert_eq!(h.runtime.starts(&id), 6);
    sleep_ms(1000).await;
    assert_eq!(h.runtime.starts(&id), 6, "the old timer did not fire");
}

#[tokio::test(start_paused = true)]
async fn a_signal_other_than_the_stop_signal_is_a_manual_stop_only() {
    // As in Moby: `docker kill -s HUP` (not the stop signal) does not cancel restarts, but counts
    // as a manual stop, which `unless-stopped` honours and `always` does not.
    let h = harness();
    let always = h
        .create(
            "always",
            json!({"Image": "alpine", "Cmd": ["sleep", "inf"], "StopSignal": "SIGINT",
                   "HostConfig": {"RestartPolicy": {"Name": "always"}}}),
        )
        .await;
    let unless = h
        .create(
            "unless",
            json!({"Image": "alpine", "Cmd": ["sleep", "inf"], "StopSignal": "SIGINT",
                   "HostConfig": {"RestartPolicy": {"Name": "unless-stopped"}}}),
        )
        .await;
    for name in ["always", "unless"] {
        h.post(&format!("/containers/{name}/start")).await;
        assert_eq!(
            h.post(&format!("/containers/{name}/kill?signal=HUP"))
                .await
                .0,
            StatusCode::NO_CONTENT
        );
    }
    sleep_ms(1000).await;
    assert_eq!(h.restart_state("always").await, ("running".to_owned(), 1));
    assert_eq!(h.runtime.starts(&always), 2);
    assert_eq!(h.restart_state("unless").await, ("exited".to_owned(), 0));
    assert_eq!(h.runtime.starts(&unless), 1);

    // The stop signal cancels.
    h.post("/containers/always/kill?signal=SIGINT").await;
    sleep_ms(1000).await;
    assert_eq!(h.restart_state("always").await.0, "exited");
}

#[tokio::test(start_paused = true)]
async fn restarting_containers_in_wait_list_and_rm() {
    let h = harness();
    let id = h
        .run_with_policy("web", &["sleep", "inf"], json!({"Name": "always"}))
        .await;

    // `wait` returns at an exit even though the container restarts, as in Moby.
    let api = &h;
    let (wait, ()) = tokio::join!(api.wait("web", "not-running"), async {
        settle().await;
        h.runtime.exit(&id, 4);
    });
    assert_eq!(wait, (StatusCode::OK, json!({"StatusCode": 4})));

    // Restarting containers are listed without `all`, as Moby does.
    assert_eq!(h.names("").await, ["/web"]);
    assert_eq!(
        h.names("?filters={\"status\":[\"restarting\"]}").await,
        ["/web"]
    );
    let (_, list) = h.get("/containers/json").await;
    let status = list[0]["Status"].as_str().expect("status");
    assert!(status.starts_with("Restarting (4) "), "{status}");
    assert_eq!(list[0]["State"], "restarting");
    // Counted as running.
    let (_, info) = h.get("/info").await;
    assert_eq!(info["ContainersRunning"], 1);
    // `start` while restarting: nothing to do.
    assert_eq!(
        h.post("/containers/web/start").await.0,
        StatusCode::NOT_MODIFIED
    );

    let (status, body) = h.delete("/containers/web").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        message(&body),
        "cannot remove container \"/web\": container is restarting: stop the container before \
         removing or force remove"
    );
    assert_eq!(
        h.delete("/containers/web?force=1").await.0,
        StatusCode::NO_CONTENT
    );
    sleep_ms(120_000).await;
    assert_eq!(h.runtime.starts(&id), 1);
    assert_eq!(h.runtime.removed(), [id]);

    // `rm -f` of a running `always` container does not restart it while removing.
    let id = h
        .run_with_policy("db", &["sleep", "inf"], json!({"Name": "always"}))
        .await;
    assert_eq!(
        h.delete("/containers/db?force=1").await.0,
        StatusCode::NO_CONTENT
    );
    sleep_ms(1000).await;
    assert_eq!(h.runtime.starts(&id), 1);
}

#[tokio::test(start_paused = true)]
async fn update_changes_the_restart_policy() {
    let h = harness();
    let id = h.run("web", &["sleep", "inf"]).await;
    // What `docker update --restart on-failure:1` sends: every resource unset.
    let (status, body) = h
        .update(
            "web",
            json!({
                "CpuShares": 0, "Memory": 0, "CgroupParent": "", "BlkioWeight": 0,
                "BlkioWeightDevice": null, "Devices": null, "Ulimits": null,
                "OomKillDisable": null, "PidsLimit": null,
                "RestartPolicy": {"Name": "on-failure", "MaximumRetryCount": 1},
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"Warnings": []}));
    assert_eq!(
        h.inspect("web").await["HostConfig"]["RestartPolicy"],
        json!({"Name": "on-failure", "MaximumRetryCount": 1})
    );
    h.runtime.exit(&id, 1);
    sleep_ms(1000).await;
    assert_eq!(h.restart_state("web").await, ("running".to_owned(), 1));
    h.runtime.exit(&id, 1);
    sleep_ms(1000).await;
    assert_eq!(h.restart_state("web").await, ("exited".to_owned(), 1));

    // An empty name keeps the policy.
    assert_eq!(
        h.update("web", json!({"Memory": 0})).await.0,
        StatusCode::OK
    );
    assert_eq!(
        h.inspect("web").await["HostConfig"]["RestartPolicy"]["Name"],
        "on-failure"
    );

    for (body, expected) in [
        (
            json!({"RestartPolicy": {"Name": "always", "MaximumRetryCount": 2}}),
            "invalid restart policy: maximum retry count can only be used with 'on-failure'",
        ),
        (
            json!({"RestartPolicy": {"Name": "on-failure", "MaximumRetryCount": -1}}),
            "invalid restart policy: maximum retry count cannot be negative",
        ),
        (
            json!({"RestartPolicy": {"Name": "sometimes"}}),
            "invalid restart policy: unknown policy 'sometimes'; use one of 'no', 'always', \
             'on-failure', or 'unless-stopped'",
        ),
        (
            json!({"Memory": 1_048_576}),
            "updating Memory is not supported by Hafen yet; only the restart policy can be \
             updated",
        ),
    ] {
        let (status, response) = h.update("web", body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
        assert_eq!(message(&response), expected);
    }

    let (status, response) = h
        .update("nope", json!({"RestartPolicy": {"Name": "always"}}))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{response}");

    h.create(
        "temp",
        json!({"Image": "alpine", "HostConfig": {"AutoRemove": true}}),
    )
    .await;
    let (status, response) = h
        .update("temp", json!({"RestartPolicy": {"Name": "always"}}))
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        message(&response),
        "Restart policy cannot be updated because AutoRemove is enabled for the container"
    );
    assert_eq!(
        h.inspect("temp").await["HostConfig"]["RestartPolicy"]["Name"],
        "no"
    );
    assert_eq!(
        h.update("temp", json!({"RestartPolicy": {"Name": "no"}}))
            .await
            .0,
        StatusCode::OK
    );
}

#[tokio::test(start_paused = true)]
async fn a_lost_task_is_not_restarted_until_boot() {
    let h = harness();
    let policy = |name: &str| json!({"Name": name});
    let lost_always = h
        .run_with_policy("lost-always", &["sleep", "inf"], policy("always"))
        .await;
    let lost_on_failure = h
        .run_with_policy("lost-on-failure", &["sleep", "inf"], policy("on-failure"))
        .await;
    let lost_no = h.run("lost-no", &["sleep", "inf"]).await;
    let stopped_always = h
        .run_with_policy("stopped-always", &["sleep", "inf"], policy("always"))
        .await;
    let stopped_unless = h
        .run_with_policy(
            "stopped-unless",
            &["sleep", "inf"],
            policy("unless-stopped"),
        )
        .await;
    let never_started = h
        .create(
            "never-started",
            json!({"Image": "alpine", "HostConfig": {"RestartPolicy": {"Name": "always"}}}),
        )
        .await;
    for name in ["stopped-always", "stopped-unless"] {
        h.post(&format!("/containers/{name}/stop")).await;
    }
    // The VM stops: tasks are gone without an exit status.
    for id in [&lost_always, &lost_on_failure, &lost_no] {
        h.runtime.lose(id);
    }
    sleep_ms(120_000).await;
    for name in ["lost-always", "lost-on-failure", "lost-no"] {
        let inspect = h.inspect(name).await;
        assert_eq!(inspect["State"]["Status"], "exited", "{name}");
        assert_eq!(inspect["State"]["ExitCode"], 255, "{name}");
    }

    let mut started = h.api.containers.start_at_boot().await;
    started.sort();
    let mut expected = vec![lost_always, lost_on_failure, stopped_always];
    expected.sort();
    assert_eq!(started, expected);
    for name in ["lost-always", "lost-on-failure", "stopped-always"] {
        assert_eq!(
            h.restart_state(name).await,
            ("running".to_owned(), 0),
            "{name}"
        );
    }
    for id in [&lost_no, &stopped_unless, &never_started] {
        assert!(!h.runtime.has_task(id));
    }
}

/// `docker rename` of a running container (Moby's `TestStartAttachWithRename`,
/// `TestRenameRunningContainerAndReuse`): the ID, process, waiters, exec instances and logs stay;
/// the old name is free at once.
#[tokio::test(start_paused = true)]
async fn rename_keeps_the_running_container() {
    let h = harness();
    let id = h.run("before", &["ignore-term"]).await;
    let (status, exec) = h
        .call(
            ApiRequest::new(Method::POST, "/containers/before/exec")
                .json(&json!({"Cmd": ["true"]})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{exec}");
    // A waiter subscribed under the old name sees the exit under the new one.
    let waiter = {
        let response = h
            .api
            .handle(ApiRequest::new(Method::POST, "/containers/before/wait"))
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        tokio::spawn(response.into_body().collect())
    };

    let (status, body) = h.post("/containers/before/rename?name=after").await;
    assert_eq!((status, body), (StatusCode::NO_CONTENT, Value::Null));
    let inspect = h.inspect("after").await;
    assert_eq!(inspect["Id"], id);
    assert_eq!(inspect["Name"], "/after");
    assert_eq!(inspect["State"]["Status"], "running");
    assert!(h.runtime.has_task(&id), "the process keeps running");
    let (status, body) = h.get("/containers/before/json").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(message(&body), "No such container: before");
    assert_eq!(h.names("").await, ["/after"]);
    assert_eq!(h.names("?filters={\"name\":[\"after\"]}").await, ["/after"]);
    assert_eq!(
        h.names("?filters={\"name\":[\"before\"]}").await,
        Vec::<String>::new()
    );
    let exec_id = exec["Id"].as_str().expect("Id");
    let (status, exec) = h.get(&format!("/exec/{exec_id}/json")).await;
    assert_eq!(status, StatusCode::OK, "{exec}");
    assert_eq!(exec["ContainerID"], id);
    let (status, _) = h.get("/containers/after/logs?stdout=1").await;
    assert_eq!(status, StatusCode::OK);

    // The old name can be used again right away.
    let reuse = h.create("before", json!({"Image": "alpine"})).await;
    assert_ne!(reuse, id);

    // `docker stop --time=2 after`: the process ignores SIGTERM and is killed.
    assert_eq!(
        h.post("/containers/after/stop?t=2").await.0,
        StatusCode::NO_CONTENT
    );
    let collected = waiter.await.expect("task").expect("body");
    let result: Value = serde_json::from_slice(&collected.to_bytes()).expect("JSON");
    assert_eq!(result, json!({"StatusCode": 137}));
    assert_eq!(h.inspect(&id).await["State"]["ExitCode"], 137);
}

/// A client can disconnect after the new name is reserved but before DNS is updated.
#[tokio::test]
async fn dropping_a_rename_request_does_not_leave_both_names_reserved() {
    let h = harness();
    let id = h.create("before", json!({"Image": "alpine"})).await;
    let containers = &h.api.containers;
    let container = containers.get(&id).unwrap();
    let network = containers.net_ops.lock().await;
    tokio::select! {
        _ = h.post("/containers/before/rename?name=after") => panic!("network is locked"),
        () = async {
            while containers.get("after").is_err() {
                tokio::task::yield_now().await;
            }
        } => {}
        () = tokio::time::sleep(std::time::Duration::from_secs(2)) => panic!("name not reserved"),
    }
    // The request is gone. Let the operation finish before inspecting the index.
    drop(network);
    let _operation = container.ops.lock().await;
    assert!(containers.get("before").is_err());
    assert_eq!(containers.get("after").unwrap().id(), id);
}

/// Moby's checks and messages; a failed rename changes nothing.
#[tokio::test]
async fn rename_errors_keep_the_old_name() {
    let h = harness();
    let web = h.create("web", json!({"Image": "alpine"})).await;
    let db = h.create("db", json!({"Image": "alpine"})).await;
    let cases = [
        (
            "/containers/web/rename",
            StatusCode::BAD_REQUEST,
            "Neither old nor new names may be empty".to_owned(),
        ),
        (
            "/containers/web/rename?name=",
            StatusCode::BAD_REQUEST,
            "Neither old nor new names may be empty".to_owned(),
        ),
        (
            "/containers/web/rename?name=web",
            StatusCode::BAD_REQUEST,
            "Renaming a container with the same name as its current name".to_owned(),
        ),
        (
            &*format!("/containers/{}/rename?name=/web", &web[..12]),
            StatusCode::BAD_REQUEST,
            "Renaming a container with the same name as its current name".to_owned(),
        ),
        (
            "/containers/web/rename?name=new:invalid",
            StatusCode::BAD_REQUEST,
            "Invalid container name (/new:invalid), only [a-zA-Z0-9][a-zA-Z0-9_.-] are allowed"
                .to_owned(),
        ),
        (
            "/containers/web/rename?name=x",
            StatusCode::BAD_REQUEST,
            "Invalid container name (/x), only [a-zA-Z0-9][a-zA-Z0-9_.-] are allowed".to_owned(),
        ),
        (
            "/containers/web/rename?name=db",
            StatusCode::CONFLICT,
            format!(
                "Error when allocating new name: Conflict. The container name \"/db\" is already \
                 in use by container \"{db}\". You have to remove (or rename) that container to \
                 be able to reuse that name."
            ),
        ),
        (
            "/containers/nothing/rename?name=other",
            StatusCode::NOT_FOUND,
            "No such container: nothing".to_owned(),
        ),
    ];
    for (target, status, text) in cases {
        let (got, body) = h.post(target).await;
        assert_eq!(got, status, "{target}: {body}");
        assert_eq!(message(&body), text, "{target}");
    }
    let mut names = h.names("?all=1").await;
    names.sort();
    assert_eq!(names, ["/db", "/web"]);
    assert_eq!(h.inspect("web").await["Id"], web);

    // A leading `/` is accepted; renaming twice works (moby#47186); a stopped container too.
    // After removal a hex-only name could still resolve to an unrelated ID prefix.
    for (from, to) in [("web", "/ctr1"), ("ctr1", "ctr2")] {
        let (status, body) = h
            .post(&format!("/containers/{from}/rename?name={to}"))
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    }
    assert_eq!(h.inspect("ctr2").await["Id"], web);
    let mut names = h.names("?all=1").await;
    names.sort();
    assert_eq!(names, ["/ctr2", "/db"]);
    for free in ["web", "ctr1"] {
        h.create(free, json!({"Image": "alpine"})).await;
    }
    assert_eq!(
        h.post("/containers/ctr2/start").await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        h.delete("/containers/ctr2?force=1").await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        h.post("/containers/ctr2/rename?name=ctr3").await.0,
        StatusCode::NOT_FOUND
    );
}

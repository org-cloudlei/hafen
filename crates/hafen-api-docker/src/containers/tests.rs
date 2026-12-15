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
    assert_eq!(status, StatusCode::BAD_REQUEST);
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
    assert_eq!(body["Warnings"].as_array().expect("warnings").len(), 2);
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
        ("node", json!(null), user(1000, 1000, &[100], "/home/node")),
        (
            "node:root",
            json!(["users", "7"]),
            user(1000, 0, &[100, 7], "/home/node"),
        ),
        ("4242", json!(null), user(4242, 0, &[], "/")),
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
            "SizeRw": 0,
            "SizeRootFs": 0,
        })
    );
    h.post("/containers/web/stop").await;
    let (_, list) = h.get("/containers/json?all=true").await;
    assert_eq!(list[0]["Status"], "Exited (143) Less than a second ago");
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

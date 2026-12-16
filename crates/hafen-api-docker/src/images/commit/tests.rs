//! `docker commit`: request parsing, Moby's config merge and documents, and `POST /commit`
//! end to end through [`Api::handle`] with the fake runtime and a recording image store.

use std::sync::{Arc, Mutex, PoisonError};

use http_body_util::BodyExt as _;
use hyper::{Method, StatusCode};
use serde_json::{Value, json};

use super::*;
use crate::containers::fake::{FakeRuntime, IMAGE_ID, ScratchDir};
use crate::images::{
    Archive, DeleteItem, ImageInspect, ImageStore, ImageSummary, InspectOptions, ListOptions,
    LoginRequest, PullRequest, PullStream, SaveRequest, SaveStream,
};
use crate::{Api, ApiRequest, Engine, SystemState};

fn query(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

fn options(pairs: &[(&str, &str)]) -> CommitOptions {
    CommitOptions::parse(&query(pairs), None, b"").expect("valid")
}

/// The config `docker run busybox` gives a container: the image's `PATH` and `Cmd`.
fn busybox() -> ContainerConfig {
    ContainerConfig {
        env: vec!["PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_owned()],
        cmd: vec!["sh".to_owned()],
        ..ContainerConfig::default()
    }
}

fn source(config: ContainerConfig) -> CommitSource {
    CommitSource {
        id: "c".repeat(64),
        image: "sha256:parent".to_owned(),
        cmd: config.cmd.clone(),
        config,
    }
}

#[test]
fn parses_the_cli_request() {
    // `docker commit -a me -m hi -c 'ENV A=1' -p=false web me/app:v1`
    let parsed = options(&[
        ("container", "web"),
        ("repo", "me/app"),
        ("tag", "v1"),
        ("author", "me"),
        ("comment", "hi"),
        ("changes", "ENV A=1"),
        ("changes", "CMD [\"sh\"]"),
        ("pause", "0"),
    ]);
    assert_eq!(parsed.container, "web");
    assert_eq!(
        parsed
            .reference
            .as_ref()
            .map(ToString::to_string)
            .as_deref(),
        Some("docker.io/me/app:v1")
    );
    assert_eq!(parsed.image_ref(), "me/app:v1");
    assert_eq!(
        (parsed.author.as_str(), parsed.comment.as_str()),
        ("me", "hi")
    );
    assert_eq!(parsed.changes, ["ENV A=1", "CMD [\"sh\"]"]);
    assert!(!parsed.pause);
    assert_eq!(parsed.config, None);

    // Defaults: paused, dangling; a name without a tag gets `latest`, one in `repo` stays.
    let parsed = options(&[("container", "web")]);
    assert!(parsed.pause);
    assert_eq!(parsed.reference, None);
    assert_eq!(parsed.image_ref(), "");
    assert_eq!(options(&[("repo", "app")]).image_ref(), "app:latest");
    assert_eq!(options(&[("repo", "app:2")]).image_ref(), "app:2");
    assert_eq!(
        options(&[("repo", "app:2"), ("tag", "3")]).image_ref(),
        "app:3"
    );
    // `BoolValueOrDefault`: a given but empty `pause` is false.
    assert!(!options(&[("pause", "")]).pause);
    assert!(options(&[("pause", "1")]).pause);
}

#[test]
fn reads_a_config_from_the_body() {
    let parse = |body: &str| CommitOptions::parse(&[], Some("application/json"), body.as_bytes());
    // The CLI sends `null`; Go leaves the config nil for an object without config fields.
    for body in ["", "null", "{}", r#"{"HostConfig": {}}"#, " \n"] {
        assert_eq!(parse(body).expect("valid").config, None, "{body:?}");
    }
    let config = parse(r#"{"Cmd": "top", "Env": ["A=1"], "ExposedPorts": {"80/tcp": {}}}"#)
        .expect("valid")
        .config
        .expect("a config");
    assert_eq!(config.cmd, ["top"]);
    assert_eq!(config.env, ["A=1"]);
    assert_eq!(config.exposed_ports.iter().collect::<Vec<_>>(), ["80/tcp"]);

    for (body, content_type, needle) in [
        ("{", Some("application/json"), "invalid JSON"),
        ("[1]", Some("application/json"), "invalid JSON"),
        (r#"{"Cmd": 5}"#, Some("application/json"), "invalid JSON"),
        (
            "null",
            Some("text/plain"),
            "unsupported Content-Type header (text/plain)",
        ),
        ("null", None, "unsupported Content-Type header ()"),
    ] {
        let error = CommitOptions::parse(&[], content_type, body.as_bytes()).expect_err(body);
        assert_eq!(error.status(), StatusCode::BAD_REQUEST, "{body}");
        assert!(error.to_string().contains(needle), "{body}: {error}");
    }
}

#[test]
fn invalid_names_are_bad_requests() {
    for (pairs, needle) in [
        (&[("repo", "App")][..], "lowercase"),
        (
            &[(
                "repo",
                "a@sha256:4bcff63911fcb4448bd4fdacec207030997caf25e9bea4045fa6c8c44de311d1",
            )][..],
            "cannot import digest reference",
        ),
        (&[("repo", "a"), ("tag", "-x")][..], ""),
    ] {
        let error = CommitOptions::parse(&query(pairs), None, b"").expect_err("invalid");
        assert_eq!(error.status(), StatusCode::BAD_REQUEST, "{pairs:?}");
        assert!(error.to_string().contains(needle), "{pairs:?}: {error}");
    }
}

#[test]
fn changes_as_test_commit_change_expects_them() {
    let changes = [
        "EXPOSE 8080",
        "ENV DEBUG true",
        "ENV test 1",
        "ENV PATH /foo",
        "LABEL foo bar",
        r#"CMD ["/bin/sh"]"#,
        "WORKDIR /opt",
        r#"ENTRYPOINT ["/bin/sh"]"#,
        "USER testuser",
        "VOLUME /var/lib/docker",
        "ONBUILD /usr/local/bin/python-build --dir /app/src",
    ];
    let pairs: Vec<(&str, &str)> = changes.iter().map(|c| ("changes", *c)).collect();
    let request = options(&pairs).request(source(busybox())).expect("valid");
    assert_eq!(
        serde_json::to_value(&request.config).expect("json"),
        json!({
            "User": "testuser",
            "ExposedPorts": {"8080/tcp": {}},
            // `PATH` is replaced where the container's config has it.
            "Env": ["PATH=/foo", "DEBUG=true", "test=1"],
            "Entrypoint": ["/bin/sh"],
            "Cmd": ["/bin/sh"],
            "Volumes": {"/var/lib/docker": {}},
            "WorkingDir": "/opt",
            "Labels": {"foo": "bar"},
            "OnBuild": ["/usr/local/bin/python-build --dir /app/src"],
        })
    );
    assert_eq!(request.created_by, "sh");
    assert!(request.pause);

    // TestCommitChangeLabels: the change wins over the container's label.
    let mut labelled = busybox();
    labelled
        .labels
        .insert("some".to_owned(), "label".to_owned());
    let request = options(&[("changes", "LABEL some=label2")])
        .request(source(labelled))
        .expect("valid");
    assert_eq!(request.config.labels["some"], "label2");

    // TestCommitInheritsEnv: `$PATH` expands from the container's config.
    let mut config = busybox();
    config.env = vec!["PATH=/bin".to_owned()];
    let request = options(&[("changes", "ENV PATH=/usr/bin:$PATH")])
        .request(source(config))
        .expect("valid");
    assert_eq!(request.config.env, ["PATH=/usr/bin:/bin"]);

    let error = options(&[("changes", "RUN true")])
        .request(source(busybox()))
        .expect_err("not a change");
    assert_eq!(error.status(), StatusCode::BAD_REQUEST);
    assert_eq!(error.to_string(), "run is not a valid change command");
}

#[test]
fn a_body_config_is_completed_from_the_container() {
    let mut container = busybox();
    container
        .labels
        .insert("a".to_owned(), "container".to_owned());
    container.working_dir = "/srv".to_owned();
    container.healthcheck = Some(Healthcheck {
        test: vec!["CMD".to_owned(), "true".to_owned()],
        interval: 5,
        retries: 3,
        ..Healthcheck::default()
    });
    let mut parsed = options(&[("changes", "LABEL b=change")]);
    parsed.config = Some(ContainerConfig {
        env: vec!["A=1".to_owned()],
        entrypoint: vec!["top".to_owned()],
        labels: [("a".to_owned(), "body".to_owned())].into(),
        healthcheck: Some(Healthcheck {
            interval: 7,
            ..Healthcheck::default()
        }),
        ..ContainerConfig::default()
    });
    let config = parsed.request(source(container)).expect("valid").config;
    // The body's own values win; what it lacks comes from the container (Moby's `merge`).
    assert_eq!(
        config.env,
        [
            "A=1",
            "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
        ]
    );
    assert_eq!(config.labels["a"], "body");
    assert_eq!(config.labels["b"], "change");
    assert_eq!(config.entrypoint, ["top"]);
    // With an entrypoint of its own, the container's command is not taken over.
    assert_eq!(config.cmd.len(), 0, "{:?}", config.cmd);
    assert_eq!(config.working_dir, "/srv");
    assert_eq!(
        config.healthcheck,
        Some(Healthcheck {
            test: vec!["CMD".to_owned(), "true".to_owned()],
            interval: 7,
            retries: 3,
            ..Healthcheck::default()
        })
    );
}

#[test]
fn the_container_config_keeps_what_an_image_config_has() {
    let config: Config = serde_json::from_value(json!({
        "Hostname": "web",
        "User": "app",
        "Env": ["A=1"],
        "Cmd": "top",
        "Entrypoint": null,
        "ExposedPorts": {"80/tcp": {}},
        "Volumes": {"/data": {}},
        "WorkingDir": "/srv",
        "Labels": {"l": "v"},
        "StopSignal": "SIGINT",
        "OnBuild": ["RUN true"],
        "Shell": ["/bin/bash", "-c"],
        "Healthcheck": {"Test": ["CMD-SHELL", "true"], "Retries": 2},
        "Tty": true,
        "Image": "busybox",
    }))
    .expect("config");
    assert_eq!(
        serde_json::to_value(container_config(&config)).expect("json"),
        json!({
            "User": "app",
            "ExposedPorts": {"80/tcp": {}},
            "Env": ["A=1"],
            "Cmd": ["top"],
            "Volumes": {"/data": {}},
            "WorkingDir": "/srv",
            "Labels": {"l": "v"},
            "StopSignal": "SIGINT",
            "Healthcheck": {"Test": ["CMD-SHELL", "true"], "Retries": 2},
            "OnBuild": ["RUN true"],
            "Shell": ["/bin/bash", "-c"],
        })
    );
}

fn request(author: &str) -> CommitRequest {
    let mut request = options(&[("comment", "hi"), ("author", author)])
        .request(source(busybox()))
        .expect("valid");
    request.config.labels.insert("l".to_owned(), "v".to_owned());
    request
}

fn parent_config() -> Value {
    json!({
        "architecture": "arm64",
        "variant": "v8",
        "os": "linux",
        "author": "parent author",
        "config": {"Cmd": ["sh"]},
        "rootfs": {"type": "layers", "diff_ids": ["sha256:base"]},
        "history": [{"created": "2024-01-01T00:00:00Z", "created_by": "BusyBox"}],
    })
}

#[test]
fn documents_as_moby_writes_them() {
    let created = "2026-12-16T10:00:00.5Z";
    assert_eq!(
        request("me").config_document(&parent_config(), Some("sha256:new"), created),
        json!({
            "created": created,
            "author": "me",
            // The parent's platform, without its variant (Moby's `generateCommitImageConfig`).
            "architecture": "arm64",
            "os": "linux",
            "config": {
                "Env": ["PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"],
                "Cmd": ["sh"],
                "Labels": {"l": "v"},
            },
            "rootfs": {"type": "layers", "diff_ids": ["sha256:base", "sha256:new"]},
            "history": [
                {"created": "2024-01-01T00:00:00Z", "created_by": "BusyBox"},
                {"created": created, "created_by": "sh", "author": "me", "comment": "hi"},
            ],
        })
    );
    // No changes: no layer, an empty history entry, and the parent's author.
    let config = request("").config_document(&parent_config(), None, created);
    assert_eq!(config["rootfs"]["diff_ids"], json!(["sha256:base"]));
    assert_eq!(config["author"], "parent author");
    assert_eq!(
        config["history"][1],
        json!({
            "created": created,
            "created_by": "sh",
            "author": "parent author",
            "comment": "hi",
            "empty_layer": true,
        })
    );
    // A parent without platform or layers (`FROM scratch` imports): the guest's.
    let config = request("").config_document(&json!({}), Some("sha256:new"), created);
    assert_eq!(
        (config["architecture"].as_str(), config["os"].as_str()),
        (Some("arm64"), Some("linux"))
    );
    assert_eq!(config["rootfs"]["diff_ids"], json!(["sha256:new"]));
    assert!(config.get("author").is_none());

    let config = Descriptor {
        media_type: super::super::import::CONFIG_MEDIA_TYPE.to_owned(),
        digest: "sha256:c".to_owned(),
        size: 3,
    };
    let base = json!({"mediaType": "application/vnd.docker.image.rootfs.diff.tar.gzip", "digest": "sha256:b", "size": 9, "annotations": {"a": "b"}});
    assert_eq!(
        manifest(&config, std::slice::from_ref(&base)),
        json!({
            "schemaVersion": 2,
            "mediaType": MANIFEST_MEDIA_TYPE,
            "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": "sha256:c", "size": 3},
            "layers": [base],
        })
    );
}

#[test]
fn the_empty_layer_is_an_empty_tar() {
    use sha2::{Digest as _, Sha256};
    use std::fmt::Write as _;
    let digest = Sha256::digest([0_u8; 1024]);
    let id = digest.iter().fold("sha256:".to_owned(), |mut id, b| {
        let _ = write!(id, "{b:02x}");
        id
    });
    assert_eq!(EMPTY_LAYER, id);
}

#[test]
fn image_events_in_moby_order() {
    let named = options(&[("repo", "me/app")])
        .request(source(busybox()))
        .expect("valid");
    let events = events("sha256:i", &named);
    let summary: Vec<_> = events
        .iter()
        .map(|e| {
            (
                e.action.as_str(),
                e.actor_id.as_str(),
                e.attributes["name"].as_str(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        [
            ("create", "sha256:i", "sha256:i"),
            ("tag", "sha256:i", "me/app:latest")
        ]
    );
    let dangling = request("");
    let events = super::events("sha256:i", &dangling);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].attributes["l"], "v");
}

// --- `POST /commit` through the API ------------------------------------------------------------

struct Running;

impl Engine for Running {
    fn system(&self) -> SystemState {
        SystemState {
            vm_state: "running".to_owned(),
            ..SystemState::default()
        }
    }
}

/// Records commits and answers with [`NEW_ID`], or with `fail` once set.
#[derive(Clone, Default)]
struct Store {
    commits: Arc<Mutex<Vec<CommitRequest>>>,
    fail: Arc<Mutex<Option<ImageError>>>,
}

const NEW_ID: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";

impl Store {
    fn commits(&self) -> Vec<CommitRequest> {
        self.commits
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[expect(
    clippy::unused_async_trait_impl,
    reason = "the fake store answers at once"
)]
impl ImageStore for Store {
    fn pull(&self, _: PullRequest) -> PullStream {
        tokio::sync::mpsc::channel(1).1
    }
    async fn list(&self, _: ListOptions) -> Result<Vec<ImageSummary>, ImageError> {
        Ok(Vec::new())
    }
    async fn inspect(&self, name: &str, _: InspectOptions) -> Result<ImageInspect, ImageError> {
        Err(ImageError::no_such_image(name))
    }
    async fn remove(&self, name: &str, _: bool) -> Result<Vec<DeleteItem>, ImageError> {
        Err(ImageError::no_such_image(name))
    }
    async fn tag(&self, name: &str, _: Reference) -> Result<(), ImageError> {
        Err(ImageError::no_such_image(name))
    }
    fn load(&self, _: Archive) -> PullStream {
        tokio::sync::mpsc::channel(1).1
    }
    async fn save(&self, _: SaveRequest) -> Result<SaveStream, ImageError> {
        Err(ImageError::Internal("no save".into()))
    }
    async fn login(&self, _: LoginRequest) -> Result<(), ImageError> {
        Ok(())
    }
    async fn commit(&self, request: CommitRequest) -> Result<String, ImageError> {
        if let Some(error) = self
            .fail
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            return Err(error);
        }
        self.commits
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(request);
        Ok(NEW_ID.to_owned())
    }
}

struct Harness {
    api: Api<Running, FakeRuntime, Store>,
    store: Store,
    _dir: ScratchDir,
}

fn harness() -> Harness {
    let dir = ScratchDir::new();
    let store = Store::default();
    Harness {
        api: Api::new(
            hafen_core::host::Host::detect(),
            Running,
            FakeRuntime::default(),
        )
        .with_containers_dir(dir.path().to_owned())
        .with_images(store.clone()),
        store,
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

    async fn commit(&self, target: &str) -> (StatusCode, Value) {
        // As the CLI sends it: a `null` config.
        let mut request = ApiRequest::new(Method::POST, target);
        request.content_type = Some("application/json".to_owned());
        request.body = "null".into();
        self.call(request).await
    }

    async fn create(&self, name: &str, body: &Value) -> String {
        let (status, response) = self
            .call(
                ApiRequest::new(
                    Method::POST,
                    &format!("/v1.51/containers/create?name={name}"),
                )
                .json(body),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{response}");
        response["Id"].as_str().expect("Id").to_owned()
    }
}

#[tokio::test]
async fn commits_a_container_with_moby_events() {
    let h = harness();
    let id = h
        .create(
            "web",
            &json!({"Image": "alpine", "Cmd": ["top", "-b"], "Labels": {"some": "label"}}),
        )
        .await;
    let (_, mut events) = h.api.events().subscribe(
        hafen_core::events::EventFilter::default(),
        hafen_core::events::Window::default(),
    );

    let (status, body) = h
        .commit("/v1.51/commit?container=web&repo=snap&comment=hi&author=me&changes=LABEL%20some%3Dlabel2")
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body, json!({"Id": NEW_ID}));

    let commits = h.store.commits();
    assert_eq!(commits.len(), 1);
    let commit = &commits[0];
    assert_eq!(commit.container, id);
    assert_eq!(commit.image, IMAGE_ID);
    assert!(commit.pause);
    assert_eq!(
        commit
            .reference
            .as_ref()
            .map(ToString::to_string)
            .as_deref(),
        Some("docker.io/library/snap:latest")
    );
    assert_eq!(
        (commit.author.as_str(), commit.comment.as_str()),
        ("me", "hi")
    );
    assert_eq!(commit.created_by, "top -b");
    assert_eq!(commit.config.cmd, ["top", "-b"]);
    // The image's label (merged into the container at create) and the changed one.
    assert_eq!(commit.config.labels["some"], "label2");
    assert_eq!(commit.config.labels["org.example.image"], "fake");

    let mut seen = Vec::new();
    for _ in 0..3 {
        let event = events.next().await.expect("event");
        seen.push((
            event.kind,
            event.action.clone(),
            event.actor_id.clone(),
            event.attributes,
        ));
    }
    assert_eq!(
        seen.iter()
            .map(|(kind, action, actor, attributes)| (
                *kind,
                action.as_str(),
                actor.as_str(),
                attributes["name"].as_str()
            ))
            .collect::<Vec<_>>(),
        [
            (
                hafen_core::events::EventType::Image,
                "create",
                NEW_ID,
                NEW_ID
            ),
            (
                hafen_core::events::EventType::Image,
                "tag",
                NEW_ID,
                "snap:latest"
            ),
            (
                hafen_core::events::EventType::Container,
                "commit",
                id.as_str(),
                "web"
            ),
        ]
    );
    let commit_attributes = &seen[2].3;
    assert_eq!(commit_attributes["comment"], "hi");
    assert_eq!(commit_attributes["imageID"], NEW_ID);
    assert_eq!(commit_attributes["imageRef"], "snap:latest");
    assert_eq!(commit_attributes["image"], "alpine");
    // The container keeps its own labels.
    let (_, inspect) = h
        .call(ApiRequest::new(Method::GET, "/containers/web/json"))
        .await;
    assert_eq!(inspect["Config"]["Labels"]["some"], "label");

    // `-p=false`, by ID prefix, dangling.
    let (status, _) = h
        .commit(&format!("/v1.51/commit?container={}&pause=0", &id[..12]))
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let commits = h.store.commits();
    assert!(!commits[1].pause);
    assert_eq!(commits[1].reference, None);
}

#[tokio::test]
async fn commit_errors_match_moby() {
    let h = harness();
    h.create("web", &json!({"Image": "alpine"})).await;
    for (target, status, message) in [
        (
            "/v1.51/commit",
            StatusCode::BAD_REQUEST,
            "invalid name or ID supplied: \"\"",
        ),
        (
            "/v1.51/commit?container=nope",
            StatusCode::NOT_FOUND,
            "No such container: nope",
        ),
        // The container is looked up before the changes are read.
        (
            "/v1.51/commit?container=nope&changes=RUN%20x",
            StatusCode::NOT_FOUND,
            "No such container: nope",
        ),
        (
            "/v1.51/commit?container=web&changes=RUN%20x",
            StatusCode::BAD_REQUEST,
            "run is not a valid change command",
        ),
        (
            "/v1.51/commit?container=web&repo=Web",
            StatusCode::BAD_REQUEST,
            "lowercase",
        ),
    ] {
        let (got, body) = h.commit(target).await;
        assert_eq!(got, status, "{target}: {body}");
        assert!(
            body["message"]
                .as_str()
                .is_some_and(|m| m.contains(message)),
            "{target}: {body}"
        );
    }
    assert_eq!(h.store.commits().len(), 0);

    // The store's errors keep their status; no `commit` event then.
    let (_, mut events) = h.api.events().subscribe(
        hafen_core::events::EventFilter::default(),
        hafen_core::events::Window::default(),
    );
    *h.store.fail.lock().expect("lock") = Some(ImageError::no_such_image("sha256:gone"));
    let (status, body) = h.commit("/v1.51/commit?container=web").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["message"], "No such image: sha256:gone");
    let quiet = tokio::time::timeout(std::time::Duration::from_millis(50), events.next()).await;
    assert!(quiet.is_err(), "unexpected event: {quiet:?}");

    let (status, _) = h.call(ApiRequest::new(Method::GET, "/v1.51/commit")).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn without_an_image_store_commit_fails() {
    let dir = ScratchDir::new();
    let api = Api::new(
        hafen_core::host::Host::detect(),
        Running,
        FakeRuntime::default(),
    )
    .with_containers_dir(dir.path().to_owned());
    let created = api
        .handle(
            ApiRequest::new(Method::POST, "/containers/create?name=web")
                .json(&json!({"Image": "alpine"})),
        )
        .await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let response = api
        .handle(ApiRequest::new(Method::POST, "/commit?container=web"))
        .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

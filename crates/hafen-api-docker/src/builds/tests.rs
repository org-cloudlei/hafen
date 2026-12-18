//! Tests of the build endpoints against a fake `buildkitd` ([`FakeBuildkit`]).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use hafen_buildkit::control::control_client::ControlClient;
use hafen_buildkit::control::{
    Exporter as ControlExporter, InfoRequest, SolveRequest, StatusResponse, UsageRecord, Vertex,
    VertexLog,
};
use hafen_buildkit::fake::{FakeBuildkit, Outcome};
use hafen_core::events::{Event, EventFilter, EventType, Window};
use hafen_core::host::Host;
use http_body_util::BodyExt as _;
use hyper::body::Bytes;
use hyper::{Method, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::UnixStream;
use tokio::sync::mpsc;

use super::options::{BuildOptions, OptionsError, Output};
use super::prune;
use crate::containers::fake::FakeRuntime;
use crate::images::Upload;
use crate::query::Query;
use crate::version::{ApiVersion, MAX_VERSION};
use crate::{Api, ApiRequest, ApiResponse, Engine, SystemState};

const DIGEST: &str = "sha256:4f1d0c3b2a1908e7d6c5b4a39281706f5e4d3c2b1a09f8e7d6c5b4a392817060";

struct Running;

impl Engine for Running {
    fn system(&self) -> SystemState {
        SystemState {
            vm_state: "running".to_owned(),
            ..SystemState::default()
        }
    }
}

fn host() -> Host {
    Host {
        os: "macos".to_owned(),
        arch: "aarch64".to_owned(),
        macos_version: None,
        model: None,
        chip: None,
        cpus: None,
        memory_bytes: None,
    }
}

fn api(fake: &FakeBuildkit) -> Api<Running, FakeRuntime> {
    Api::new(host(), Running, FakeRuntime::default()).with_builder(fake.buildkit())
}

/// `POST target` with `body` as the streamed upload.
fn build_request(target: &str, body: &[u8]) -> ApiRequest {
    let (sender, receiver) = mpsc::channel(1);
    sender
        .try_send(Ok(Bytes::copy_from_slice(body)))
        .expect("room for one chunk");
    let mut request = ApiRequest::new(Method::POST, target);
    request.upload = Some(Upload::new(receiver));
    request
}

async fn body(response: ApiResponse) -> Bytes {
    response
        .into_body()
        .collect()
        .await
        .expect("a complete body")
        .to_bytes()
}

/// The JSON messages of a streamed response.
async fn messages(response: ApiResponse) -> Vec<Value> {
    let bytes = body(response).await;
    std::str::from_utf8(&bytes)
        .expect("UTF-8")
        .split("\r\n")
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_str(line).expect("a JSON message"))
        .collect()
}

fn subscribe(api: &Api<Running, FakeRuntime>) -> hafen_core::events::Subscription {
    api.events()
        .subscribe(EventFilter::default(), Window::default())
        .1
}

async fn next_event(events: &mut hafen_core::events::Subscription) -> Event {
    tokio::time::timeout(Duration::from_secs(5), events.next())
        .await
        .expect("an event in time")
        .expect("the bus is open")
}

fn exported(names: &str) -> HashMap<String, String> {
    let config = json!({"config": {"Labels": {"org.example": "yes"}}}).to_string();
    HashMap::from([
        ("containerimage.digest".to_owned(), DIGEST.to_owned()),
        ("image.name".to_owned(), names.to_owned()),
        ("containerimage.config".to_owned(), STANDARD.encode(config)),
    ])
}

fn step_statuses() -> Vec<StatusResponse> {
    let started = prost_types::Timestamp {
        seconds: 100,
        nanos: 0,
    };
    let completed = prost_types::Timestamp {
        seconds: 101,
        nanos: 500_000_000,
    };
    vec![
        StatusResponse {
            vertexes: vec![Vertex {
                digest: "sha256:step".to_owned(),
                name: "[1/1] RUN echo hi".to_owned(),
                started: Some(started),
                ..Vertex::default()
            }],
            logs: vec![VertexLog {
                vertex: "sha256:step".to_owned(),
                msg: b"hi\n".to_vec(),
                ..VertexLog::default()
            }],
            ..StatusResponse::default()
        },
        StatusResponse {
            vertexes: vec![Vertex {
                digest: "sha256:step".to_owned(),
                name: "[1/1] RUN echo hi".to_owned(),
                started: Some(started),
                completed: Some(completed),
                ..Vertex::default()
            }],
            ..StatusResponse::default()
        },
    ]
}

fn parse(query: &str) -> Result<BuildOptions, OptionsError> {
    BuildOptions::parse(&Query::parse(Some(query)), MAX_VERSION)
}

#[test]
fn options_follow_mobys_parser() {
    let options = parse(
        "t=app&t=app:latest&t=ghcr.io/org/tool:v1&dockerfile=build/Dockerfile&target=final&\
         nocache=1&pull=1&buildargs=%7B%22A%22%3A%221%22%2C%22B%22%3Anull%7D&\
         labels=%7B%22l%22%3A%22v%22%7D&cachefrom=%5B%22app%3Acache%22%5D&version=2&\
         platform=linux%2Famd64&networkmode=host&extrahosts=db%3A10.0.0.2&shmsize=1024",
    )
    .unwrap();
    assert_eq!(options.output(), Output::Buildkit);
    let tags: Vec<String> = options.tags.iter().map(ToString::to_string).collect();
    assert_eq!(
        tags,
        ["docker.io/library/app:latest", "ghcr.io/org/tool:v1"],
        "tags are normalized, tagged and deduplicated"
    );
    let solve = options
        .solve(
            "ref".to_owned(),
            "session".to_owned(),
            Some("ctx".to_owned()),
        )
        .unwrap();
    let attrs = &solve.frontend_attrs;
    let expected = [
        ("filename", "build/Dockerfile"),
        ("target", "final"),
        ("context", "ctx"),
        ("cache-from", "app:cache"),
        ("build-arg:A", "1"),
        ("label:l", "v"),
        ("no-cache", ""),
        ("image-resolve-mode", "pull"),
        ("platform", "linux/amd64"),
        ("force-network-mode", "host"),
        ("add-hosts", "db=10.0.0.2"),
        ("shm-size", "1024"),
    ];
    for (key, value) in expected {
        assert_eq!(attrs.get(key).map(String::as_str), Some(value), "{key}");
    }
    assert!(
        !attrs.contains_key("build-arg:B"),
        "null build args are dropped"
    );
    assert_eq!(attrs.len(), expected.len());
    assert_eq!(solve.frontend, "dockerfile.v0");
    assert_eq!(solve.session, "session");
    assert_eq!(solve.entitlements, ["network.host"]);
    let [exporter] = solve.exporters.as_slice() else {
        panic!("one exporter: {:?}", solve.exporters);
    };
    assert_eq!(exporter.r#type, "image");
    let get = |key: &str| exporter.attrs.get(key).map(String::as_str);
    assert_eq!(
        get("name"),
        Some("docker.io/library/app:latest,ghcr.io/org/tool:v1")
    );
    assert_eq!(get("unpack"), Some("true"));
    assert_eq!(get("dangling-name-prefix"), Some("moby-dangling"));
    assert_eq!(get("danging-name-empty-only"), Some("true"));
}

#[test]
fn options_refuse_what_moby_refuses() {
    let invalid = |query: &str| match parse(query) {
        Err(OptionsError::Invalid(message)) => message,
        other => panic!("{query}: {other:?}"),
    };
    assert_eq!(
        invalid("securityopt=seccomp%3Dunconfined"),
        "security options are not supported on linux"
    );
    assert_eq!(
        invalid("squash=1"),
        "squash is only supported with experimental mode"
    );
    assert_eq!(invalid("version=3"), "invalid version \"3\"");
    assert_eq!(
        invalid("isolation=hyperv"),
        "unsupported isolation: \"hyperv\""
    );
    assert!(invalid("buildargs=x").starts_with("error reading build args"));
    assert!(invalid("outputs=x").starts_with("invalid outputs specified"));
    assert_eq!(
        parse(&format!("t=app@{DIGEST}")),
        Err(OptionsError::Other(
            "build tag cannot contain a digest".to_owned()
        ))
    );

    let solve_error = |query: &str| {
        parse(query)
            .unwrap()
            .solve(String::new(), String::new(), None)
            .unwrap_err()
    };
    assert_eq!(
        solve_error("networkmode=bridge"),
        OptionsError::Other("network mode \"bridge\" not supported by buildkit".to_owned())
    );
    assert_eq!(
        solve_error("outputs=%5B%7B%22Type%22%3A%22a%22%7D%2C%7B%22Type%22%3A%22b%22%7D%5D"),
        OptionsError::Other("multiple outputs not supported".to_owned())
    );
    assert_eq!(
        solve_error("extrahosts=gw%3Ahost-gateway"),
        OptionsError::Other("unable to derive the IP value for host-gateway".to_owned())
    );
    assert!(matches!(
        solve_error("platform=Linux"),
        OptionsError::Invalid(_)
    ));
}

#[test]
fn outputs_select_the_exporter() {
    let solve = |query: &str| {
        parse(query)
            .unwrap()
            .solve(String::new(), String::new(), None)
            .unwrap()
    };
    let cache_only = solve("outputs=%5B%7B%22Type%22%3A%22cacheonly%22%7D%5D");
    assert_eq!(cache_only.exporters, Vec::new());
    assert!(
        !parse("outputs=%5B%7B%22Type%22%3A%22cacheonly%22%7D%5D")
            .unwrap()
            .exports_image()
    );
    let tar = solve("t=app&outputs=%5B%7B%22Type%22%3A%22tar%22%7D%5D");
    assert_eq!(tar.exporters[0].r#type, "tar");
    assert!(
        tar.exporters[0].attrs.is_empty(),
        "names go to image exporters only"
    );
    let inline = solve("buildargs=%7B%22BUILDKIT_INLINE_CACHE%22%3A%221%22%7D");
    let exports = &inline.cache.unwrap().exports;
    assert_eq!(exports.len(), 1);
    assert_eq!(exports[0].r#type, "inline");
    let untagged = solve("");
    assert_eq!(
        untagged.exporters[0].attrs.get("name").map(String::as_str),
        Some("")
    );
    assert_eq!(untagged.frontend_attrs["image-resolve-mode"], "local");
}

#[test]
fn the_classic_builder_prefers_local_images_unless_pull_is_requested() {
    for (query, expected) in [
        ("", "local"),
        ("version=1&pull=0", "local"),
        ("version=2", "default"),
        ("version=1&pull=1", "pull"),
        ("version=2&pull=1", "pull"),
    ] {
        let request = parse(query)
            .unwrap()
            .solve(String::new(), String::new(), None)
            .unwrap();
        assert_eq!(
            request.frontend_attrs["image-resolve-mode"], expected,
            "{query}"
        );
    }
}

/// Moby's classic builder dates images at the build; `version=2` builds stay `BuildKit`'s.
#[test]
fn classic_builds_are_dated_now() {
    let now = UNIX_EPOCH + Duration::from_secs(1_800_000_001);
    let dated = |query: &str| {
        let options = parse(query).unwrap();
        let mut request = options.solve(String::new(), String::new(), None).unwrap();
        options.classic_created(&mut request, now);
        request
            .frontend_attrs
            .get("build-arg:SOURCE_DATE_EPOCH")
            .cloned()
    };
    assert_eq!(dated(""), Some("1800000001".to_owned()));
    assert_eq!(dated("version=1&t=app"), Some("1800000001".to_owned()));
    assert_eq!(dated("version=2"), None);
    assert_eq!(
        dated("buildargs=%7B%22SOURCE_DATE_EPOCH%22%3A%2242%22%7D"),
        Some("42".to_owned()),
        "the build's own value stays"
    );
}

#[test]
fn prune_requests_follow_moby() {
    let now = UNIX_EPOCH + Duration::from_secs(1_000_000);
    let request = |query: &str, version| prune::request(&Query::parse(Some(query)), version, now);
    let v148 = ApiVersion::new(1, 48);
    let pruned = request(
        "all=1&filters=%7B%22until%22%3A%5B%2224h%22%5D%2C%22id%22%3A%5B%22abc%22%5D%2C%22inuse%22%3A%5B%5D%7D&reserved-space=10&max-used-space=20&min-free-space=30",
        v148,
    )
    .unwrap();
    assert!(pruned.all);
    assert_eq!(pruned.keep_duration, 24 * 3600 * 1_000_000_000);
    assert_eq!(pruned.filter, ["id~=abc,inuse"]);
    assert_eq!(
        (
            pruned.reserved_space,
            pruned.max_used_space,
            pruned.min_free_space
        ),
        (10, 20, 30)
    );
    let older = request("keep-storage=5&max-used-space=20", ApiVersion::new(1, 47)).unwrap();
    assert_eq!((older.reserved_space, older.max_used_space), (5, 0));
    assert_eq!(request("keep-storage=7", v148).unwrap().reserved_space, 7);
    assert_eq!(request("", v148).unwrap().filter, [""]);
    let timestamp = request("filters=%7B%22unused-for%22%3A%5B%22999000%22%5D%7D", v148).unwrap();
    assert_eq!(timestamp.keep_duration, 1000 * 1_000_000_000);

    assert_eq!(
        request("filters=%7B%22dangling%22%3A%5B%22true%22%5D%7D", v148).unwrap_err(),
        "invalid filter 'dangling'"
    );
    assert_eq!(
        request(
            "filters=%7B%22until%22%3A%5B%221h%22%5D%2C%22unused-for%22%3A%5B%221h%22%5D%7D",
            v148
        )
        .unwrap_err(),
        "failed to prune build cache: conflicting filters: \"until\" and \"unused-for\""
    );
    assert!(
        request("filters=%7B%22until%22%3A%5B%22soon%22%5D%7D", v148)
            .unwrap_err()
            .starts_with(
                "failed to prune build cache: \"until\" filter expects a duration (e.g., '24h') \
                 or a timestamp"
            )
    );
    assert_eq!(
        request("reserved-space=lots", v148).unwrap_err(),
        "reserved-space is in bytes and expects an integer, got lots: strconv.Atoi: parsing \
         \"lots\": invalid syntax"
    );
}

#[tokio::test]
async fn ping_announces_buildkit_only_with_a_builder() {
    let fake = FakeBuildkit::new();
    let response = api(&fake)
        .handle(ApiRequest::new(Method::GET, "/_ping"))
        .await;
    assert_eq!(response.headers()["Builder-Version"], "2");
    let plain = Api::new(host(), Running, FakeRuntime::default());
    let response = plain.handle(ApiRequest::new(Method::GET, "/_ping")).await;
    assert!(!response.headers().contains_key("Builder-Version"));
    for path in ["/build", "/grpc", "/session", "/build/prune"] {
        let response = plain.handle(ApiRequest::new(Method::POST, path)).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
    }
}

#[tokio::test]
async fn buildkit_builds_stream_traces_and_publish_image_events() {
    let fake = FakeBuildkit::new();
    fake.set_outcome(Outcome::Succeed(exported(
        "docker.io/library/app:latest,moby-dangling@sha256:ignored",
    )));
    fake.set_statuses(step_statuses());
    let api = api(&fake);
    let mut events = subscribe(&api);
    let response = api
        .handle(build_request(
            "/v1.51/build?t=app&version=2&dockerfile=Dockerfile",
            b"context tar",
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let messages = messages(response).await;
    let traces: Vec<StatusResponse> = messages
        .iter()
        .filter(|m| m["id"] == "moby.buildkit.trace")
        .map(|m| {
            let bytes = STANDARD.decode(m["aux"].as_str().unwrap()).unwrap();
            prost::Message::decode(bytes.as_slice()).unwrap()
        })
        .collect();
    assert_eq!(traces, step_statuses());
    assert_eq!(
        messages.last().unwrap(),
        &json!({"id": "moby.image.id", "aux": {"ID": DIGEST}})
    );

    let [solve] = fake.solves().try_into().expect("one solve");
    assert_eq!(solve.context.as_deref(), Some(b"context tar".as_slice()));
    assert!(solve.session_healthy);
    assert_eq!(solve.request.exporters[0].r#type, "image");
    assert_eq!(
        solve.request.exporters[0].attrs["name"],
        "docker.io/library/app:latest"
    );

    let created = next_event(&mut events).await;
    assert_eq!(
        (
            created.kind,
            created.action.as_str(),
            created.actor_id.as_str()
        ),
        (EventType::Image, "create", DIGEST)
    );
    assert_eq!(created.attributes["name"], DIGEST);
    assert_eq!(created.attributes["org.example"], "yes");
    let tagged = next_event(&mut events).await;
    assert_eq!(tagged.action, "tag");
    assert_eq!(tagged.attributes["name"], "app:latest");
}

#[tokio::test]
async fn classic_builds_get_text_progress_and_success_lines() {
    let fake = FakeBuildkit::new();
    fake.set_outcome(Outcome::Succeed(exported(
        "docker.io/library/app:latest,docker.io/library/app:v2",
    )));
    fake.set_statuses(step_statuses());
    let response = api(&fake)
        .handle(build_request("/build?t=app&t=app:v2", b"tar"))
        .await;
    let messages = messages(response).await;
    let text: String = messages
        .iter()
        .filter_map(|m| m["stream"].as_str())
        .collect();
    assert_eq!(
        text,
        "#1 [1/1] RUN echo hi\n#1 hi\n#1 DONE 1.5s\n\n\
         Successfully built 4f1d0c3b2a19\n\
         Successfully tagged app:latest\n\
         Successfully tagged app:v2\n"
    );
    assert!(messages.contains(&json!({"aux": {"ID": DIGEST}})));
}

#[tokio::test]
async fn quiet_builds_send_only_the_image_id() {
    let fake = FakeBuildkit::new();
    fake.set_outcome(Outcome::Succeed(exported("docker.io/library/app:latest")));
    fake.set_statuses(step_statuses());
    for version in ["1", "2"] {
        let response = api(&fake)
            .handle(build_request(
                &format!("/build?q=1&t=app&version={version}"),
                b"tar",
            ))
            .await;
        assert_eq!(
            messages(response).await,
            [json!({"stream": format!("{DIGEST}\n")})],
            "version {version}"
        );
    }
}

#[tokio::test]
async fn failures_are_http_errors_until_output_was_sent() {
    let fake = FakeBuildkit::new();
    fake.set_outcome(Outcome::Fail(
        "failed to solve: process did not complete successfully".to_owned(),
    ));
    let response = api(&fake)
        .handle(build_request("/build?version=2", b"tar"))
        .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        serde_json::from_slice::<Value>(&body(response).await).unwrap(),
        json!({"message": "failed to solve: process did not complete successfully"})
    );

    fake.set_statuses(step_statuses());
    let response = api(&fake)
        .handle(build_request("/build?version=2", b"tar"))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let message = "failed to solve: process did not complete successfully";
    assert_eq!(
        messages(response).await.last().unwrap(),
        &json!({"errorDetail": {"message": message}, "error": message})
    );

    // `q` sends what it held back before the error.
    let response = api(&fake)
        .handle(build_request("/build?version=2&q=1", b"tar"))
        .await;
    let messages = messages(response).await;
    assert_eq!(messages.len(), 3, "{messages:?}");
    assert_eq!(messages[0]["id"], "moby.buildkit.trace");

    let response = api(&fake)
        .handle(build_request("/build?networkmode=bridge", b"tar"))
        .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let response = api(&fake)
        .handle(build_request("/build?squash=1", b"tar"))
        .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn cancelling_a_build_cancels_its_solve() {
    let fake = FakeBuildkit::new();
    fake.set_outcome(Outcome::Hang);
    fake.set_statuses(step_statuses()[..1].to_vec());
    let api = Arc::new(api(&fake));
    let build = tokio::spawn({
        let api = Arc::clone(&api);
        async move {
            let response = api
                .handle(build_request("/build?version=2&buildid=job-1", b"tar"))
                .await;
            messages(response).await
        }
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while fake.solves().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the solve started");

    let missing = api
        .handle(ApiRequest::new(Method::POST, "/build/cancel"))
        .await;
    assert_eq!(missing.status(), StatusCode::BAD_REQUEST);
    let cancel = api
        .handle(ApiRequest::new(Method::POST, "/build/cancel?id=job-1"))
        .await;
    assert_eq!(cancel.status(), StatusCode::OK);

    let messages = tokio::time::timeout(Duration::from_secs(5), build)
        .await
        .expect("the build ends")
        .unwrap();
    assert_eq!(
        messages.last().unwrap(),
        &json!({"errorDetail": {"message": "context canceled"}, "error": "context canceled"})
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        while fake.cancelled() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("buildkitd saw the cancellation");
}

#[tokio::test]
async fn a_client_that_goes_away_cancels_its_build() {
    let fake = FakeBuildkit::new();
    fake.set_outcome(Outcome::Hang);
    fake.set_statuses(step_statuses()[..1].to_vec());
    let response = api(&fake)
        .handle(build_request("/build?version=2", b"tar"))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    drop(response);
    tokio::time::timeout(Duration::from_secs(5), async {
        while fake.cancelled() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("buildkitd saw the cancellation");
}

#[tokio::test]
async fn prune_reports_what_buildkit_removed() {
    let fake = FakeBuildkit::new();
    fake.set_prune(vec![
        UsageRecord {
            id: "a".to_owned(),
            size: 100,
            ..UsageRecord::default()
        },
        UsageRecord {
            id: "b".to_owned(),
            size: 23,
            ..UsageRecord::default()
        },
    ]);
    let api = api(&fake);
    let mut events = subscribe(&api);
    let response = api
        .handle(ApiRequest::new(Method::POST, "/v1.51/build/prune?all=1"))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&body(response).await).unwrap(),
        json!({"CachesDeleted": ["a", "b"], "SpaceReclaimed": 123})
    );
    assert!(fake.prunes()[0].all);
    let event = next_event(&mut events).await;
    assert_eq!(
        (event.kind, event.action.as_str()),
        (EventType::Builder, "prune")
    );
    assert_eq!(event.attributes["reclaimed"], "123");

    fake.set_prune(Vec::new());
    let response = api
        .handle(ApiRequest::new(Method::POST, "/build/prune"))
        .await;
    assert_eq!(
        serde_json::from_slice::<Value>(&body(response).await).unwrap(),
        json!({"CachesDeleted": null, "SpaceReclaimed": 0})
    );
    let response = api
        .handle(ApiRequest::new(
            Method::POST,
            "/build/prune?filters=%7B%22x%22%3A%5B%5D%7D",
        ))
        .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

/// Sends `POST path` asking for an upgrade to `h2c` and returns the status line and the
/// connection, as the Docker client's `DialHijack` does.
async fn upgrade(socket: &mut UnixStream, path: &str, headers: &str) -> String {
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: docker\r\nConnection: Upgrade\r\nUpgrade: h2c\r\n\
         {headers}\r\n"
    );
    socket.write_all(request.as_bytes()).await.unwrap();
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        socket.read_exact(&mut byte).await.unwrap();
        head.push(byte[0]);
    }
    String::from_utf8(head).unwrap()
}

/// A tonic channel over one existing connection.
async fn channel(socket: UnixStream) -> tonic::transport::Channel {
    let socket = std::sync::Mutex::new(Some(socket));
    tonic::transport::Endpoint::from_static("http://docker")
        .connect_with_connector(tower::service_fn(move |_| {
            let socket = socket.lock().unwrap().take();
            async move {
                socket
                    .map(TokioIo::new)
                    .ok_or_else(|| std::io::Error::other("one connection only"))
            }
        }))
        .await
        .unwrap()
}

#[tokio::test]
async fn grpc_upgrades_to_buildkits_api_with_mobys_exporter() {
    let fake = FakeBuildkit::new();
    fake.set_outcome(Outcome::Succeed(exported("docker.io/library/app:latest")));
    let api = Arc::new(api(&fake));
    let mut events = subscribe(&api);
    let (mut client, server) = UnixStream::pair().unwrap();
    crate::server::spawn_connection(server, Arc::clone(&api));
    let head = upgrade(&mut client, "/grpc", "").await;
    assert!(head.starts_with("HTTP/1.1 101 "), "{head}");
    assert!(head.to_ascii_lowercase().contains("upgrade: h2c"), "{head}");

    let mut control = ControlClient::new(channel(client).await);
    let info = control.info(InfoRequest {}).await.unwrap().into_inner();
    assert_eq!(info.buildkit_version.unwrap().version, "v0.35.2-fake");
    control
        .solve(SolveRequest {
            r#ref: "build-1".to_owned(),
            exporters: vec![ControlExporter {
                r#type: "moby".to_owned(),
                attrs: HashMap::from([("name".to_owned(), "app".to_owned())]),
            }],
            ..SolveRequest::default()
        })
        .await
        .unwrap();
    let [solve] = fake.solves().try_into().expect("one solve");
    let exporter = &solve.request.exporters[0];
    assert_eq!(exporter.r#type, "image");
    assert_eq!(exporter.attrs["name"], "docker.io/library/app:latest");
    assert_eq!(exporter.attrs["unpack"], "true");
    assert_eq!(next_event(&mut events).await.action, "create");
    assert_eq!(next_event(&mut events).await.action, "tag");
}

#[tokio::test]
async fn session_carries_the_clients_session_to_buildkit() {
    let fake = FakeBuildkit::new();
    let api = Arc::new(api(&fake));
    let (mut client, server) = UnixStream::pair().unwrap();
    crate::server::spawn_connection(server, Arc::clone(&api));
    let head = upgrade(
        &mut client,
        "/session",
        "X-Docker-Expose-Session-Uuid: s-1\r\nX-Docker-Expose-Session-Name: ctx\r\n\
         X-Docker-Expose-Session-Sharedkey: key\r\n\
         X-Docker-Expose-Session-Grpc-Method: /grpc.health.v1.Health/Check\r\n",
    )
    .await;
    assert!(head.starts_with("HTTP/1.1 101 "), "{head}");
    // The client serves its session's services on the connection, BuildKit calls them.
    let routes = tonic::service::Routes::new(
        hafen_buildkit::health::health_server::HealthServer::new(Healthy),
    );
    tokio::spawn(async move {
        let service = hyper::service::service_fn(move |request: hyper::Request<_>| {
            tower::ServiceExt::oneshot(routes.clone(), request.map(tonic::body::Body::new))
        });
        let _ = hyper::server::conn::http2::Builder::new(hyper_util::rt::TokioExecutor::new())
            .serve_connection(TokioIo::new(client), service)
            .await;
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while !fake.check_session("s-1").await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("buildkitd reaches the client's session");
    let metadata = fake.session_metadata("s-1").await.unwrap();
    assert_eq!(metadata["x-docker-expose-session-name"], ["ctx"]);

    let (mut client, server) = UnixStream::pair().unwrap();
    crate::server::spawn_connection(server, api);
    client
        .write_all(b"POST /session HTTP/1.1\r\nHost: docker\r\n\r\n")
        .await
        .unwrap();
    let mut response = vec![0; 256];
    let n = client.read(&mut response).await.unwrap();
    let response = String::from_utf8_lossy(&response[..n]);
    assert!(response.starts_with("HTTP/1.1 400 "), "{response}");
    assert!(
        response.contains("no upgrade proto in request"),
        "{response}"
    );
}

/// A session health service that is always serving.
struct Healthy;

#[tonic::async_trait]
impl hafen_buildkit::health::health_server::Health for Healthy {
    async fn check(
        &self,
        _: tonic::Request<hafen_buildkit::health::HealthCheckRequest>,
    ) -> Result<tonic::Response<hafen_buildkit::health::HealthCheckResponse>, tonic::Status> {
        Ok(tonic::Response::new(
            hafen_buildkit::health::HealthCheckResponse {
                status: hafen_buildkit::health::health_check_response::ServingStatus::Serving
                    .into(),
            },
        ))
    }
}

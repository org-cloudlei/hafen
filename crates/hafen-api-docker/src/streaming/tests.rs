//! Attach, logs, exec and resize end to end through [`Api::handle`] on the [`FakeRuntime`], and
//! the hijacked connection over a real socket ([`crate::server::serve`]).

use std::sync::Arc;
use std::time::Duration;

use http_body_util::BodyExt as _;
use hyper::body::Bytes;
use hyper::{Method, StatusCode};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::UnixStream;

use crate::containers;
use crate::containers::fake::{FakeRuntime, ScratchDir};
use crate::containers::logs::{LOG_CHUNK_MAX, LogChunk};
use crate::containers::runtime::OutputStream;
use crate::stdcopy::{self, MULTIPLEXED_STREAM, RAW_STREAM};
use crate::{Api, ApiRequest, ApiResponse, Engine, SystemState};

/// Bound on anything a test waits for, so a hang fails instead of blocking the run.
const TIMEOUT: Duration = Duration::from_secs(5);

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
    api: Arc<Api<Running, FakeRuntime>>,
    runtime: FakeRuntime,
    dir: ScratchDir,
}

fn harness() -> Harness {
    let runtime = FakeRuntime::default();
    let dir = ScratchDir::new();
    Harness {
        api: Arc::new(
            Api::new(hafen_core::host::Host::detect(), Running, runtime.clone())
                .with_containers_dir(dir.path().to_owned()),
        ),
        runtime,
        dir,
    }
}

async fn body_bytes(response: ApiResponse) -> Bytes {
    tokio::time::timeout(TIMEOUT, response.into_body().collect())
        .await
        .expect("the body ends")
        .expect("infallible")
        .to_bytes()
}

/// The frames of a multiplexed body, as (stream, text).
fn frames(bytes: &[u8]) -> Vec<(u8, String)> {
    let (frames, rest) = stdcopy::demultiplex(bytes);
    assert!(rest.is_empty(), "a partial frame: {rest:?}");
    frames
        .into_iter()
        .map(|(stream, data)| (stream, String::from_utf8(data).expect("UTF-8")))
        .collect()
}

impl Harness {
    async fn call(&self, request: ApiRequest) -> ApiResponse {
        self.api.handle(request).await
    }

    async fn json(&self, request: ApiRequest) -> (StatusCode, Value) {
        let response = self.call(request).await;
        let status = response.status();
        let bytes = body_bytes(response).await;
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).expect("JSON body")
        };
        (status, body)
    }

    async fn create(&self, body: Value) -> String {
        let (status, response) = self
            .json(ApiRequest::new(Method::POST, "/v1.47/containers/create").json(&body))
            .await;
        assert_eq!(status, StatusCode::CREATED, "{response}");
        response["Id"].as_str().expect("Id").to_owned()
    }

    async fn start(&self, id: &str) {
        let (status, body) = self
            .json(ApiRequest::new(
                Method::POST,
                &format!("/containers/{id}/start"),
            ))
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    }

    /// Creates and starts a container running `cmd`.
    async fn run(&self, cmd: &[&str], extra: Value) -> String {
        let mut body = json!({"Image": "alpine", "Cmd": cmd});
        body.as_object_mut()
            .expect("object")
            .extend(extra.as_object().expect("object").clone());
        let id = self.create(body).await;
        self.start(&id).await;
        id
    }

    async fn wait(&self, id: &str) -> i64 {
        let (status, body) = tokio::time::timeout(
            TIMEOUT,
            self.json(ApiRequest::new(
                Method::POST,
                &format!("/containers/{id}/wait"),
            )),
        )
        .await
        .expect("the container exits");
        assert_eq!(status, StatusCode::OK, "{body}");
        body["StatusCode"].as_i64().expect("StatusCode")
    }

    async fn logs(&self, id: &str, query: &str) -> ApiResponse {
        self.call(ApiRequest::new(
            Method::GET,
            &format!("/containers/{id}/logs?{query}"),
        ))
        .await
    }

    async fn exec_create(&self, id: &str, config: Value) -> String {
        let (status, body) = self
            .json(ApiRequest::new(Method::POST, &format!("/containers/{id}/exec")).json(&config))
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        body["Id"].as_str().expect("Id").to_owned()
    }

    async fn exec_inspect(&self, exec_id: &str) -> Value {
        let (status, body) = self
            .json(ApiRequest::new(
                Method::GET,
                &format!("/exec/{exec_id}/json"),
            ))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    /// `POST path` with a body that detaches exec starts.
    async fn post_detached(&self, path: &str) -> (StatusCode, Value) {
        self.json(ApiRequest::new(Method::POST, path).json(&json!({"Detach": true})))
            .await
    }

    /// Waits until exec `exec_id` has an exit code.
    async fn exec_exit_code(&self, exec_id: &str) -> i64 {
        let exec = self.api.containers.exec(exec_id).expect("exec");
        tokio::time::timeout(TIMEOUT, exec.exited())
            .await
            .expect("the exec exits")
    }
}

fn message(body: &Value) -> &str {
    body["message"].as_str().expect("error message")
}

#[tokio::test]
async fn logs_hold_the_output_after_the_container_exited() {
    let h = harness();
    let id = h.run(&["echo", "hi"], json!({})).await;
    assert_eq!(h.wait(&id).await, 0);

    let response = h.logs(&id, "stdout=1&stderr=1").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], MULTIPLEXED_STREAM);
    assert_eq!(
        frames(&body_bytes(response).await),
        [(1, "hi\n".to_owned())]
    );

    // The log is in the container's directory, as inspect says.
    let (_, inspect) = h
        .json(ApiRequest::new(
            Method::GET,
            &format!("/containers/{id}/json"),
        ))
        .await;
    let path = inspect["LogPath"].as_str().expect("LogPath");
    assert!(path.ends_with(&format!("{id}/{id}-json.log")), "{path}");
    let line = std::fs::read_to_string(path).expect("log file");
    let entry: Value = serde_json::from_str(line.trim_end()).expect("json-file line");
    assert_eq!(entry["log"], "hi\n");
    assert_eq!(entry["stream"], "stdout");
}

#[tokio::test]
async fn logs_filter_streams_and_add_timestamps() {
    let h = harness();
    let id = h.run(&["warn", "oops"], json!({})).await;
    h.wait(&id).await;

    let only_stdout = body_bytes(h.logs(&id, "stdout=1").await).await;
    assert!(only_stdout.is_empty(), "{only_stdout:?}");
    let stderr = frames(&body_bytes(h.logs(&id, "stderr=1&timestamps=1").await).await);
    let [(2, line)] = stderr.as_slice() else {
        panic!("one stderr frame: {stderr:?}")
    };
    // `2006-01-02T15:04:05.000000000Z oops`, nine digits like Moby's.
    let (time, text) = line.split_once(' ').expect("timestamp");
    assert_eq!(text, "oops\n");
    assert_eq!(time.len(), 30, "{time}");
    assert!(time.ends_with('Z'), "{time}");

    let none = body_bytes(h.logs(&id, "stderr=1&tail=0").await).await;
    assert!(none.is_empty(), "{none:?}");

    let (status, body) = h
        .json(ApiRequest::new(
            Method::GET,
            &format!("/containers/{id}/logs"),
        ))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        message(&body),
        "Bad parameters: you must choose at least one stream"
    );
}

#[tokio::test]
async fn a_terminal_logs_raw_bytes() {
    let h = harness();
    let id = h.run(&["warn", "raw"], json!({"Tty": true})).await;
    h.wait(&id).await;
    let response = h.logs(&id, "stdout=1&stderr=1").await;
    assert_eq!(response.headers()["content-type"], RAW_STREAM);
    assert_eq!(body_bytes(response).await.as_ref(), b"raw\n");
    assert_eq!(
        h.runtime.stdio(&id).expect("started"),
        crate::containers::runtime::Stdio {
            stdin: false,
            terminal: true
        }
    );
}

#[tokio::test]
async fn the_none_driver_has_no_logs_to_read() {
    let h = harness();
    let id = h
        .run(
            &["echo", "hi"],
            json!({"HostConfig": {"LogConfig": {"Type": "none", "Config": {}}}}),
        )
        .await;
    h.wait(&id).await;
    let (status, body) = h
        .json(ApiRequest::new(
            Method::GET,
            &format!("/containers/{id}/logs?stdout=1"),
        ))
        .await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{body}");
    assert_eq!(
        message(&body),
        "configured logging driver does not support reading"
    );
}

#[tokio::test]
async fn following_logs_ends_with_the_container() {
    let h = harness();
    let id = h.run(&["cat"], json!({"OpenStdin": true})).await;
    let response = h.logs(&id, "stdout=1&follow=1").await;
    let mut body = response.into_body();

    let streams = h
        .api
        .containers
        .get(&id)
        .expect("container")
        .streams
        .clone();
    let stdin = streams.stdin().borrow().clone().expect("stdin is open");
    stdin
        .send(Bytes::from_static(b"one\n"))
        .await
        .expect("send");
    let frame = tokio::time::timeout(TIMEOUT, body.frame())
        .await
        .expect("a followed line")
        .expect("not the end")
        .expect("infallible")
        .into_data()
        .expect("data");
    assert_eq!(frames(&frame), [(1, "one\n".to_owned())]);

    // Closing stdin ends `cat`, which ends the followed stream.
    drop(stdin);
    streams.close_stdin();
    let rest = tokio::time::timeout(TIMEOUT, body.collect())
        .await
        .expect("the follow ends")
        .expect("infallible")
        .to_bytes();
    assert!(rest.is_empty(), "{rest:?}");
    assert_eq!(h.wait(&id).await, 0);
}

#[tokio::test]
async fn attach_before_start_sees_all_output() {
    let h = harness();
    let id = h
        .create(json!({"Image": "alpine", "Cmd": ["echo", "hello"]}))
        .await;
    let response = h
        .call(ApiRequest::new(
            Method::POST,
            &format!("/containers/{id}/attach?stream=1&stdout=1&stderr=1"),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], MULTIPLEXED_STREAM);
    h.start(&id).await;
    assert_eq!(
        frames(&body_bytes(response).await),
        [(1, "hello\n".to_owned())]
    );

    // `logs=1` replays the log; without `stream` that is all.
    let replay = h
        .call(ApiRequest::new(
            Method::POST,
            &format!("/containers/{id}/attach?logs=1&stdout=1"),
        ))
        .await;
    assert_eq!(
        frames(&body_bytes(replay).await),
        [(1, "hello\n".to_owned())]
    );

    // Moby writes an attach error onto the hijacked connection, as plain text.
    let refused = h
        .call(ApiRequest::new(
            Method::POST,
            &format!("/containers/{id}/attach?stream=1&detachKeys=ctrl-"),
        ))
        .await;
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    assert_eq!(refused.headers()["content-type"], RAW_STREAM);
    assert_eq!(
        &body_bytes(refused).await[..],
        b"Invalid detach keys (ctrl-) provided\r\n"
    );
}

#[tokio::test]
async fn exec_runs_with_the_containers_settings() {
    let h = harness();
    let id = h
        .run(
            &["sleep", "inf"],
            json!({"Env": ["FROM_CONTAINER=1"], "WorkingDir": "/srv"}),
        )
        .await;
    let exec_id = h
        .exec_create(
            &id,
            json!({
                "Cmd": ["echo", "from", "exec"],
                "AttachStdout": true,
                "AttachStderr": true,
                "Env": ["EXTRA=2"],
                "Privileged": true,
            }),
        )
        .await;
    let inspect = h.exec_inspect(&exec_id).await;
    assert_eq!(inspect["Running"], false);
    assert_eq!(inspect["ExitCode"], Value::Null);
    assert_eq!(inspect["ContainerID"], id.as_str());
    assert_eq!(inspect["ProcessConfig"]["entrypoint"], "echo");
    assert_eq!(
        inspect["ProcessConfig"]["arguments"],
        json!(["from", "exec"])
    );

    let response = h
        .call(
            ApiRequest::new(Method::POST, &format!("/exec/{exec_id}/start"))
                .json(&json!({"Detach": false, "Tty": false})),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        frames(&body_bytes(response).await),
        [(1, "from exec\n".to_owned())]
    );
    // The exit code is there once the stream ended.
    let inspect = h.exec_inspect(&exec_id).await;
    assert_eq!(inspect["ExitCode"], 0, "{inspect}");
    assert_eq!(inspect["Running"], false);

    let process = h.runtime.exec_process(&exec_id).expect("exec ran");
    assert_eq!(process.args, ["echo", "from", "exec"]);
    assert_eq!(process.cwd, "/srv");
    assert!(process.privileged);
    assert!(!process.terminal);
    assert!(process.env.contains(&"FROM_CONTAINER=1".to_owned()));
    assert!(process.env.contains(&"EXTRA=2".to_owned()));
    assert!(process.env.iter().any(|var| var.starts_with("PATH=")));

    // An instance runs once.
    let (status, body) = h
        .json(ApiRequest::new(Method::POST, &format!("/exec/{exec_id}/start")).json(&json!({})))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        message(&body),
        format!("Error: Exec command {exec_id} has already run")
    );
}

#[tokio::test]
async fn exec_reports_start_failures_with_mobys_exit_codes() {
    let h = harness();
    let id = h.run(&["sleep", "inf"], json!({})).await;
    let exec_id = h
        .exec_create(&id, json!({"Cmd": ["missing"], "AttachStdout": true}))
        .await;
    let response = h
        .call(ApiRequest::new(
            Method::POST,
            &format!("/exec/{exec_id}/start"),
        ))
        .await;
    let output = frames(&body_bytes(response).await);
    let [(1, line)] = output.as_slice() else {
        panic!("the error as stdout: {output:?}")
    };
    assert!(line.contains("executable file not found"), "{line}");
    assert!(line.ends_with("\r\n"), "{line:?}");
    assert_eq!(h.exec_inspect(&exec_id).await["ExitCode"], 127);
}

#[tokio::test]
async fn detached_exec_keeps_its_exit_code() {
    let h = harness();
    let id = h.run(&["sleep", "inf"], json!({})).await;
    let exec_id = h.exec_create(&id, json!({"Cmd": ["exit", "3"]})).await;
    let (status, body) = h
        .json(
            ApiRequest::new(Method::POST, &format!("/exec/{exec_id}/start"))
                .json(&json!({"Detach": true})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(h.exec_exit_code(&exec_id).await, 3);

    // The container's inspect lists running execs only.
    let (_, inspect) = h
        .json(ApiRequest::new(
            Method::GET,
            &format!("/containers/{id}/json"),
        ))
        .await;
    assert_eq!(inspect["ExecIDs"], Value::Null, "{inspect}");
}

#[tokio::test]
async fn exec_start_follows_the_container_like_moby() {
    // Moby's TestExecAPIStart and TestExecAPIStartInvalidCommand.
    let h = harness();
    let id = h.run(&["sleep", "inf"], json!({})).await;

    // A bad command is the client's fault: 400, exit code 127, not listed afterwards.
    let exec_id = h.exec_create(&id, json!({"Cmd": ["missing"]})).await;
    let (status, body) = h.post_detached(&format!("/exec/{exec_id}/start")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        message(&body).contains("executable file not found"),
        "{body}"
    );
    assert_eq!(h.exec_exit_code(&exec_id).await, 127);
    let (_, inspect) = h
        .json(ApiRequest::new(
            Method::GET,
            &format!("/containers/{id}/json"),
        ))
        .await;
    assert_eq!(inspect["ExecIDs"], Value::Null, "{inspect}");

    // A paused container refuses the start without using the instance up.
    let exec_id = h.exec_create(&id, json!({"Cmd": ["true"]})).await;
    let (status, _) = h.post_detached(&format!("/containers/{id}/pause")).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, body) = h.post_detached(&format!("/exec/{exec_id}/start")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        message(&body),
        format!("Container {id} is paused, unpause the container before exec")
    );
    let (status, _) = h.post_detached(&format!("/containers/{id}/unpause")).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, body) = h.post_detached(&format!("/exec/{exec_id}/start")).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // The container's exit ends its exec instances, even if it starts again.
    let exec_id = h.exec_create(&id, json!({"Cmd": ["true"]})).await;
    let (status, _) = h.post_detached(&format!("/containers/{id}/stop?t=0")).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, body) = h.post_detached(&format!("/exec/{exec_id}/start")).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(message(&body), format!("No such exec instance: {exec_id}"));
    h.start(&id).await;
    let (status, _) = h.post_detached(&format!("/exec/{exec_id}/start")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_start_decides_the_framing_and_the_console() {
    // Moby's TestExecConsoleSize: a terminal exec started without `Tty` (as the Go client's
    // `ContainerExecAttach` does) still has multiplexed output, and the start's console size
    // counts only with `Tty`; the instance's own size is used then.
    let h = harness();
    let id = h.run(&["sleep", "inf"], json!({})).await;
    let exec_id = h
        .exec_create(
            &id,
            json!({"Cmd": ["echo", "size"], "Tty": true, "ConsoleSize": [57, 123],
                   "AttachStdout": true}),
        )
        .await;
    let response = h
        .call(
            ApiRequest::new(Method::POST, &format!("/exec/{exec_id}/start"))
                .json(&json!({"ConsoleSize": [1, 2]})),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        frames(&body_bytes(response).await),
        [(1, "size\n".to_owned())]
    );
    let process = h.runtime.exec_process(&exec_id).expect("exec ran");
    assert!(process.terminal);
    assert_eq!(process.console_size, Some([57, 123]));
}

#[tokio::test]
async fn exec_create_checks_like_moby() {
    let h = harness();
    let id = h
        .create(json!({"Image": "alpine", "Cmd": ["sleep", "inf"]}))
        .await;
    let request =
        |body: Value| ApiRequest::new(Method::POST, &format!("/containers/{id}/exec")).json(&body);
    let (status, body) = h.json(request(json!({"Cmd": ["true"]}))).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(message(&body), format!("container {id} is not running"));

    h.start(&id).await;
    let (status, body) = h.json(request(json!({"Cmd": []}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(message(&body), "No exec command specified");

    let (status, body) = h
        .json(request(json!({"Cmd": ["true"], "DetachKeys": "ctrl-x,y,"})))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    let (status, body) = h
        .json(ApiRequest::new(Method::GET, "/exec/nope/json"))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(message(&body), "No such exec instance: nope");
}

#[tokio::test]
async fn resizes_reach_the_runtime() {
    let h = harness();
    let id = h
        .run(
            &["sleep", "inf"],
            json!({"Tty": true, "HostConfig": {"ConsoleSize": [24, 80]}}),
        )
        .await;
    let (status, _) = h
        .json(ApiRequest::new(
            Method::POST,
            &format!("/containers/{id}/resize?h=40&w=120"),
        ))
        .await;
    assert_eq!(status, StatusCode::OK);

    let exec_id = h
        .exec_create(&id, json!({"Cmd": ["sleep"], "Tty": true}))
        .await;
    let (status, _) = h
        .json(
            ApiRequest::new(Method::POST, &format!("/exec/{exec_id}/start"))
                .json(&json!({"Detach": true, "Tty": true, "ConsoleSize": [10, 20]})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = h
        .json(ApiRequest::new(
            Method::POST,
            &format!("/exec/{exec_id}/resize?h=30&w=90"),
        ))
        .await;
    assert_eq!(status, StatusCode::OK);

    assert_eq!(
        h.runtime.resizes(),
        [
            (id.clone(), None, 80, 24),
            (id.clone(), None, 120, 40),
            (id.clone(), Some(exec_id.clone()), 20, 10),
            (id.clone(), Some(exec_id.clone()), 90, 30),
        ]
    );

    // Moby's `TestResize/invalid size` and `TestExecResize`.
    for (query, message) in [
        ("w=100", r#"invalid resize height "": invalid syntax"#),
        ("h=100", r#"invalid resize width "": invalid syntax"#),
        ("h=&w=100", r#"invalid resize height "": invalid syntax"#),
        (
            "h=not-a-number&w=100",
            r#"invalid resize height "not-a-number": invalid syntax"#,
        ),
        (
            "h=100&w=not-a-number",
            r#"invalid resize width "not-a-number": invalid syntax"#,
        ),
        (
            "h=-100&w=100",
            r#"invalid resize height "-100": value out of range"#,
        ),
        (
            "h=100&w=-100",
            r#"invalid resize width "-100": value out of range"#,
        ),
        (
            "h=4294967296&w=100",
            r#"invalid resize height "4294967296": value out of range"#,
        ),
        (
            "h=%2B5&w=100",
            r#"invalid resize height "+5": invalid syntax"#,
        ),
    ] {
        for target in [
            format!("/containers/{id}/resize?{query}"),
            format!("/exec/{exec_id}/resize?{query}"),
        ] {
            let (status, body) = h.json(ApiRequest::new(Method::POST, &target)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{target}: {body}");
            assert_eq!(body["message"], message, "{target}");
        }
    }
}

/// The API served on a socket, for the upgraded connections.
struct Served {
    harness: Harness,
    socket: std::path::PathBuf,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

fn served() -> Served {
    let harness = harness();
    let socket = harness.dir.path().join("docker.sock");
    std::fs::create_dir_all(harness.dir.path()).expect("scratch dir");
    let listener = tokio::net::UnixListener::bind(&socket).expect("bind");
    let (shutdown, stop) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(crate::server::serve(
        listener,
        Arc::clone(&harness.api),
        async move {
            let _ = stop.await;
        },
    ));
    Served {
        harness,
        socket,
        _shutdown: shutdown,
    }
}

/// Sends `request` with an upgrade and reads the response head; the stream is then hijacked.
async fn hijack(socket: &std::path::Path, target: &str, body: &str) -> (UnixStream, String) {
    hijack_pipelined(socket, target, body, b"").await
}

/// [`hijack`], with `stdin` already in the same write as the request (#133).
async fn hijack_pipelined(
    socket: &std::path::Path,
    target: &str,
    body: &str,
    stdin: &[u8],
) -> (UnixStream, String) {
    let mut stream = UnixStream::connect(socket).await.expect("connect");
    let mut request = format!(
        "POST {target} HTTP/1.1\r\nHost: docker\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .into_bytes();
    request.extend_from_slice(stdin);
    stream.write_all(&request).await.expect("write");
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let byte = tokio::time::timeout(TIMEOUT, stream.read_u8())
            .await
            .expect("a response")
            .expect("read");
        head.push(byte);
    }
    (stream, String::from_utf8(head).expect("UTF-8 head"))
}

/// Reads from `stream` until `done` holds for what was read.
async fn read_until(stream: &mut UnixStream, done: impl Fn(&[u8]) -> bool) -> Vec<u8> {
    let mut read = Vec::new();
    let mut buf = [0; 1024];
    while !done(&read) {
        let n = tokio::time::timeout(TIMEOUT, stream.read(&mut buf))
            .await
            .unwrap_or_else(|_| panic!("more output; got {read:?}"))
            .expect("read");
        assert_ne!(n, 0, "the stream ended early; got {read:?}");
        read.extend_from_slice(&buf[..n]);
    }
    read
}

async fn read_to_end(stream: &mut UnixStream) -> Vec<u8> {
    let mut rest = Vec::new();
    tokio::time::timeout(TIMEOUT, stream.read_to_end(&mut rest))
        .await
        .expect("the stream ends")
        .expect("read");
    rest
}

#[tokio::test]
async fn attach_upgrades_and_relays_stdin() {
    let served = served();
    let h = &served.harness;
    let id = h
        .create(json!({
            "Image": "alpine", "Cmd": ["cat"],
            "OpenStdin": true, "StdinOnce": true, "AttachStdin": true,
        }))
        .await;
    let (mut stream, head) = hijack(
        &served.socket,
        &format!("/v1.47/containers/{id}/attach?stream=1&stdin=1&stdout=1&stderr=1"),
        "",
    )
    .await;
    assert!(head.starts_with("HTTP/1.1 101 UPGRADED\r\n"), "{head}");
    let head = head.to_ascii_lowercase();
    assert!(
        head.contains("content-type: application/vnd.docker.multiplexed-stream"),
        "{head}"
    );
    assert!(head.contains("connection: upgrade"), "{head}");
    assert!(head.contains("upgrade: tcp"), "{head}");

    h.start(&id).await;
    stream.write_all(b"ping\n").await.expect("write");
    let output = read_until(&mut stream, |read| read.len() >= 13).await;
    assert_eq!(frames(&output), [(1, "ping\n".to_owned())]);

    // With `StdinOnce`, the client's EOF closes stdin: `cat` exits and the stream ends.
    stream.shutdown().await.expect("half-close");
    assert_eq!(read_to_end(&mut stream).await, b"");
    assert_eq!(h.wait(&id).await, 0);
}

#[tokio::test]
async fn a_failed_start_ends_the_attachments_waiting_for_it() {
    // `docker run -i busybox commandNotFound`: the client attached before the start; the
    // container stays for inspection and can be attached to again.
    let served = served();
    let h = &served.harness;
    let id = h
        .create(json!({
            "Image": "alpine", "Cmd": ["missing"],
            "OpenStdin": true, "StdinOnce": true, "AttachStdin": true,
        }))
        .await;
    let (mut hijacked, head) = hijack(
        &served.socket,
        &format!("/v1.47/containers/{id}/attach?stream=1&stdin=1&stdout=1&stderr=1"),
        "",
    )
    .await;
    assert!(head.starts_with("HTTP/1.1 101 UPGRADED\r\n"), "{head}");
    let plain = h
        .call(ApiRequest::new(
            Method::POST,
            &format!("/containers/{id}/attach?stream=1&stdout=1&stderr=1"),
        ))
        .await;
    let (status, body) = h
        .json(ApiRequest::new(
            Method::POST,
            &format!("/containers/{id}/start"),
        ))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(read_to_end(&mut hijacked).await, b"");
    assert!(body_bytes(plain).await.is_empty());
    let (status, inspect) = h
        .json(ApiRequest::new(
            Method::GET,
            &format!("/containers/{id}/json"),
        ))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(inspect["State"]["ExitCode"], 127);
    assert_eq!(inspect["State"]["Status"], "created");
}

#[tokio::test]
async fn stdin_in_the_same_write_as_the_request_reaches_the_container() {
    let served = served();
    let h = &served.harness;
    let id = h
        .run(
            &["cat"],
            json!({"OpenStdin": true, "StdinOnce": true, "AttachStdin": true}),
        )
        .await;
    let (mut stream, head) = hijack_pipelined(
        &served.socket,
        &format!("/v1.47/containers/{id}/attach?stream=1&stdin=1&stdout=1&stderr=1"),
        "",
        b"ping\n",
    )
    .await;
    assert!(head.starts_with("HTTP/1.1 101 UPGRADED\r\n"), "{head}");
    let output = read_until(&mut stream, |read| read.len() >= 13).await;
    assert_eq!(frames(&output), [(1, "ping\n".to_owned())]);
    stream.shutdown().await.expect("half-close");
    assert_eq!(read_to_end(&mut stream).await, b"");
    assert_eq!(h.wait(&id).await, 0);
}

#[tokio::test]
async fn detach_keys_leave_a_terminal_running() {
    let served = served();
    let h = &served.harness;
    let id = h
        .run(
            &["cat"],
            json!({"OpenStdin": true, "Tty": true, "AttachStdin": true}),
        )
        .await;
    let (mut stream, head) = hijack(
        &served.socket,
        &format!("/containers/{id}/attach?stream=1&stdin=1&stdout=1&detachKeys=ctrl-a,x"),
        "",
    )
    .await;
    assert!(head.starts_with("HTTP/1.1 101 UPGRADED\r\n"), "{head}");
    assert!(
        head.to_ascii_lowercase()
            .contains("application/vnd.docker.raw-stream")
    );

    stream.write_all(b"typed").await.expect("write");
    assert_eq!(
        read_until(&mut stream, |read| read.len() >= 5).await,
        b"typed"
    );
    // The keys end the session, not the container; nothing after them reaches it.
    stream.write_all(b"\x01x!").await.expect("write");
    assert_eq!(read_to_end(&mut stream).await, b"");
    let (_, inspect) = h
        .json(ApiRequest::new(
            Method::GET,
            &format!("/containers/{id}/json"),
        ))
        .await;
    assert_eq!(inspect["State"]["Running"], true, "{inspect}");
}

#[tokio::test]
async fn exec_start_upgrades_and_closes_stdin_at_eof() {
    let served = served();
    let h = &served.harness;
    let id = h.run(&["sleep", "inf"], json!({})).await;
    let exec_id = h
        .exec_create(
            &id,
            json!({"Cmd": ["cat"], "AttachStdin": true, "AttachStdout": true}),
        )
        .await;
    let (mut stream, head) = hijack(
        &served.socket,
        &format!("/v1.47/exec/{exec_id}/start"),
        r#"{"Detach":false,"Tty":false}"#,
    )
    .await;
    assert!(head.starts_with("HTTP/1.1 101 UPGRADED\r\n"), "{head}");
    stream.write_all(b"via exec\n").await.expect("write");
    stream.shutdown().await.expect("half-close");
    let output = read_to_end(&mut stream).await;
    assert_eq!(frames(&output), [(1, "via exec\n".to_owned())]);
    assert_eq!(h.exec_inspect(&exec_id).await["ExitCode"], 0);
}

/// Demultiplexes `bytes` into the stdout and stderr payloads.
fn split_streams(bytes: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let (frames, rest) = stdcopy::demultiplex(bytes);
    assert!(rest.is_empty(), "a partial frame of {} bytes", rest.len());
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    for (stream, data) in frames {
        match stream {
            1 => stdout.extend_from_slice(&data),
            2 => stderr.extend_from_slice(&data),
            other => panic!("frame on stream {other}"),
        }
    }
    (stdout, stderr)
}

/// Sends `POST /containers/{id}/wait?condition=…` now, as the Docker CLI does before the start;
/// the returned task completes with the exit code.
fn wait_in_background(h: &Harness, id: &str, condition: &str) -> tokio::task::JoinHandle<i64> {
    let api = Arc::clone(&h.api);
    let request = ApiRequest::new(
        Method::POST,
        &format!("/v1.47/containers/{id}/wait?condition={condition}"),
    );
    tokio::spawn(async move {
        let response = api.handle(request).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body: Value = serde_json::from_slice(&body_bytes(response).await).expect("JSON body");
        body["StatusCode"].as_i64().expect("StatusCode")
    })
}

/// #55, Moby's `TestRunSlowStdoutConsumer`: `docker run --rm` whose client reads slowly gets
/// every byte of stdout and stderr, then the end of the stream, the exit code and the removal.
/// The process exits long before the client has read its output, and the client keeps reading
/// past the exit monitor's drain timeout.
#[tokio::test]
async fn a_slow_client_of_docker_run_rm_gets_all_output_and_the_exit_code() {
    const OUT: usize = 4_096_000;
    const ERR: usize = 100_000;
    let served = served();
    let h = &served.harness;
    let id = h
        .create(json!({
            "Image": "alpine",
            "Cmd": ["flood", OUT.to_string(), ERR.to_string(), "3"],
            "HostConfig": {"AutoRemove": true},
        }))
        .await;
    let (mut stream, head) = hijack(
        &served.socket,
        &format!("/v1.47/containers/{id}/attach?stream=1&stdout=1&stderr=1"),
        "",
    )
    .await;
    assert!(head.starts_with("HTTP/1.1 101 UPGRADED\r\n"), "{head}");
    let removed = wait_in_background(h, &id, "removed");
    h.start(&id).await;

    // Moby's `ConsumeWithSpeed`, a bit slower: 10,000 bytes at a time with a pause.
    let started = tokio::time::Instant::now();
    let mut received = Vec::new();
    let mut buf = vec![0; 10_000];
    loop {
        let n = tokio::time::timeout(TIMEOUT, stream.read(&mut buf))
            .await
            .expect("more output or its end")
            .expect("read");
        if n == 0 {
            break;
        }
        received.extend_from_slice(&buf[..n]);
        tokio::time::sleep(Duration::from_millis(6)).await;
    }
    let (stdout, stderr) = split_streams(&received);
    assert_eq!(stdout.len(), OUT);
    assert_eq!(stderr.len(), ERR);
    assert!(
        stdout == containers::fake::flood(0, 0, OUT),
        "byte-exact stdout"
    );
    assert!(
        stderr == containers::fake::flood(1, 0, ERR),
        "byte-exact stderr"
    );
    assert!(
        started.elapsed() > containers::DRAIN_TIMEOUT,
        "the client read past the drain timeout ({:?})",
        started.elapsed()
    );
    let code = tokio::time::timeout(TIMEOUT, removed)
        .await
        .expect("the container is removed")
        .expect("wait");
    assert_eq!(code, 3);
    let (status, _) = h
        .json(ApiRequest::new(
            Method::GET,
            &format!("/containers/{id}/json"),
        ))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// A client that stops reading and leaves holds up the container only while it is attached: the
/// process then finishes, its whole output is logged, and the exit is reported.
#[tokio::test]
async fn a_client_that_leaves_mid_stream_lets_the_container_finish() {
    const OUT: usize = 8 << 20;
    let served = served();
    let h = &served.harness;
    let id = h
        .create(json!({"Image": "alpine", "Cmd": ["flood", OUT.to_string(), "0", "0"]}))
        .await;
    let (mut stream, head) = hijack(
        &served.socket,
        &format!("/v1.47/containers/{id}/attach?stream=1&stdout=1&stderr=1"),
        "",
    )
    .await;
    assert!(head.starts_with("HTTP/1.1 101 UPGRADED\r\n"), "{head}");
    let exited = wait_in_background(h, &id, "next-exit");
    h.start(&id).await;
    read_until(&mut stream, |read| read.len() >= 100_000).await;
    // More output than every buffer on the way holds: the process waits for the client.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(state_of(h, &id), "running");
    drop(stream);

    let code = tokio::time::timeout(TIMEOUT, exited)
        .await
        .expect("the container exits once the client is gone")
        .expect("wait");
    assert_eq!(code, 0);
    let (stdout, stderr) = split_streams(&body_bytes(h.logs(&id, "stdout=1&stderr=1").await).await);
    assert_eq!(stderr, b"");
    assert_eq!(stdout.len(), OUT);
    assert!(
        stdout == containers::fake::flood(0, 0, OUT),
        "the whole output is logged"
    );
}

#[tokio::test]
async fn restarts_get_fresh_streams_and_append_to_the_same_log() {
    let h = harness();
    let id = h
        .run(
            &["echo", "hi"],
            json!({"HostConfig": {"RestartPolicy": {"Name": "always"}}}),
        )
        .await;
    let inspect = || async {
        h.json(ApiRequest::new(
            Method::GET,
            &format!("/containers/{id}/json"),
        ))
        .await
        .1
    };
    // Back-off 100 ms, then 200 ms: wait until the third run is pending.
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    loop {
        let state = inspect().await;
        if state["RestartCount"].as_u64() >= Some(2) && state["State"]["Status"] == "restarting" {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "{state}");
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    // No exec into a restarting container (Moby's message).
    let (status, body) = h
        .json(
            ApiRequest::new(Method::POST, &format!("/containers/{id}/exec"))
                .json(&json!({"Cmd": ["true"]})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        message(&body),
        format!("Container {id} is restarting, wait until the container is running")
    );

    let (status, _) = h
        .json(ApiRequest::new(
            Method::POST,
            &format!("/containers/{id}/stop"),
        ))
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let runs = h.runtime.starts(&id);
    let count = inspect().await["RestartCount"].as_u64().expect("count");
    // The count went up when the cancelled restart was scheduled, as in Moby.
    assert_eq!(runs, usize::try_from(count).expect("count"));
    assert!(runs >= 2);

    // Every run's output, in one log.
    let response = h.logs(&id, "stdout=1").await;
    let frames = frames(&body_bytes(response).await);
    assert_eq!(frames, vec![(1, "hi\n".to_owned()); runs]);
}

/// One `json-file` line as Moby writes it.
fn json_line(stream: &str, log: &str) -> String {
    format!(
        "{}\n",
        json!({"log": log, "stream": stream, "time": "2026-12-15T09:30:00.000000001Z"})
    )
}

/// Appends `lines` to container `id`'s log file as if earlier runs had logged them.
fn append_log(h: &Harness, id: &str, lines: &[String]) {
    use std::io::Write as _;
    let path = crate::containers::logs::log_path(&h.dir.path().join(id), id);
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .expect("the log exists from create");
    for line in lines {
        file.write_all(line.as_bytes()).expect("append");
    }
}

/// Receives log chunks until the stream ends.
async fn all_chunks(
    receiver: &mut tokio::sync::mpsc::Receiver<Result<LogChunk, containers::Error>>,
) -> Vec<(OutputStream, Bytes)> {
    let mut chunks = Vec::new();
    while let Some(chunk) = tokio::time::timeout(TIMEOUT, receiver.recv())
        .await
        .expect("the stream goes on or ends")
    {
        let chunk = chunk.expect("no read error");
        chunks.push((chunk.stream, chunk.data));
    }
    chunks
}

/// Docker's state token of container `id`, from the typed list.
fn state_of(h: &Harness, id: &str) -> String {
    h.api
        .container_summaries(true)
        .into_iter()
        .find(|summary| summary.id == id)
        .expect("listed")
        .state
}

fn log_readers(h: &Harness, id: &str) -> usize {
    h.api
        .containers
        .get(id)
        .expect("container")
        .streams
        .log_readers()
}

/// Waits until no log reader of `id` is left.
async fn readers_gone(h: &Harness, id: &str) {
    tokio::time::timeout(TIMEOUT, async {
        while log_readers(h, id) > 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the reader ended");
}

#[tokio::test]
async fn typed_logs_keep_the_engine_order_from_backlog_to_follow() {
    let h = harness();
    let id = h
        .create(json!({"Image": "alpine", "Cmd": ["cat"], "OpenStdin": true}))
        .await;
    let long = "x".repeat(2 * LOG_CHUNK_MAX + 7) + "\n";
    append_log(
        &h,
        &id,
        &[
            json_line("stdout", "a\n"),
            json_line("stderr", "b\n"),
            json_line("stdout", "c"),
            json_line("stdout", &long),
        ],
    );
    h.start(&id).await;
    let mut chunks = h.api.container_log_chunks(&id, None, true).expect("logs");
    let mut backlog = Vec::new();
    for _ in 0..6 {
        let chunk = tokio::time::timeout(TIMEOUT, chunks.recv())
            .await
            .expect("a chunk")
            .expect("not the end")
            .expect("no error");
        backlog.push((chunk.stream, chunk.data));
    }
    let sizes: Vec<_> = backlog.iter().map(|(_, data)| data.len()).collect();
    assert_eq!(sizes, [2, 2, 1, LOG_CHUNK_MAX, LOG_CHUNK_MAX, 8]);
    assert_eq!(
        backlog[..3],
        [
            (OutputStream::Stdout, Bytes::from_static(b"a\n")),
            (OutputStream::Stderr, Bytes::from_static(b"b\n")),
            (OutputStream::Stdout, Bytes::from_static(b"c")),
        ]
    );
    let joined: Vec<u8> = backlog[3..].iter().flat_map(|(_, d)| d.to_vec()).collect();
    assert_eq!(joined, long.as_bytes());

    // Then what the running container logs, right after the backlog.
    let streams = h
        .api
        .containers
        .get(&id)
        .expect("container")
        .streams
        .clone();
    let stdin = streams.stdin().borrow().clone().expect("stdin is open");
    stdin
        .send(Bytes::from_static(b"live\n"))
        .await
        .expect("send");
    drop(stdin);
    streams.close_stdin();
    assert_eq!(
        all_chunks(&mut chunks).await,
        [(OutputStream::Stdout, Bytes::from_static(b"live\n"))],
        "the follow ends with the container"
    );
    assert_eq!(h.wait(&id).await, 0);

    // `tail` counts log entries; an exited container is not followed.
    let mut tail = h
        .api
        .container_log_chunks(&id, Some(2), true)
        .expect("logs");
    let tail = all_chunks(&mut tail).await;
    assert_eq!(tail.len(), 4, "{tail:?}");
    assert_eq!(
        tail[3],
        (OutputStream::Stdout, Bytes::from_static(b"live\n"))
    );
    let mut none = h
        .api
        .container_log_chunks(&id, Some(0), false)
        .expect("logs");
    assert_eq!(all_chunks(&mut none).await, []);
    readers_gone(&h, &id).await;
}

#[tokio::test]
async fn typed_logs_stop_reading_when_the_client_goes_away() {
    let h = harness();
    let id = h
        .create(json!({"Image": "alpine", "Cmd": ["cat"], "OpenStdin": true}))
        .await;
    let lines: Vec<String> = (0..10_000)
        .map(|n| json_line("stdout", &format!("line {n}\n")))
        .collect();
    append_log(&h, &id, &lines);
    h.start(&id).await;

    // A client that stops reading mid-backlog: the reader waits for it, then ends with it.
    let mut slow = h.api.container_log_chunks(&id, None, true).expect("logs");
    let first = tokio::time::timeout(TIMEOUT, slow.recv())
        .await
        .expect("a chunk")
        .expect("not the end")
        .expect("no error");
    assert_eq!(first.data, Bytes::from_static(b"line 0\n"));
    assert_eq!(log_readers(&h, &id), 1);
    drop(slow);
    readers_gone(&h, &id).await;

    // An idle follow (nothing new is logged) ends with its client too.
    let mut idle = h
        .api
        .container_log_chunks(&id, Some(1), true)
        .expect("logs");
    let last = tokio::time::timeout(TIMEOUT, idle.recv())
        .await
        .expect("a chunk")
        .expect("not the end")
        .expect("no error");
    assert_eq!(last.data, Bytes::from_static(b"line 9999\n"));
    assert!(
        tokio::time::timeout(Duration::from_millis(50), idle.recv())
            .await
            .is_err(),
        "nothing new"
    );
    assert_eq!(log_readers(&h, &id), 1);
    drop(idle);
    readers_gone(&h, &id).await;
    assert_eq!(state_of(&h, &id), "running");
}

#[tokio::test]
async fn typed_logs_and_actions_report_docker_errors() {
    let h = harness();
    assert!(matches!(
        h.api.container_log_chunks("nope", None, false),
        Err(containers::Error::NoSuchContainer(_))
    ));
    for result in [
        h.api.start_container("nope").await,
        h.api.stop_container("nope").await,
        h.api.restart_container("nope").await,
    ] {
        assert!(
            matches!(result, Err(containers::Error::NoSuchContainer(_))),
            "{result:?}"
        );
    }
    let id = h
        .create(json!({"Image": "alpine", "Cmd": ["true"], "HostConfig": {"LogConfig": {"Type": "none"}}}))
        .await;
    assert!(matches!(
        h.api.container_log_chunks(&id, None, false),
        Err(containers::Error::NotImplemented(_))
    ));
}

#[tokio::test]
async fn typed_actions_follow_docker_semantics() {
    let h = harness();
    let id = h
        .create(json!({"Image": "alpine", "Cmd": ["sleep", "600"]}))
        .await;
    let running = |h: &Harness| state_of(h, &id) == "running";

    // Stop of a created container, start twice: already in that state.
    assert!(matches!(
        h.api.stop_container(&id).await,
        Err(containers::Error::NotModified)
    ));
    h.api.start_container(&id).await.expect("start");
    assert!(running(&h));
    assert!(matches!(
        h.api.start_container(&id).await,
        Err(containers::Error::NotModified)
    ));

    // Restart of a running container stops it with SIGTERM and starts it again.
    h.api.restart_container(&id).await.expect("restart");
    assert!(running(&h));
    assert_eq!(h.runtime.starts(&id), 2);

    // Stop by name prefix-free ID prefix; then stop again is a no-op, restart starts it.
    h.api.stop_container(&id[..12]).await.expect("stop");
    assert!(!running(&h));
    assert!(matches!(
        h.api.stop_container(&id).await,
        Err(containers::Error::NotModified)
    ));
    h.api
        .restart_container(&id)
        .await
        .expect("restart a stopped container");
    assert!(running(&h));
    assert_eq!(h.runtime.starts(&id), 3);
    h.api.stop_container(&id).await.expect("stop");
}

/// Sends `request` (a complete HTTP/1.1 request) and reads the response head.
async fn raw_request(socket: &std::path::Path, request: &str) -> (UnixStream, String) {
    let mut stream = UnixStream::connect(socket).await.expect("connect");
    stream
        .write_all(request.as_bytes())
        .await
        .expect("write the request");
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let byte = tokio::time::timeout(TIMEOUT, stream.read_u8())
            .await
            .expect("a response")
            .expect("read");
        head.push(byte);
    }
    (stream, String::from_utf8(head).expect("UTF-8 head"))
}

/// A hijack request as Go's HTTP client sends it for Moby's `requestHijack`: `Upgrade: tcp`
/// and no `Connection: Upgrade`.
fn upgrade_only(target: &str, content_type: &str, body: &str) -> String {
    format!(
        "POST {target} HTTP/1.1\r\nHost: api.moby.localhost\r\nUser-Agent: Go-http-client/1.1\r\n\
         Content-Length: {}\r\nContent-Type: {content_type}\r\nUpgrade: tcp\r\n\r\n{body}",
        body.len()
    )
}

/// Whether nothing arrives on `stream` for a while (Moby's `expectTimeout`).
async fn stays_silent(stream: &mut UnixStream) -> bool {
    let mut buf = [0; 1];
    tokio::time::timeout(Duration::from_millis(300), stream.read(&mut buf))
        .await
        .is_err()
}

#[tokio::test]
async fn an_upgrade_header_alone_hijacks_attach() {
    // Moby's TestPostContainersAttach: `docker run -di busybox cat`, then attach with only
    // `Upgrade: tcp`. Without the 101 Go's client reports "response.Body not writable".
    let served = served();
    let h = &served.harness;
    let id = h
        .create(json!({"Image": "alpine", "Cmd": ["cat"], "OpenStdin": true}))
        .await;
    h.start(&id).await;

    let (mut stdout, head) = raw_request(
        &served.socket,
        &upgrade_only(
            &format!("/containers/{id}/attach?stream=1&stdin=1&stdout=1"),
            "text/plain",
            "",
        ),
    )
    .await;
    assert!(head.starts_with("HTTP/1.1 101 UPGRADED\r\n"), "{head}");
    assert!(
        head.to_ascii_lowercase()
            .contains("content-type: application/vnd.docker.multiplexed-stream"),
        "{head}"
    );
    stdout.write_all(b"success").await.expect("write");
    let output = read_until(&mut stdout, |read| read.len() >= 15).await;
    assert_eq!(frames(&output), [(1, "success".to_owned())]);
    drop(stdout);

    // The container only writes to stdout: attached to stderr, nothing comes back.
    let (mut stderr, head) = raw_request(
        &served.socket,
        &upgrade_only(
            &format!("/containers/{id}/attach?stream=1&stdin=1&stderr=1"),
            "text/plain",
            "",
        ),
    )
    .await;
    assert!(head.starts_with("HTTP/1.1 101 UPGRADED\r\n"), "{head}");
    stderr.write_all(b"t").await.expect("write");
    assert!(stays_silent(&mut stderr).await);
}

#[tokio::test]
async fn an_upgrade_header_alone_hijacks_exec_start() {
    // Moby's TestExecResizeImmediatelyAfterExecStart starts the exec the same way.
    let served = served();
    let h = &served.harness;
    let id = h.run(&["sleep", "inf"], json!({})).await;
    let exec_id = h
        .exec_create(
            &id,
            json!({"Cmd": ["cat"], "AttachStdin": true, "AttachStdout": true, "Tty": true}),
        )
        .await;
    let (mut stream, head) = raw_request(
        &served.socket,
        &upgrade_only(
            &format!("/exec/{exec_id}/start"),
            "application/json",
            r#"{"Detach":false,"Tty":true}"#,
        ),
    )
    .await;
    assert!(head.starts_with("HTTP/1.1 101 UPGRADED\r\n"), "{head}");
    assert!(
        head.to_ascii_lowercase()
            .contains("content-type: application/vnd.docker.raw-stream"),
        "{head}"
    );
    let (status, body) = h
        .json(ApiRequest::new(
            Method::POST,
            &format!("/exec/{exec_id}/resize?h=24&w=80"),
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    stream.write_all(b"typed").await.expect("write");
    assert_eq!(
        read_until(&mut stream, |read| read.len() >= 5).await,
        b"typed"
    );
}

#[tokio::test]
async fn attaching_to_a_missing_container_fails_as_plain_text() {
    // Moby's TestPostContainersAttachContainerNotFound: the error is written onto the hijacked
    // connection, so it is no JSON document.
    let served = served();
    let (mut stream, head) = raw_request(
        &served.socket,
        "POST /containers/doesnotexist/attach HTTP/1.1\r\nHost: docker\r\nContent-Length: 0\r\n\r\n",
    )
    .await;
    assert!(head.starts_with("HTTP/1.1 404 Not Found\r\n"), "{head}");
    let lower = head.to_ascii_lowercase();
    assert!(
        lower.contains("content-type: application/vnd.docker.raw-stream"),
        "{head}"
    );
    assert!(lower.contains("connection: close"), "{head}");
    assert_eq!(
        read_to_end(&mut stream).await,
        b"No such container: doesnotexist\r\n"
    );
}

/// A client's WebSocket frame: final, masked.
fn client_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    const MASK: [u8; 4] = [0x12, 0x34, 0x56, 0x78];
    let length = u8::try_from(payload.len()).expect("a short payload");
    assert!(length < 126);
    let mut frame = vec![0x80 | opcode, 0x80 | length];
    frame.extend_from_slice(&MASK);
    frame.extend(payload.iter().zip(MASK.iter().cycle()).map(|(b, k)| b ^ k));
    frame
}

#[tokio::test]
async fn attach_over_a_websocket_relays_stdin_and_output() {
    // Moby's TestGetContainersAttachWebsocket: `docker run -di busybox cat`, write "hello" to
    // the socket and read it back.
    let served = served();
    let h = &served.harness;
    let id = h
        .create(json!({"Image": "alpine", "Cmd": ["cat"], "OpenStdin": true}))
        .await;
    h.start(&id).await;

    // The handshake of `golang.org/x/net/websocket`'s client.
    let (mut ws, head) = raw_request(
        &served.socket,
        &format!(
            "GET /containers/{id}/attach/ws?stream=1&stdin=1&stdout=1&stderr=1 HTTP/1.1\r\n\
             Host: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nOrigin: http://localhost\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n"
        ),
    )
    .await;
    assert!(
        head.starts_with("HTTP/1.1 101 Switching Protocols\r\n"),
        "{head}"
    );
    let lower = head.to_ascii_lowercase();
    assert!(lower.contains("upgrade: websocket"), "{head}");
    assert!(lower.contains("connection: upgrade"), "{head}");
    assert!(
        lower.contains("sec-websocket-accept: s3pplmbitxaq9kygzzhzrbk+xoo="),
        "{head}"
    );

    // The client writes text frames by default; the output comes back as one binary frame,
    // without stdcopy headers.
    ws.write_all(&client_frame(0x1, b"hello"))
        .await
        .expect("write");
    assert_eq!(
        read_until(&mut ws, |read| read.len() >= 7).await,
        b"\x82\x05hello"
    );

    // A ping is answered, and the client's close ends the session with a close frame.
    ws.write_all(&client_frame(0x9, b"hi")).await.expect("ping");
    assert_eq!(
        read_until(&mut ws, |read| read.len() >= 4).await,
        b"\x8a\x02hi"
    );
    ws.write_all(&client_frame(0x8, b"")).await.expect("close");
    assert_eq!(read_to_end(&mut ws).await, [0x88, 0]);
    // Without `StdinOnce`, the container keeps running.
    assert_eq!(state_of(h, &id), "running");
}

#[tokio::test]
async fn websocket_attach_fails_as_json_before_the_handshake() {
    // Moby's TestGetContainersWsAttachContainerNotFound.
    let h = harness();
    let (status, body) = h
        .json(ApiRequest::new(
            Method::GET,
            "/containers/doesnotexist/attach/ws",
        ))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(
        message(&body).contains("No such container: doesnotexist"),
        "{body}"
    );

    // An existing container, but no WebSocket handshake.
    let id = h.create(json!({"Image": "alpine", "Cmd": ["cat"]})).await;
    let (status, body) = h
        .json(ApiRequest::new(
            Method::GET,
            &format!("/containers/{id}/attach/ws?stream=1&stdout=1"),
        ))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    // The route is `GET` only.
    let (status, _) = h
        .json(ApiRequest::new(
            Method::POST,
            &format!("/containers/{id}/attach/ws"),
        ))
        .await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
}

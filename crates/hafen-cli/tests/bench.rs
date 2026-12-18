//! End-to-end tests of `hafen bench` with the real binary.
//!
//! The default tests use a fake Docker API on a Unix socket, so they need no engine: it runs the
//! container side of the read and TCP scenarios (`python3`) as host processes, so the whole
//! pipeline runs on any Unix machine with Python 3.
//! `measures_a_real_engine` runs against an installed engine and is opt-in:
//! `cargo nextest run -p hafen-cli --run-ignored only` (see `bench/methodology.md`).

#![cfg(unix)]

use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

/// Short paths under `/tmp`: Unix sockets on macOS are limited to 104 bytes.
fn temp_path(name: &str) -> PathBuf {
    PathBuf::from(format!("/tmp/hafen-bench-{}-{name}", std::process::id()))
}

fn hafen() -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_hafen"));
    // Keep the developer's real Docker contexts out of the tests.
    c.env("DOCKER_CONFIG", temp_path("no-docker-config"));
    c
}

/// Diff IDs of the pinned linux/arm64 images (`src/bench/images.rs`), as an engine reports them.
const ALPINE_LAYERS: &[&str] =
    &["sha256:4154419d13c4db5f2e910214abf684812a6cc507f3e8d77e793da4ce07adedfd"];
const PYTHON_LAYERS: &[&str] = &[
    "sha256:dffde27e47b1a49c13d02cea2eb7f917ba25136c4d2f25dd4c09c0f74e182322",
    "sha256:29f61ae2f57d1aa46a21a1945ed02fccca17ce6eb5664b5df9bc9a2e2fe46a7c",
    "sha256:d73f7307f9ce665d21c2fc24e4f8613276e91f4f9e705bbfe2592b2d2f56b7a4",
    "sha256:1cbd933318ec706c018afc4c1c63bd93342b266ba470267ef2728316e9f24d2c",
];

/// A container of the fake engine. `python3` commands really run, as host processes, with
/// `/data` mapped to the bind mount's source; everything else exits 0 at once.
#[derive(Default)]
struct FakeContainer {
    body: Value,
    child: Option<Child>,
    exit: Option<i64>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    port: Option<u16>,
}

/// State of a fake engine, shared with the test.
#[derive(Default)]
struct FakeState {
    next: usize,
    images: Vec<String>,
    pulls: Vec<String>,
    containers: BTreeMap<String, FakeContainer>,
    /// Every container ever created, with its labels.
    created: Vec<Value>,
    /// The layers to report for the Python image (to simulate a different image).
    python_layers: Option<Vec<String>>,
}

type Shared = Arc<Mutex<FakeState>>;

/// Serves the parts of the Docker Engine API `hafen bench` uses.
fn fake_engine(socket: &Path) -> Shared {
    let _ = std::fs::remove_file(socket);
    let listener = UnixListener::bind(socket).expect("bind fake engine socket");
    let state: Shared = Arc::default();
    let shared = state.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let state = shared.clone();
            std::thread::spawn(move || serve(stream, &state));
        }
    });
    state
}

fn serve(stream: UnixStream, state: &Shared) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
    let mut writer = stream;
    loop {
        let mut request_line = String::new();
        if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
            return;
        }
        let mut length = 0;
        loop {
            let mut header = String::new();
            reader.read_line(&mut header).expect("read header");
            let header = header.trim_end();
            if header.is_empty() {
                break;
            }
            if let Some((name, value)) = header.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                length = value.trim().parse().expect("content length");
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).expect("read body");

        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_owned();
        let path = parts.next().unwrap_or_default().to_owned();
        let (status, body) = handle(state, &method, &path, &body);
        let mut response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        response.extend_from_slice(&body);
        if writer.write_all(&response).is_err() {
            return;
        }
    }
}

fn json_response(status: &'static str, v: &Value) -> (&'static str, Vec<u8>) {
    (status, v.to_string().into_bytes())
}

fn handle(state: &Shared, method: &str, path: &str, body: &[u8]) -> (&'static str, Vec<u8>) {
    let (route, query) = path.split_once('?').unwrap_or((path, ""));
    let mut s = state.lock().expect("lock");
    match (method, route) {
        ("GET", "/_ping") => ("200 OK", b"OK".to_vec()),
        ("GET", "/version") => json_response(
            "200 OK",
            &json!({"Version":"0.0.0-fake","ApiVersion":"1.47","Os":"linux","Arch":"arm64"}),
        ),
        ("GET", "/info") => json_response(
            "200 OK",
            &json!({"OperatingSystem":"Fake","NCPU":2,"MemTotal":1_073_741_824u64,"Driver":"fake"}),
        ),
        ("POST", "/images/create") => {
            assert!(query.contains("platform=linux%2Farm64"), "{query}");
            assert!(
                !query.contains("tag="),
                "pinned images are pulled by digest: {query}"
            );
            let image = decode(
                query
                    .split('&')
                    .find_map(|q| q.strip_prefix("fromImage="))
                    .unwrap_or(""),
            );
            s.pulls.push(image.clone());
            s.images.push(image);
            ("200 OK", b"{\"status\":\"done\"}\n".to_vec())
        }
        ("GET", p) if p.starts_with("/images/") && p.ends_with("/json") => {
            let image = &p["/images/".len()..p.len() - "/json".len()];
            if !s.images.iter().any(|i| i == image) {
                return json_response("404 Not Found", &json!({"message":"No such image"}));
            }
            let layers: Vec<String> = if image.contains("python") {
                s.python_layers
                    .clone()
                    .unwrap_or_else(|| PYTHON_LAYERS.iter().map(|l| (*l).to_owned()).collect())
            } else {
                ALPINE_LAYERS.iter().map(|l| (*l).to_owned()).collect()
            };
            json_response(
                "200 OK",
                &json!({
                    "Id": "sha256:fake", "Os": "linux", "Architecture": "arm64", "Variant": "v8",
                    "RootFS": { "Type": "layers", "Layers": layers }
                }),
            )
        }
        ("POST", "/containers/create") => {
            let body: Value = serde_json::from_slice(body).expect("JSON body");
            s.next += 1;
            let id = format!("c{}", s.next);
            s.created.push(body.clone());
            s.containers.insert(
                id.clone(),
                FakeContainer {
                    body,
                    ..FakeContainer::default()
                },
            );
            json_response("201 Created", &json!({ "Id": id }))
        }
        ("GET", "/containers/json") => {
            let list: Vec<Value> = s
                .containers
                .iter()
                .map(|(id, c)| json!({ "Id": id, "Labels": c.body["Labels"] }))
                .collect();
            json_response("200 OK", &Value::Array(list))
        }
        _ => container_route(&mut s, method, route),
    }
}

fn container_route(s: &mut FakeState, method: &str, route: &str) -> (&'static str, Vec<u8>) {
    let Some(rest) = route.strip_prefix("/containers/") else {
        return json_response("404 Not Found", &json!({"message":"not faked"}));
    };
    let (id, action) = rest.split_once('/').unwrap_or((rest, ""));
    let Some(c) = s.containers.get_mut(id) else {
        return json_response("404 Not Found", &json!({"message":"no such container"}));
    };
    match (method, action) {
        ("POST", "start") => {
            start(c);
            ("204 No Content", Vec::new())
        }
        ("POST", "wait") => {
            if let Some(mut child) = c.child.take() {
                let mut out = Vec::new();
                child
                    .stdout
                    .take()
                    .expect("stdout")
                    .read_to_end(&mut out)
                    .expect("stdout");
                child
                    .stderr
                    .take()
                    .expect("stderr")
                    .read_to_end(&mut c.stderr)
                    .expect("stderr");
                c.stdout.extend_from_slice(&out);
                c.exit = Some(child.wait().expect("wait").code().map_or(-1, i64::from));
            }
            json_response("200 OK", &json!({ "StatusCode": c.exit.unwrap_or(0) }))
        }
        ("GET", "logs") => {
            let mut framed = Vec::new();
            for (stream, data) in [(1u8, &c.stdout), (2u8, &c.stderr)] {
                if !data.is_empty() {
                    framed.extend_from_slice(&[stream, 0, 0, 0]);
                    framed.extend_from_slice(
                        &u32::try_from(data.len()).expect("small").to_be_bytes(),
                    );
                    framed.extend_from_slice(data);
                }
            }
            ("200 OK", framed)
        }
        ("GET", "json") => {
            let ports = c.port.map_or(
                Value::Null,
                |p| json!([{ "HostIp": "127.0.0.1", "HostPort": p.to_string() }]),
            );
            json_response(
                "200 OK",
                &json!({ "NetworkSettings": { "Ports": { "5201/tcp": ports } } }),
            )
        }
        ("DELETE", "") => {
            if let Some(mut child) = c.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
            s.containers.remove(id);
            ("204 No Content", Vec::new())
        }
        _ => json_response("404 Not Found", &json!({"message":"not faked"})),
    }
}

/// Runs a `python3` command as a host process; `/data` is the read-only bind mount's source.
fn start(c: &mut FakeContainer) {
    let cmd: Vec<String> = c.body["Cmd"]
        .as_array()
        .expect("Cmd")
        .iter()
        .map(|a| a.as_str().expect("string").to_owned())
        .collect();
    if cmd[0] != "python3" {
        c.exit = Some(0);
        return;
    }
    // The test socket must never accept arbitrary programs for execution on the host.
    assert_eq!(
        cmd[1..4],
        ["-I", "-c", include_str!("../src/bench/guest.py")]
    );
    let data = c.body["HostConfig"]["Binds"]
        .as_array()
        .and_then(|b| b.first())
        .and_then(Value::as_str)
        .and_then(|b| b.strip_suffix(":/data:ro"))
        .map(str::to_owned);
    let serve = cmd.get(4).is_some_and(|a| a == "serve");
    let args: Vec<String> = cmd[1..]
        .iter()
        .map(|a| match (&data, a.strip_prefix("/data/")) {
            (Some(d), Some(rest)) => format!("{d}/{rest}"),
            _ if serve && a == "5201" => "0".to_owned(),
            _ => a.clone(),
        })
        .collect();
    // This fake executes the Linux guest script on the host. macOS has no posix_fadvise;
    // model only that syscall, checking the descriptor and arguments. These timings are
    // test data. The real guest and the standalone measurement tool must still evict pages.
    #[cfg(target_os = "macos")]
    let args = {
        let mut args = args;
        args[2].insert_str(
            0,
            r"import os
def advise(fd, offset, length, advice):
    assert os.fstat(fd).st_size > 0
    assert (offset, length, advice) == (0, 0, os.POSIX_FADV_DONTNEED)
os.POSIX_FADV_DONTNEED = 4
os.posix_fadvise = advise
",
        );
        args
    };
    let mut child = Command::new("python3")
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("python3 must be installed for the bench tests");
    if serve {
        let mut line = String::new();
        BufReader::new(child.stdout.as_mut().expect("stdout"))
            .read_line(&mut line)
            .expect("listening line");
        let v: Value = serde_json::from_str(&line).expect("listening JSON");
        c.port = v["listening"].as_u64().and_then(|p| u16::try_from(p).ok());
    }
    c.child = Some(child);
}

/// Percent-decoding of a query value.
fn decode(v: &str) -> String {
    let mut out = Vec::new();
    let bytes = v.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            out.push(u8::from_str_radix(&v[i + 1..i + 3], 16).expect("hex"));
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).expect("utf-8")
}

#[test]
fn measures_a_fake_engine_and_writes_json() {
    let socket = temp_path("engine.sock");
    let output = temp_path("result.json");
    let state = fake_engine(&socket);

    let run = hafen()
        .args(["--json", "bench", "--scenario", "run-api"])
        .args(["--iterations", "30", "--warmup", "2"])
        .arg("--engine")
        .arg(format!("fake=unix://{}", socket.display()))
        .arg("--output")
        .arg(&output)
        .output()
        .expect("run hafen bench");
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(run.status.success(), "hafen bench failed: {stderr}");

    let printed: Value = serde_json::from_slice(&run.stdout).expect("stdout is JSON");
    let written: Value =
        serde_json::from_slice(&std::fs::read(&output).expect("results file")).expect("JSON");
    assert_eq!(printed, written);

    assert_eq!(written["format"], "hafen-bench");
    assert_eq!(written["schema_version"], 1);
    assert_eq!(written["engines"][0]["id"], "fake");
    assert_eq!(written["engines"][0]["status"], "available");
    assert_eq!(written["engines"][0]["version"]["version"], "0.0.0-fake");
    assert_eq!(written["engines"][0]["image_id"], "sha256:fake");
    let result = &written["results"][0];
    assert_eq!(result["scenario"], "run-api");
    assert_eq!(result["status"], "ok", "{result}");
    assert_eq!(result["warmup"].as_array().map(Vec::len), Some(2));
    assert_eq!(result["samples"].as_array().map(Vec::len), Some(30));
    assert_eq!(result["summary"]["n"], 30);
    assert!(result["summary"]["p50"].as_f64().is_some_and(|p| p > 0.0));

    // The pinned image was pulled by digest for linux/arm64 and its layers recorded.
    let image = &written["engines"][0]["images"][0];
    assert_eq!(image["role"], "run");
    assert_eq!(image["pulled"], true);
    assert_eq!(image["error"], Value::Null);
    assert_eq!(image["info"]["layers"], json!(ALPINE_LAYERS));
    assert_eq!(written["config"]["workload"]["platform"], "linux/arm64");
    let s = state.lock().expect("lock");
    assert_eq!(s.pulls.len(), 1);
    assert!(
        s.pulls[0].starts_with("docker.io/library/alpine@sha256:"),
        "{:?}",
        s.pulls
    );
    // Every container carried the run's label, and none is left.
    let run_id = written["config"]["workload"]["run_id"]
        .as_str()
        .expect("run id");
    assert!(
        s.created
            .iter()
            .all(|c| c["Labels"]["dev.hafen.bench.run"] == run_id)
    );
    assert!(s.containers.is_empty());
    drop(s);

    let _ = std::fs::remove_file(&socket);
    let _ = std::fs::remove_file(&output);
}

/// Two fake engines, the read and TCP scenarios with a small file; returns the document.
fn io_run(
    name: &str,
    extra: &[&str],
    python_layers: Option<&[String]>,
) -> (Option<i32>, Value, Vec<Shared>, PathBuf) {
    let work = temp_path(&format!("{name}-work"));
    let _ = std::fs::remove_dir_all(&work);
    let output = temp_path(&format!("{name}.json"));
    let mut states = Vec::new();
    let mut engines = Vec::new();
    for engine in ["hafen", "other"] {
        let socket = temp_path(&format!("{name}-{engine}.sock"));
        let state = fake_engine(&socket);
        if engine == "other" {
            state.lock().expect("lock").python_layers = python_layers.map(<[String]>::to_vec);
        }
        states.push(state);
        engines.push(format!("{engine}=unix://{}", socket.display()));
    }
    let run = hafen()
        .args([
            "--json",
            "bench",
            "-s",
            "read-cold,read-warm,tcp-upload,tcp-download",
        ])
        .args([
            "-n",
            "3",
            "--warmup",
            "1",
            "--read-mib",
            "4",
            "--tcp-mib",
            "8",
        ])
        .args(["--engine", &engines.join(",")])
        .arg("--work-dir")
        .arg(&work)
        .arg("--output")
        .arg(&output)
        .args(extra)
        .output()
        .expect("run hafen bench");
    let doc: Value = serde_json::from_slice(&run.stdout).unwrap_or_else(|e| {
        panic!(
            "stdout is not JSON ({e}): {}",
            String::from_utf8_lossy(&run.stderr)
        )
    });
    (run.status.code(), doc, states, output)
}

#[test]
fn measures_read_and_tcp_and_compares_engines() {
    let (code, doc, states, output) = io_run("io", &[], None);
    assert_eq!(code, Some(0), "{doc}");
    let mib4 = 4u64 << 20;
    for r in doc["results"].as_array().expect("results") {
        assert_eq!(r["status"], "ok", "{r}");
        assert_eq!(r["samples"].as_array().map(Vec::len), Some(3), "{r}");
        let bytes = if r["scenario"]
            .as_str()
            .is_some_and(|s| s.starts_with("read"))
        {
            mib4
        } else {
            8 << 20
        };
        assert_eq!(r["bytes"], bytes, "{r}");
    }
    let workload = &doc["config"]["workload"];
    assert_eq!(workload["read"]["size"], mib4);
    assert_eq!(workload["read"]["mode"], 0o644);
    assert_eq!(workload["tcp_bytes"], 8u64 << 20);
    assert_eq!(workload["images"][0]["role"], "io");
    // The private work directory is gone, and so is every container.
    let work = temp_path("io-work");
    assert_eq!(std::fs::read_dir(&work).map_or(0, Iterator::count), 0);
    for s in &states {
        assert!(s.lock().expect("lock").containers.is_empty());
    }
    // Read containers mount the shared file read-only and have no network.
    let s = states[0].lock().expect("lock");
    let read = s
        .created
        .iter()
        .find(|c| c["Cmd"][4] == "read")
        .expect("a read container");
    assert_eq!(read["HostConfig"]["NetworkMode"], "none");
    assert!(
        read["HostConfig"]["Binds"][0]
            .as_str()
            .is_some_and(|b| b.ends_with("/read:/data:ro"))
    );
    drop(s);

    // hafen versus other, per metric, without a verdict on 3 samples.
    let rows = doc["comparison"]["rows"].as_array().expect("rows");
    let metrics: Vec<&str> = rows.iter().filter_map(|r| r["metric"].as_str()).collect();
    assert_eq!(
        metrics,
        [
            "read-cold p50",
            "read-warm p50",
            "tcp-upload p50",
            "tcp-download p50"
        ]
    );
    for r in rows {
        assert_eq!(r["baseline"]["engine"], "hafen");
        assert_eq!(r["other"]["engine"], "other");
        assert_eq!(r["direction"], "higher-is-better");
        assert_eq!(
            (r["baseline"]["n"].as_u64(), r["other"]["n"].as_u64()),
            (Some(3), Some(3))
        );
        assert!(
            r["baseline"]["value"].as_f64().is_some_and(|v| v > 0.0),
            "{r}"
        );
        assert_eq!(r["verdict"], "withheld");
        assert!(
            r["reasons"][0]
                .as_str()
                .is_some_and(|x| x.contains("fewer than 30 samples")),
            "{r}"
        );
    }
    assert_eq!(rows[2]["unit"], "Gbit/s");
    assert_eq!(rows[2]["target"], "≥ 40 Gbit/s");

    // The same comparison from the file, as a table.
    let out = hafen()
        .args(["bench", "versus"])
        .arg(&output)
        .output()
        .expect("run hafen");
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let table = String::from_utf8(out.stdout).expect("utf-8");
    assert!(
        table.contains("| read-cold p50 | higher | ≥ 2 GB/s |"),
        "{table}"
    );
    assert!(table.contains("| other |"), "{table}");
    assert!(table.contains("no verdict"), "{table}");
    let out = hafen()
        .args(["--json", "bench", "versus", "--baseline", "other"])
        .arg(&output)
        .output()
        .expect("run hafen");
    let v: Value = serde_json::from_slice(&out.stdout).expect("JSON");
    assert_eq!(v["baseline"], "other");
    assert_eq!(v["rows"][0]["other"]["engine"], "hafen");
    let _ = std::fs::remove_file(output);
    let _ = std::fs::remove_dir_all(work);
}

#[test]
fn engines_with_other_image_layers_are_not_measured() {
    let layers = ["sha256:0000".to_owned()];
    let (code, doc, states, output) = io_run("layers", &[], Some(&layers));
    assert_eq!(code, Some(1), "{doc}");
    for r in doc["results"].as_array().expect("results") {
        if r["engine"] == "other" {
            assert_eq!(r["status"], "failed");
            assert!(
                r["reason"]
                    .as_str()
                    .is_some_and(|x| x.contains("differ from the pinned linux/arm64 layers")),
                "{r}"
            );
        } else {
            assert_eq!(r["status"], "ok", "{r}");
        }
    }
    assert!(
        states[1].lock().expect("lock").created.is_empty(),
        "nothing runs on a mismatching engine"
    );
    let row = &doc["comparison"]["rows"][0];
    assert_eq!(row["verdict"], "withheld");
    let _ = std::fs::remove_file(output);
    let _ = std::fs::remove_dir_all(temp_path("layers-work"));
}

#[test]
fn check_sets_up_and_verifies_without_measuring() {
    let (code, doc, states, output) = io_run("check", &["--check"], None);
    assert_eq!(code, Some(0), "{doc}");
    for r in doc["results"].as_array().expect("results") {
        assert_eq!(r["status"], "skipped", "{r}");
        assert!(
            r["reason"]
                .as_str()
                .is_some_and(|x| x.starts_with("--check")),
            "{r}"
        );
        assert_eq!(r["samples"], json!([]));
    }
    for s in &states {
        let s = s.lock().expect("lock");
        // The verify container ran and the TCP server was started, then removed.
        assert!(s.created.iter().any(|c| c["Cmd"][4] == "verify"));
        assert!(s.created.iter().any(|c| c["Cmd"][4] == "serve"));
        assert!(s.containers.is_empty());
    }
    let _ = std::fs::remove_file(output);
    let _ = std::fs::remove_dir_all(temp_path("check-work"));
}

/// A stand-in for the Docker CLI: with `HAFEN_FAKE_LEAVE=1` it creates the container through
/// the API with the labels it was given and leaves it, as a broken `--rm` would.
const FAKE_DOCKER: &str = r#"#!/bin/sh
[ "$1" = "--version" ] && { echo "Docker version 0.0.0-fake"; exit 0; }
sock=${2#unix://}
labels=""
while [ $# -gt 0 ]; do
    if [ "$1" = "--label" ]; then
        labels="$labels\"${2%%=*}\":\"${2#*=}\","
        shift
    fi
    shift
done
if [ "$HAFEN_FAKE_LEAVE" = 1 ]; then
    curl -fsS --unix-socket "$sock" -X POST -H 'Content-Type: application/json' \
        -d "{\"Image\":\"x\",\"Labels\":{${labels%,}}}" http://fake/containers/create >/dev/null
fi
"#;

fn run_cli_with_fake_docker(name: &str, leave: bool) -> (Option<i32>, Value, Shared) {
    use std::os::unix::fs::PermissionsExt as _;
    let bin = temp_path(&format!("{name}-bin"));
    std::fs::create_dir_all(&bin).expect("mkdir");
    let docker = bin.join("docker");
    std::fs::write(&docker, FAKE_DOCKER).expect("write");
    std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let socket = temp_path(&format!("{name}.sock"));
    let state = fake_engine(&socket);
    // This fake ignores the server-side label filter, as some compatible APIs do.
    let mut engine = state.lock().expect("lock");
    engine
        .containers
        .insert("unrelated".to_owned(), FakeContainer::default());
    engine.containers.insert(
        "other-run".to_owned(),
        FakeContainer {
            body: json!({"Labels": {"dev.hafen.bench": "1", "dev.hafen.bench.run": "other"}}),
            ..FakeContainer::default()
        },
    );
    drop(engine);
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let run = hafen()
        .env("PATH", path)
        .env("HAFEN_FAKE_LEAVE", if leave { "1" } else { "0" })
        .args([
            "--json", "bench", "-s", "run-cli", "-n", "2", "--warmup", "0",
        ])
        .arg("--engine")
        .arg(format!("hafen=unix://{}", socket.display()))
        .arg("--output")
        .arg(temp_path(&format!("{name}.json")))
        .output()
        .expect("run hafen bench");
    let doc: Value = serde_json::from_slice(&run.stdout).expect("stdout is JSON");
    let _ = std::fs::remove_dir_all(bin);
    let _ = std::fs::remove_file(temp_path(&format!("{name}.json")));
    (run.status.code(), doc, state)
}

#[test]
fn run_cli_containers_left_behind_fail_the_scenario() {
    assert!(
        Command::new("curl").arg("--version").output().is_ok(),
        "curl is needed for this test"
    );
    let (code, doc, _) = run_cli_with_fake_docker("cli-ok", false);
    assert_eq!(code, Some(0), "{doc}");
    assert_eq!(doc["results"][0]["status"], "ok");
    assert_eq!(
        doc["config"]["workload"]["docker_cli"]["version"],
        "Docker version 0.0.0-fake"
    );

    let (code, doc, state) = run_cli_with_fake_docker("cli-leave", true);
    assert_eq!(code, Some(1), "{doc}");
    let result = &doc["results"][0];
    assert_eq!(result["status"], "failed");
    assert_eq!(
        result["reason"],
        "`docker run --rm` left 2 container(s) behind (removed now)"
    );
    let s = state.lock().expect("lock");
    assert_eq!(s.created.len(), 2);
    assert_eq!(
        s.created[0]["Labels"]["dev.hafen.bench.scenario"],
        "run-cli"
    );
    assert_eq!(s.containers.len(), 2);
    assert!(s.containers.contains_key("unrelated"));
    assert!(s.containers.contains_key("other-run"));
}

#[test]
fn missing_requested_engine_exits_with_3() {
    let socket = temp_path("missing.sock");
    let run = hafen()
        .args(["--json", "bench", "--engine"])
        .arg(format!("ghost=unix://{}", socket.display()))
        .output()
        .expect("run hafen bench");
    assert_eq!(run.status.code(), Some(3));
    let doc: Value = serde_json::from_slice(&run.stdout).expect("stdout is JSON");
    assert!(
        doc["error"]
            .as_str()
            .is_some_and(|e| e.contains("requested engine not available: ghost")),
        "{doc}"
    );
    assert_eq!(doc["engines"][0]["status"], "skipped");
}

#[test]
fn unknown_engine_is_a_usage_error() {
    let run = hafen()
        .args(["bench", "--engine", "nonsense"])
        .output()
        .expect("run hafen bench");
    assert_eq!(run.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&run.stderr).contains("unknown engine `nonsense`"));
}

/// A minimal result document with one scenario of 30 samples around `center` (spread ±3 %).
fn result_document(commit: &str, center: u64) -> String {
    let samples: Vec<u64> = (0..30)
        .map(|i| center + (i * 7 % 30) * center / 500)
        .collect();
    serde_json::json!({
        "format": "hafen-bench",
        "schema_version": 1,
        "revision": { "commit": commit, "dirty": false },
        "results": [{
            "engine": "hafen-vmm", "scenario": "vm-cold-start", "status": "ok", "reason": null,
            "unit": "ns", "warmup": [], "samples": samples, "summary": null
        }]
    })
    .to_string()
}

#[test]
fn compare_blocks_a_regression() {
    let base = temp_path("compare-base.json");
    let slower = temp_path("compare-slower.json");
    let same = temp_path("compare-same.json");
    std::fs::write(&base, result_document("aaa", 150_000_000)).expect("write base");
    std::fs::write(&slower, result_document("bbb", 165_000_000)).expect("write head");
    std::fs::write(&same, result_document("ccc", 150_000_000)).expect("write head");

    let out = hafen()
        .args(["bench", "compare", "--base"])
        .arg(&base)
        .arg("--head")
        .arg(&slower)
        .output()
        .expect("run hafen");
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let markdown = String::from_utf8(out.stdout).expect("utf-8");
    assert!(markdown.contains("❌ regression"), "{markdown}");
    assert!(
        markdown.contains("| hafen-vmm | vm-cold-start | 30 / 30 |"),
        "{markdown}"
    );

    let out = hafen()
        .args(["--json", "bench", "compare", "--base"])
        .arg(&base)
        .arg("--head")
        .arg(&same)
        .output()
        .expect("run hafen");
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let report: Value = serde_json::from_slice(&out.stdout).expect("JSON output");
    assert_eq!(report["outcome"], "pass");
    assert_eq!(report["scenarios"][0]["verdict"], "pass");

    // A larger threshold turns the regression into a warning (significant only).
    let out = hafen()
        .args([
            "--json",
            "bench",
            "compare",
            "--max-regression",
            "20",
            "--base",
        ])
        .arg(&base)
        .arg("--head")
        .arg(&slower)
        .output()
        .expect("run hafen");
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let report: Value = serde_json::from_slice(&out.stdout).expect("JSON output");
    assert_eq!(report["outcome"], "warn");

    for p in [base, slower, same] {
        let _ = std::fs::remove_file(p);
    }
}

#[test]
fn compare_rejects_invalid_input() {
    let foreign = temp_path("compare-foreign.json");
    std::fs::write(
        &foreign,
        r#"{"format":"other","schema_version":1,"results":[]}"#,
    )
    .expect("write");
    let out = hafen()
        .args(["bench", "compare", "--base"])
        .arg(&foreign)
        .arg("--head")
        .arg(temp_path("compare-missing.json"))
        .output()
        .expect("run hafen");
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let _ = std::fs::remove_file(foreign);

    let out = hafen()
        .args(["bench", "compare", "--base", "a.json"])
        .output()
        .expect("run hafen");
    assert_eq!(out.status.code(), Some(2), "{out:?}");
}

/// Opt-in: needs an installed, running engine (e.g. `HAFEN_BENCH_ENGINE=orbstack`).
#[test]
#[ignore = "needs a running Docker engine; run with --run-ignored only"]
fn measures_a_real_engine() {
    let engine = std::env::var("HAFEN_BENCH_ENGINE").unwrap_or_else(|_| "orbstack".into());
    let output = temp_path("real.json");
    let run = Command::new(env!("CARGO_BIN_EXE_hafen"))
        .args(["--json", "bench", "--iterations", "5", "--warmup", "1"])
        .args(["--engine", &engine])
        .arg("--output")
        .arg(&output)
        .output()
        .expect("run hafen bench");
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let doc: Value = serde_json::from_slice(&run.stdout).expect("stdout is JSON");
    for result in doc["results"].as_array().expect("results") {
        assert_eq!(result["status"], "ok", "{result}");
        assert_eq!(result["samples"].as_array().map(Vec::len), Some(5));
    }
    let _ = std::fs::remove_file(&output);
}

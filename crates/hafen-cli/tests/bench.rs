//! End-to-end tests of `hafen bench` with the real binary.
//!
//! The default tests use a tiny fake Docker API on a Unix socket, so they need no engine.
//! `measures_a_real_engine` runs against an installed engine and is opt-in:
//! `cargo nextest run -p hafen-cli --run-ignored only` (see `bench/methodology.md`).

#![cfg(unix)]

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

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

/// Serves just enough of the Docker Engine API for the `run-api` scenario.
fn fake_engine(socket: &Path) {
    let _ = std::fs::remove_file(socket);
    let listener = UnixListener::bind(socket).expect("bind fake engine socket");
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || serve(stream));
        }
    });
}

fn serve(stream: UnixStream) {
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
        let method = parts.next().unwrap_or_default();
        let path = parts.next().unwrap_or_default();
        let (status, body) = match (method, path) {
            ("GET", "/_ping") => ("200 OK", "OK"),
            ("GET", "/version") => (
                "200 OK",
                r#"{"Version":"0.0.0-fake","ApiVersion":"1.47","Os":"linux","Arch":"arm64"}"#,
            ),
            ("GET", "/info") => (
                "200 OK",
                r#"{"OperatingSystem":"Fake","NCPU":2,"MemTotal":1073741824}"#,
            ),
            ("GET", p) if p.starts_with("/images/") => ("200 OK", r#"{"Id":"sha256:fake"}"#),
            ("POST", "/containers/create") => ("201 Created", r#"{"Id":"c1"}"#),
            ("POST", "/containers/c1/start") => ("204 No Content", ""),
            ("POST", p) if p.starts_with("/containers/c1/wait") => {
                ("200 OK", r#"{"StatusCode":0}"#)
            }
            ("DELETE", p) if p.starts_with("/containers/c1") => ("204 No Content", ""),
            _ => ("404 Not Found", r#"{"message":"not faked"}"#),
        };
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        if writer.write_all(response.as_bytes()).is_err() {
            return;
        }
    }
}

#[test]
fn measures_a_fake_engine_and_writes_json() {
    let socket = temp_path("engine.sock");
    let output = temp_path("result.json");
    fake_engine(&socket);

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

    let _ = std::fs::remove_file(&socket);
    let _ = std::fs::remove_file(&output);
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

//! End-to-end: start the real `hafend` binary and speak the Docker Engine API to it over its
//! Unix socket, as raw HTTP/1.1 and, where a `docker` CLI is installed, with the CLI itself.

#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};

/// A running `hafend --no-vm` with private sockets; stopped (SIGTERM) by [`Daemon::stop`].
struct Daemon {
    child: Child,
    socket: PathBuf,
    docker_socket: PathBuf,
}

impl Daemon {
    async fn start(name: &str) -> Self {
        // Short paths: Unix sockets on macOS are limited to 104 bytes.
        let socket = PathBuf::from(format!("/tmp/hafend-{name}-{}.sock", std::process::id()));
        let docker_socket = socket.with_extension("docker.sock");
        let child = Command::new(env!("CARGO_BIN_EXE_hafend"))
            .arg("--no-vm")
            .arg("--socket")
            .arg(&socket)
            .arg("--docker-socket")
            .arg(&docker_socket)
            .arg("--containers-dir")
            .arg(socket.with_extension("containers"))
            .env("HAFEN_LOG", "warn")
            .kill_on_drop(true)
            .spawn()
            .expect("start hafend");
        for _ in 0..100 {
            if UnixStream::connect(&docker_socket).await.is_ok() {
                return Self {
                    child,
                    socket,
                    docker_socket,
                };
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("hafend did not open its Docker API socket within 2 s");
    }

    async fn stop(mut self) {
        let pid = self.child.id().expect("pid").to_string();
        let status = std::process::Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .expect("kill");
        assert!(status.success());
        let exit = tokio::time::timeout(Duration::from_secs(5), self.child.wait())
            .await
            .expect("hafend did not stop within 5 s")
            .expect("wait");
        assert!(exit.success(), "hafend exited with {exit}");
        assert!(!self.socket.exists(), "gRPC socket was not removed");
        assert!(
            !self.docker_socket.exists(),
            "Docker API socket was not removed"
        );
    }
}

/// A parsed HTTP/1.1 response.
#[derive(Debug)]
struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("{e}: {}", self.body))
    }
}

async fn request(socket: &Path, method: &str, path: &str) -> Reply {
    let mut stream = UnixStream::connect(socket).await.expect("connect");
    let request = format!("{method} {path} HTTP/1.1\r\nHost: docker\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.expect("write");
    let mut raw = String::new();
    stream.read_to_string(&mut raw).await.expect("read");
    let (head, body) = raw.split_once("\r\n\r\n").expect("header end");
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|line| line.split(' ').nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or_else(|| panic!("no status line: {raw}"));
    let headers = lines
        .filter_map(|line| line.split_once(": "))
        .map(|(n, v)| (n.to_owned(), v.to_owned()))
        .collect();
    Reply {
        status,
        headers,
        body: body.to_owned(),
    }
}

#[tokio::test]
async fn serves_ping_version_info_and_negotiates() {
    let daemon = Daemon::start("dapi").await;
    let socket = &daemon.docker_socket;

    for method in ["GET", "HEAD"] {
        let ping = request(socket, method, "/_ping").await;
        assert_eq!(ping.status, 200, "{method}: {ping:?}");
        assert_eq!(ping.header("Api-Version"), Some("1.51"), "{ping:?}");
        assert_eq!(ping.header("Ostype"), Some("linux"), "{ping:?}");
        assert_eq!(
            ping.header("Docker-Experimental"),
            Some("false"),
            "{ping:?}"
        );
        let expected = if method == "GET" { "OK" } else { "" };
        assert_eq!(ping.body, expected);
    }

    // What a client does after negotiating: the version prefix on every path.
    let version = request(socket, "GET", "/v1.47/version").await;
    assert_eq!(version.status, 200, "{version:?}");
    assert_eq!(version.header("Content-Type"), Some("application/json"));
    let version = version.json();
    assert_eq!(version["Version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(version["ApiVersion"], "1.51");
    assert_eq!(version["MinAPIVersion"], "1.44");
    assert_eq!(version["Os"], "linux");
    assert_eq!(version["Arch"], "arm64");
    assert_eq!(version["Components"][0]["Name"], "Engine");

    let too_new = request(socket, "GET", "/v1.99/version").await;
    assert_eq!(too_new.status, 400, "{too_new:?}");
    assert_eq!(
        too_new.json()["message"],
        "client version 1.99 is too new. Maximum supported API version is 1.51"
    );
    let too_old = request(socket, "GET", "/v1.20/_ping").await;
    assert_eq!(too_old.status, 400, "{too_old:?}");

    // Without a VM the counts are zero and the warning says why nothing can run.
    let info = request(socket, "GET", "/v1.51/info").await;
    assert_eq!(info.status, 200, "{info:?}");
    let info = info.json();
    assert_eq!(info["OSType"], "linux");
    assert_eq!(info["Architecture"], "aarch64");
    assert_eq!(info["Containers"], 0);
    assert_eq!(info["Images"], 0);
    assert_eq!(info["NCPU"], 0);
    assert_eq!(info["ServerVersion"], env!("CARGO_PKG_VERSION"));
    let warnings = info["Warnings"].to_string();
    assert!(warnings.contains("VM is disabled"), "{warnings}");

    let containers = request(socket, "GET", "/v1.51/containers/json?all=1").await;
    assert_eq!(containers.status, 200, "{containers:?}");
    assert_eq!(containers.json(), serde_json::json!([]));

    // Images live in containerd in the guest; without a VM there is no store to list.
    let images = request(socket, "GET", "/v1.51/images/json").await;
    assert_eq!(images.status, 500, "{images:?}");
    assert!(
        images.json()["message"]
            .as_str()
            .is_some_and(|m| m.contains("Hafen VM")),
        "{images:?}"
    );

    // Networks are daemon state: listed without a VM.
    let networks = request(socket, "GET", "/v1.51/networks").await;
    assert_eq!(networks.status, 200, "{networks:?}");
    let names: Vec<String> = networks
        .json()
        .as_array()
        .expect("list")
        .iter()
        .map(|n| n["Name"].as_str().expect("name").to_owned())
        .collect();
    assert_eq!(names, ["bridge", "host", "none"]);

    let missing = request(socket, "GET", "/v1.51/swarm").await;
    assert_eq!(missing.status, 404, "{missing:?}");
    assert_eq!(
        missing.json(),
        serde_json::json!({"message": "page not found"})
    );

    daemon.stop().await;
}

/// A `docker` CLI to test with: `$HAFEN_TEST_DOCKER`, `docker` on the `PATH`, or the one that
/// ships with `OrbStack`.
fn docker_cli() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("HAFEN_TEST_DOCKER") {
        return Some(PathBuf::from(path));
    }
    let on_path = std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|dir| dir.join("docker"))
            .find(|candidate| candidate.is_file())
    });
    let orbstack = std::env::home_dir()
        .map(|home| home.join(".orbstack/bin/docker"))
        .filter(|p| p.is_file());
    on_path.or(orbstack)
}

/// The real Docker CLI negotiates with `hafend` and prints `docker version` and `docker info`.
/// Skipped where no CLI is installed (CI).
#[tokio::test]
async fn docker_cli_works_against_hafend() {
    let Some(docker) = docker_cli() else {
        eprintln!("skipped: no docker CLI found (set HAFEN_TEST_DOCKER)");
        return;
    };
    let daemon = Daemon::start("dcli").await;
    // A private config directory: no contexts, plugins or credentials of the user are used.
    let config = std::env::temp_dir().join(format!("hafen-docker-config-{}", std::process::id()));
    std::fs::create_dir_all(&config).expect("create docker config dir");
    let run = |args: &'static [&'static str]| {
        let mut command = Command::new(&docker);
        command
            .args(args)
            .env(
                "DOCKER_HOST",
                format!("unix://{}", daemon.docker_socket.display()),
            )
            .env("DOCKER_CONFIG", &config)
            .env_remove("DOCKER_CONTEXT")
            .env_remove("DOCKER_API_VERSION");
        command
    };

    let version = run(&["version", "--format", "{{json .}}"])
        .output()
        .await
        .expect("run docker version");
    let stdout = String::from_utf8_lossy(&version.stdout);
    let stderr = String::from_utf8_lossy(&version.stderr);
    assert!(
        version.status.success(),
        "docker version failed: {stdout}{stderr}"
    );
    let version: serde_json::Value = serde_json::from_str(&stdout).expect("JSON");
    // The client negotiated down to Hafen's newest version.
    assert_eq!(version["Client"]["ApiVersion"], "1.51", "{version}");
    assert_eq!(version["Server"]["Version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(version["Server"]["ApiVersion"], "1.51");

    let info = run(&["info", "--format", "{{json .}}"])
        .output()
        .await
        .expect("run docker info");
    let stdout = String::from_utf8_lossy(&info.stdout);
    let stderr = String::from_utf8_lossy(&info.stderr);
    assert!(
        info.status.success(),
        "docker info failed: {stdout}{stderr}"
    );
    let info: serde_json::Value = serde_json::from_str(&stdout).expect("JSON");
    assert_eq!(info["OperatingSystem"], "Hafen", "{info}");
    assert_eq!(info["OSType"], "linux");

    // The human-readable forms, too (they format more fields).
    for args in [&["version"][..], &["info"][..]] {
        let output = run(args).output().await.expect("run docker");
        assert!(
            output.status.success(),
            "docker {args:?} failed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // Container commands reach the container endpoints (no VM here: nothing to list or find).
    let ps = run(&["ps", "-a", "--format", "{{.ID}}"])
        .output()
        .await
        .expect("run docker ps");
    assert!(
        ps.status.success(),
        "docker ps failed: {}",
        String::from_utf8_lossy(&ps.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&ps.stdout), "");
    let inspect = run(&["container", "inspect", "nope"])
        .output()
        .await
        .expect("run docker inspect");
    assert!(!inspect.status.success());
    let stderr = String::from_utf8_lossy(&inspect.stderr);
    assert!(stderr.contains("No such container: nope"), "{stderr}");

    daemon.stop().await;
    let _ = std::fs::remove_dir_all(config);
}

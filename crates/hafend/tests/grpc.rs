//! End-to-end: start the real `hafend` binary and query it over the Unix socket.

#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

use std::path::{Path, PathBuf};
use std::time::Duration;

use hafen_client::Client;
use hafen_client::v1::{
    ContainerLogChunk, ContainerLogsRequest, GetInfoRequest, ListContainersRequest,
    RestartContainerRequest, StartContainerRequest, StopContainerRequest, SubscribeEventsRequest,
    VmState,
};
use hafen_core::state::{ContainerRow, Store};
use tokio::process::{Child, Command};

mod support;

fn socket_path(name: &str) -> PathBuf {
    // Short path: Unix sockets on macOS are limited to 104 bytes.
    PathBuf::from(format!("/tmp/hafend-{name}-{}.sock", std::process::id()))
}

async fn connect(daemon: &mut Child, socket: &Path) -> Client {
    support::connect(daemon, socket, || Client::connect(socket)).await
}

fn hafend(socket: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hafend"));
    command
        .arg("--socket")
        .arg(socket)
        // Next to the gRPC socket, so parallel tests do not share the default.
        .arg("--docker-socket")
        .arg(socket.with_extension("docker.sock"))
        .arg("--containers-dir")
        .arg(socket.with_extension("containers"))
        // A private state database, never the user's.
        .arg("--state")
        .arg(state_dir(socket).join("hafen.db"))
        .env("HAFEN_LOG", "warn")
        .kill_on_drop(true);
    command
}

/// The private state directory of the daemon on `socket`.
fn state_dir(socket: &Path) -> PathBuf {
    socket.with_extension("state")
}

/// Stops the daemon on `socket` (SIGTERM) and removes its state.
async fn terminate(mut daemon: Child, socket: &Path) {
    let pid = daemon.id().expect("pid").to_string();
    let status = std::process::Command::new("kill")
        .args(["-TERM", &pid])
        .status()
        .expect("kill");
    assert!(status.success());
    let exit = tokio::time::timeout(Duration::from_secs(5), daemon.wait())
        .await
        .expect("hafend did not stop within 5 s")
        .expect("wait");
    assert!(exit.success(), "hafend exited with {exit}");
    let _ = std::fs::remove_dir_all(state_dir(socket));
}

#[tokio::test]
#[should_panic(expected = "exited before opening")]
async fn startup_reports_an_early_exit_instead_of_waiting_for_a_socket() {
    let socket = socket_path("early-exit");
    let mut child = hafend(&socket)
        .arg("--help")
        .stdout(std::process::Stdio::null())
        .spawn()
        .expect("start hafend");
    connect(&mut child, &socket).await;
}

#[tokio::test]
async fn serves_get_info_and_cleans_up() {
    let socket = socket_path("api");
    let mut daemon = hafend(&socket)
        .arg("--no-vm")
        .spawn()
        .expect("start hafend");
    let client = connect(&mut daemon, &socket).await;

    let info = client
        .system()
        .get_info(GetInfoRequest {})
        .await
        .expect("GetInfo")
        .into_inner();
    assert_eq!(info.version, env!("CARGO_PKG_VERSION"));
    assert!(!info.vm_running);
    assert_eq!(info.vm_state(), VmState::Disabled);
    assert_eq!(info.vm_error, "");
    // Without a VM, containerd is not asked.
    assert_eq!(info.containerd_version, "");
    assert_eq!(info.containerd_error, "");

    // SIGTERM → clean shutdown, both sockets are removed.
    let docker_socket = socket.with_extension("docker.sock");
    assert_eq!(Path::new(&info.docker_socket), docker_socket);
    assert!(docker_socket.exists(), "Docker API socket was not created");
    terminate(daemon, &socket).await;
    assert!(!socket.exists(), "socket was not removed");
    assert!(!docker_socket.exists(), "Docker API socket was not removed");
}

#[tokio::test]
async fn refuses_a_regular_file_at_the_docker_socket_and_releases_grpc() {
    let socket = socket_path("occupied");
    let docker = socket.with_extension("docker.sock");
    std::fs::write(&docker, "keep").unwrap();
    let output = tokio::time::timeout(
        Duration::from_secs(5),
        hafend(&socket).arg("--no-vm").output(),
    )
    .await
    .expect("hafend should refuse the occupied path")
    .expect("start hafend");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("not a Unix socket"));
    assert!(!socket.exists());
    assert_eq!(std::fs::read_to_string(&docker).unwrap(), "keep");
    std::fs::remove_file(docker).unwrap();
    std::fs::remove_dir_all(state_dir(&socket)).unwrap();
}

/// The desktop stays connected while the user stops the engine from a terminal.
#[tokio::test]
async fn shutdown_with_an_open_event_stream() {
    let socket = socket_path("live-events");
    let mut daemon = hafend(&socket)
        .arg("--no-vm")
        .spawn()
        .expect("start hafend");
    let client = connect(&mut daemon, &socket).await;
    let mut stream = client
        .events()
        .subscribe(SubscribeEventsRequest::default())
        .await
        .expect("Subscribe")
        .into_inner();

    terminate(daemon, &socket).await;
    assert!(!socket.exists());
    assert!(!socket.with_extension("docker.sock").exists());
    assert!(
        stream
            .message()
            .await
            .expect("clean end of stream")
            .is_none()
    );
}

/// `EventService.Subscribe` streams until `until_unix_nano` and checks its window.
#[tokio::test]
async fn streams_events_until_the_window_ends() {
    let socket = socket_path("events");
    let mut daemon = hafend(&socket)
        .arg("--no-vm")
        .spawn()
        .expect("start hafend");
    let client = connect(&mut daemon, &socket).await;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("after the epoch");
    let now = i64::try_from(now.as_nanos()).expect("fits");

    let mut stream = client
        .events()
        .subscribe(SubscribeEventsRequest {
            since_unix_nano: now - 60_000_000_000,
            until_unix_nano: now + 300_000_000,
            filters: Vec::new(),
        })
        .await
        .expect("Subscribe")
        .into_inner();
    // Nothing happened, so the stream ends empty once `until` has passed.
    let first = tokio::time::timeout(Duration::from_secs(5), stream.message())
        .await
        .expect("the stream ends at until")
        .expect("no error");
    assert!(first.is_none(), "unexpected event {first:?}");

    let error = client
        .events()
        .subscribe(SubscribeEventsRequest {
            since_unix_nano: now,
            until_unix_nano: now - 1,
            filters: Vec::new(),
        })
        .await
        .expect_err("since after until");
    assert_eq!(error.code(), tonic::Code::InvalidArgument);
    terminate(daemon, &socket).await;
}

/// The environment `pid` runs with, as `ps` reports it (macOS: `-E`).
fn environment_of(pid: u32) -> String {
    let output = std::process::Command::new("ps")
        .args(["-E", "-ww", "-o", "command=", "-p", &pid.to_string()])
        .output()
        .expect("ps");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// `hafend` restarts itself with the space-efficient allocator (see `bench/memory.md`), keeping
/// its process ID, and leaves an explicit choice alone.
#[tokio::test]
async fn runs_with_the_space_efficient_allocator() {
    for (name, preset, expected) in [
        ("malloc", None, "MallocSpaceEfficient=1"),
        ("malloc-off", Some("0"), "MallocSpaceEfficient=0"),
    ] {
        let socket = socket_path(name);
        let mut command = hafend(&socket);
        command.arg("--no-vm").env_remove("MallocSpaceEfficient");
        if let Some(value) = preset {
            command.env("MallocSpaceEfficient", value);
        }
        let mut daemon = command.spawn().expect("start hafend");
        let _client = connect(&mut daemon, &socket).await;
        let environment = environment_of(daemon.id().expect("pid"));
        assert!(
            environment.contains(expected),
            "expected {expected} in: {environment}"
        );
        terminate(daemon, &socket).await;
    }
}

/// Starts `hafend` with `vm_args`, waits until the API reports the VM as failed and checks that
/// the error names `missing` (or missing virtualization).
async fn expect_vm_failure(name: &str, vm_args: &[&std::ffi::OsStr], missing: &str) {
    let socket = socket_path(name);
    let console =
        std::env::temp_dir().join(format!("hafend-console-{name}-{}.log", std::process::id()));
    let mac_file = console.with_extension("mac");
    let mut daemon = hafend(&socket)
        .args(vm_args)
        .arg("--console-log")
        .arg(&console)
        // Not the user's `~/.hafen/vm/mac-address`.
        .arg("--mac-file")
        .arg(&mac_file)
        // Never the user's data disk.
        .arg("--no-data-disk")
        .spawn()
        .expect("start hafend");
    let client = connect(&mut daemon, &socket).await;

    let mut info = None;
    for _ in 0..100 {
        let current = client
            .system()
            .get_info(GetInfoRequest {})
            .await
            .expect("GetInfo")
            .into_inner();
        if current.vm_state() == VmState::Failed {
            info = Some(current);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let info = info.expect("VM state did not become failed within 2 s");
    assert!(!info.vm_running);
    // Hosts without nested virtualization (e.g. GitHub's macOS runners, which are VMs themselves)
    // fail before the paths are checked; both errors are a VM that cannot boot.
    assert!(
        info.vm_error.contains(missing)
            || info.vm_error.contains("virtualization is not available"),
        "error names {missing} or missing virtualization: {}",
        info.vm_error
    );

    terminate(daemon, &socket).await;
    let _ = std::fs::remove_file(console);
    let _ = std::fs::remove_file(mac_file);
}

/// A VM that cannot boot does not stop the daemon: the API reports why.
#[tokio::test]
async fn reports_a_vm_that_cannot_boot() {
    let args = ["--kernel", "/nonexistent/hafen/Image"].map(std::ffi::OsStr::new);
    expect_vm_failure("novm", &args, "/nonexistent/hafen/Image").await;
}

/// Checking requested VM resources must also leave `GetInfo` available on hosts without VMs.
#[tokio::test]
async fn reports_a_boot_failure_with_explicit_vm_resources() {
    let args = [
        "--kernel",
        "/nonexistent/hafen/Image",
        "--cpus",
        "2",
        "--memory-mib",
        "1024",
    ]
    .map(std::ffi::OsStr::new);
    expect_vm_failure("sized", &args, "/nonexistent/hafen/Image").await;
}

/// The default boot needs the root file system image; a missing one is reported, too.
#[tokio::test]
async fn reports_a_missing_rootfs() {
    // Any existing file passes the kernel check, which comes first.
    let kernel = std::ffi::OsStr::new(env!("CARGO_BIN_EXE_hafend"));
    let args = [
        std::ffi::OsStr::new("--kernel"),
        kernel,
        std::ffi::OsStr::new("--rootfs"),
        std::ffi::OsStr::new("/nonexistent/hafen/rootfs.erofs"),
    ];
    expect_vm_failure("norootfs", &args, "disk /nonexistent/hafen/rootfs.erofs").await;
}

/// A container row as `hafen-api-docker` stores it (`containers::store`).
fn stored_container(id: char, name: &str, created_secs: i64, status: &str) -> ContainerRow {
    let started = (status != "created").then_some(1_765_000_000_000_000_000_i64);
    let finished = (status == "exited").then_some(1_765_000_060_000_000_000_i64);
    ContainerRow {
        id: id.to_string().repeat(64),
        name: format!("/{name}"),
        created_nanos: created_secs * 1_000_000_000,
        config: serde_json::json!({
            "Command": {"path": "nginx", "args": []},
            "Config": {
                "Image": "nginx:alpine",
                "Cmd": ["nginx"],
                "ExposedPorts": {"80/tcp": {}},
            },
            "HostConfig": {
                "NetworkMode": "bridge",
                "PortBindings": {"80/tcp": [{"HostPort": "8080"}]},
            },
            "ImageId": "sha256:0a1b",
        })
        .to_string(),
        state: serde_json::json!({
            "Status": status,
            "Pid": if status == "running" { 42 } else { 0 },
            "ExitCode": if status == "exited" { 3 } else { 0 },
            "StartedAt": started,
            "FinishedAt": finished,
        })
        .to_string(),
    }
}

/// `ContainerService.List` serves the stored containers without a VM, as `docker ps` does.
#[tokio::test]
async fn lists_stored_containers_without_a_vm() {
    let socket = socket_path("list");
    let _ = std::fs::remove_dir_all(state_dir(&socket));
    {
        let store = Store::open(&state_dir(&socket).join("hafen.db")).expect("state database");
        for row in [
            stored_container('a', "web", 1_764_000_000, "running"),
            stored_container('b', "job", 1_764_000_100, "exited"),
            stored_container('c', "fresh", 1_764_000_200, "created"),
        ] {
            store.put_container(&row).expect("seed");
        }
    }
    let mut daemon = hafend(&socket)
        .arg("--no-vm")
        .spawn()
        .expect("start hafend");
    let client = connect(&mut daemon, &socket).await;

    let running = client
        .containers()
        .list(ListContainersRequest { all: false })
        .await
        .expect("List")
        .into_inner();
    assert!(running.containers.is_empty(), "{running:?}");

    let all = client
        .containers()
        .list(ListContainersRequest { all: true })
        .await
        .expect("List all")
        .into_inner()
        .containers;
    let rows: Vec<(&str, &str, &str)> = all
        .iter()
        .map(|c| (c.name.as_str(), c.image.as_str(), c.state.as_str()))
        .collect();
    // Newest first; the task of `web` was lost with the daemon.
    assert_eq!(
        rows,
        [
            ("fresh", "nginx:alpine", "created"),
            ("job", "nginx:alpine", "exited"),
            ("web", "nginx:alpine", "exited"),
        ]
    );
    assert_eq!(all[0].id, "c".repeat(64));
    assert_eq!(all[0].status, "Created");
    assert!(
        all[1].status.starts_with("Exited (3) "),
        "{}",
        all[1].status
    );
    assert!(
        all[2].status.starts_with("Exited (255) "),
        "{}",
        all[2].status
    );
    assert!(
        all.iter().all(|c| c.ports.is_empty()),
        "not running: no ports"
    );

    terminate(daemon, &socket).await;
}

/// Collects a log stream until it ends, as (stderr, text).
async fn collect_logs(
    client: &Client,
    id: &str,
    tail: u32,
    follow: bool,
) -> Result<Vec<(bool, String)>, tonic::Status> {
    let mut stream = client
        .containers()
        .logs(ContainerLogsRequest {
            id: id.to_owned(),
            tail,
            follow,
        })
        .await?
        .into_inner();
    let mut chunks = Vec::new();
    while let Some(ContainerLogChunk { data, stderr }) =
        tokio::time::timeout(Duration::from_secs(5), stream.message())
            .await
            .expect("the stream goes on or ends")?
    {
        chunks.push((stderr, String::from_utf8(data).expect("UTF-8")));
    }
    Ok(chunks)
}

/// The actions and the log stream over gRPC on stored containers, without a VM: the log is on
/// the Mac, already-stopped is success, and every error has its code.
#[tokio::test]
async fn controls_and_logs_stored_containers_without_a_vm() {
    let socket = socket_path("ctl");
    let _ = std::fs::remove_dir_all(state_dir(&socket));
    let log = state_dir(&socket).join("job-json.log");
    {
        let store = Store::open(&state_dir(&socket).join("hafen.db")).expect("state database");
        let mut job = stored_container('d', "job", 1_764_000_000, "exited");
        let mut config: serde_json::Value = serde_json::from_str(&job.config).expect("config");
        config["LogPath"] = serde_json::json!(log);
        job.config = config.to_string();
        store.put_container(&job).expect("seed");
        // No log path: the `none` driver.
        store
            .put_container(&stored_container('e', "quiet", 1_764_000_100, "exited"))
            .expect("seed");
    }
    let line = |stream: &str, text: &str| {
        format!(
            "{}\n",
            serde_json::json!({"log": text, "stream": stream, "time": "2026-12-15T09:30:00Z"})
        )
    };
    std::fs::write(
        &log,
        [
            line("stdout", "one\n"),
            line("stderr", "two\n"),
            line("stdout", "three"),
        ]
        .concat(),
    )
    .expect("write the log");
    let mut daemon = hafend(&socket)
        .arg("--no-vm")
        .spawn()
        .expect("start hafend");
    let client = connect(&mut daemon, &socket).await;

    // The whole log in order, raw; an exited container is not followed.
    let all = collect_logs(&client, "job", 0, true).await.expect("Logs");
    assert_eq!(
        all,
        [
            (false, "one\n".to_owned()),
            (true, "two\n".to_owned()),
            (false, "three".to_owned()),
        ]
    );
    let tail = collect_logs(&client, &"d".repeat(12), 2, false)
        .await
        .expect("Logs by ID prefix");
    assert_eq!(
        tail,
        [(true, "two\n".to_owned()), (false, "three".to_owned())]
    );

    let code =
        |result: Result<Vec<(bool, String)>, tonic::Status>| result.expect_err("fails").code();
    assert_eq!(
        code(collect_logs(&client, "nope", 0, false).await),
        tonic::Code::NotFound
    );
    assert_eq!(
        code(collect_logs(&client, "", 0, false).await),
        tonic::Code::InvalidArgument
    );
    assert_eq!(
        code(collect_logs(&client, "quiet", 0, false).await),
        tonic::Code::Unimplemented
    );

    check_actions_without_a_vm(&client).await;

    terminate(daemon, &socket).await;
}

/// Start, Stop and Restart without a VM on the stored container `job` (exited) and unknown ones.
async fn check_actions_without_a_vm(client: &Client) {
    // Stopping a container that does not run succeeds, as `docker stop` does.
    client
        .containers()
        .stop(StopContainerRequest {
            id: "job".to_owned(),
        })
        .await
        .expect("Stop of an exited container");
    let mut containers = client.containers();
    for result in [
        containers
            .start(StartContainerRequest {
                id: "nope".to_owned(),
            })
            .await
            .map(|_| ()),
        containers
            .stop(StopContainerRequest {
                id: "nope".to_owned(),
            })
            .await
            .map(|_| ()),
        containers
            .restart(RestartContainerRequest {
                id: "nope".to_owned(),
            })
            .await
            .map(|_| ()),
    ] {
        let status = result.expect_err("unknown container");
        assert_eq!(status.code(), tonic::Code::NotFound, "{status:?}");
        assert_eq!(status.message(), "No such container: nope");
    }
    let empty = containers
        .start(StartContainerRequest { id: String::new() })
        .await
        .expect_err("empty id");
    assert_eq!(empty.code(), tonic::Code::InvalidArgument);
    // Without a VM a start reaches the runtime and fails there; the container stays exited.
    let start = containers
        .start(StartContainerRequest {
            id: "job".to_owned(),
        })
        .await
        .expect_err("no VM");
    assert_eq!(start.code(), tonic::Code::Internal, "{start:?}");
    let restart = containers
        .restart(RestartContainerRequest {
            id: "job".to_owned(),
        })
        .await
        .expect_err("no VM");
    assert_eq!(restart.code(), tonic::Code::Internal, "{restart:?}");
    let listed = containers
        .list(ListContainersRequest { all: true })
        .await
        .expect("List")
        .into_inner()
        .containers;
    assert!(
        listed
            .iter()
            .any(|c| c.name == "job" && c.state == "exited"),
        "{listed:?}"
    );
}

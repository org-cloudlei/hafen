//! The container endpoints on containerd in a real VM: boots the rootfs, imports the self-test
//! image through containerd's transfer service, then runs containers through [`Api::handle`]
//! with [`ContainerdRuntime`]: create, start, inspect, list, stop (SIGTERM, then SIGKILL),
//! kill, wait, restart, rm, and checks Docker's isolation and spec defaults by exit codes (the
//! standard streams are not connected yet, #39), users resolved from the image's `/etc/passwd`
//! and `/etc/group` (read by `hafen-init`) and OOM kills.
//!
//! Opt-in: needs a kernel, the rootfs with its self-test image and the virtualization
//! entitlement, so it is `#[ignore]`d. Run it with `cargo xtask vm-test` (after
//! `cargo xtask rootfs`), which sets `HAFEN_TEST_KERNEL`, `HAFEN_TEST_ROOTFS` and
//! `HAFEN_TEST_IMAGE` and signs the test binary.

#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

use std::env;
use std::io;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use hafen_api_docker::containerd::{ContainerdRuntime, GuestFiles};
use hafen_api_docker::{Api, ApiRequest, Engine, SystemState};
use hafen_containerd::Containerd;
use hafen_containerd::services::streaming::v1::StreamInit;
use hafen_containerd::services::transfer::v1::TransferRequest;
use hafen_containerd::types::transfer::{
    Data, ImageImportStream, ImageReference, ImageStore, UnpackConfiguration, WindowUpdate,
};
use hafen_containerd::types::{Mount, Platform};
use hafen_guest_api::CONTAINERD_PORT;
use hafen_guest_api::CONTROL_PORT;
use hafen_guest_api::client::{AttemptError, ControlClient, RetryPolicy};
use hafen_guest_api::v1::{RootfsMount, ShutdownAction};
use hafen_vmm::vz::{VzHypervisor, VzVm};
use hafen_vmm::{
    BootConfig, ConsoleOutput, GuestRoot, Hypervisor, KernelCmdline, StopReason, VirtualMachine,
    VmConfig, VmState, VmmError,
};
use http_body_util::BodyExt as _;
use hyper::{Method, StatusCode};
use prost::Message as _;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

const BOOT_TIMEOUT: Duration = Duration::from_secs(30);
const CONTAINERD_TIMEOUT: Duration = Duration::from_secs(15);
const STOP_TIMEOUT: Duration = Duration::from_secs(30);
/// Name of the image in the self-test tar (`io.containerd.image.name`).
const IMAGE: &str = "hafen.test/selftest:1";

fn env_path(name: &str) -> PathBuf {
    let Some(path) = env::var_os(name) else {
        panic!("{name} is not set; run this test via `cargo xtask vm-test`")
    };
    PathBuf::from(path)
}

struct Running;

impl Engine for Running {
    fn system(&self) -> SystemState {
        SystemState {
            vm_state: "running".to_owned(),
            ..SystemState::default()
        }
    }
}

/// Reads root file system files through a control connection per request, as `hafend` does.
#[derive(Clone)]
struct Guest(Arc<VzVm>);

impl GuestFiles for Guest {
    async fn read_rootfs_files(
        &self,
        mounts: Vec<Mount>,
        paths: Vec<String>,
    ) -> Result<Vec<Option<Vec<u8>>>, String> {
        let vm = Arc::clone(&self.0);
        tokio::task::spawn_blocking(move || {
            let stream = vm
                .connect_vsock(CONTROL_PORT)
                .map_err(|error| error.to_string())?;
            let mut client = ControlClient::handshake(stream, Duration::from_secs(5))
                .map_err(|error| error.to_string())?;
            let mounts = mounts
                .into_iter()
                .map(|mount| RootfsMount {
                    r#type: mount.r#type,
                    source: mount.source,
                    options: mount.options,
                })
                .collect();
            client
                .read_rootfs_files(mounts, paths)
                .map_err(|error| error.to_string())
        })
        .await
        .map_err(|error| error.to_string())?
    }
}

type TestApi = Api<Running, ContainerdRuntime<Guest>>;

/// A containerd connection through the VM's vsock, as `hafend` dials it.
fn containerd(vm: Arc<VzVm>) -> Containerd {
    Containerd::lazy(move || {
        let vm = Arc::clone(&vm);
        async move {
            let stream = tokio::task::spawn_blocking(move || vm.connect_vsock(CONTAINERD_PORT))
                .await
                .map_err(io::Error::other)?
                .map_err(io::Error::other)?;
            let socket = std::os::unix::net::UnixStream::from(OwnedFd::from(stream));
            socket.set_nonblocking(true)?;
            tokio::net::UnixStream::from_std(socket)
        }
    })
}

fn any(type_url: &str, message: &impl prost::Message) -> prost_types::Any {
    prost_types::Any {
        type_url: type_url.to_owned(),
        value: message.encode_to_vec(),
    }
}

/// Imports an OCI image tar with containerd's transfer service and unpacks it for `overlayfs`,
/// as `ctr images import` does: the tar goes through a stream of the streaming service, sent
/// as the server's window allows.
async fn import(containerd: &Containerd, tar: Vec<u8>) {
    const STREAM: &str = "hafen-test-import";
    let (sender, receiver) = mpsc::channel(8);
    sender
        .send(any(
            "containerd.services.streaming.v1.StreamInit",
            &StreamInit {
                id: STREAM.to_owned(),
            },
        ))
        .await
        .expect("stream open");
    let mut responses = containerd
        .streaming()
        .stream(ReceiverStream::new(receiver))
        .await
        .expect("open stream")
        .into_inner();
    responses
        .message()
        .await
        .expect("stream ack")
        .expect("stream registered");
    let send = tokio::spawn(async move {
        let mut window = 0_i64;
        let mut offset = 0;
        while offset < tar.len() {
            while window <= 0 {
                let update = responses
                    .message()
                    .await
                    .expect("window update")
                    .expect("stream open");
                window += i64::from(
                    WindowUpdate::decode(update.value.as_slice())
                        .expect("a window update")
                        .update,
                );
            }
            let len = (tar.len() - offset)
                .min(32 * 1024)
                .min(usize::try_from(window).expect("positive window"));
            let data = Data {
                data: tar[offset..offset + len].to_vec(),
            };
            sender
                .send(any("containerd.types.transfer.Data", &data))
                .await
                .expect("send data");
            offset += len;
            window -= i64::try_from(len).expect("small chunk");
        }
        // Closing the sender ends the stream; the responses stay open until the import is done.
        drop(sender);
        responses
    });
    let platform = Platform {
        os: "linux".to_owned(),
        architecture: "arm64".to_owned(),
        ..Platform::default()
    };
    containerd
        .transfer()
        .transfer(TransferRequest {
            source: Some(any(
                "containerd.types.transfer.ImageImportStream",
                &ImageImportStream {
                    stream: STREAM.to_owned(),
                    media_type: String::new(),
                    force_compress: false,
                },
            )),
            destination: Some(any(
                "containerd.types.transfer.ImageStore",
                &ImageStore {
                    platforms: vec![platform.clone()],
                    // Names come from the `io.containerd.image.name` annotation.
                    extra_references: vec![ImageReference {
                        name: "hafen.test/import".to_owned(),
                        is_prefix: true,
                        allow_overwrite: true,
                        ..ImageReference::default()
                    }],
                    unpacks: vec![UnpackConfiguration {
                        platform: Some(platform),
                        snapshotter: "overlayfs".to_owned(),
                    }],
                    ..ImageStore::default()
                },
            )),
            options: None,
        })
        .await
        .expect("import the image");
    drop(send.await.expect("sender task"));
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
        serde_json::from_slice(&bytes).expect("JSON")
    };
    (status, body)
}

async fn post(api: &TestApi, target: &str) -> (StatusCode, Value) {
    call(api, ApiRequest::new(Method::POST, target)).await
}

/// Creates a container from the self-test image and returns its ID.
async fn create(api: &TestApi, name: &str, config: Value) -> String {
    let mut body = json!({"Image": IMAGE});
    body.as_object_mut()
        .expect("object")
        .extend(config.as_object().expect("object").clone());
    let (status, response) = call(
        api,
        ApiRequest::new(
            Method::POST,
            &format!("/v1.51/containers/create?name={name}"),
        )
        .json(&body),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create {name}: {response}");
    response["Id"].as_str().expect("Id").to_owned()
}

/// Runs a shell script in a new container to its end; returns the exit code.
async fn run_script(api: &TestApi, name: &str, script: &str, config: Value) -> i64 {
    let mut config = config;
    config["Cmd"] = json!(["/bin/sh", "-c", script]);
    create(api, name, config).await;
    let (status, body) = post(api, &format!("/containers/{name}/start")).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "start {name}: {body}");
    let (status, body) = post(api, &format!("/containers/{name}/wait")).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call(
        api,
        ApiRequest::new(Method::DELETE, &format!("/containers/{name}")),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "rm {name}");
    body["StatusCode"].as_i64().expect("StatusCode")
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

/// The production boot from the rootfs, with 1 GiB and the console in `console`.
fn vm_config(console: &std::path::Path) -> VmConfig {
    let mut boot = BootConfig::new(env_path("HAFEN_TEST_KERNEL"));
    boot.cmdline = KernelCmdline::guest_defaults();
    let mut config = VmConfig {
        memory_mib: 1024,
        console: ConsoleOutput::File(console.to_owned()),
        ..VmConfig::new(boot)
    };
    GuestRoot::Erofs(env_path("HAFEN_TEST_ROOTFS")).apply(&mut config);
    config
}

/// Start, inspect, list, stop (SIGTERM, then SIGKILL after `t`), restart, kill and rm.
async fn lifecycle(api: &TestApi) {
    // A long-running container: running state, PID, listed by `ps`.
    let id = create(
        api,
        "sleeper",
        json!({"Cmd": ["/bin/sh", "-c", "trap 'exit 7' TERM; sleep 60 & wait"]}),
    )
    .await;
    assert_eq!(
        post(api, "/containers/sleeper/start").await.0,
        StatusCode::NO_CONTENT
    );
    let state = inspect(api, "sleeper").await["State"].clone();
    assert_eq!(state["Status"], "running", "{state}");
    assert!(state["Pid"].as_u64().expect("Pid") > 0, "{state}");
    let (_, list) = call(api, ApiRequest::new(Method::GET, "/containers/json")).await;
    assert_eq!(list[0]["Id"], id.as_str(), "{list}");
    assert_eq!(list[0]["Image"], IMAGE);
    assert!(
        list[0]["Status"]
            .as_str()
            .expect("Status")
            .starts_with("Up ")
    );

    // `stop` sends SIGTERM; the trap exits 7.
    let stopping = Instant::now();
    assert_eq!(
        post(api, "/containers/sleeper/stop").await.0,
        StatusCode::NO_CONTENT
    );
    eprintln!("stopped in {:?}", stopping.elapsed());
    let state = inspect(api, "sleeper").await["State"].clone();
    assert_eq!(state["Status"], "exited", "{state}");
    assert_eq!(state["ExitCode"], 7, "{state}");

    // Restart runs it again; `kill` (SIGKILL) ends it with 137.
    assert_eq!(
        post(api, "/containers/sleeper/restart").await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(inspect(api, "sleeper").await["State"]["Status"], "running");
    assert_eq!(
        post(api, "/containers/sleeper/kill").await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(inspect(api, "sleeper").await["State"]["ExitCode"], 137);

    // A process that ignores SIGTERM is killed after `t` seconds.
    create(
        api,
        "stubborn",
        json!({"Cmd": ["/bin/sh", "-c", "trap '' TERM; while true; do sleep 1; done"]}),
    )
    .await;
    assert_eq!(
        post(api, "/containers/stubborn/start").await.0,
        StatusCode::NO_CONTENT
    );
    let stopping = Instant::now();
    assert_eq!(
        post(api, "/containers/stubborn/stop?t=1").await.0,
        StatusCode::NO_CONTENT
    );
    let took = stopping.elapsed();
    assert!(took >= Duration::from_secs(1), "{took:?}");
    assert_eq!(inspect(api, "stubborn").await["State"]["ExitCode"], 137);

    // `rm -f` removes a running container, `rm` a stopped one.
    assert_eq!(
        post(api, "/containers/stubborn/start").await.0,
        StatusCode::NO_CONTENT
    );
    let (status, _) = call(api, ApiRequest::new(Method::DELETE, "/containers/stubborn")).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = call(
        api,
        ApiRequest::new(Method::DELETE, "/containers/stubborn?force=1"),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = call(api, ApiRequest::new(Method::DELETE, "/containers/sleeper")).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

/// Exit codes, Docker's spec defaults and options as the process sees them, a failed start and
/// `AutoRemove`.
async fn spec_and_exit_codes(api: &TestApi) {
    // Exit codes and the spec Docker would give the process.
    assert_eq!(run_script(api, "exit3", "exit 3", json!({})).await, 3);
    let checks = [
        // Own PID namespace: the process is PID 1.
        ("pid1", r#"[ "$$" = 1 ]"#, json!({})),
        // Hostname: the short ID, also in $HOSTNAME.
        (
            "hostname",
            r#"[ "$(hostname)" = "$HOSTNAME" ] && [ ${#HOSTNAME} = 12 ]"#,
            json!({}),
        ),
        (
            "named-host",
            r#"[ "$(hostname)" = web ]"#,
            json!({"Hostname": "web"}),
        ),
        // Environment: the image's PATH, the client's variables.
        (
            "env",
            r#"[ "$PATH" = /bin ] && [ "$GREETING" = hi ]"#,
            json!({"Env": ["GREETING=hi"]}),
        ),
        // Working directory and user.
        (
            "cwd",
            r#"[ "$(pwd)" = /tmp ]"#,
            json!({"WorkingDir": "/tmp"}),
        ),
        (
            "user",
            r#"[ "$(id -u):$(id -g)" = 1000:1000 ]"#,
            json!({"User": "1000:1000"}),
        ),
        // Own network namespace with only `lo`; Docker's default capabilities (no NET_ADMIN).
        ("net", r#"[ "$(ls /sys/class/net)" = lo ]"#, json!({})),
        ("caps", r"! ip link set lo up 2>/dev/null", json!({})),
        (
            "cap-add",
            r"ip link set lo up",
            json!({"HostConfig": {"CapAdd": ["NET_ADMIN"]}}),
        ),
        // Masked and read-only paths, read-only root file system.
        (
            "masked",
            r"[ ! -s /proc/kcore ] && ! touch /proc/sys/x 2>/dev/null",
            json!({}),
        ),
        (
            "readonly",
            r"! touch /x 2>/dev/null",
            json!({"HostConfig": {"ReadonlyRootfs": true}}),
        ),
        ("writable", r"touch /x", json!({})),
        // Memory limit in the container's cgroup.
        (
            "memory",
            r#"[ "$(cat /sys/fs/cgroup/memory.max)" = 67108864 ]"#,
            json!({"HostConfig": {"Memory": 67_108_864}}),
        ),
    ];
    for (name, script, config) in checks {
        assert_eq!(
            run_script(api, name, script, config).await,
            0,
            "{name}: {script}"
        );
    }

    // A command that does not exist: 400 and exit code 127, like Docker.
    create(api, "missing", json!({"Cmd": ["/no/such/binary"]})).await;
    let (status, body) = post(api, "/containers/missing/start").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let state = inspect(api, "missing").await["State"].clone();
    assert_eq!(state["ExitCode"], 127, "{state}");
    assert_eq!(state["Status"], "created", "{state}");
    let (status, _) = call(api, ApiRequest::new(Method::DELETE, "/containers/missing")).await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    // AutoRemove: gone after it exits.
    create(
        api,
        "once",
        json!({"Cmd": ["true"], "HostConfig": {"AutoRemove": true}}),
    )
    .await;
    let removed = {
        let response = api
            .handle(ApiRequest::new(
                Method::POST,
                "/containers/once/wait?condition=removed",
            ))
            .await;
        response.into_body().collect()
    };
    assert_eq!(
        post(api, "/containers/once/start").await.0,
        StatusCode::NO_CONTENT
    );
    removed.await.expect("wait body");
    let (status, _) = call(api, ApiRequest::new(Method::GET, "/containers/once/json")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// Users and groups from the image's `/etc/passwd` and `/etc/group`, as Docker resolves them,
/// and an OOM kill in `State.OOMKilled`.
async fn users_and_oom(api: &TestApi) {
    let checks = [
        // root: its groups from /etc/group, HOME from /etc/passwd.
        (
            "root",
            r#"[ "$(id -u):$(id -g)" = 0:0 ] && [ "$(id -G)" = "0 10" ] && [ "$HOME" = /root ]"#,
            json!({}),
        ),
        (
            "named",
            r#"[ "$(id -u):$(id -g)" = 1000:1000 ] && [ "$(id -G)" = "1000 10 50" ] && [ "$HOME" = /home/app ]"#,
            json!({"User": "app"}),
        ),
        (
            "named-group",
            r#"[ "$(id -u):$(id -g)" = 1000:50 ] && [ "$(id -G)" = 50 ]"#,
            json!({"User": "app:staff"}),
        ),
        (
            "uid-with-entry",
            r#"[ "$(id -u):$(id -g)" = 65534:65534 ] && [ "$HOME" = /nonexistent ]"#,
            json!({"User": "65534"}),
        ),
        (
            "group-add",
            r#"[ "$(id -G)" = "65534 50 4242" ]"#,
            json!({"User": "nobody", "HostConfig": {"GroupAdd": ["staff", "4242"]}}),
        ),
        (
            "home-from-env",
            r#"[ "$HOME" = /data ]"#,
            json!({"User": "app", "Env": ["HOME=/data"]}),
        ),
    ];
    for (name, script, config) in checks {
        assert_eq!(
            run_script(api, name, script, config).await,
            0,
            "{name}: {script}"
        );
    }

    // An unknown user fails the start, with Docker's message.
    create(api, "stranger", json!({"User": "stranger"})).await;
    let (status, body) = post(api, "/containers/stranger/start").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(
        body["message"],
        "unable to find user stranger: no matching entries in passwd file"
    );
    let (status, _) = call(api, ApiRequest::new(Method::DELETE, "/containers/stranger")).await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    // `tail` buffers /dev/zero until the memory limit's OOM killer ends it.
    create(
        api,
        "hog",
        json!({"Cmd": ["tail", "/dev/zero"], "HostConfig": {"Memory": 16_777_216}}),
    )
    .await;
    assert_eq!(
        post(api, "/containers/hog/start").await.0,
        StatusCode::NO_CONTENT
    );
    let (_, waited) = post(api, "/containers/hog/wait").await;
    assert_eq!(waited["StatusCode"], 137, "{waited}");
    let state = inspect(api, "hog").await["State"].clone();
    assert_eq!(state["OOMKilled"], true, "{state}");
    let (status, _) = call(api, ApiRequest::new(Method::DELETE, "/containers/hog")).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    // A process that just exits was not OOM-killed.
    create(api, "calm", json!({"Cmd": ["true"]})).await;
    post(api, "/containers/calm/start").await;
    post(api, "/containers/calm/wait").await;
    assert_eq!(inspect(api, "calm").await["State"]["OOMKilled"], false);
    let (status, _) = call(api, ApiRequest::new(Method::DELETE, "/containers/calm")).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

#[tokio::test]
#[ignore = "boots a real VM: needs a kernel, the rootfs and the entitlement (cargo xtask vm-test)"]
async fn runs_docker_containers_on_containerd() {
    let console = env::temp_dir().join(format!("hafen-containerd-{}.log", std::process::id()));
    let config = vm_config(&console);
    let tar = std::fs::read(env_path("HAFEN_TEST_IMAGE")).expect("read the self-test image");
    let console_log = || std::fs::read_to_string(&console).unwrap_or_default();

    let vm = Arc::new(
        VzHypervisor::new()
            .expect("Virtualization.framework")
            .create_vm(&config)
            .expect("create VM"),
    );
    vm.start().expect("start");
    let booted = Instant::now();

    // hafen-init answers on the control port once it has started containerd.
    let control_vm = Arc::clone(&vm);
    let control = tokio::task::spawn_blocking(move || {
        let policy = RetryPolicy {
            timeout: BOOT_TIMEOUT,
            ..RetryPolicy::default()
        };
        ControlClient::connect(&policy, || match control_vm.connect_vsock(CONTROL_PORT) {
            Ok(stream) => Ok(stream),
            Err(error @ VmmError::Backend { .. }) if control_vm.state() == VmState::Running => {
                Err(AttemptError::retry(error))
            }
            Err(error) => Err(AttemptError::fatal(error)),
        })
    })
    .await
    .expect("join")
    .unwrap_or_else(|error| panic!("no control connection: {error:?}\n{}", console_log()));

    let containerd = containerd(Arc::clone(&vm));
    wait_for_containerd(&containerd, booted, &console_log).await;

    let imported = Instant::now();
    import(&containerd, tar).await;
    eprintln!("imported {IMAGE} in {:?}", imported.elapsed());

    let api = Api::new(
        hafen_core::host::Host::detect(),
        Running,
        ContainerdRuntime::new(containerd.clone(), Guest(Arc::clone(&vm))),
    );

    // An unknown image: 404 as Docker words it, so the CLI would pull.
    let (status, body) = call(
        &api,
        ApiRequest::new(Method::POST, "/containers/create").json(&json!({"Image": "nope"})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["message"], "No such image: nope:latest");

    lifecycle(&api).await;
    spec_and_exit_codes(&api).await;
    users_and_oom(&api).await;

    // Nothing left behind in containerd.
    let (_, list) = call(&api, ApiRequest::new(Method::GET, "/containers/json?all=1")).await;
    assert_eq!(list, json!([]));
    let left = containerd
        .containers()
        .list(hafen_containerd::services::containers::v1::ListContainersRequest::default())
        .await
        .expect("list containers")
        .into_inner()
        .containers;
    assert!(left.is_empty(), "containers left in containerd: {left:?}");

    // A container still running at shutdown is stopped by the guest.
    // PID 1 of a container ignores SIGTERM without a handler: trap it.
    create(
        &api,
        "left",
        json!({"Cmd": ["sh", "-c", "trap 'exit 0' TERM; while true; do sleep 0.1; done"]}),
    )
    .await;
    assert_eq!(
        post(&api, "/containers/left/start").await.0,
        StatusCode::NO_CONTENT
    );
    tokio::task::spawn_blocking(move || {
        control
            .shutdown(ShutdownAction::PowerOff, Duration::from_secs(10))
            .expect("shutdown");
    })
    .await
    .expect("join");
    let stop_vm = Arc::clone(&vm);
    let reason = tokio::task::spawn_blocking(move || stop_vm.wait_for_stop(Some(STOP_TIMEOUT)))
        .await
        .expect("join")
        .unwrap_or_else(|e| panic!("{e}\n{}", console_log()));
    assert_eq!(reason, StopReason::Guest, "{}", console_log());
    // The exit monitor saw the container end with the VM.
    let (status, waited) = post(&api, "/containers/left/wait").await;
    assert_eq!(status, StatusCode::OK, "{waited}");
    assert_eq!(inspect(&api, "left").await["State"]["Running"], false);
    let log = console_log();
    assert!(log.contains("containers stopped"), "{log}");
    let _ = std::fs::remove_file(&console);
}

/// Waits until containerd in the guest answers, at most `CONTAINERD_TIMEOUT` after boot.
async fn wait_for_containerd(
    containerd: &Containerd,
    booted: Instant,
    console_log: &impl Fn() -> String,
) {
    let version = loop {
        match containerd.version().await {
            Ok(version) => break version,
            Err(status) if booted.elapsed() < CONTAINERD_TIMEOUT => {
                eprintln!("containerd not ready: {status}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(status) => panic!("containerd does not answer: {status}\n{}", console_log()),
        }
    };
    eprintln!(
        "containerd {} after {:?}",
        version.version,
        booted.elapsed()
    );
}

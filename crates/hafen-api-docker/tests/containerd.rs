//! The container endpoints on containerd in a real VM: boots the rootfs, imports the self-test
//! image through containerd's transfer service, then runs containers through [`Api::handle`]
//! with [`ContainerdRuntime`]: create, start, inspect, list, stop (SIGTERM, then SIGKILL),
//! kill, wait, restart, rm, and checks Docker's isolation and spec defaults by exit codes, users
//! resolved from the image's `/etc/passwd` and `/etc/group` (read by `hafen-init`), OOM kills and
//! restart policies, pause and unpause on the cgroup freezer ([`pause`]). The standard streams go through the API served on a socket, as the docker
//! CLI uses them: attach (multiplexed and with a terminal, upgraded), logs after the exit, exec
//! with stdin and exit code, terminal size and detach keys. Then volumes, bind mounts of a
//! virtiofs share (`/Users`, as `hafend` shares it) and tmpfs mounts. Containers get networks
//! from the guest as in `hafend` (bridges, embedded DNS, published ports by guest DNAT; the Mac
//! reaches them at the guest's address, `hafend`'s `localhost` forwarder is not part of this
//! test). Finally `docker import` of the self-test image's root file system ([`imports`]) and
//! `docker commit` of running, paused and stopped containers ([`commits`]).
//! Tests also round-trip `docker export` through `docker import` ([`exports`]).
//!
//! Opt-in: needs a kernel, the rootfs with its self-test image and the virtualization
//! entitlement, so it is `#[ignore]`d. Run it with `cargo xtask vm-test` (after
//! `cargo xtask rootfs`), which sets `HAFEN_TEST_KERNEL`, `HAFEN_TEST_ROOTFS` and
//! `HAFEN_TEST_IMAGE` and signs the test binary.

#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

use std::env;
use std::io::{self, Read as _, Write as _};
use std::net::{IpAddr, Ipv4Addr, TcpStream};
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use hafen_api_docker::containerd::images::ContainerdImages;
use hafen_api_docker::containerd::{ContainerdRuntime, Guest, Workdir};
use hafen_api_docker::networks::driver::{
    BridgeSpec, NetworkDriver, NetworkError, SandboxPaths, SandboxSpec, Uplink,
};
use hafen_api_docker::networks::ipam::{Ipv4Net, parse_cidr};
use hafen_api_docker::networks::ports::{PortBinding, PortRequest, Protocol};
use hafen_api_docker::volumes::host::SharedDir;
use hafen_api_docker::volumes::runtime::SubpathError;
use hafen_api_docker::{Api, ApiRequest, Engine, SystemState};
use hafen_containerd::Containerd;
use hafen_containerd::services::streaming::v1::StreamInit;
use hafen_containerd::services::transfer::v1::TransferRequest;
use hafen_containerd::types::transfer::{
    Data, ImageImportStream, ImageReference, ImageStore, UnpackConfiguration, WindowUpdate,
};
use hafen_containerd::types::{Mount, Platform};
use hafen_guest_api::CONTAINERD_PORT;
use hafen_guest_api::client::{AttemptError, ClientError, ControlClient, RetryPolicy};
use hafen_guest_api::v1::{
    BridgeNetwork, Endpoint, PortMapping, PortProtocol, ReadStatsResponse, RootfsMount, Sandbox,
    Share, ShutdownAction, StatsTarget, SubpathFailureKind, SubpathMount, WorkdirState,
};
use hafen_guest_api::{
    ARCHIVE_PORT, CONTROL_PORT, EXPORT_PORT, STDIO_PORT, container_file_path, netns_path,
};
use hafen_vmm::vz::{VzHypervisor, VzVm};
use hafen_vmm::{
    BootConfig, ConsoleOutput, GuestRoot, Hypervisor, KernelCmdline, Network, SharedDirectory,
    StopReason, VirtualMachine, VmConfig, VmState, VmmError, VsockStream,
};
use http_body_util::BodyExt as _;
use hyper::{Method, StatusCode};
use prost::Message as _;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::UnixStream;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

const BOOT_TIMEOUT: Duration = Duration::from_secs(30);
const CONTAINERD_TIMEOUT: Duration = Duration::from_secs(15);
const STOP_TIMEOUT: Duration = Duration::from_secs(30);
/// The share for bind mounts, and its virtiofs tag.
const USERS: &str = "/Users";
const SHARE_TAG: &str = "hafen0";
/// Name of the image in the self-test tar (`io.containerd.image.name`).
const IMAGE: &str = "hafen.test/selftest:1";

fn env_path(name: &str) -> PathBuf {
    let Some(path) = env::var_os(name) else {
        panic!("{name} is not set; run this test via `cargo xtask vm-test`")
    };
    PathBuf::from(path)
}

/// The VM's memory (`/info`'s `MemTotal`, the limit `docker stats` reports without one).
const MEMORY_MIB: u64 = 1024;
const MEMORY_BYTES: u64 = MEMORY_MIB * 1024 * 1024;

struct Running;

impl Engine for Running {
    fn system(&self) -> SystemState {
        SystemState {
            vm_state: "running".to_owned(),
            memory_bytes: MEMORY_BYTES,
            ..SystemState::default()
        }
    }
}

/// Reads root file system files and copies up through a control connection per request, as
/// `hafend` does.
#[derive(Clone)]
struct TestGuest(Arc<VzVm>);

impl TestGuest {
    async fn control<T: Send + 'static>(
        &self,
        call: impl FnOnce(&mut ControlClient<VsockStream>) -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        let vm = Arc::clone(&self.0);
        tokio::task::spawn_blocking(move || {
            let stream = vm
                .connect_vsock(CONTROL_PORT)
                .map_err(|error| error.to_string())?;
            let mut client = ControlClient::handshake(stream, Duration::from_secs(5))
                .map_err(|error| error.to_string())?;
            client
                .set_request_timeout(Duration::from_secs(60))
                .map_err(|error| error.to_string())?;
            call(&mut client)
        })
        .await
        .map_err(|error| error.to_string())?
    }
}

fn rootfs_mounts(mounts: Vec<Mount>) -> Vec<RootfsMount> {
    mounts
        .into_iter()
        .map(|mount| RootfsMount {
            r#type: mount.r#type,
            source: mount.source,
            options: mount.options,
        })
        .collect()
}

impl Guest for TestGuest {
    async fn read_rootfs_files(
        &self,
        mounts: Vec<Mount>,
        paths: Vec<String>,
    ) -> Result<Vec<Option<Vec<u8>>>, String> {
        let mounts = rootfs_mounts(mounts);
        self.control(move |client| {
            client
                .read_rootfs_files(mounts, paths)
                .map_err(|error| error.to_string())
        })
        .await
    }

    async fn copy_up(
        &self,
        mounts: Vec<Mount>,
        path: String,
        target: String,
    ) -> Result<bool, String> {
        let mounts = rootfs_mounts(mounts);
        self.control(move |client| {
            client
                .copy_up(mounts, path, target)
                .map_err(|error| error.to_string())
        })
        .await
    }

    async fn mount_subpaths(
        &self,
        container_id: String,
        mounts: Vec<SubpathMount>,
    ) -> Result<(), SubpathError> {
        let answer = self
            .control(move |client| {
                client
                    .mount_subpaths(container_id, mounts)
                    .map_err(|error| error.to_string())
            })
            .await
            .map_err(SubpathError::Failed)?;
        match answer {
            None => Ok(()),
            Some(failure) => Err(match failure.kind() {
                SubpathFailureKind::NotAccessible => SubpathError::NotAccessible(failure.message),
                SubpathFailureKind::EscapesBase => SubpathError::EscapesBase(failure.message),
                SubpathFailureKind::Unspecified => SubpathError::Failed(failure.message),
            }),
        }
    }

    async fn unmount_subpaths(&self, container_id: String) -> Result<(), String> {
        self.control(move |client| {
            client
                .unmount_subpaths(container_id)
                .map_err(|error| error.to_string())
        })
        .await
    }

    async fn unmount_all_subpaths(&self) -> Result<(), String> {
        self.control(|client| {
            client
                .unmount_all_subpaths()
                .map_err(|error| error.to_string())
        })
        .await
    }

    async fn check_subpaths(&self) -> Result<(), String> {
        // The guest booted here is built from this tree.
        self.unmount_subpaths("hafen-subpath-probe".to_owned())
            .await
    }

    async fn make_workdir(&self, mounts: Vec<Mount>, path: String) -> Result<Workdir, String> {
        let mounts = rootfs_mounts(mounts);
        self.control(move |client| {
            client
                .make_workdir(mounts, path)
                .map(|state| match state {
                    WorkdirState::Created => Workdir::Created,
                    WorkdirState::NotADirectory => Workdir::NotADirectory,
                    WorkdirState::Exists | WorkdirState::Unspecified => Workdir::Exists,
                })
                .map_err(|error| error.to_string())
        })
        .await
    }

    async fn list_processes(
        &self,
        pids: Vec<u32>,
    ) -> Result<hafen_guest_api::v1::ListProcessesResponse, String> {
        self.control(move |client| {
            client
                .list_processes(pids)
                .map_err(|error| error.to_string())
        })
        .await
    }

    async fn read_stats(
        &self,
        targets: Vec<StatsTarget>,
    ) -> Result<Option<ReadStatsResponse>, String> {
        self.control(move |client| {
            client
                .read_stats(targets)
                .map(Some)
                .map_err(|error| error.to_string())
        })
        .await
    }

    async fn connect_stdio(&self) -> Result<tokio::net::UnixStream, String> {
        self.connect(STDIO_PORT).await
    }

    async fn connect_export(&self) -> Result<tokio::net::UnixStream, String> {
        self.connect(EXPORT_PORT).await
    }

    async fn connect_archive(&self) -> Result<tokio::net::UnixStream, String> {
        self.connect(ARCHIVE_PORT).await
    }
}

impl TestGuest {
    /// A new connection to `port` in the guest.
    async fn connect(&self, port: u32) -> Result<tokio::net::UnixStream, String> {
        let vm = Arc::clone(&self.0);
        let stream = tokio::task::spawn_blocking(move || vm.connect_vsock(port))
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        let socket = std::os::unix::net::UnixStream::from(OwnedFd::from(stream));
        socket
            .set_nonblocking(true)
            .map_err(|error| error.to_string())?;
        tokio::net::UnixStream::from_std(socket).map_err(|error| error.to_string())
    }
}

/// Container networking through control connections, as `hafend` does it, without the host
/// listeners: a published port is the guest's DNAT rule on the same port number.
#[derive(Clone)]
struct Net(Arc<VzVm>);

impl Net {
    async fn control<T: Send + 'static>(
        &self,
        call: impl FnOnce(&mut ControlClient<VsockStream>) -> Result<T, ClientError> + Send + 'static,
    ) -> Result<T, NetworkError> {
        let vm = Arc::clone(&self.0);
        tokio::task::spawn_blocking(move || {
            let stream = vm
                .connect_vsock(CONTROL_PORT)
                .map_err(|error| error.to_string())?;
            let mut client = ControlClient::handshake(stream, Duration::from_secs(10))
                .map_err(|error| error.to_string())?;
            call(&mut client).map_err(|error| error.to_string())
        })
        .await
        .map_err(|error| NetworkError(error.to_string()))?
        .map_err(NetworkError)
    }
}

impl NetworkDriver for Net {
    fn paths(&self, id: &str) -> Option<SandboxPaths> {
        Some(SandboxPaths {
            netns: netns_path(id),
            hostname: container_file_path(id, "hostname"),
            hosts: container_file_path(id, "hosts"),
            resolv_conf: container_file_path(id, "resolv.conf"),
        })
    }

    async fn uplink(&self) -> Result<Uplink, NetworkError> {
        let status = self.control(ControlClient::get_info).await?.uplink;
        Ok(status.map_or_else(Uplink::default, |status| Uplink {
            subnet: parse_cidr(&status.address)
                .ok()
                .and_then(|(address, prefix)| Ipv4Net::new(address, prefix)),
            gateway: status.gateway.parse().ok(),
            nameservers: status.nameservers,
        }))
    }

    async fn configure_networks(&self, networks: Vec<BridgeSpec>) -> Result<(), NetworkError> {
        let networks = networks
            .into_iter()
            .map(|n| BridgeNetwork {
                bridge: n.bridge,
                subnet: n.subnet.to_string(),
                gateway: n.gateway.to_string(),
                internal: n.internal,
                masquerade: n.masquerade,
                mtu: n.mtu,
            })
            .collect();
        self.control(move |c| c.configure_networks(networks)).await
    }

    async fn configure_sandbox(&self, spec: SandboxSpec) -> Result<(), NetworkError> {
        let sandbox = Sandbox {
            id: spec.id,
            host_network: spec.host_network,
            endpoints: spec
                .endpoints
                .into_iter()
                .map(|e| Endpoint {
                    bridge: e.bridge,
                    interface: e.interface,
                    mac_address: e.mac_address,
                    address: format!("{}/{}", e.address, e.prefix),
                    default_route: e.default_route,
                    network_name: e.network_name,
                    dns_names: e.dns_names,
                })
                .collect(),
            hostname: spec.hostname,
            hosts: spec.hosts,
            resolv_conf: spec.resolv_conf,
            embedded_dns: spec.embedded_dns,
            dns_upstream: spec.dns_upstream,
        };
        self.control(move |c| c.configure_sandbox(sandbox).map(drop))
            .await
    }

    async fn remove_sandbox(&self, id: &str) -> Result<(), NetworkError> {
        let id = id.to_owned();
        self.control(move |c| c.remove_sandbox(id)).await
    }

    async fn publish(
        &self,
        owner: &str,
        target: Ipv4Addr,
        ports: Vec<PortRequest>,
    ) -> Result<Vec<PortBinding>, NetworkError> {
        let mappings = ports
            .iter()
            .map(|request| PortMapping {
                protocol: match request.port.protocol {
                    Protocol::Tcp => PortProtocol::Tcp,
                    Protocol::Udp => PortProtocol::Udp,
                }
                .into(),
                published_port: request.host_ports.map_or(0, |(first, _)| u32::from(first)),
                target_address: target.to_string(),
                target_port: u32::from(request.port.number),
                owner: owner.to_owned(),
            })
            .collect();
        let applied = self.control(move |c| c.add_port_mappings(mappings)).await?;
        Ok(ports
            .iter()
            .zip(applied)
            .map(|(request, mapping)| PortBinding {
                port: request.port,
                host_ip: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                host_port: u16::try_from(mapping.published_port).unwrap_or_default(),
            })
            .collect())
    }

    async fn unpublish(&self, owner: &str) -> Result<(), NetworkError> {
        let owner = owner.to_owned();
        self.control(move |c| c.remove_port_mappings(Vec::new(), owner).map(drop))
            .await
    }
}

#[path = "containerd/commits.rs"]
mod commits;
#[path = "containerd/exports.rs"]
mod exports;
#[path = "containerd/health.rs"]
mod health;
#[path = "containerd/imports.rs"]
mod imports;
#[path = "containerd/pause.rs"]
mod pause;
#[path = "containerd/stats.rs"]
mod stats;

type TestApi = Api<Running, ContainerdRuntime<TestGuest>, ContainerdImages, Net>;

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

/// Bind mounts of Mac paths; `dir` is a fresh directory below the `/Users` share.
async fn bind_mounts(api: &TestApi) {
    // A directory below the share; not under the temporary directory, which is not shared.
    let binds = PathBuf::from(env::var_os("HOME").expect("HOME"))
        .join(".hafen")
        .join(format!("vm-test-binds-{}", std::process::id()));
    std::fs::create_dir_all(&binds).expect("create the bind directory");
    bind_mounts_in(api, &binds).await;
    std::fs::remove_dir_all(&binds).expect("remove the bind directory");
}

async fn bind_mounts_in(api: &TestApi, dir: &std::path::Path) {
    // A bind mount of a Mac directory: written in the container, visible on the Mac; `-v`
    // creates the missing directory.
    let out = dir.join("out");
    let code = run_script(
        api,
        "binder",
        "echo hello > /out/hello.txt && ! touch /ro/denied",
        json!({"HostConfig": {"Binds": [
            format!("{}:/out", out.display()),
            format!("{}:/ro:ro", dir.display()),
        ]}}),
    )
    .await;
    assert_eq!(code, 0);
    assert_eq!(
        std::fs::read_to_string(out.join("hello.txt")).expect("written in the container"),
        "hello\n"
    );
    assert!(!dir.join("denied").exists());
    // And the other way round: a file from the Mac, read in the container.
    std::fs::write(dir.join("from-mac.txt"), "mac\n").expect("write");
    let code = run_script(
        api,
        "reader",
        "test \"$(cat /in/from-mac.txt)\" = mac",
        json!({"HostConfig": {"Mounts": [{"Type": "bind", "Source": dir.display().to_string(),
                                          "Target": "/in", "ReadOnly": true}]}}),
    )
    .await;
    assert_eq!(code, 0);
}

/// Named and anonymous volumes, copy-up and tmpfs mounts.
async fn volumes(api: &TestApi) {
    let get = |target: String| call(api, ApiRequest::new(Method::GET, &target));
    let delete = |target: String| call(api, ApiRequest::new(Method::DELETE, &target));

    // A named volume outlives its container and keeps its content.
    let code = run_script(
        api,
        "writer",
        "echo 42 > /data/answer",
        json!({"HostConfig": {"Binds": ["vmtest-data:/data"]}}),
    )
    .await;
    assert_eq!(code, 0);
    let (status, volume) = get("/volumes/vmtest-data".to_owned()).await;
    assert_eq!(status, StatusCode::OK, "{volume}");
    assert_eq!(volume["Driver"], "local");
    let mountpoint = volume["Mountpoint"].as_str().expect("Mountpoint");
    assert!(
        mountpoint.starts_with("/var/lib/containerd/"),
        "{mountpoint}"
    );
    let code = run_script(
        api,
        "reader2",
        "test \"$(cat /data/answer)\" = 42",
        json!({"HostConfig": {"Binds": ["vmtest-data:/data:ro"]}}),
    )
    .await;
    assert_eq!(code, 0, "the volume kept its content");

    // In use: 409; unused: removed.
    create(
        api,
        "holder",
        json!({"Cmd": ["true"], "HostConfig": {"Binds": ["vmtest-data:/data"]}}),
    )
    .await;
    let (status, body) = delete("/volumes/vmtest-data".to_owned()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        delete("/containers/holder".to_owned()).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        delete("/volumes/vmtest-data".to_owned()).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        get("/volumes/vmtest-data".to_owned()).await.0,
        StatusCode::NOT_FOUND
    );

    // Copy-up: an empty volume over the image's /bin gets its content (busybox and its
    // symbolic links), so the shell still runs from it.
    let code = run_script(
        api,
        "copier",
        "test -L /bin/ls && test -x /bin/busybox && ls /bin >/dev/null",
        json!({"HostConfig": {"Binds": ["vmtest-bin:/bin"]}}),
    )
    .await;
    assert_eq!(code, 0, "image content copied into the volume");
    assert_eq!(
        delete("/volumes/vmtest-bin".to_owned()).await.0,
        StatusCode::NO_CONTENT
    );

    // An anonymous volume (`VOLUME`, `-v /path`) goes with `docker rm -v`.
    create(
        api,
        "anon",
        json!({"Cmd": ["true"], "Volumes": {"/scratch": {}}}),
    )
    .await;
    let name = inspect(api, "anon").await["Mounts"][0]["Name"]
        .as_str()
        .expect("anonymous volume")
        .to_owned();
    assert_eq!(get(format!("/volumes/{name}")).await.0, StatusCode::OK);
    assert_eq!(
        delete("/containers/anon?v=1".to_owned()).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        get(format!("/volumes/{name}")).await.0,
        StatusCode::NOT_FOUND
    );

    // tmpfs mounts live in memory with their size and mode.
    let code = run_script(
        api,
        "tmpfs",
        "grep ' /t tmpfs ' /proc/mounts | grep -q size=1024k \
         && ! dd if=/dev/zero of=/t/big bs=1024 count=2048 2>/dev/null \
         && grep ' /m tmpfs ' /proc/mounts | grep -q mode=700",
        json!({"HostConfig": {
            "Tmpfs": {"/t": "size=1m"},
            "Mounts": [{"Type": "tmpfs", "Target": "/m", "TmpfsOptions": {"Mode": 0o700}}],
        }}),
    )
    .await;
    assert_eq!(code, 0, "tmpfs with size and mode");

    let (_, list) = get("/volumes".to_owned()).await;
    assert_eq!(list["Volumes"], json!([]), "no volumes left");
}

/// The production boot from the rootfs, with 1 GiB and the console in `console`.
fn vm_config(console: &std::path::Path) -> VmConfig {
    let mut boot = BootConfig::new(env_path("HAFEN_TEST_KERNEL"));
    boot.cmdline = KernelCmdline::guest_defaults();
    let mut config = VmConfig {
        memory_mib: MEMORY_MIB,
        console: ConsoleOutput::File(console.to_owned()),
        // The uplink, as `hafend` gives the VM: published ports are reached at its address.
        network: Network::Nat { mac: None },
        ..VmConfig::new(boot)
    };
    GuestRoot::Erofs(env_path("HAFEN_TEST_ROOTFS")).apply(&mut config);
    // `/Users`, as `hafend` shares it by default.
    config.shares = vec![SharedDirectory {
        tag: SHARE_TAG.to_owned(),
        path: PathBuf::from(USERS),
        read_only: false,
    }];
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

    pause::pause_and_unpause(api).await;
    processes(api).await;
}

/// `GET /containers/{name}/top`, with `ps_args` unless empty.
async fn top(api: &TestApi, name: &str, args: &str) -> (StatusCode, Value) {
    let target = if args.is_empty() {
        format!("/v1.51/containers/{name}/top")
    } else {
        format!(
            "/v1.51/containers/{name}/top?ps_args={}",
            args.replace(' ', "%20")
        )
    };
    call(api, ApiRequest::new(Method::GET, &target)).await
}

/// One column of every row of a `top` response.
fn column(body: &Value, column: usize) -> Vec<String> {
    body["Processes"]
        .as_array()
        .expect("Processes")
        .iter()
        .map(|row| row[column].as_str().expect("column").to_owned())
        .collect()
}

/// `docker top`: the container's processes from containerd's PIDs and the guest's `/proc`,
/// nothing of the guest's own.
async fn processes(api: &TestApi) {
    create(
        api,
        "top",
        json!({"Cmd": ["/bin/sh", "-c", "sleep 61 & top -b -d 30 >/dev/null && true"], "User": "65534"}),
    )
    .await;
    let (status, body) = post(api, "/containers/top/start").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    // The shell forks both children right away (`&& true` keeps it from exec'ing the last);
    // give them a moment to exec.
    let mut body = Value::Null;
    for _ in 0..50 {
        let (status, listed) = top(api, "top", "").await;
        assert_eq!(status, StatusCode::OK, "{listed}");
        body = listed;
        let cmds = column(&body, 7);
        if cmds.iter().any(|c| c == "sleep 61") && cmds.iter().any(|c| c.starts_with("top -b")) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        body["Titles"],
        json!(["UID", "PID", "PPID", "C", "STIME", "TTY", "TIME", "CMD"])
    );
    let rows = body["Processes"].as_array().expect("Processes").clone();
    assert_eq!(rows.len(), 3, "{body}");
    let shell = rows
        .iter()
        .find(|row| row[7] == "/bin/sh -c sleep 61 & top -b -d 30 >/dev/null && true")
        .unwrap_or_else(|| panic!("no shell in {body}"));
    for row in &rows {
        assert_eq!(row[0], "65534", "{body}");
        assert_eq!(row[5], "?", "{body}");
        if row != shell {
            assert_eq!(row[2], shell[1], "children of the shell: {body}");
        }
    }
    // Moby's TestContainerAPITop: `aux --sort=comm`, the command in the last of 11 columns.
    let (status, body) = top(api, "top", "aux --sort=comm").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["Titles"].as_array().map(Vec::len), Some(11), "{body}");
    assert_eq!(
        column(&body, 10),
        [
            "/bin/sh -c sleep 61 & top -b -d 30 >/dev/null && true",
            "sleep 61",
            "top -b -d 30"
        ]
    );
    // TestTopMultipleArgs.
    let (status, body) = top(api, "top", "-o pid,user,comm").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["Titles"], json!(["PID", "USER", "COMMAND"]));
    assert_eq!(column(&body, 2), ["sh", "sleep", "top"]);
    exec_processes(api).await;
    top_privileged(api).await;
}

/// An exec'd process is the container's, too; nothing of the guest's own shows up.
async fn exec_processes(api: &TestApi) {
    let (status, created) = call(
        api,
        ApiRequest::new(Method::POST, "/containers/top/exec")
            .json(&json!({"Cmd": ["sleep", "62"], "User": "0"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let exec_id = created["Id"].as_str().expect("Id");
    let (status, body) = call(
        api,
        ApiRequest::new(Method::POST, &format!("/exec/{exec_id}/start"))
            .json(&json!({"Detach": true})),
    )
    .await;
    assert!(status.is_success(), "{status}: {body}");
    let mut listed = Vec::new();
    for _ in 0..50 {
        let (_, body) = top(api, "top", "-o pid,user,args").await;
        listed = column(&body, 2);
        if listed.iter().any(|c| c == "sleep 62") {
            let root = body["Processes"]
                .as_array()
                .expect("Processes")
                .iter()
                .find(|row| row[2] == "sleep 62")
                .map(|row| row[1].clone());
            assert_eq!(root, Some(json!("root")), "{body}");
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(listed.iter().any(|c| c == "sleep 62"), "{listed:?}");
    assert!(
        !listed
            .iter()
            .any(|c| c.contains("containerd") || c.contains("hafen-init") || c.contains("youki")),
        "guest processes leaked: {listed:?}"
    );
    let (status, body) = top(api, "top", "-L").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
}

/// `TestTopPrivileged`, then `top` of stopped containers.
async fn top_privileged(api: &TestApi) {
    create(
        api,
        "top-privileged",
        json!({"Cmd": ["top", "-b", "-d", "30"], "HostConfig": {"Privileged": true}}),
    )
    .await;
    let (status, body) = post(api, "/containers/top-privileged/start").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, body) = top(api, "top-privileged", "").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(column(&body, 7), ["top -b -d 30"]);

    for name in ["top", "top-privileged"] {
        let (status, body) = post(api, &format!("/containers/{name}/kill")).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        let (status, body) = top(api, name, "").await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        remove(api, name).await;
    }
}

/// The Docker CLI uses a missing image response to decide whether to pull it. A pinned
/// image is already present if its repository and target digest match a local tag.
async fn image_lookups(api: &TestApi) {
    let (status, body) = call(
        api,
        ApiRequest::new(Method::POST, "/containers/create").json(&json!({"Image": "nope"})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["message"], "No such image: nope:latest");

    let (status, image) = call(
        api,
        ApiRequest::new(Method::GET, &format!("/images/{IMAGE}/json")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{image}");
    let id = image["Id"].as_str().expect("target digest");
    let pinned = format!("hafen.test/selftest:another-tag@{id}");
    assert_eq!(
        run_script(api, "pinned", "exit 7", json!({"Image": pinned})).await,
        7
    );
    for missing in [
        format!("hafen.test/unrelated@{id}"),
        format!("{IMAGE}@sha256:{}", "0".repeat(64)),
    ] {
        let (status, body) = call(
            api,
            ApiRequest::new(Method::POST, "/containers/create").json(&json!({"Image": missing})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{missing}: {body}");
    }
}

/// Exit codes and Docker's spec defaults and options as the process sees them.
async fn spec_and_exit_codes(api: &TestApi) {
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
        // Own network namespace on the default bridge; with `none`, only `lo`. Docker's default
        // capabilities (no NET_ADMIN).
        (
            "net",
            r#"[ "$(ls /sys/class/net | tr '\n' ' ')" = "eth0 lo " ]"#,
            json!({}),
        ),
        (
            "net-none",
            r#"[ "$(ls /sys/class/net)" = lo ]"#,
            json!({"HostConfig": {"NetworkMode": "none"}}),
        ),
        // `lo` is up already, as in Docker; changing it needs NET_ADMIN.
        ("caps", r"! ip link set lo down 2>/dev/null", json!({})),
        (
            "cap-add",
            r"ip link set lo down",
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
}

/// Moby's `TestRunMountVolumeSubdir` and `TestMountIntoProc` in the guest: volume subpaths
/// resolve inside the volume (links included), never out of it, and nothing is mounted inside
/// `/proc`.
async fn volume_subpaths(api: &TestApi) {
    let delete = |target: String| call(api, ApiRequest::new(Method::DELETE, &target));
    let code = run_script(
        api,
        "subpath-setup",
        "echo foo > /volume/bar.txt && mkdir /volume/bin /volume/subdir /volume/hack \
         && echo world > /volume/subdir/hello.txt && ln -s / /volume/hack/root \
         && ln -s ../subdir /volume/hack/good && ln -s root /volume/hack/bad",
        json!({"HostConfig": {"Binds": ["vmtest-subpath:/volume"]}}),
    )
    .await;
    assert_eq!(code, 0, "fixture");
    let mount = |subpath: &str, target: &str| {
        json!({"HostConfig": {"Mounts": [{"Type": "volume", "Source": "vmtest-subpath",
            "Target": target, "VolumeOptions": {"Subpath": subpath}}]}})
    };
    for (subpath, target, script) in [
        ("subdir", "/volume", "test \"$(ls /volume)\" = hello.txt"),
        ("hack/good", "/volume", "test \"$(ls /volume)\" = hello.txt"),
        ("bar.txt", "/volume", "test \"$(cat /volume)\" = foo"),
        ("bin", "/bin", "test -x /bin/busybox"),
    ] {
        let code = run_script(api, "subpath-ok", script, mount(subpath, target)).await;
        assert_eq!(code, 0, "{subpath}");
    }
    for (subpath, status, wording) in [
        (
            "not-existing-path",
            StatusCode::NOT_FOUND,
            "cannot access path ",
        ),
        (
            "hack/root",
            StatusCode::BAD_REQUEST,
            "path concatenation escapes the base directory",
        ),
        (
            "hack/bad",
            StatusCode::BAD_REQUEST,
            "path concatenation escapes the base directory",
        ),
    ] {
        let mut config = mount(subpath, "/volume");
        config["Cmd"] = json!(["ls", "/volume"]);
        create(api, "subpath-bad", config).await;
        let (code, body) = post(api, "/containers/subpath-bad/start").await;
        assert_eq!(code, status, "{subpath}: {body}");
        assert!(body.to_string().contains(wording), "{subpath}: {body}");
        assert_eq!(
            delete("/containers/subpath-bad".to_owned()).await.0,
            StatusCode::NO_CONTENT
        );
    }

    subpath_copies(api, mount).await;

    assert_eq!(
        delete("/volumes/vmtest-subpath".to_owned()).await.0,
        StatusCode::NO_CONTENT
    );
}

/// `docker cp` resolves a subpath as the start does, out of and into the container; one that
/// leads out of the volume is refused both ways. `mount` gives a container a subpath of
/// `vmtest-subpath`.
async fn subpath_copies(api: &TestApi, mount: impl Fn(&str, &str) -> Value) {
    create(api, "subpath-cp", mount("hack/good", "/volume")).await;
    let tar = raw_body(api, "/containers/subpath-cp/archive?path=/volume/hello.txt").await;
    assert_eq!(
        imports::tar_files(&tar),
        [("hello.txt".to_owned(), &b"world\n"[..])]
    );
    let mut put = ApiRequest::new(Method::PUT, "/containers/subpath-cp/archive?path=/volume");
    put.content_type = Some("application/x-tar".to_owned());
    put.body = file_tar("copied.txt", b"in\n").into();
    let (status, body) = call(api, put).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    remove(api, "subpath-cp").await;
    let code = run_script(
        api,
        "subpath-cp-check",
        "test \"$(cat /volume/subdir/copied.txt)\" = in",
        json!({"HostConfig": {"Binds": ["vmtest-subpath:/volume"]}}),
    )
    .await;
    assert_eq!(code, 0, "docker cp wrote into the subpath");
    // One leading out of the volume is refused, neither read nor written.
    create(api, "subpath-cp-bad", mount("hack/root", "/volume")).await;
    let (status, body) = call(
        api,
        ApiRequest::new(
            Method::GET,
            "/containers/subpath-cp-bad/archive?path=/volume/etc/hostname",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body.to_string().contains("escapes the base directory"),
        "{body}"
    );
    let mut put = ApiRequest::new(
        Method::PUT,
        "/containers/subpath-cp-bad/archive?path=/volume",
    );
    put.content_type = Some("application/x-tar".to_owned());
    put.body = file_tar("escaped.txt", b"out\n").into();
    let (status, body) = call(api, put).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    remove(api, "subpath-cp-bad").await;
}

/// Nothing is mounted inside `/proc` (runc's `checkProcMount`), also when a link in the image
/// leads the target there.
async fn mounts_into_proc(api: &TestApi) {
    let delete = |target: &str| call(api, ApiRequest::new(Method::DELETE, target));
    create(
        api,
        "into-proc",
        json!({"Cmd": ["true"], "Volumes": {"/proc//sys": {}}}),
    )
    .await;
    let (status, body) = post(api, "/containers/into-proc/start").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.to_string().contains("inside /proc"), "{body}");
    assert_eq!(
        delete("/containers/into-proc?v=1").await.0,
        StatusCode::NO_CONTENT
    );

    // A link in the image that leads the target into `/proc` is caught by youki's check, which
    // resolves the target inside the root file system.
    create(
        api,
        "proc-link",
        json!({"Cmd": ["ln", "-s", "/proc", "/myproc"]}),
    )
    .await;
    assert_eq!(
        post(api, "/containers/proc-link/start").await.0,
        StatusCode::NO_CONTENT
    );
    post(api, "/containers/proc-link/wait").await;
    let mut commit = ApiRequest::new(
        Method::POST,
        "/v1.51/commit?container=proc-link&repo=hafen.test/proc-link&tag=1",
    );
    commit.content_type = Some("application/json".to_owned());
    commit.body = "null".into();
    let (status, body) = call(api, commit).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    remove(api, "proc-link").await;
    // The committed image keeps the link (the setup of the case below).
    let code = run_script(
        api,
        "proc-link-kept",
        "test \"$(readlink /myproc)\" = /proc",
        json!({"Image": "hafen.test/proc-link:1"}),
    )
    .await;
    assert_eq!(code, 0, "the image links /myproc to /proc");
    create(
        api,
        "into-proc-link",
        json!({"Image": "hafen.test/proc-link:1", "Cmd": ["true"],
               "Volumes": {"/myproc/sys": {}}}),
    )
    .await;
    let (status, body) = post(api, "/containers/into-proc-link/start").await;
    assert_ne!(status, StatusCode::NO_CONTENT, "{body}");
    assert!(
        body.to_string().contains("not a valid mount under /proc"),
        "{body}"
    );
    assert_ne!(
        inspect(api, "into-proc-link").await["State"]["Running"],
        true
    );
    assert_eq!(
        delete("/containers/into-proc-link?v=1").await.0,
        StatusCode::NO_CONTENT
    );
    let (status, body) = call(
        api,
        ApiRequest::new(Method::DELETE, "/images/hafen.test/proc-link:1"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// A tar with one regular file `name`, owned by root, for `docker cp` into a container.
fn file_tar(name: &str, content: &[u8]) -> Vec<u8> {
    let mut header = [0_u8; 512];
    let mut put = |at: usize, value: &[u8]| header[at..at + value.len()].copy_from_slice(value);
    put(0, name.as_bytes());
    put(100, b"0000644\0");
    put(108, b"0000000\0");
    put(116, b"0000000\0");
    put(124, format!("{:011o}\0", content.len()).as_bytes());
    put(136, b"00000000000\0");
    put(148, b"        ");
    put(156, b"0");
    put(257, b"ustar\0");
    put(263, b"00");
    let sum: u32 = header.iter().map(|&b| u32::from(b)).sum();
    header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    let mut tar = header.to_vec();
    tar.extend_from_slice(content);
    tar.resize(tar.len().div_ceil(512) * 512 + 1024, 0);
    tar
}

/// Failed starts return 400, Moby's exit code and the wording the CLI maps to an exit code.
async fn failed_starts(api: &TestApi) {
    for (cmd, code, wording) in [
        ("/no/such/binary", 127, "no such file or directory"),
        ("commandNotFound", 127, "executable file not found"),
        ("/etc", 126, "permission denied"),
    ] {
        create(api, "missing", json!({"Cmd": [cmd]})).await;
        let (status, body) = post(api, "/containers/missing/start").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.to_string().contains(wording), "{cmd}: {body}");
        let state = inspect(api, "missing").await["State"].clone();
        assert_eq!(state["ExitCode"], code, "{state}");
        assert_eq!(state["Status"], "created", "{state}");
        let (status, _) = call(api, ApiRequest::new(Method::DELETE, "/containers/missing")).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }
}

/// A missing working directory is created before the process starts, as Moby does: every
/// missing directory owned by root with mode 0755, also for another user and a read-only root
/// file system, and again after a restart; existing directories keep their mode.
async fn working_dirs(api: &TestApi) {
    let checks = [
        (
            "workdir-new",
            r#"[ "$(pwd)" = /new/subfolder ] && [ "$(stat -c '%a %u %g' /new)" = "755 0 0" ] && [ "$(stat -c '%a %u %g' /new/subfolder)" = "755 0 0" ]"#,
            json!({"WorkingDir": "/new/subfolder"}),
        ),
        (
            "workdir-user",
            r#"[ "$(pwd)" = /home/app ] && [ "$(id -u)" = 1000 ] && [ "$(stat -c '%u' /home/app)" = 0 ]"#,
            json!({"WorkingDir": "/home/app", "User": "app"}),
        ),
        (
            "workdir-read-only",
            r#"[ "$(pwd)" = /ro/dir ] && ! touch /ro/dir/file 2>/dev/null"#,
            json!({"WorkingDir": "/ro/dir", "HostConfig": {"ReadonlyRootfs": true}}),
        ),
        (
            "workdir-existing",
            r#"[ "$(pwd)" = /tmp ] && [ "$(stat -c %a /tmp)" = 1777 ]"#,
            json!({"WorkingDir": "/tmp"}),
        ),
        (
            "workdir-cleaned",
            r#"[ "$(pwd)" = /srv/x ]"#,
            json!({"WorkingDir": "/new/../srv/./x/"}),
        ),
    ];
    for (name, script, config) in checks {
        assert_eq!(
            run_script(api, name, script, config).await,
            0,
            "{name}: {script}"
        );
    }

    // `docker run --rm --workdir /new/subfolder … pwd`, as the Docker CLI sends it.
    create(
        api,
        "workdir-pwd",
        json!({"WorkingDir": "/new/subfolder", "Cmd": ["/bin/sh", "-c", "pwd"],
               "HostConfig": {"AutoRemove": true}}),
    )
    .await;
    assert_eq!(
        inspect(api, "workdir-pwd").await["Config"]["WorkingDir"],
        "/new/subfolder"
    );
    let removed = api
        .handle(ApiRequest::new(
            Method::POST,
            "/containers/workdir-pwd/wait?condition=removed",
        ))
        .await
        .into_body()
        .collect();
    let (status, body) = post(api, "/containers/workdir-pwd/start").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let waited: Value =
        serde_json::from_slice(&removed.await.expect("wait body").to_bytes()).expect("JSON");
    assert_eq!(waited["StatusCode"], 0, "{waited}");

    // Created again by the second start, which finds it: both runs succeed.
    create(
        api,
        "workdir-twice",
        json!({"WorkingDir": "/twice", "Cmd": ["/bin/sh", "-c", "[ \"$(pwd)\" = /twice ]"]}),
    )
    .await;
    for run in 0..2 {
        let (status, body) = post(api, "/containers/workdir-twice/start").await;
        assert_eq!(status, StatusCode::NO_CONTENT, "run {run}: {body}");
        let (_, waited) = post(api, "/containers/workdir-twice/wait").await;
        assert_eq!(waited["StatusCode"], 0, "run {run}: {waited}");
    }
    remove(api, "workdir-twice").await;

    working_dir_errors(api).await;
}

/// A file on the working directory's path fails the start with Moby's message; a relative
/// working directory fails the create.
async fn working_dir_errors(api: &TestApi) {
    for (working_dir, script) in [
        ("/etc/passwd", "true"),
        ("/bin/sh/sub", "true"),
        ("/etc/group/sub", "true"),
    ] {
        create(
            api,
            "workdir-file",
            json!({"WorkingDir": working_dir, "Cmd": ["/bin/sh", "-c", script]}),
        )
        .await;
        let (status, body) = post(api, "/containers/workdir-file/start").await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert_eq!(
            body["message"],
            format!("Cannot mkdir: {working_dir} is not a directory"),
            "{body}"
        );
        assert_eq!(
            inspect(api, "workdir-file").await["State"]["Status"],
            "created"
        );
        remove(api, "workdir-file").await;
    }

    // A relative working directory is refused at create, with Moby's message.
    let (status, body) = call(
        api,
        ApiRequest::new(
            Method::POST,
            "/v1.51/containers/create?name=workdir-relative",
        )
        .json(&json!({"Image": IMAGE, "WorkingDir": "relative/dir"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(
        body["message"],
        "the working directory 'relative/dir' is invalid, it needs to be an absolute path"
    );
}

/// `docker run --rm` removes the container after both a failed start and a normal exit.
async fn auto_remove(api: &TestApi) {
    create(
        api,
        "sparkles",
        json!({"Cmd": ["commandNotFound"], "HostConfig": {"AutoRemove": true}}),
    )
    .await;
    let (status, body) = post(api, "/containers/sparkles/start").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, _) = call(
        api,
        ApiRequest::new(Method::GET, "/containers/sparkles/json"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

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

const DENY_MKDIR: &str = r#"seccomp={"defaultAction":"SCMP_ACT_ALLOW","syscalls":[{"names":["mkdir","mkdirat"],"action":"SCMP_ACT_ERRNO"}]}"#;

/// Docker's default seccomp profile and `--security-opt`, enforced by youki: `unshare` needs
/// `CAP_SYS_ADMIN` (EPERM otherwise); `seccomp=unconfined` and `--privileged` run without a filter.
async fn security_options(api: &TestApi) {
    let checks = [
        (
            "seccomp",
            r#"[ "$(grep ^Seccomp: /proc/self/status | cut -f2)" = 2 ] && ! unshare -U true"#,
            json!({}),
        ),
        (
            "seccomp-eperm",
            r#"unshare -U true 2>&1 | grep -q "Operation not permitted""#,
            json!({}),
        ),
        (
            "unconfined",
            r#"[ "$(grep ^Seccomp: /proc/self/status | cut -f2)" = 0 ] && unshare -U true"#,
            json!({"HostConfig": {"SecurityOpt": ["seccomp=unconfined"]}}),
        ),
        (
            "privileged",
            r#"[ "$(grep ^Seccomp: /proc/self/status | cut -f2)" = 0 ]"#,
            json!({"HostConfig": {"Privileged": true}}),
        ),
        (
            "seccomp-sys-admin",
            r"unshare -U true",
            json!({"HostConfig": {"CapAdd": ["SYS_ADMIN"]}}),
        ),
        (
            "seccomp-custom",
            r"! mkdir /x 2>/dev/null && touch /y",
            json!({"HostConfig": {"SecurityOpt": [DENY_MKDIR]}}),
        ),
        (
            "no-new-privileges",
            r#"[ "$(grep ^NoNewPrivs: /proc/self/status | cut -f2)" = 1 ]"#,
            json!({"HostConfig": {"SecurityOpt": ["no-new-privileges"]}}),
        ),
    ];
    for (name, script, config) in checks {
        assert_eq!(
            run_script(api, name, script, config).await,
            0,
            "{name}: {script}"
        );
    }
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

/// A crashing container with `--restart on-failure:2` gets `RestartCount` 2 and stays exited;
/// `docker stop` keeps an `always` container down.
async fn restart_policies(api: &TestApi) {
    create(
        api,
        "crasher",
        json!({
            "Cmd": ["/bin/sh", "-c", "exit 3"],
            "HostConfig": {"RestartPolicy": {"Name": "on-failure", "MaximumRetryCount": 2}},
        }),
    )
    .await;
    let started = Instant::now();
    assert_eq!(
        post(api, "/containers/crasher/start").await.0,
        StatusCode::NO_CONTENT
    );
    let inspect_done = loop {
        let body = inspect(api, "crasher").await;
        if body["State"]["Status"] == "exited" {
            break body;
        }
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "still restarting: {body}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    eprintln!("on-failure:2 done in {:?}", started.elapsed());
    assert_eq!(inspect_done["RestartCount"], 2, "{inspect_done}");
    assert_eq!(inspect_done["State"]["ExitCode"], 3, "{inspect_done}");
    assert_eq!(inspect_done["State"]["Restarting"], false);
    // The back-off was 100 ms, then 200 ms.
    assert!(started.elapsed() >= Duration::from_millis(300));
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(inspect(api, "crasher").await["RestartCount"], 2);

    create(
        api,
        "always",
        json!({
            "Cmd": ["/bin/sh", "-c", "trap 'exit 0' TERM; sleep 60 & wait"],
            "HostConfig": {"RestartPolicy": {"Name": "always"}},
        }),
    )
    .await;
    assert_eq!(
        post(api, "/containers/always/start").await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        post(api, "/containers/always/stop").await.0,
        StatusCode::NO_CONTENT
    );
    tokio::time::sleep(Duration::from_secs(1)).await;
    let body = inspect(api, "always").await;
    assert_eq!(body["State"]["Status"], "exited", "{body}");
    assert_eq!(body["RestartCount"], 0, "{body}");

    for name in ["crasher", "always"] {
        let (status, _) = call(
            api,
            ApiRequest::new(Method::DELETE, &format!("/containers/{name}")),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "rm {name}");
    }
}

/// Nothing left behind in containerd.
async fn nothing_left(api: &TestApi, containerd: &Containerd) {
    let (_, list) = call(api, ApiRequest::new(Method::GET, "/containers/json?all=1")).await;
    assert_eq!(list, json!([]));
    let left = containerd
        .containers()
        .list(hafen_containerd::services::containers::v1::ListContainersRequest::default())
        .await
        .expect("list containers")
        .into_inner()
        .containers;
    assert!(left.is_empty(), "containers left in containerd: {left:?}");
}

#[tokio::test]
#[ignore = "boots a real VM: needs a kernel, the rootfs and the entitlement (cargo xtask vm-test)"]
#[allow(
    clippy::too_many_lines,
    reason = "one boot of the VM, then every area's checks in order"
)]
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

    let control = mount_users(control).await;

    let containerd = containerd(Arc::clone(&vm));
    wait_for_containerd(&containerd, booted, &console_log).await;

    let imported = Instant::now();
    import(&containerd, tar.clone()).await;
    eprintln!("imported {IMAGE} in {:?}", imported.elapsed());

    let containers_dir =
        env::temp_dir().join(format!("hafen-containerd-ctrs-{}", std::process::id()));
    let api = Arc::new(
        Api::with_network(
            hafen_core::host::Host::detect(),
            Running,
            ContainerdRuntime::new(containerd.clone(), TestGuest(Arc::clone(&vm))),
            Net(Arc::clone(&vm)),
        )
        .with_containers_dir(containers_dir.clone())
        .with_shares([SharedDir {
            path: PathBuf::from(USERS),
            read_only: false,
        }])
        .with_images(ContainerdImages::new(containerd.clone(), Vec::new())),
    );
    let server = Served::start(Arc::clone(&api));

    image_lookups(&api).await;
    lifecycle(&api).await;
    spec_and_exit_codes(&api).await;
    failed_starts(&api).await;
    working_dirs(&api).await;
    auto_remove(&api).await;
    security_options(&api).await;
    exec_security_options(&api, &server.socket).await;
    users_and_oom(&api).await;
    stats::stats(&api).await;
    standard_streams(&api, &server.socket).await;
    restart_policies(&api).await;
    health::healthchecks(&api).await;
    bind_mounts(&api).await;
    volumes(&api).await;
    volume_subpaths(&api).await;
    mounts_into_proc(&api).await;
    networking(&api, &Net(Arc::clone(&vm))).await;
    imports::imports(&api, &tar).await;
    commits::commits(&api, &containerd).await;
    exports::exports(&api).await;

    nothing_left(&api, &containerd).await;

    // A container still running at shutdown is stopped by the guest.
    start_trapping(&api, &server.socket, "left").await;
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
    server.stop().await;
    let _ = std::fs::remove_dir_all(&containers_dir);
}

/// Starts a container that exits on SIGTERM, once its trap is set.
async fn start_trapping(api: &TestApi, socket: &std::path::Path, name: &str) {
    // PID 1 of a container ignores SIGTERM without a handler: trap it, and shut down only once
    // the trap is set.
    create(
        api,
        name,
        json!({"Cmd": ["sh", "-c", "trap 'exit 0' TERM; echo trapped; while true; do sleep 0.1; done"]}),
    )
    .await;
    let mut attached = hijack(
        socket,
        &format!("POST /v1.51/containers/{name}/attach?stream=1&stdout=1"),
        "",
    )
    .await;
    assert_eq!(
        post(api, &format!("/containers/{name}/start")).await.0,
        StatusCode::NO_CONTENT
    );
    read_until(&mut attached, "trapped").await;
}

/// The API served on a socket, for the upgraded connections.
struct Served {
    socket: PathBuf,
    stop: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

impl Served {
    fn start(api: Arc<TestApi>) -> Self {
        // Short path: Unix sockets on macOS are limited to 104 bytes.
        let socket = PathBuf::from(format!("/tmp/hafen-ctrd-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&socket);
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind the API socket");
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(hafen_api_docker::server::serve(listener, api, async move {
            let _ = stopped.await;
        }));
        Self { socket, stop, task }
    }

    async fn stop(self) {
        let _ = self.stop.send(());
        self.task.await.expect("server");
        let _ = std::fs::remove_file(&self.socket);
    }
}

/// Sends `request` (a method and target) on a new connection to `socket` with an upgrade and
/// `body` as JSON; returns the stream after a `101 UPGRADED` head.
async fn hijack(socket: &std::path::Path, request: &str, body: &str) -> UnixStream {
    let mut stream = UnixStream::connect(socket).await.expect("connect");
    let head = format!(
        "{request} HTTP/1.1\r\nHost: docker\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(head.as_bytes()).await.expect("write");
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(stream.read_u8().await.expect("response head"));
    }
    let head = String::from_utf8(head).expect("UTF-8");
    assert!(
        head.starts_with("HTTP/1.1 101 UPGRADED\r\n"),
        "{request}: {head}"
    );
    stream
}

async fn read_to_end(stream: &mut UnixStream) -> Vec<u8> {
    let mut read = Vec::new();
    tokio::time::timeout(STOP_TIMEOUT, stream.read_to_end(&mut read))
        .await
        .unwrap_or_else(|_| panic!("the stream ends; got {:?}", String::from_utf8_lossy(&read)))
        .expect("read");
    read
}

/// Reads until `needle` came (terminal output has no frames to count).
async fn read_until(stream: &mut UnixStream, needle: &str) -> String {
    let mut read = Vec::new();
    let mut buf = [0; 4096];
    while !String::from_utf8_lossy(&read).contains(needle) {
        let n = tokio::time::timeout(STOP_TIMEOUT, stream.read(&mut buf))
            .await
            .unwrap_or_else(|_| panic!("no {needle:?} in {:?}", String::from_utf8_lossy(&read)))
            .expect("read");
        assert_ne!(
            n,
            0,
            "ended before {needle:?}: {:?}",
            String::from_utf8_lossy(&read)
        );
        read.extend_from_slice(&buf[..n]);
    }
    String::from_utf8_lossy(&read).into_owned()
}

/// The frames of a multiplexed stream as (stream, text), joined per stream.
fn streams_of(bytes: &[u8]) -> (String, String) {
    let (frames, rest) = hafen_api_docker::stdcopy::demultiplex(bytes);
    assert_eq!(rest, b"", "a partial frame");
    let (mut stdout, mut stderr) = (String::new(), String::new());
    for (stream, data) in frames {
        let text = String::from_utf8(data).expect("UTF-8");
        match stream {
            1 => stdout.push_str(&text),
            2 => stderr.push_str(&text),
            other => panic!("stream {other}"),
        }
    }
    (stdout, stderr)
}

async fn raw_body(api: &TestApi, target: &str) -> Vec<u8> {
    let response = api.handle(ApiRequest::new(Method::GET, target)).await;
    assert_eq!(response.status(), StatusCode::OK, "{target}");
    response
        .into_body()
        .collect()
        .await
        .expect("infallible")
        .to_bytes()
        .to_vec()
}

async fn remove(api: &TestApi, name: &str) {
    let (status, body) = call(
        api,
        ApiRequest::new(Method::DELETE, &format!("/containers/{name}?force=1")),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "rm {name}: {body}");
}

/// `docker run`, `logs`, `exec`, `run -it` and detaching, through the socket at `socket`.
async fn standard_streams(api: &TestApi, socket: &std::path::Path) {
    run_and_logs(api, socket).await;
    execs(api, socket).await;
    terminals(api, socket).await;
}

/// `docker run` without a terminal and `docker logs` after it.
async fn run_and_logs(api: &TestApi, socket: &std::path::Path) {
    // `docker run`: attach first, then start; output on both streams and the exit code.
    create(
        api,
        "output",
        json!({"Cmd": ["sh", "-c", "echo out; echo err >&2; exit 3"]}),
    )
    .await;
    let mut attached = hijack(
        socket,
        "POST /v1.51/containers/output/attach?stream=1&stdout=1&stderr=1",
        "",
    )
    .await;
    assert_eq!(
        post(api, "/containers/output/start").await.0,
        StatusCode::NO_CONTENT
    );
    let output = read_to_end(&mut attached).await;
    assert_eq!(
        streams_of(&output),
        ("out\n".to_owned(), "err\n".to_owned())
    );
    let (_, waited) = post(api, "/containers/output/wait").await;
    assert_eq!(waited["StatusCode"], 3);

    // `docker logs` after the exit: the same, from the json-file log on the host.
    let logs = raw_body(api, "/containers/output/logs?stdout=1&stderr=1").await;
    assert_eq!(streams_of(&logs), ("out\n".to_owned(), "err\n".to_owned()));
    // Moby takes the tail before filtering by stream, and the two streams reach the log in
    // either order, so the tail has to cover both lines for `stderr=1` to be deterministic.
    let only_err = raw_body(api, "/containers/output/logs?stderr=1&tail=2").await;
    assert_eq!(streams_of(&only_err), (String::new(), "err\n".to_owned()));
    remove(api, "output").await;
}

/// `docker exec -i`, and an exec that cannot start.
async fn execs(api: &TestApi, socket: &std::path::Path) {
    // `docker exec -i`: stdin until EOF, the container's environment, the exit code.
    create(
        api,
        "execs",
        json!({"Cmd": ["sleep", "60"], "Env": ["FROM_IMAGE_RUN=yes"]}),
    )
    .await;
    assert_eq!(
        post(api, "/containers/execs/start").await.0,
        StatusCode::NO_CONTENT
    );
    let (status, created) = call(
        api,
        ApiRequest::new(Method::POST, "/containers/execs/exec").json(&json!({
            "Cmd": ["sh", "-c", "echo $FROM_IMAGE_RUN $EXTRA $(id -u); cat; exit 5"],
            "Env": ["EXTRA=more"],
            "User": "65534",
            "AttachStdin": true, "AttachStdout": true, "AttachStderr": true,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let exec_id = created["Id"].as_str().expect("Id");
    let mut exec = hijack(
        socket,
        &format!("POST /v1.51/exec/{exec_id}/start"),
        r#"{"Detach":false,"Tty":false}"#,
    )
    .await;
    exec.write_all(b"from stdin\n").await.expect("write");
    exec.shutdown().await.expect("half-close");
    let output = read_to_end(&mut exec).await;
    assert_eq!(
        streams_of(&output),
        ("yes more 65534\nfrom stdin\n".to_owned(), String::new())
    );
    let (status, inspected) = call(
        api,
        ApiRequest::new(Method::GET, &format!("/exec/{exec_id}/json")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(inspected["ExitCode"], 5, "{inspected}");
    assert_eq!(inspected["Running"], false);

    signals(api, socket).await;

    // A command that does not exist: 127, as Docker reports it.
    let (_, created) = call(
        api,
        ApiRequest::new(Method::POST, "/containers/execs/exec")
            .json(&json!({"Cmd": ["no-such-command"], "AttachStdout": true})),
    )
    .await;
    let exec_id = created["Id"].as_str().expect("Id");
    let mut exec = hijack(socket, &format!("POST /v1.51/exec/{exec_id}/start"), "{}").await;
    let output = read_to_end(&mut exec).await;
    assert!(!output.is_empty(), "an error message");
    let (_, inspected) = call(
        api,
        ApiRequest::new(Method::GET, &format!("/exec/{exec_id}/json")),
    )
    .await;
    assert_eq!(inspected["ExitCode"], 127, "{inspected}");
    remove(api, "execs").await;
}

/// Run a command in an existing container over the same hijacked socket as `docker exec`.
async fn exec_output(
    api: &TestApi,
    socket: &std::path::Path,
    name: &str,
    cmd: &Value,
) -> (String, String) {
    let (status, created) = call(
        api,
        ApiRequest::new(Method::POST, &format!("/containers/{name}/exec")).json(&json!({
            "Cmd": cmd, "AttachStdout": true, "AttachStderr": true,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let exec_id = created["Id"].as_str().expect("Id");
    let mut exec = hijack(socket, &format!("POST /v1.51/exec/{exec_id}/start"), "{}").await;
    streams_of(&read_to_end(&mut exec).await)
}

/// The runtime builds a new process spec for exec. Check both the filter mode and the
/// effect of an explicit profile, including when the container is privileged (#119).
async fn exec_security_options(api: &TestApi, socket: &std::path::Path) {
    let cmd = json!([
        "sh",
        "-c",
        r"
        awk '/^Seccomp:/ {print $2}' /proc/self/status
        if mkdir /from-exec 2>/dev/null; then echo allowed; else echo denied; fi
    "
    ]);
    for (host, expected) in [
        (json!({}), "2\nallowed\n"),
        (
            json!({"SecurityOpt": ["seccomp=unconfined"]}),
            "0\nallowed\n",
        ),
        (json!({"SecurityOpt": [DENY_MKDIR]}), "2\ndenied\n"),
        (
            json!({"Privileged": true, "SecurityOpt": [DENY_MKDIR]}),
            "2\ndenied\n",
        ),
    ] {
        create(
            api,
            "exec-filter",
            json!({"Cmd": ["sleep", "60"], "HostConfig": host}),
        )
        .await;
        let (status, body) = post(api, "/containers/exec-filter/start").await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        let output = exec_output(api, socket, "exec-filter", &cmd).await;
        remove(api, "exec-filter").await;
        assert_eq!(output, (expected.to_owned(), String::new()), "{host}");
    }
}

/// Signals in a container and in an exec process of the running container `execs` (#36): none
/// blocked or ignored, as with Docker. hafen-init's mask used to reach both, and youki left
/// `SIGPIPE` ignored, so `yes | head` spun forever. Here the writer must die of `SIGPIPE`
/// (128 + 13); `timeout` bounds a regression.
async fn signals(api: &TestApi, socket: &std::path::Path) {
    const SIGNALS: &str = r#"/^Sig(Blk|Ign):/ { printf "%s ", $2 }"#;
    const PIPE: &str = "( ( yes X; echo $? >&3 ) | head -c 150000 >/dev/null ) 3>&1";
    let script = format!(
        r#"[ "$(awk '{SIGNALS}' /proc/self/status)" = "0000000000000000 0000000000000000 " ] &&
        [ "$(timeout 30 sh -c '{PIPE}')" = 141 ]"#
    );
    assert_eq!(
        run_script(api, "signals", &script, json!({})).await,
        0,
        "signals of a container"
    );
    for (cmd, expected) in [
        (
            json!(["awk", SIGNALS, "/proc/self/status"]),
            "0000000000000000 0000000000000000 ",
        ),
        (json!(["timeout", "30", "sh", "-c", PIPE]), "141\n"),
    ] {
        assert_eq!(
            exec_output(api, socket, "execs", &cmd).await,
            (expected.to_owned(), String::new()),
            "exec {cmd}"
        );
    }
}

/// `docker run -it`, `docker attach` and the detach keys.
async fn terminals(api: &TestApi, socket: &std::path::Path) {
    // `docker run -it`: a terminal of the client's size, input echoed, raw output.
    create(
        api,
        "terminal",
        json!({
            "Cmd": ["sh", "-c", "[ -t 0 ] && [ -t 1 ] && echo is-a-tty; stty size; read line; echo got:$line; exit 4"],
            "Tty": true, "OpenStdin": true, "StdinOnce": true, "AttachStdin": true,
            "HostConfig": {"ConsoleSize": [33, 101]},
        }),
    )
    .await;
    let mut terminal = hijack(
        socket,
        "POST /v1.51/containers/terminal/attach?stream=1&stdin=1&stdout=1&stderr=1",
        "",
    )
    .await;
    assert_eq!(
        post(api, "/containers/terminal/start").await.0,
        StatusCode::NO_CONTENT
    );
    let seen = read_until(&mut terminal, "33 101").await;
    assert!(seen.contains("is-a-tty\r\n"), "{seen:?}");
    terminal.write_all(b"typed\r").await.expect("write");
    let rest = String::from_utf8_lossy(&read_to_end(&mut terminal).await).into_owned();
    assert!(rest.contains("got:typed"), "{rest:?}");
    let (_, waited) = post(api, "/containers/terminal/wait").await;
    assert_eq!(waited["StatusCode"], 4);
    remove(api, "terminal").await;

    // Detach keys (ctrl-p,ctrl-q) leave the container running; a resize reaches it.
    create(
        api,
        "detach",
        json!({
            "Cmd": ["sh", "-c", "while read line; do stty size; done"],
            "Tty": true, "OpenStdin": true, "AttachStdin": true,
        }),
    )
    .await;
    assert_eq!(
        post(api, "/containers/detach/start").await.0,
        StatusCode::NO_CONTENT
    );
    let (status, _) = post(api, "/containers/detach/resize?h=50&w=150").await;
    assert_eq!(status, StatusCode::OK);
    let mut terminal = hijack(
        socket,
        "POST /v1.51/containers/detach/attach?stream=1&stdin=1&stdout=1",
        "",
    )
    .await;
    terminal.write_all(b"\r").await.expect("write");
    read_until(&mut terminal, "50 150").await;
    terminal.write_all(b"\x10\x11").await.expect("detach keys");
    read_to_end(&mut terminal).await;
    assert_eq!(inspect(api, "detach").await["State"]["Running"], true);
    remove(api, "detach").await;
}

/// Mounts the `/Users` share in the guest, as `hafend` does after boot.
async fn mount_users(mut control: ControlClient<VsockStream>) -> ControlClient<VsockStream> {
    tokio::task::spawn_blocking(move || {
        control
            .mount_shares(vec![Share {
                tag: SHARE_TAG.to_owned(),
                mount_point: USERS.to_owned(),
                read_only: false,
                transport: 0,
                read_ahead_kb: 0,
                backing_tag: String::new(),
            }])
            .expect("mount /Users");
        control
    })
    .await
    .expect("join")
}

/// `GET /` over HTTP/1.0 from the Mac; the whole reply.
async fn http_get(address: Ipv4Addr, port: u16) -> String {
    tokio::task::spawn_blocking(move || {
        let mut stream =
            TcpStream::connect_timeout(&(address, port).into(), Duration::from_secs(5))
                .expect("connect to the published port");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("timeout");
        stream
            .write_all(b"GET / HTTP/1.0\r\n\r\n")
            .expect("request");
        let mut reply = String::new();
        stream.read_to_string(&mut reply).expect("reply");
        reply
    })
    .await
    .expect("join")
}

/// User networks with names and aliases, isolation from the default bridge, the files Docker
/// writes, and published ports reached from the Mac at the guest's address.
async fn networking(api: &TestApi, net: &Net) {
    let (status, body) = call(
        api,
        ApiRequest::new(Method::POST, "/networks/create").json(&json!({"Name": "testnet"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    create(
        api,
        "web",
        json!({
            "Cmd": ["/bin/sh", "-c",
                "mkdir -p /www && echo hello-hafen > /www/index.html && exec httpd -f -p 80 -h /www"],
            "ExposedPorts": {"80/tcp": {}},
            "HostConfig": {
                "NetworkMode": "testnet",
                "PortBindings": {
                    "80/tcp": [{"HostPort": "18080"}],
                    "5353/udp": [{"HostPort": "15353"}],
                },
            },
            "NetworkingConfig": {"EndpointsConfig": {"testnet": {"Aliases": ["www"]}}},
        }),
    )
    .await;
    let (status, body) = post(api, "/containers/web/start").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let web = inspect(api, "web").await;
    let address = web["NetworkSettings"]["Networks"]["testnet"]["IPAddress"]
        .as_str()
        .expect("address")
        .to_owned();
    assert!(address.starts_with("172.18."), "{web}");
    assert_eq!(
        web["NetworkSettings"]["Ports"]["80/tcp"][0]["HostPort"], "18080",
        "{web}"
    );

    // Names, aliases and the embedded DNS server on the user network; the files Docker writes.
    let user_network = [
        "wget -qO- http://web/ | grep -q hello-hafen",
        "wget -qO- http://www/ | grep -q hello-hafen",
        "nslookup web 127.0.0.11",
        "grep -q 'nameserver 127.0.0.11' /etc/resolv.conf",
        r#"grep -q "$(hostname)" /etc/hosts"#,
        r#"[ "$(cat /etc/hostname)" = "$(hostname)" ]"#,
        "ip route | grep -q 'default via 172.18.0.1'",
        r#"[ "$(cat /sys/class/net/eth0/mtu)" = 65535 ]"#,
    ];
    for (i, script) in user_network.iter().enumerate() {
        let config = json!({"HostConfig": {"NetworkMode": "testnet"}});
        assert_eq!(
            run_script(api, &format!("user-{i}"), script, config).await,
            0,
            "{script}"
        );
    }
    // The default bridge has no embedded DNS and cannot reach other networks.
    let default_bridge = [
        format!("! wget -T 2 -qO- http://{address}/"),
        "! grep -q 127.0.0.11 /etc/resolv.conf".to_owned(),
        "ip route | grep -q 'default via 172.17.0.1'".to_owned(),
    ];
    for (i, script) in default_bridge.iter().enumerate() {
        assert_eq!(
            run_script(api, &format!("bridge-{i}"), script, json!({})).await,
            0,
            "{script}"
        );
    }

    // From the Mac: the published TCP port at the guest's address.
    let status = net.control(ControlClient::get_info).await.expect("info");
    let guest_ip: Ipv4Addr = parse_cidr(&status.uplink.expect("uplink").address)
        .expect("address")
        .0;
    let reply = http_get(guest_ip, 18080).await;
    assert!(reply.contains("hello-hafen"), "{reply}");
    // The UDP port is a DNAT rule in the guest (busybox has no UDP server to answer it; the
    // traffic path is covered by `cargo xtask bench-net` and the forwarder's tests).
    let mappings = net
        .control(ControlClient::list_port_mappings)
        .await
        .expect("list");
    assert!(
        mappings.iter().any(|m| m.published_port == 15353
            && m.protocol == i32::from(PortProtocol::Udp)
            && m.target_address == address
            && m.target_port == 5353),
        "{mappings:?}"
    );

    // Stopping takes the ports and the address away; then the network can go.
    let (status, body) = call(api, ApiRequest::new(Method::DELETE, "/networks/testnet")).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, _) = call(
        api,
        ApiRequest::new(Method::DELETE, "/containers/web?force=1"),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let mappings = net
        .control(ControlClient::list_port_mappings)
        .await
        .expect("list");
    assert!(mappings.is_empty(), "{mappings:?}");
    let (status, body) = call(api, ApiRequest::new(Method::DELETE, "/networks/testnet")).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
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

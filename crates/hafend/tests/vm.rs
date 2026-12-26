//! End-to-end VM lifecycle: the signed `hafend` boots the guest, `hafen status` reports it, and
//! SIGTERM shuts the guest down in order before the daemon exits. Images survive a restart of
//! `hafend` on the persistent data disk, and containers run from them; containers themselves
//! survive it in `hafend`'s state database, and `docker events` reports their lifecycle.
//! `hafen.v1.ContainerService` starts, stops, restarts and streams the logs of a real container.
//!
//! Opt-in: needs a kernel, the root file system image, the data disk template, the self-test
//! OCI image, the `hafen` CLI and the virtualization entitlement, so it is `#[ignore]`d and does
//! not run in CI. Run it with `cargo xtask vm-test`, which finds or builds all of them and sets
//! `HAFEN_TEST_KERNEL`, `HAFEN_TEST_ROOTFS`, `HAFEN_TEST_DATA_DISK` (the template) and
//! `HAFEN_TEST_IMAGE`. Every test uses a data disk of its own in a scratch directory.
//! `hafend` boots the root file system, as it does by default. The test signs a copy of
//! `hafend` with `crates/hafend/entitlements.plist` itself, like `cargo xtask sign` does.

#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output};
use std::thread;
use std::time::{Duration, Instant};

/// From spawning `hafend` until `hafen status` reports a running VM.
const BOOT_TIMEOUT: Duration = Duration::from_secs(45);
/// The containerd release in the root file system, as containerd reports it (`v2.4.3`).
fn containerd_version() -> String {
    let version = include_str!("../../../guest/rootfs/rootfs.env")
        .lines()
        .find_map(|line| line.strip_prefix("CONTAINERD_VERSION="))
        .expect("CONTAINERD_VERSION in guest/rootfs/rootfs.env");
    format!("v{}", version.trim())
}
/// From a running VM until containerd answers.
const CONTAINERD_TIMEOUT: Duration = Duration::from_secs(15);
/// From a running VM until the guest has its DHCP lease.
const NETWORK_TIMEOUT: Duration = Duration::from_secs(20);
/// From SIGTERM until `hafend` has exited.
const STOP_TIMEOUT: Duration = Duration::from_secs(30);
const GIB: u64 = 1 << 30;

/// `GET path` on the Docker API socket; the JSON body of a `200` response.
fn docker_get(socket: &Path, path: &str) -> serde_json::Value {
    use std::io::{Read as _, Write as _};

    let mut stream = std::os::unix::net::UnixStream::connect(socket).expect("connect Docker API");
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: docker\r\nConnection: close\r\n\r\n"
    )
    .expect("write");
    let mut raw = String::new();
    stream.read_to_string(&mut raw).expect("read");
    let (head, body) = raw.split_once("\r\n\r\n").expect("header end");
    assert!(head.starts_with("HTTP/1.1 200 "), "GET {path}: {raw}");
    serde_json::from_str(body).unwrap_or_else(|e| panic!("GET {path}: {e}: {body}"))
}

fn env_path(name: &str) -> PathBuf {
    let Some(path) = env::var_os(name) else {
        panic!("{name} is not set; run this test via `cargo xtask vm-test`")
    };
    PathBuf::from(path)
}

/// A scratch directory for the signed binary and the logs, removed when the test passes.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        if !thread::panicking() {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

/// Copies `hafend` and signs the copy with the entitlements, leaving the build output alone.
fn signed_hafend(dir: &Path) -> PathBuf {
    let binary = dir.join("hafend");
    fs::copy(env!("CARGO_BIN_EXE_hafend"), &binary).expect("copy hafend");
    let entitlements = Path::new(env!("CARGO_MANIFEST_DIR")).join("entitlements.plist");
    let status = Command::new("codesign")
        .args([
            "--force",
            "--sign",
            "-",
            "--options",
            "runtime",
            "--entitlements",
        ])
        .arg(&entitlements)
        .arg(&binary)
        .status()
        .expect("run codesign");
    assert!(status.success(), "codesign failed");
    binary
}

/// The `hafen` CLI from the same build (`cargo xtask vm-test` builds it).
fn hafen_cli() -> PathBuf {
    let cli = env::var_os("HAFEN_TEST_CLI").map_or_else(
        || Path::new(env!("CARGO_BIN_EXE_hafend")).with_file_name("hafen"),
        PathBuf::from,
    );
    assert!(
        cli.is_file(),
        "{} is missing; build it with `cargo build -p hafen-cli` (cargo xtask vm-test does)",
        cli.display()
    );
    cli
}

fn status(cli: &Path, socket: &Path, json: bool) -> Output {
    let mut command = Command::new(cli);
    command.arg("status").env("HAFEN_SOCKET", socket);
    if json {
        command.arg("--json");
    }
    command.output().expect("run hafen status")
}

fn status_json(cli: &Path, socket: &Path) -> serde_json::Value {
    let output = status(cli, socket, true);
    serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
        panic!(
            "hafen status --json printed no JSON ({e}): {}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

fn logs(daemon_log: &Path, console: &Path) -> String {
    format!(
        "--- hafend ---\n{}\n--- console ---\n{}",
        read(daemon_log),
        read(console)
    )
}

fn wait_with_timeout(child: &mut Child, timeout: Duration) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait().expect("wait for hafend") {
            return Some(status);
        }
        thread::sleep(Duration::from_millis(50));
    }
    None
}

/// Arguments that keep `hafend` off the user's files in `~/.hafen`: a MAC address file, a
/// data disk (cloned from the template `HAFEN_TEST_DATA_DISK`), the state database and the
/// containers directory in `scratch`.
fn private_files(scratch: &Path) -> Vec<std::ffi::OsString> {
    vec![
        "--state".into(),
        scratch.join("state").join("hafen.db").into(),
        "--containers-dir".into(),
        scratch.join("containers").into(),
        "--mac-file".into(),
        scratch.join("mac-address").into(),
        "--data-disk".into(),
        scratch.join("data.img").into(),
        "--data-template".into(),
        env_path("HAFEN_TEST_DATA_DISK").into(),
    ]
}

/// The default share (/Users) was mounted, and host file events were forwarded into the guest.
fn assert_default_share(daemon_log: &str, console: &str, all: &str) {
    assert!(daemon_log.contains("shared directories mounted"), "{all}");
    assert!(daemon_log.contains("FSEvents → inotify"), "{all}");
    assert!(
        console.contains("share mounted") && console.contains("mount_point=/Users"),
        "the guest mounted /Users\n{all}"
    );
}

/// containerd in the guest answers through the vsock forward (hafen-containerd → hafen-init's
/// relay → containerd.sock); `hafen status` reports its version. containerd starts a moment
/// after hafen-init answers, so this waits a little.
fn assert_containerd_answers(cli: &Path, socket: &Path, daemon_log: &Path, console: &Path) {
    let started = Instant::now();
    let report = loop {
        let report = status_json(cli, socket);
        if report["containerd_version"].is_string() || started.elapsed() > CONTAINERD_TIMEOUT {
            break report;
        }
        thread::sleep(Duration::from_millis(100));
    };
    eprintln!("containerd answered after {:?}", started.elapsed());
    assert_eq!(
        report["containerd_version"],
        containerd_version().as_str(),
        "{report}\n{}",
        logs(daemon_log, console)
    );
    assert!(report["containerd_error"].is_null(), "{report}");
}

/// hafen-init configures the uplink (the NAT network device) by DHCP: address, default route
/// and a DNS server. DHCP finishes a moment after the VM runs, so this waits for the line.
fn assert_network_configured(daemon_log: &Path, console: &Path) {
    network_configured(daemon_log, console);
}

/// The guest's `network configured` line, once DHCP has finished; checks route and DNS.
fn network_configured(daemon_log: &Path, console: &Path) -> String {
    let started = Instant::now();
    let network = loop {
        let log = read(console);
        if let Some(line) = log
            .lines()
            .find(|line| line.contains("network configured interface=eth0 address="))
        {
            break line.to_owned();
        }
        assert!(
            started.elapsed() < NETWORK_TIMEOUT,
            "the guest network was not configured\n{}",
            logs(daemon_log, console)
        );
        thread::sleep(Duration::from_millis(100));
    };
    eprintln!(
        "network configured after {:?}: {network}",
        started.elapsed()
    );
    assert!(!network.contains("gateway=none"), "{network}");
    assert!(!network.contains("dns=none"), "{network}");
    network
}

/// The `address=` field of a `network configured` line (`192.168.64.3/24`).
fn guest_address(network: &str) -> &str {
    network
        .split_whitespace()
        .find_map(|field| field.strip_prefix("address="))
        .unwrap_or_else(|| panic!("no address in {network:?}"))
}

/// The data disk is mounted and was grown from the 1 GiB template to the default 64 GiB.
fn assert_data_disk_grown(report: &serde_json::Value) {
    assert_eq!(report["data_disk"]["state"], "mounted", "{report}");
    assert!(
        report["data_disk"]["fs_size_bytes"].as_u64() > Some(GIB),
        "grown from the 1 GiB template: {report}"
    );
}

/// The guest booted from the root file system image and hafen-init powered it off.
fn assert_guest_console(console: &str, all: &str) {
    assert!(
        console.contains("VFS: Mounted root (erofs filesystem) readonly"),
        "booted from the root file system image\n{all}"
    );
    assert!(console.contains("goodbye"), "init powered off\n{all}");
}

#[test]
#[ignore = "boots a real VM: needs a kernel, the rootfs and the entitlement (cargo xtask vm-test)"]
fn hafend_boots_the_vm_and_shuts_it_down_in_order() {
    let kernel = env_path("HAFEN_TEST_KERNEL");
    let rootfs = env_path("HAFEN_TEST_ROOTFS");
    let cli = hafen_cli();
    let scratch = Scratch(env::temp_dir().join(format!("hafend-vm-{}", std::process::id())));
    fs::create_dir_all(&scratch.0).expect("create scratch dir");
    let hafend = signed_hafend(&scratch.0);
    let console = scratch.0.join("console.log");
    let daemon_log = scratch.0.join("hafend.log");
    // Short path: Unix sockets on macOS are limited to 104 bytes.
    let socket = PathBuf::from(format!("/tmp/hafend-vm-{}.sock", std::process::id()));
    let docker_socket = socket.with_extension("docker.sock");

    // hafend logs to stdout.
    let log_file = fs::File::create(&daemon_log).expect("create daemon log");
    let mut daemon = Command::new(&hafend)
        .arg("--socket")
        .arg(&socket)
        .arg("--docker-socket")
        .arg(&docker_socket)
        .arg("--kernel")
        .arg(&kernel)
        .arg("--rootfs")
        .arg(&rootfs)
        .arg("--console-log")
        .arg(&console)
        .args(private_files(&scratch.0))
        .env("HAFEN_LOG", "info")
        .env("NO_COLOR", "1")
        .stderr(log_file.try_clone().expect("clone daemon log"))
        .stdout(log_file)
        .spawn()
        .expect("start hafend");

    // `hafen status --json` goes from not running → starting → running.
    let booted = Instant::now();
    let report = loop {
        let report = status_json(&cli, &socket);
        if report["vm_state"] == "running" {
            break report;
        }
        if report["vm_state"] == "failed" || booted.elapsed() > BOOT_TIMEOUT {
            let _ = daemon.kill();
            panic!(
                "VM did not reach running: {report}\n{}",
                logs(&daemon_log, &console)
            );
        }
        thread::sleep(Duration::from_millis(100));
    };
    eprintln!("VM running after {:?}: {report}", booted.elapsed());
    assert_eq!(report["running"], true);
    assert_eq!(report["vm_running"], true);
    assert_eq!(report["daemon_version"], env!("CARGO_PKG_VERSION"));
    assert!(report["vm_error"].is_null(), "{report}");
    assert_data_disk_grown(&report);

    assert_containerd_answers(&cli, &socket, &daemon_log, &console);
    assert_network_configured(&daemon_log, &console);

    let text = status(&cli, &socket, false);
    assert!(text.status.success(), "hafen status exits 0");
    let text = String::from_utf8_lossy(&text.stdout);
    assert!(text.contains("VM:      running"), "{text}");
    assert!(
        text.contains(&format!("containerd: {}", containerd_version())),
        "{text}"
    );

    // The Docker API reports the running guest, including the kernel it booted.
    let info = docker_get(&docker_socket, "/v1.47/info");
    assert_eq!(info["Labels"][0], "com.hafen.vm.state=running", "{info}");
    assert_eq!(info["Warnings"], serde_json::json!([]), "{info}");
    let kernel = info["KernelVersion"].as_str().unwrap_or_default();
    assert!(!kernel.is_empty(), "no guest kernel in /info: {info}");
    assert_eq!(
        docker_get(&docker_socket, "/version")["KernelVersion"],
        kernel
    );

    // SIGTERM → Shutdown over the control channel → the guest powers off → hafend exits.
    let stopping = Instant::now();
    let kill = Command::new("kill")
        .args(["-TERM", &daemon.id().to_string()])
        .status()
        .expect("kill");
    assert!(kill.success());
    let Some(exit) = wait_with_timeout(&mut daemon, STOP_TIMEOUT) else {
        let _ = daemon.kill();
        panic!(
            "hafend did not exit within {STOP_TIMEOUT:?}\n{}",
            logs(&daemon_log, &console)
        );
    };
    eprintln!("hafend exited after {:?}", stopping.elapsed());
    let all = logs(&daemon_log, &console);
    assert!(exit.success(), "hafend exited with {exit}\n{all}");

    // The VM is gone, and it went in order: the guest powered itself off, no hard stop.
    let (log, guest) = (read(&daemon_log), read(&console));
    assert!(log.contains("VM running"), "{all}");
    assert_default_share(&log, &guest, &all);
    assert!(log.contains("the guest powered off"), "{all}");
    assert!(!log.contains("stopping the VM"), "no hard stop\n{all}");
    assert!(!log.contains("unexpectedly"), "{all}");
    assert_guest_console(&guest, &all);
    assert!(!socket.exists(), "socket was removed");
    assert!(!docker_socket.exists(), "Docker API socket was removed");
    let after = status_json(&cli, &socket);
    assert_eq!(after["running"], false, "{after}");
    eprintln!("{all}");
}

/// One boot of `hafend` with the stored MAC address in `mac_file`: waits until the guest has its
/// DHCP lease, shuts the daemon down in order and returns the guest's address.
fn boot_for_address(
    hafend: &Path,
    cli: &Path,
    scratch: &Path,
    run: u32,
    mac_file: &Path,
) -> String {
    let kernel = env_path("HAFEN_TEST_KERNEL");
    let rootfs = env_path("HAFEN_TEST_ROOTFS");
    let console = scratch.join(format!("console-{run}.log"));
    let daemon_log = scratch.join(format!("hafend-{run}.log"));
    // Short path: Unix sockets on macOS are limited to 104 bytes.
    let socket = PathBuf::from(format!("/tmp/hafend-mac-{}-{run}.sock", std::process::id()));
    let docker_socket = socket.with_extension("docker.sock");
    let log_file = fs::File::create(&daemon_log).expect("create daemon log");
    let mut daemon = Command::new(hafend)
        .arg("--socket")
        .arg(&socket)
        .arg("--docker-socket")
        .arg(&docker_socket)
        .arg("--kernel")
        .arg(&kernel)
        .arg("--rootfs")
        .arg(&rootfs)
        .arg("--console-log")
        .arg(&console)
        .arg("--mac-file")
        .arg(mac_file)
        .arg("--state")
        .arg(scratch.join("state").join("hafen.db"))
        .arg("--containers-dir")
        .arg(scratch.join("containers"))
        .arg("--no-share")
        .arg("--no-data-disk")
        .env("HAFEN_LOG", "info")
        .env("NO_COLOR", "1")
        .stderr(log_file.try_clone().expect("clone daemon log"))
        .stdout(log_file)
        .spawn()
        .expect("start hafend");

    let booted = Instant::now();
    loop {
        let report = status_json(cli, &socket);
        if report["vm_state"] == "running" {
            break;
        }
        if report["vm_state"] == "failed" || booted.elapsed() > BOOT_TIMEOUT {
            let _ = daemon.kill();
            panic!(
                "VM did not reach running: {report}\n{}",
                logs(&daemon_log, &console)
            );
        }
        thread::sleep(Duration::from_millis(100));
    }
    let network = network_configured(&daemon_log, &console);
    eprintln!("boot {run}: {network}");

    let kill = Command::new("kill")
        .args(["-TERM", &daemon.id().to_string()])
        .status()
        .expect("kill");
    assert!(kill.success());
    let Some(exit) = wait_with_timeout(&mut daemon, STOP_TIMEOUT) else {
        let _ = daemon.kill();
        panic!(
            "hafend did not exit within {STOP_TIMEOUT:?}\n{}",
            logs(&daemon_log, &console)
        );
    };
    assert!(
        exit.success(),
        "hafend exited with {exit}\n{}",
        logs(&daemon_log, &console)
    );
    guest_address(&network).to_owned()
}

/// The guest keeps its address across restarts (#123): the first boot generates the MAC
/// address and stores it, the second reuses it, so VZ's DHCP server hands out the same lease.
#[test]
#[ignore = "boots a real VM: needs a kernel, the rootfs and the entitlement (cargo xtask vm-test)"]
fn the_guest_keeps_its_address_across_restarts() {
    let cli = hafen_cli();
    let scratch = Scratch(env::temp_dir().join(format!("hafend-mac-{}", std::process::id())));
    fs::create_dir_all(&scratch.0).expect("create scratch dir");
    let hafend = signed_hafend(&scratch.0);
    let mac_file = scratch.0.join("vm").join("mac-address");

    let first = boot_for_address(&hafend, &cli, &scratch.0, 1, &mac_file);
    let stored = fs::read_to_string(&mac_file).expect("the MAC address was stored");
    let log = read(&scratch.0.join("hafend-1.log"));
    assert!(log.contains("generated the guest's MAC address"), "{log}");
    assert!(
        log.contains(stored.trim()),
        "the VM used the stored address\n{log}"
    );

    let second = boot_for_address(&hafend, &cli, &scratch.0, 2, &mac_file);
    assert_eq!(
        fs::read_to_string(&mac_file).expect("still stored"),
        stored,
        "the second boot reused the file"
    );
    let log = read(&scratch.0.join("hafend-2.log"));
    assert!(!log.contains("generated the guest's MAC address"), "{log}");
    assert!(
        log.contains(stored.trim()),
        "the VM used the stored address\n{log}"
    );
    assert_eq!(first, second, "the guest got a different address");
}

/// A request on the Docker API socket: `(status code, body)`; a chunked body is decoded.
fn docker_request(
    socket: &Path,
    method: &str,
    path: &str,
    body: Option<(&str, &[u8])>,
) -> (u16, Vec<u8>) {
    use std::io::{Read as _, Write as _};

    let mut stream = std::os::unix::net::UnixStream::connect(socket).expect("connect Docker API");
    let (content_type, body) = body.unwrap_or(("text/plain", b""));
    // Head and body in one write (#133): the server must not depend on how they arrive.
    let mut request = format!(
        "{method} {path} HTTP/1.1\r\nHost: docker\r\nConnection: close\r\n\
         Content-Type: {content_type}\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    request.extend_from_slice(body);
    stream.write_all(&request).expect("write request");
    let mut raw = Vec::new();
    let mut buf = vec![0; 64 << 10];
    // Read until the response is complete rather than until EOF: the server may keep the
    // connection open while it drains the rest of a request body it did not need.
    let end = loop {
        let header_end = raw.windows(4).position(|w| w == b"\r\n\r\n");
        if let Some(end) = header_end
            && response_complete(&raw[..end], &raw[end + 4..])
        {
            break end;
        }
        let n = stream.read(&mut buf).expect("read");
        assert!(n > 0, "{method} {path}: {}", String::from_utf8_lossy(&raw));
        raw.extend_from_slice(&buf[..n]);
    };
    let head = String::from_utf8_lossy(&raw[..end]).to_ascii_lowercase();
    let code = head
        .split(' ')
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or_else(|| panic!("{method} {path}: {head}"));
    let body = &raw[end + 4..];
    if head.contains("transfer-encoding: chunked") {
        (code, dechunk(body))
    } else {
        (code, body.to_vec())
    }
}

/// Whether `body` is the whole body of a response with header `head`.
fn response_complete(head: &[u8], body: &[u8]) -> bool {
    let head = String::from_utf8_lossy(head).to_ascii_lowercase();
    if head.contains("transfer-encoding: chunked") {
        return body.ends_with(b"0\r\n\r\n");
    }
    let length = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .and_then(|n| n.trim().parse::<usize>().ok());
    // 204/304 and friends have neither.
    body.len() >= length.unwrap_or(0)
}

/// Decodes an HTTP/1.1 chunked body.
fn dechunk(mut body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(line_end) = body.windows(2).position(|w| w == b"\r\n") {
        let size = std::str::from_utf8(&body[..line_end])
            .ok()
            .and_then(|s| usize::from_str_radix(s.split(';').next().unwrap_or("").trim(), 16).ok())
            .expect("chunk size");
        if size == 0 {
            break;
        }
        let start = line_end + 2;
        out.extend_from_slice(&body[start..start + size]);
        body = &body[start + size + 2..];
    }
    out
}

fn docker_json(
    socket: &Path,
    method: &str,
    path: &str,
    body: Option<&serde_json::Value>,
) -> (u16, serde_json::Value) {
    let encoded = body.map(|b| serde_json::to_vec(b).expect("encode"));
    let (code, body) = docker_request(
        socket,
        method,
        path,
        encoded.as_deref().map(|b| ("application/json", b)),
    );
    let value = if body.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_slice(&body)
            .unwrap_or_else(|e| panic!("{method} {path}: {e}: {}", String::from_utf8_lossy(&body)))
    };
    (code, value)
}

/// Creates, starts, waits for and removes a container `name` from `image` that exits with 3;
/// returns its exit code.
fn run_container(socket: &Path, image: &str, name: &str) -> i64 {
    run_config(
        socket,
        &serde_json::json!({"Image": image, "Cmd": ["/bin/sh", "-c", "exit 3"]}),
        name,
    )
}

fn run_config(socket: &Path, config: &serde_json::Value, name: &str) -> i64 {
    let (code, created) = docker_json(
        socket,
        "POST",
        &format!("/v1.51/containers/create?name={name}"),
        Some(config),
    );
    assert_eq!(code, 201, "create: {created}");
    let (code, started) = docker_request(
        socket,
        "POST",
        &format!("/v1.51/containers/{name}/start"),
        None,
    );
    assert_eq!(code, 204, "start: {}", String::from_utf8_lossy(&started));
    let (code, waited) = docker_json(
        socket,
        "POST",
        &format!("/v1.51/containers/{name}/wait"),
        None,
    );
    assert_eq!(code, 200, "wait: {waited}");
    let (code, removed) =
        docker_request(socket, "DELETE", &format!("/v1.51/containers/{name}"), None);
    assert_eq!(code, 204, "rm: {}", String::from_utf8_lossy(&removed));
    waited["StatusCode"].as_i64().unwrap_or(-1)
}

/// A `hafend` with its own sockets, console log and data disk in `scratch`.
struct Daemon {
    child: Child,
    socket: PathBuf,
    docker_socket: PathBuf,
    log: PathBuf,
    console: PathBuf,
}

impl Daemon {
    /// Starts `hafend` (logs to `<name>.log`) and waits until containerd answers.
    fn start(hafend: &Path, cli: &Path, scratch: &Path, name: &str, extra: &[&str]) -> Self {
        let console = scratch.join(format!("{name}-console.log"));
        let log = scratch.join(format!("{name}.log"));
        let socket = PathBuf::from(format!("/tmp/hafend-{name}-{}.sock", std::process::id()));
        let docker_socket = socket.with_extension("docker.sock");
        let log_file = fs::File::create(&log).expect("create daemon log");
        let child = Command::new(hafend)
            .arg("--socket")
            .arg(&socket)
            .arg("--docker-socket")
            .arg(&docker_socket)
            .arg("--kernel")
            .arg(env_path("HAFEN_TEST_KERNEL"))
            .arg("--rootfs")
            .arg(env_path("HAFEN_TEST_ROOTFS"))
            .arg("--console-log")
            .arg(&console)
            .args(private_files(scratch))
            .args(if extra.contains(&"--share") {
                &[][..]
            } else {
                &["--no-share"][..]
            })
            .args(extra)
            .env("HAFEN_LOG", "info")
            .env("NO_COLOR", "1")
            .stderr(log_file.try_clone().expect("clone daemon log"))
            .stdout(log_file)
            .spawn()
            .expect("start hafend");
        let mut daemon = Self {
            child,
            socket,
            docker_socket,
            log,
            console,
        };
        let booted = Instant::now();
        loop {
            let report = status_json(cli, &daemon.socket);
            if report["vm_state"] == "running" && report["containerd_version"].is_string() {
                eprintln!("{name}: containerd answers after {:?}", booted.elapsed());
                break;
            }
            if report["vm_state"] == "failed"
                || booted.elapsed() > BOOT_TIMEOUT + CONTAINERD_TIMEOUT
            {
                let _ = daemon.child.kill();
                panic!("{name}: VM did not come up: {report}\n{}", daemon.logs());
            }
            thread::sleep(Duration::from_millis(100));
        }
        daemon
    }

    fn logs(&self) -> String {
        logs(&self.log, &self.console)
    }

    /// SIGTERM, and the guest must power off in order.
    fn stop(mut self) {
        let kill = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()
            .expect("kill");
        assert!(kill.success());
        let Some(exit) = wait_with_timeout(&mut self.child, STOP_TIMEOUT) else {
            let _ = self.child.kill();
            panic!(
                "hafend did not exit within {STOP_TIMEOUT:?}\n{}",
                self.logs()
            );
        };
        assert!(exit.success(), "hafend exited with {exit}\n{}", self.logs());
        let console = read(&self.console);
        assert!(
            console.contains("goodbye"),
            "init powered off\n{}",
            self.logs()
        );
        assert!(
            !read(&self.log).contains("stopping the VM"),
            "no hard stop\n{}",
            self.logs()
        );
    }
}

/// A share below `/Users` without `/Users` itself (`--share ~/project`) is mounted on a tmpfs
/// mount point in the read-only root, and a container sees it through a bind mount in both
/// directions (#43).
#[test]
#[ignore = "boots a real VM: needs a kernel, the rootfs and the entitlement (cargo xtask vm-test)"]
fn a_share_below_users_is_mounted_and_bind_mountable() {
    share_round_trip("subshare", None);
}

/// Run the same real host ↔ VM ↔ container test over the opt-in vsock relay.
#[test]
#[ignore = "boots a real VM: needs a kernel, the rootfs and the entitlement (cargo xtask vm-test)"]
fn experimental_fuse_share_round_trips_a_bind_mount() {
    share_round_trip("fuseshare", Some("lean"));
}

/// The same with the relay in `hafen-init` answering names itself (#43).
#[test]
#[ignore = "boots a real VM: needs a kernel, the rootfs and the entitlement (cargo xtask vm-test)"]
fn experimental_fuse_share_with_relay_names_round_trips_a_bind_mount() {
    share_round_trip("fuserelay", Some("lean+relay"));
}

/// The same with cached names under the validated cache, and the relay answering names (#43).
#[test]
#[ignore = "boots a real VM: needs a kernel, the rootfs and the entitlement (cargo xtask vm-test)"]
fn experimental_fuse_share_with_validated_names_round_trips_a_bind_mount() {
    share_round_trip("fusenames", Some("validated+names+relay"));
}

fn share_round_trip(name: &str, fuse: Option<&str>) {
    const IMAGE: &str = "hafen.test/selftest:1";
    let cli = hafen_cli();
    let pid = std::process::id();
    let path = env::temp_dir().join(format!("hafend-{name}-{pid}"));
    fs::create_dir(&path).expect("create a fresh scratch directory");
    let scratch = Scratch(path);
    let hafend = signed_hafend(&scratch.0);
    // Below $HOME, so below /Users on macOS (the temporary directory is in /var/folders).
    let home = PathBuf::from(env::var_os("HOME").expect("HOME"));
    let path = home.join(format!(".hafen-test-{name}-{pid}"));
    fs::create_dir(&path).expect("create a fresh share below the home directory");
    let share = Scratch(path);
    fs::create_dir(share.0.join("app")).expect("create the shared directory");
    let share_path = fs::canonicalize(&share.0).expect("canonical share path");
    fs::write(share_path.join("app/hello"), "from the Mac\n").expect("write host file");
    let share_arg = share_path.to_str().expect("UTF-8 share path");

    let mut args = vec!["--share", share_arg];
    let profile = fuse.map(|profile| format!("--experimental-fuse-shares={profile}"));
    if let Some(profile) = &profile {
        args.push(profile);
    }
    let daemon = Daemon::start(&hafend, &cli, &scratch.0, name, &args);
    let console = read(&daemon.console);
    assert_eq!(
        console.contains("experimental FUSE transport"),
        fuse.is_some(),
        "{}",
        daemon.logs()
    );
    assert!(
        console.contains("tmpfs for share mount points")
            && console.contains(&format!("mount_point={}", share_path.display())),
        "{}",
        daemon.logs()
    );

    let image = fs::read(env_path("HAFEN_TEST_IMAGE")).expect("read the self-test image");
    let (code, body) = docker_request(
        &daemon.docker_socket,
        "POST",
        "/v1.51/images/load?quiet=1",
        Some(("application/x-tar", &image)),
    );
    assert_eq!(code, 200, "load: {}", String::from_utf8_lossy(&body));
    let app = share_path.join("app");
    let script =
        r#"test "$(cat /app/hello)" = "from the Mac" && echo from the guest > /app/back && exit 3"#;
    let (code, created) = docker_json(
        &daemon.docker_socket,
        "POST",
        "/v1.51/containers/create?name=subshare",
        Some(&serde_json::json!({
            "Image": IMAGE,
            "Cmd": ["/bin/sh", "-c", script],
            "HostConfig": {"Binds": [format!("{}:/app", app.display())]},
        })),
    );
    assert_eq!(code, 201, "create: {created}\n{}", daemon.logs());
    let (code, started) = docker_request(
        &daemon.docker_socket,
        "POST",
        "/v1.51/containers/subshare/start",
        None,
    );
    assert_eq!(code, 204, "start: {}", String::from_utf8_lossy(&started));
    let (code, waited) = docker_json(
        &daemon.docker_socket,
        "POST",
        "/v1.51/containers/subshare/wait",
        None,
    );
    assert_eq!(code, 200, "wait: {waited}");
    assert_eq!(
        waited["StatusCode"], 3,
        "the container read the host file: {waited}"
    );
    assert_eq!(
        fs::read_to_string(app.join("back")).expect("file written in the container"),
        "from the guest\n"
    );
    daemon.stop();
}

#[test]
#[ignore = "boots a real VM: needs a kernel, the rootfs and the entitlement (cargo xtask vm-test)"]
fn images_survive_a_hafend_restart() {
    const IMAGE: &str = "hafen.test/selftest:1";
    let cli = hafen_cli();
    let scratch = Scratch(env::temp_dir().join(format!("hafend-persist-{}", std::process::id())));
    fs::create_dir_all(&scratch.0).expect("create scratch dir");
    let hafend = signed_hafend(&scratch.0);
    let image = fs::read(env_path("HAFEN_TEST_IMAGE")).expect("read the self-test image");
    let data = scratch.0.join("data.img");

    // First start: the data disk is cloned from the template and grown to 4 GiB.
    let first = Daemon::start(&hafend, &cli, &scratch.0, "first", &["--data-size", "4G"]);
    let report = status_json(&cli, &first.socket);
    eprintln!("data disk: {}", report["data_disk"]);
    assert_eq!(report["data_disk"]["state"], "mounted", "{report}");
    let fs_size = report["data_disk"]["fs_size_bytes"]
        .as_u64()
        .unwrap_or_default();
    assert!(
        fs_size > 3 * GIB && fs_size <= 4 * GIB,
        "the file system was grown to the disk: {report}\n{}",
        first.logs()
    );
    assert!(
        read(&first.console).contains("data file system grown to the disk"),
        "{}",
        first.logs()
    );
    assert_eq!(fs::metadata(&data).expect("data.img").len(), 4 * GIB);

    let (code, body) = docker_request(
        &first.docker_socket,
        "POST",
        "/v1.51/images/load?quiet=1",
        Some(("application/x-tar", &image)),
    );
    assert_eq!(code, 200, "load: {}", String::from_utf8_lossy(&body));
    assert_eq!(run_container(&first.docker_socket, IMAGE, "first"), 3);
    first.stop();

    // Second start: same disk, nothing is created or grown again.
    let second = Daemon::start(&hafend, &cli, &scratch.0, "second", &["--data-size", "4G"]);
    let all = second.logs();
    assert!(!all.contains("data disk created"), "{all}");
    assert!(!all.contains("data file system grown"), "{all}");
    let (code, images) = docker_json(&second.docker_socket, "GET", "/v1.51/images/json", None);
    assert_eq!(code, 200);
    assert!(
        images
            .as_array()
            .is_some_and(|list| list.iter().any(|i| i["RepoTags"]
                .as_array()
                .is_some_and(|t| t.contains(&IMAGE.into())))),
        "the loaded image is still there: {images}\n{all}"
    );
    // Its layers are still unpacked: a container from it runs without pulling or loading.
    assert_eq!(run_container(&second.docker_socket, IMAGE, "second"), 3);
    let report = status_json(&cli, &second.socket);
    eprintln!("data disk after the restart: {}", report["data_disk"]);
    assert!(
        report["data_disk"]["fs_used_bytes"].as_u64() > Some(0),
        "{report}"
    );
    second.stop();
}

/// The self-test busybox lacks Unix socket support in nc. Use curl when pulls are enabled.
#[test]
#[ignore = "boots a real VM and pulls curl from Docker Hub (cargo xtask vm-test)"]
fn mounted_docker_socket_reaches_this_daemon() {
    if env::var_os("HAFEN_TEST_NO_PULL").is_some() {
        return;
    }
    let scratch = Scratch(env::temp_dir().join(format!("hafend-socket-{}", std::process::id())));
    fs::create_dir_all(&scratch.0).expect("create scratch dir");
    let daemon = Daemon::start(
        &signed_hafend(&scratch.0),
        &hafen_cli(),
        &scratch.0,
        "relay",
        &[],
    );
    // Containerd can answer before DHCP has installed the resolver for the pull.
    assert_network_configured(&daemon.log, &daemon.console);
    let socket = &daemon.docker_socket;
    let (code, body) = docker_request(
        socket,
        "POST",
        "/v1.51/images/create?fromImage=curlimages%2Fcurl&tag=8.12.1",
        None,
    );
    let progress = String::from_utf8_lossy(&body);
    assert!(
        code == 200 && !progress.contains("\"error\""),
        "pull: {code} {progress}"
    );
    let script = r#"
        get() { curl -fsS --max-time 10 --unix-socket /var/run/docker.sock "http://localhost/$1"; }
        test "$(get _ping)" = OK
        get containers/json | grep -q "/$PROBE_NAME"
    "#;
    for (name, mount) in [
        (
            "socket-bind",
            serde_json::json!({"Binds": ["/var/run/docker.sock:/var/run/docker.sock"]}),
        ),
        (
            "socket-mount",
            serde_json::json!({"Mounts": [{
                "Type": "bind", "Source": "/run/docker.sock", "Target": "/var/run/docker.sock"
            }]}),
        ),
    ] {
        let config = serde_json::json!({
            "Image": "curlimages/curl:8.12.1", "User": "0",
            "Entrypoint": ["/bin/sh"], "Cmd": ["-ec", script],
            "Env": [format!("PROBE_NAME={name}")], "HostConfig": mount
        });
        assert_eq!(run_config(socket, &config, name), 0, "{}", daemon.logs());
    }
    daemon.stop();
}

/// Name of the image in the self-test tar (`HAFEN_TEST_IMAGE`).
const SELFTEST_IMAGE: &str = "hafen.test/selftest:1";
/// From a running VM until the Docker API reaches containerd.
const DOCKER_READY_TIMEOUT: Duration = Duration::from_secs(20);

/// Reads one HTTP/1.1 response: status and body (a chunked body raw, with its chunk lines). Ends
/// at the end of the body (`Content-Length` or the last chunk), not at the end of the stream,
/// so a kept-alive connection does not hang it.
fn read_response(stream: &mut std::os::unix::net::UnixStream) -> (u16, String) {
    use std::io::Read as _;

    let mut raw = Vec::new();
    let mut buffer = [0_u8; 16 << 10];
    loop {
        let text = String::from_utf8_lossy(&raw).into_owned();
        if let Some((head, body)) = text.split_once("\r\n\r\n") {
            let length = head.lines().find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            });
            let chunked = head
                .to_ascii_lowercase()
                .contains("transfer-encoding: chunked");
            let status: u16 = head
                .split(' ')
                .nth(1)
                .and_then(|code| code.parse().ok())
                .unwrap_or_else(|| panic!("no status line: {text}"));
            // `204` and `304` have no body.
            let complete = matches!(status, 204 | 304)
                || match length {
                    Some(length) => body.len() >= length,
                    None => {
                        chunked && (body.starts_with("0\r\n") || body.contains("\r\n0\r\n\r\n"))
                    }
                };
            if complete {
                return (status, body.to_owned());
            }
        }
        let read = stream.read(&mut buffer).expect("read");
        assert!(
            read > 0,
            "connection closed early: {}",
            String::from_utf8_lossy(&raw)
        );
        raw.extend_from_slice(&buffer[..read]);
    }
}

/// One request to the Docker API: status and body (chunked bodies are returned raw).
fn docker_call(socket: &Path, method: &str, path: &str, body: Option<&[u8]>) -> (u16, String) {
    use std::fmt::Write as _;
    use std::io::Write as _;

    let mut stream = std::os::unix::net::UnixStream::connect(socket).expect("connect Docker API");
    let mut head = format!("{method} {path} HTTP/1.1\r\nHost: docker\r\n");
    if let Some(body) = body {
        // Sent only after `100 Continue`, as curl does: `hafend` does not finish an upload
        // whose body arrives together with the request head (also on main; see the PR).
        let _ = write!(
            head,
            "Content-Type: application/x-tar\r\nContent-Length: {}\r\nExpect: 100-continue\r\n",
            body.len()
        );
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).expect("write");
    if let Some(body) = body {
        let mut interim = [0_u8; 64];
        let read = std::io::Read::read(&mut stream, &mut interim).expect("read 100 Continue");
        let interim = String::from_utf8_lossy(&interim[..read]);
        assert!(interim.starts_with("HTTP/1.1 100 "), "{interim}");
        stream.write_all(body).expect("write body");
    }
    read_response(&mut stream)
}

/// `POST path` with a JSON body; status and body.
fn docker_post_json(socket: &Path, path: &str, json: &serde_json::Value) -> (u16, String) {
    use std::io::Write as _;

    let body = json.to_string();
    let mut stream = std::os::unix::net::UnixStream::connect(socket).expect("connect Docker API");
    write!(
        stream,
        "POST {path} HTTP/1.1\r\nHost: docker\r\nConnection: close\r\nContent-Type: \
         application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .expect("write");
    read_response(&mut stream)
}

/// The JSON objects of a raw (chunked) `/events` body, one per line.
fn event_lines(raw: &str) -> Vec<serde_json::Value> {
    raw.lines()
        .map(str::trim)
        .filter(|line| line.starts_with('{'))
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// `(Action, name)` of container events.
fn container_actions(events: &[serde_json::Value]) -> Vec<(String, String)> {
    events
        .iter()
        .filter(|e| e["Type"] == "container")
        .map(|e| {
            (
                e["Action"].as_str().unwrap_or_default().to_owned(),
                e["Actor"]["Attributes"]["name"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            )
        })
        .collect()
}

/// Streams `GET /events` on a thread until the daemon exits; the raw response.
fn watch_events(socket: &Path) -> thread::JoinHandle<String> {
    use std::io::{Read as _, Write as _};

    let mut stream = std::os::unix::net::UnixStream::connect(socket).expect("connect Docker API");
    stream
        .write_all(b"GET /v1.51/events HTTP/1.1\r\nHost: docker\r\n\r\n")
        .expect("write");
    let watcher = thread::spawn(move || {
        let mut raw = Vec::new();
        // The stream ends when the daemon exits; how it ends does not matter.
        let _ = stream.read_to_end(&mut raw);
        String::from_utf8_lossy(&raw).into_owned()
    });
    // Subscribed once `/info` counts the listener.
    let started = Instant::now();
    while docker_get(socket, "/v1.51/info")["NEventsListener"] == 0 {
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "no events listener"
        );
        thread::sleep(Duration::from_millis(20));
    }
    watcher
}

/// Unix time now as `seconds.nanoseconds`, as the docker CLI sends `since`/`until`.
fn unix_now() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("after the epoch");
    format!("{}.{:09}", now.as_secs(), now.subsec_nanos())
}

/// A `hafend` with its own sockets, state database, console and log, booting the rootfs.
struct StatefulDaemon {
    child: Child,
    socket: PathBuf,
    docker_socket: PathBuf,
    log: PathBuf,
    console: PathBuf,
}

impl StatefulDaemon {
    fn start(hafend: &Path, scratch: &Path, run: usize) -> Self {
        // Per scratch directory, so the restart tests of one test process do not share sockets.
        let tag = scratch.file_name().expect("scratch name").to_string_lossy();
        let socket = PathBuf::from(format!("/tmp/{tag}.sock"));
        let docker_socket = socket.with_extension("docker.sock");
        let log = scratch.join(format!("hafend-{run}.log"));
        let console = scratch.join(format!("console-{run}.log"));
        let log_file = fs::File::create(&log).expect("create daemon log");
        let child = Command::new(hafend)
            .arg("--socket")
            .arg(&socket)
            .arg("--docker-socket")
            .arg(&docker_socket)
            .arg("--kernel")
            .arg(env_path("HAFEN_TEST_KERNEL"))
            .arg("--rootfs")
            .arg(env_path("HAFEN_TEST_ROOTFS"))
            .arg("--console-log")
            .arg(&console)
            .args(private_files(scratch))
            .arg("--no-share")
            .env("HAFEN_LOG", "info")
            .env("NO_COLOR", "1")
            .stderr(log_file.try_clone().expect("clone daemon log"))
            .stdout(log_file)
            .spawn()
            .expect("start hafend");
        let daemon = Self {
            child,
            socket,
            docker_socket,
            log,
            console,
        };
        let started = Instant::now();
        while std::os::unix::net::UnixStream::connect(&daemon.docker_socket).is_err() {
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "no Docker API socket\n{}",
                daemon.logs()
            );
            thread::sleep(Duration::from_millis(20));
        }
        daemon
    }

    fn logs(&self) -> String {
        logs(&self.log, &self.console)
    }

    /// Waits until the VM runs and containerd answers the Docker API.
    fn wait_ready(&self) {
        let started = Instant::now();
        loop {
            let info = docker_get(&self.docker_socket, "/v1.51/info");
            if info["Labels"][0] == "com.hafen.vm.state=running" {
                let (status, _) =
                    docker_call(&self.docker_socket, "GET", "/v1.51/images/json", None);
                if status == 200 {
                    return;
                }
            }
            assert!(
                started.elapsed() < BOOT_TIMEOUT + DOCKER_READY_TIMEOUT,
                "the Docker API did not reach containerd: {info}\n{}",
                self.logs()
            );
            thread::sleep(Duration::from_millis(200));
        }
    }

    fn get(&self, path: &str) -> serde_json::Value {
        docker_get(&self.docker_socket, path)
    }

    fn post(&self, path: &str) -> (u16, String) {
        docker_call(&self.docker_socket, "POST", path, None)
    }

    fn load_image(&self, tar: &[u8]) {
        let (status, body) = docker_call(
            &self.docker_socket,
            "POST",
            "/v1.51/images/load?quiet=1",
            Some(tar),
        );
        assert_eq!(status, 200, "load: {body}\n{}", self.logs());
        assert!(body.contains(SELFTEST_IMAGE), "{body}");
    }

    /// SIGTERM, then waits for the orderly exit.
    fn stop(mut self) -> String {
        let kill = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()
            .expect("kill");
        assert!(kill.success());
        let Some(exit) = wait_with_timeout(&mut self.child, STOP_TIMEOUT) else {
            let _ = self.child.kill();
            panic!("hafend did not exit\n{}", self.logs());
        };
        assert!(exit.success(), "hafend exited with {exit}\n{}", self.logs());
        assert!(!self.docker_socket.exists());
        assert!(!self.socket.exists());
        self.logs()
    }
}

/// `docker …` against `socket` with a private configuration, if a docker CLI is installed
/// (`HAFEN_TEST_DOCKER`, the `PATH` or `OrbStack`'s).
fn docker_cli(socket: &Path, config: &Path) -> Option<Command> {
    let on_path = env::var_os("PATH").and_then(|path| {
        env::split_paths(&path)
            .map(|dir| dir.join("docker"))
            .find(|candidate| candidate.is_file())
    });
    let orbstack = env::home_dir()
        .map(|home| home.join(".orbstack/bin/docker"))
        .filter(|p| p.is_file());
    let docker = env::var_os("HAFEN_TEST_DOCKER")
        .map(PathBuf::from)
        .or(on_path)
        .or(orbstack)?;
    let mut command = Command::new(docker);
    command
        .env("DOCKER_HOST", format!("unix://{}", socket.display()))
        .env("DOCKER_CONFIG", config)
        .env_remove("DOCKER_CONTEXT")
        .env_remove("DOCKER_API_VERSION");
    Some(command)
}

/// First run of the restart test: one container keeps running, one exits with 3; the event
/// stream carries their lifecycle. Returns the running one's ID.
fn first_run(hafend: &Path, scratch: &Path, tar: &[u8]) -> String {
    let daemon = StatefulDaemon::start(hafend, scratch, 1);
    daemon.wait_ready();
    let events = watch_events(&daemon.docker_socket);
    daemon.load_image(tar);
    let keeper = serde_json::json!({
        "Image": SELFTEST_IMAGE,
        "Cmd": ["/bin/sh", "-c", "trap 'exit 7' TERM; sleep 600 & wait"],
        "Labels": {"com.example.role": "keeper"},
    });
    let (status, body) = docker_post_json(
        &daemon.docker_socket,
        "/v1.51/containers/create?name=keeper",
        &keeper,
    );
    assert_eq!(status, 201, "{body}");
    let keeper_id = serde_json::from_str::<serde_json::Value>(&body).expect("json")["Id"]
        .as_str()
        .expect("Id")
        .to_owned();
    assert_eq!(daemon.post("/v1.51/containers/keeper/start").0, 204);
    let quitter = serde_json::json!({"Image": SELFTEST_IMAGE, "Cmd": ["/bin/sh", "-c", "exit 3"]});
    let (status, body) = docker_post_json(
        &daemon.docker_socket,
        "/v1.51/containers/create?name=quitter",
        &quitter,
    );
    assert_eq!(status, 201, "{body}");
    assert_eq!(daemon.post("/v1.51/containers/quitter/start").0, 204);
    let (status, body) = daemon.post("/v1.51/containers/quitter/wait");
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("\"StatusCode\":3"), "{body}");
    assert_eq!(
        daemon.get("/v1.51/containers/keeper/json")["State"]["Status"],
        "running"
    );
    let first_logs = daemon.stop();
    eprintln!("first run:\n{first_logs}");

    // The event stream ended with the daemon and carried the lifecycle.
    let seen = container_actions(&event_lines(&events.join().expect("events thread")));
    for expected in [
        ("create", "keeper"),
        ("start", "keeper"),
        ("create", "quitter"),
        ("start", "quitter"),
        ("die", "quitter"),
    ] {
        assert!(
            seen.contains(&(expected.0.to_owned(), expected.1.to_owned())),
            "{expected:?} missing in {seen:?}"
        );
    }

    keeper_id
}

/// Right after the restart, before the VM is up: both containers are listed as exited, with
/// their exit codes and configuration.
fn assert_stored_state(daemon: &StatefulDaemon) {
    let list = daemon.get("/v1.51/containers/json?all=1");
    let listed: Vec<(String, String)> = list
        .as_array()
        .expect("list")
        .iter()
        .map(|c| {
            (
                c["Names"][0].as_str().expect("name").to_owned(),
                c["State"].as_str().expect("state").to_owned(),
            )
        })
        .collect();
    assert!(
        listed.contains(&("/keeper".into(), "exited".into())),
        "{list}"
    );
    assert!(
        listed.contains(&("/quitter".into(), "exited".into())),
        "{list}"
    );
    let keeper_state = daemon.get("/v1.51/containers/keeper/json")["State"].clone();
    // Stopped by the guest's orderly shutdown (its TERM trap: 7), or lost with the VM (255).
    let code = keeper_state["ExitCode"].as_i64().expect("ExitCode");
    assert!(code == 7 || code == 255, "{keeper_state}");
    assert_eq!(keeper_state["Running"], false);
    assert_eq!(
        daemon.get("/v1.51/containers/quitter/json")["State"]["ExitCode"],
        3
    );
    assert_eq!(
        daemon.get("/v1.51/containers/keeper/json")["Config"]["Labels"]["com.example.role"],
        "keeper"
    );
}

/// Once the VM is up again: the running container starts again (its image loaded again if the
/// VM lost it). Returns the stream of events and when it began.
fn start_again(
    daemon: &StatefulDaemon,
    tar: &[u8],
    keeper_id: &str,
) -> (thread::JoinHandle<String>, String) {
    daemon.wait_ready();
    let events = watch_events(&daemon.docker_socket);
    let since = unix_now();
    // The VM's containerd state is new (no data disk): the image must come back first.
    let started = Instant::now();
    while !read(&daemon.log).contains("containers reconciled with containerd") {
        assert!(
            started.elapsed() < DOCKER_READY_TIMEOUT,
            "no reconciliation\n{}",
            daemon.logs()
        );
        thread::sleep(Duration::from_millis(100));
    }
    let (status, body) = daemon.post("/v1.51/containers/keeper/start");
    if status != 204 {
        assert!(body.contains("No such image"), "{status} {body}");
        daemon.load_image(tar);
        let (status, body) = daemon.post("/v1.51/containers/keeper/start");
        assert_eq!(status, 204, "{body}\n{}", daemon.logs());
    }
    let state = daemon.get(&format!("/v1.51/containers/{keeper_id}/json"))["State"].clone();
    assert_eq!(state["Status"], "running", "{state}");

    (events, since)
}

/// `docker ps`, and `docker events` while `docker stop` stops the container (through the API
/// where no docker CLI is installed).
fn stop_with_the_cli(daemon: &StatefulDaemon, docker_config: &Path, since: &str) {
    if let Some(mut ps) = docker_cli(&daemon.docker_socket, docker_config) {
        let output = ps
            .args(["ps", "-a", "--format", "{{.Names}} {{.State}}"])
            .output()
            .expect("docker ps");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("keeper running"), "{stdout}");
        assert!(stdout.contains("quitter exited"), "{stdout}");

        let mut stream = docker_cli(&daemon.docker_socket, docker_config)
            .expect("docker CLI")
            .args([
                "events",
                "--format",
                "{{json .}}",
                "--filter",
                "container=keeper",
            ])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("docker events");
        thread::sleep(Duration::from_millis(500));
        let stop = docker_cli(&daemon.docker_socket, docker_config)
            .expect("docker CLI")
            .args(["stop", "keeper"])
            .output()
            .expect("docker stop");
        assert!(
            stop.status.success(),
            "{}",
            String::from_utf8_lossy(&stop.stderr)
        );
        thread::sleep(Duration::from_millis(500));
        let _ = stream.kill();
        let output = stream.wait_with_output().expect("docker events output");
        let seen = container_actions(&event_lines(&String::from_utf8_lossy(&output.stdout)));
        let actions: Vec<&str> = seen.iter().map(|(action, _)| action.as_str()).collect();
        assert_eq!(actions, ["kill", "die", "stop"], "{seen:?}");

        // Replayed: everything since the VM came up, ending at `until`.
        let replay = docker_cli(&daemon.docker_socket, docker_config)
            .expect("docker CLI")
            .args([
                "events",
                "--since",
                since,
                "--until",
                &unix_now(),
                "--format",
                "{{.Action}} {{.Actor.Attributes.name}}",
            ])
            .output()
            .expect("docker events --since");
        let stdout = String::from_utf8_lossy(&replay.stdout);
        assert!(replay.status.success(), "{stdout}");
        for line in ["start keeper", "kill keeper", "die keeper", "stop keeper"] {
            assert!(
                stdout.lines().any(|l| l == line),
                "{line:?} missing in {stdout}"
            );
        }
    } else {
        eprintln!("no docker CLI: stopping through the API");
        assert_eq!(daemon.post("/v1.51/containers/keeper/stop?t=5").0, 204);
    }
}

/// Containers and their state survive a restart of `hafend` (and with it of the VM): a
/// container that ran is listed as exited right after the restart, before the VM is up; after
/// the VM is up, it starts again (created anew in containerd, whose state the VM without a data
/// disk lost) once its image is back. `docker events` reports the lifecycle throughout.
#[test]
#[ignore = "boots a real VM: needs a kernel, the rootfs and the entitlement (cargo xtask vm-test)"]
fn containers_survive_a_daemon_restart() {
    let tar = fs::read(env_path("HAFEN_TEST_IMAGE")).expect("read the self-test image");
    let scratch = Scratch(env::temp_dir().join(format!("hafend-state-vm-{}", std::process::id())));
    fs::create_dir_all(&scratch.0).expect("create scratch dir");
    let hafend = signed_hafend(&scratch.0);
    let docker_config = scratch.0.join("docker-config");
    fs::create_dir_all(&docker_config).expect("create docker config dir");

    let keeper_id = first_run(&hafend, &scratch.0, &tar);

    // Second run: the state is there before the VM is up.
    let daemon = StatefulDaemon::start(&hafend, &scratch.0, 2);
    assert_stored_state(&daemon);
    let (events, since) = start_again(&daemon, &tar, &keeper_id);
    stop_with_the_cli(&daemon, &docker_config, &since);
    for name in ["keeper", "quitter"] {
        let (status, body) = docker_call(
            &daemon.docker_socket,
            "DELETE",
            &format!("/v1.51/containers/{name}"),
            None,
        );
        assert_eq!(status, 204, "rm {name}: {body}");
    }
    let logs = daemon.stop();
    eprintln!("second run:\n{logs}");
    let seen = container_actions(&event_lines(&events.join().expect("events thread")));
    for expected in [
        ("start", "keeper"),
        ("destroy", "keeper"),
        ("destroy", "quitter"),
    ] {
        assert!(
            seen.contains(&(expected.0.to_owned(), expected.1.to_owned())),
            "{expected:?} missing in {seen:?}\n{logs}"
        );
    }

    // A third start finds nothing.
    let daemon = StatefulDaemon::start(&hafend, &scratch.0, 3);
    assert_eq!(
        daemon.get("/v1.51/containers/json?all=1"),
        serde_json::json!([])
    );
    let _ = daemon.stop();
}

/// A running `docker run --rm` container must release its name by the time the next daemon
/// finishes reconciling. Shutdown may have already removed it. A never-started `AutoRemove`
/// container and a started one without `AutoRemove` stay.
#[test]
#[ignore = "boots a real VM: needs a kernel, the rootfs and the entitlement (cargo xtask vm-test)"]
fn auto_remove_containers_are_removed_after_a_daemon_restart() {
    let tar = fs::read(env_path("HAFEN_TEST_IMAGE")).expect("read the self-test image");
    let scratch = Scratch(env::temp_dir().join(format!("hafend-autorm-{}", std::process::id())));
    fs::create_dir_all(&scratch.0).expect("create scratch dir");
    let hafend = signed_hafend(&scratch.0);
    let create = |daemon: &StatefulDaemon, name: &str, auto_remove: bool| {
        let body = serde_json::json!({
            "Image": SELFTEST_IMAGE,
            "Cmd": ["/bin/sh", "-c", "sleep 600"],
            "HostConfig": {"AutoRemove": auto_remove},
        });
        let (status, body) = docker_post_json(
            &daemon.docker_socket,
            &format!("/v1.51/containers/create?name={name}"),
            &body,
        );
        assert_eq!(status, 201, "create {name}: {body}\n{}", daemon.logs());
    };
    let status_of = |daemon: &StatefulDaemon, name: &str| {
        let (code, body) = docker_call(
            &daemon.docker_socket,
            "GET",
            &format!("/v1.51/containers/{name}/json"),
            None,
        );
        match code {
            200 => Some(
                serde_json::from_str::<serde_json::Value>(&body).expect("json")["State"]["Status"]
                    .as_str()
                    .expect("Status")
                    .to_owned(),
            ),
            404 => None,
            _ => panic!("inspect {name}: {code} {body}\n{}", daemon.logs()),
        }
    };

    let daemon = StatefulDaemon::start(&hafend, &scratch.0, 1);
    daemon.wait_ready();
    daemon.load_image(&tar);
    create(&daemon, "continuity", true);
    create(&daemon, "fresh", true);
    create(&daemon, "plain", false);
    for name in ["continuity", "plain"] {
        assert_eq!(
            daemon.post(&format!("/v1.51/containers/{name}/start")).0,
            204
        );
        assert_eq!(status_of(&daemon, name).as_deref(), Some("running"));
    }
    eprintln!("first run:\n{}", daemon.stop());

    let daemon = StatefulDaemon::start(&hafend, &scratch.0, 2);
    // The socket can become visible either before or after boot reconciliation.
    let restored = status_of(&daemon, "continuity");
    if let Some(state) = restored.as_deref() {
        assert!(
            matches!(state, "exited" | "dead"),
            "{state}\n{}",
            daemon.logs()
        );
    }
    daemon.wait_ready();
    let started = Instant::now();
    while !daemon
        .logs()
        .contains("containers reconciled with containerd")
    {
        assert!(
            started.elapsed() < BOOT_TIMEOUT,
            "boot reconciliation did not finish\n{}",
            daemon.logs()
        );
        thread::sleep(Duration::from_millis(200));
    }
    assert_eq!(status_of(&daemon, "continuity"), None, "{}", daemon.logs());
    if restored.is_some() {
        assert!(daemon.logs().contains("completed pending auto-removal"));
    }
    assert_eq!(status_of(&daemon, "fresh").as_deref(), Some("created"));
    assert_eq!(status_of(&daemon, "plain").as_deref(), Some("exited"));
    // The name is free again.
    create(&daemon, "continuity", true);
    for name in ["continuity", "fresh", "plain"] {
        let (status, body) = docker_call(
            &daemon.docker_socket,
            "DELETE",
            &format!("/v1.51/containers/{name}?force=1"),
            None,
        );
        assert_eq!(status, 204, "rm {name}: {body}");
    }
    eprintln!("second run:\n{}", daemon.stop());
}

/// Receives log chunks from `stream` until `done` holds for the (stdout, stderr) text so far,
/// checking each chunk's bounds; returns the chunks in order.
async fn read_chunks_until(
    stream: &mut tonic::Streaming<hafen_client::v1::ContainerLogChunk>,
    done: impl Fn(&str, &str) -> bool,
) -> Vec<(bool, String)> {
    let mut chunks = Vec::new();
    let (mut out, mut err) = (String::new(), String::new());
    while !done(&out, &err) {
        let chunk = tokio::time::timeout(Duration::from_secs(20), stream.message())
            .await
            .unwrap_or_else(|_| panic!("no log chunk within 20 s; so far {out:?} {err:?}"))
            .expect("Logs")
            .unwrap_or_else(|| panic!("the stream ended early: {out:?} {err:?}"));
        assert!(!chunk.data.is_empty() && chunk.data.len() <= 16 << 10);
        let text = String::from_utf8(chunk.data).expect("UTF-8");
        if chunk.stderr { &mut err } else { &mut out }.push_str(&text);
        chunks.push((chunk.stderr, text));
    }
    chunks
}

/// Docker's state token of container `name`, through `ContainerService.List`.
async fn container_state(client: &hafen_client::Client, name: &str) -> String {
    client
        .containers()
        .list(hafen_client::v1::ListContainersRequest { all: true })
        .await
        .expect("List")
        .into_inner()
        .containers
        .into_iter()
        .find(|c| c.name == name)
        .expect("listed")
        .state
}

/// The entries of a `json-file` log as (stderr, text), in file order.
fn json_log_entries(path: &Path) -> Vec<(bool, String)> {
    read(path)
        .lines()
        .map(|line| {
            let entry: serde_json::Value = serde_json::from_str(line).expect("json-file line");
            (
                entry["stream"] == "stderr",
                entry["log"].as_str().expect("log").to_owned(),
            )
        })
        .collect()
}

/// `hafen.v1.ContainerService` Start/Stop/Restart/Logs against a real container in the VM, the
/// way the desktop app's buttons and log view use them.
#[test]
#[ignore = "boots a real VM: needs a kernel, the rootfs and the entitlement (cargo xtask vm-test)"]
fn grpc_controls_and_streams_logs_of_a_real_container() {
    const IMAGE: &str = "hafen.test/selftest:1";
    let cli = hafen_cli();
    let scratch = Scratch(env::temp_dir().join(format!("hafend-grpcctl-{}", std::process::id())));
    fs::create_dir_all(&scratch.0).expect("create scratch dir");
    let hafend = signed_hafend(&scratch.0);
    let image = fs::read(env_path("HAFEN_TEST_IMAGE")).expect("read the self-test image");
    let daemon = Daemon::start(&hafend, &cli, &scratch.0, "grpcctl", &[]);
    let (code, body) = docker_request(
        &daemon.docker_socket,
        "POST",
        "/v1.51/images/load?quiet=1",
        Some(("application/x-tar", &image)),
    );
    assert_eq!(code, 200, "load: {}", String::from_utf8_lossy(&body));
    // One line on each stream right away, then one each second; exits 0 on SIGTERM.
    let script = "trap 'exit 0' TERM; i=0; while true; do echo out-$i; echo err-$i >&2; \
                  i=$((i+1)); sleep 1; done";
    let (code, created) = docker_json(
        &daemon.docker_socket,
        "POST",
        "/v1.51/containers/create?name=grpcctl",
        Some(&serde_json::json!({"Image": IMAGE, "Cmd": ["/bin/sh", "-c", script]})),
    );
    assert_eq!(code, 201, "create: {created}");
    let id = created["Id"].as_str().expect("Id").to_owned();
    let log_path = scratch
        .0
        .join("containers")
        .join(&id)
        .join(format!("{id}-json.log"));

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(exercise_container_service(&daemon.socket, &id, &log_path));

    // Restarts append to the same log, which the Docker API reads the same way.
    let entries = json_log_entries(&log_path);
    let starts = entries.iter().filter(|e| e.1 == "out-0\n").count();
    assert_eq!(starts, 3, "three runs: {entries:?}");
    let (code, removed) = docker_request(
        &daemon.docker_socket,
        "DELETE",
        &format!("/v1.51/containers/{id}"),
        None,
    );
    assert_eq!(code, 204, "rm: {}", String::from_utf8_lossy(&removed));
    daemon.stop();
}

/// Start, Stop, Restart and Logs of the running daemon on `socket` on container `grpcctl`
/// (`id`, logging to `log_path`), created but not started.
async fn exercise_container_service(socket: &Path, id: &str, log_path: &Path) {
    use hafen_client::v1::{
        ContainerLogsRequest, RestartContainerRequest, StartContainerRequest, StopContainerRequest,
    };

    let client = hafen_client::Client::connect(socket)
        .await
        .expect("connect");
    let mut containers = client.containers();
    // Start, twice: the second one is a no-op.
    for _ in 0..2 {
        containers
            .start(StartContainerRequest {
                id: "grpcctl".to_owned(),
            })
            .await
            .expect("Start");
    }
    assert_eq!(container_state(&client, "grpcctl").await, "running");

    check_follow_and_tail(&client, id, log_path).await;

    // A follow ends with OK when the container stops.
    let mut follow = containers
        .logs(ContainerLogsRequest {
            id: id.to_owned(),
            tail: 1,
            follow: true,
        })
        .await
        .expect("Logs")
        .into_inner();
    let stopping = Instant::now();
    containers
        .stop(StopContainerRequest { id: id.to_owned() })
        .await
        .expect("Stop");
    eprintln!("stopped after {:?}", stopping.elapsed());
    let ended = tokio::time::timeout(Duration::from_secs(10), async {
        while follow.message().await.expect("Logs").is_some() {}
    })
    .await;
    assert!(ended.is_ok(), "the follow ended with the container");
    assert_eq!(container_state(&client, "grpcctl").await, "exited");
    containers
        .stop(StopContainerRequest { id: id.to_owned() })
        .await
        .expect("Stop of a stopped container");

    // Restart of a stopped container starts it; of a running one restarts it.
    for _ in 0..2 {
        containers
            .restart(RestartContainerRequest {
                id: "grpcctl".to_owned(),
            })
            .await
            .expect("Restart");
        assert_eq!(container_state(&client, "grpcctl").await, "running");
    }
    let unknown = containers
        .start(StartContainerRequest {
            id: "nope".to_owned(),
        })
        .await
        .expect_err("unknown");
    assert_eq!(unknown.code(), tonic::Code::NotFound);
    containers
        .stop(StopContainerRequest { id: id.to_owned() })
        .await
        .expect("Stop");
}

/// Logs of the running container `grpcctl` (`id`): a follow from the start of the log, cancelled
/// by the client, then a tail.
async fn check_follow_and_tail(client: &hafen_client::Client, id: &str, log_path: &Path) {
    use hafen_client::v1::ContainerLogsRequest;

    let mut containers = client.containers();
    // Follow from the start of the log: both streams arrive in their order, raw.
    let mut follow = containers
        .logs(ContainerLogsRequest {
            id: id.to_owned(),
            tail: 0,
            follow: true,
        })
        .await
        .expect("Logs")
        .into_inner();
    let chunks = read_chunks_until(&mut follow, |out, err| {
        out.contains("out-2\n") && err.contains("err-2\n")
    })
    .await;
    let joined = |stderr: bool| -> String {
        chunks
            .iter()
            .filter(|c| c.0 == stderr)
            .map(|c| c.1.as_str())
            .collect()
    };
    assert!(
        joined(false).starts_with("out-0\nout-1\nout-2\n"),
        "{chunks:?}"
    );
    assert!(
        joined(true).starts_with("err-0\nerr-1\nerr-2\n"),
        "{chunks:?}"
    );
    // The same sequence the engine logged, chunk for entry.
    let entries = json_log_entries(log_path);
    assert_eq!(chunks[..], entries[..chunks.len()], "engine order");
    // Cancel while following (the client goes away).
    drop(follow);

    // A tail of the log as it is now, without following.
    let mut tail = containers
        .logs(ContainerLogsRequest {
            id: "grpcctl".to_owned(),
            tail: 2,
            follow: false,
        })
        .await
        .expect("Logs")
        .into_inner();
    let mut tailed = Vec::new();
    while let Some(chunk) = tail.message().await.expect("Logs") {
        tailed.push((chunk.stderr, String::from_utf8(chunk.data).expect("UTF-8")));
    }
    let entries = json_log_entries(log_path);
    assert_eq!(tailed.len(), 2, "{tailed:?}");
    assert!(
        entries.windows(2).any(|w| w == tailed.as_slice()),
        "{tailed:?}"
    );
}

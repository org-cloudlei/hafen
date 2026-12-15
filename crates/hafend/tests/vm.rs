//! End-to-end VM lifecycle: the signed `hafend` boots the guest, `hafen status` reports it, and
//! SIGTERM shuts the guest down in order before the daemon exits. Images survive a restart of
//! `hafend` on the persistent data disk, and containers run from them. (Docker's container
//! records live in `hafend`'s memory until #45.)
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

/// Arguments that keep `hafend` off the user's files in `~/.hafen/vm`: a MAC address file and a
/// data disk (cloned from the template `HAFEN_TEST_DATA_DISK`) in `scratch`.
fn private_files(scratch: &Path) -> Vec<std::ffi::OsString> {
    vec![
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
        .arg("--containers-dir")
        .arg(scratch.0.join("containers"))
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
    // With a body, wait for `100 Continue` first, as curl and the Docker CLI do.
    let expect = if body.is_empty() {
        ""
    } else {
        "Expect: 100-continue\r\n"
    };
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: docker\r\nConnection: close\r\n\
         Content-Type: {content_type}\r\nContent-Length: {}\r\n{expect}\r\n",
        body.len()
    )
    .expect("write head");
    let mut raw = Vec::new();
    let mut buf = vec![0; 64 << 10];
    if !body.is_empty() {
        while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = stream.read(&mut buf).expect("read 100 Continue");
            assert!(n > 0, "{method} {path}: no 100 Continue");
            raw.extend_from_slice(&buf[..n]);
        }
        if raw.starts_with(b"HTTP/1.1 100") {
            raw.clear();
            stream.write_all(body).expect("write body");
        }
    }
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
    let (code, created) = docker_json(
        socket,
        "POST",
        &format!("/v1.51/containers/create?name={name}"),
        Some(&serde_json::json!({"Image": image, "Cmd": ["/bin/sh", "-c", "exit 3"]})),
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
            .arg("--no-share")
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

//! Boots a real VM with Virtualization.framework and talks to hafen-init over vsock.
//!
//! Opt-in: needs a kernel, the root file system image, an initramfs and the virtualization
//! entitlement, so it is `#[ignore]`d and does not run in CI. Run it with:
//!
//! ```text
//! cargo xtask vm-test --kernel /path/to/Image
//! ```
//!
//! That builds `hafen-init`, packs it into an initramfs, finds the root file system image
//! (`cargo xtask rootfs`), and runs this test signed with the entitlement. Every test boots the
//! production root (the erofs image as `/dev/vda`); one boots the initramfs as well. One runs
//! the container self-test (containerd + youki) from the self-test disk that `cargo xtask
//! rootfs` builds next to the rootfs. See `crates/hafen-vmm/README.md` for where to get a
//! kernel.

#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

use std::cell::Cell;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use hafen_guest_api::client::{AttemptError, ControlClient, RetryPolicy};
use hafen_guest_api::v1::{ServiceState, ShutdownAction};
use hafen_guest_api::{CONTROL_PORT, PROTOCOL_VERSION};
use hafen_vmm::vz::VzHypervisor;
use hafen_vmm::{
    BootConfig, ConsoleOutput, DiskConfig, GuestRoot, Hypervisor, KernelCmdline, StopReason,
    VirtualMachine, VmConfig, VmState, VmmError, VsockStream,
};

/// How long the guest may take from `start` to sending `Hello` on the control connection.
const BOOT_TIMEOUT: Duration = Duration::from_secs(30);
const STOP_TIMEOUT: Duration = Duration::from_secs(30);
/// From `start` until the self-test has powered the VM off (a few seconds under VZ).
const SELFTEST_TIMEOUT: Duration = Duration::from_secs(120);

fn env_path(name: &str) -> PathBuf {
    let Some(path) = env::var_os(name) else {
        panic!("{name} is not set; run this test via `cargo xtask vm-test --kernel <Image>`")
    };
    PathBuf::from(path)
}

/// The production root: the erofs image from `cargo xtask rootfs`.
fn rootfs() -> GuestRoot {
    GuestRoot::Erofs(env_path("HAFEN_TEST_ROOTFS"))
}

/// A configuration that boots `root` with `cmdline` (plus the root parameters) and 512 MiB.
fn config(root: &GuestRoot, cmdline: KernelCmdline) -> VmConfig {
    let mut boot = BootConfig::new(env_path("HAFEN_TEST_KERNEL"));
    boot.cmdline = cmdline;
    let mut config = VmConfig {
        memory_mib: 512,
        ..VmConfig::new(boot)
    };
    root.apply(&mut config);
    config
}

/// The production command line with hafen-init's debug log.
fn debug_cmdline() -> KernelCmdline {
    KernelCmdline::guest_defaults()
        .with("HAFEN_LOG", "debug")
        .expect("valid cmdline")
}

/// A scratch directory per test (tests run in parallel in one process), removed when the test
/// passes.
struct Scratch(PathBuf);

impl Scratch {
    fn new(test: &str) -> Self {
        let dir = env::temp_dir().join(format!("hafen-vmm-{test}-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("create scratch dir");
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if !thread::panicking() {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

/// Opens a control connection, retrying while the guest boots. A backend error means the guest
/// does not listen yet; anything else (or a VM that is no longer running) ends the retries.
fn connect(vm: &impl VirtualMachine) -> ControlClient<VsockStream> {
    ControlClient::connect(&policy(), attempt(vm, &Cell::new(0)))
        .unwrap_or_else(|error| panic!("no control connection: {error:?}"))
}

fn policy() -> RetryPolicy {
    RetryPolicy {
        timeout: BOOT_TIMEOUT,
        ..RetryPolicy::default()
    }
}

/// One connection attempt for [`ControlClient::connect`], counting the streams in `streams`.
fn attempt<'a>(
    vm: &'a impl VirtualMachine,
    streams: &'a Cell<u32>,
) -> impl FnMut() -> Result<VsockStream, AttemptError> + 'a {
    move || match vm.connect_vsock(CONTROL_PORT) {
        Ok(stream) => {
            streams.set(streams.get() + 1);
            Ok(stream)
        }
        Err(error @ VmmError::Backend { .. }) if vm.state() == VmState::Running => {
            Err(AttemptError::retry(error))
        }
        Err(error) => Err(AttemptError::fatal(error)),
    }
}

fn console_log(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

#[test]
#[ignore = "boots a real VM: needs a kernel, the rootfs and the entitlement (cargo xtask vm-test)"]
fn boots_hafen_init_from_the_rootfs_and_shuts_down_over_vsock() {
    let log = boot_and_shut_down("boot-rootfs", &rootfs(), ServiceState::Running);
    assert!(
        log.contains("VFS: Mounted root (erofs filesystem) readonly"),
        "the kernel mounted the erofs image as /"
    );
    assert!(log.contains("Run /sbin/init as init process"));
}

#[test]
#[ignore = "boots a real VM: needs a kernel, an initramfs and the entitlement (cargo xtask vm-test)"]
fn boots_hafen_init_from_the_initramfs_and_shuts_down_over_vsock() {
    // The initramfs has only hafen-init, no containerd.
    let log = boot_and_shut_down(
        "boot-initramfs",
        &GuestRoot::Initramfs(env_path("HAFEN_TEST_INITRAMFS")),
        ServiceState::Unavailable,
    );
    assert!(log.contains("Run /init as init process"));
    assert!(!log.contains("VFS: Mounted root"), "no root disk mounted");
}

/// Boots `root`, exercises the control channel, pause/resume and an orderly power-off, and
/// returns the console log. `containerd` is the state `GetInfo` must report for it.
fn boot_and_shut_down(name: &str, root: &GuestRoot, containerd: ServiceState) -> String {
    let scratch = Scratch::new(name);
    let console = scratch.0.join("console.log");
    // An extra empty disk after the root: hafen-init does not use it yet, but the framework
    // must accept it.
    let disk = scratch.0.join("disk.img");
    fs::File::create(&disk)
        .and_then(|f| f.set_len(16 * 1024 * 1024))
        .expect("create disk image");

    let hypervisor = VzHypervisor::new().expect("Virtualization.framework is available");
    // The production defaults (a kernel panic ends the VM instead of hanging until the timeout).
    let mut config = config(root, debug_cmdline());
    config.cpus = 2;
    config.disks.push(DiskConfig::read_only(disk));
    config.console = ConsoleOutput::File(console.clone());
    let vm = hypervisor.create_vm(&config).expect("create VM");
    assert_eq!(vm.state(), VmState::Stopped);
    assert!(
        matches!(vm.pause(), Err(VmmError::InvalidState { .. })),
        "a stopped VM cannot be paused"
    );

    let booted = Instant::now();
    vm.start()
        .unwrap_or_else(|e| panic!("start: {e}\n--- console ---\n{}", console_log(&console)));
    assert_eq!(vm.state(), VmState::Running);

    let mut client = connect(&vm);
    let hello = client.hello();
    assert_eq!(hello.protocol_version, PROTOCOL_VERSION);
    assert_ne!(hello.init_version, "");
    eprintln!(
        "hello from hafen-init {} after {:?}",
        hello.init_version,
        booted.elapsed()
    );

    client.ping().expect("ping");

    let info = client.get_info().expect("get_info");
    eprintln!(
        "guest kernel {}, uptime {} ms",
        info.kernel_release, info.uptime_ms
    );
    assert_ne!(info.kernel_release, "", "kernel release");
    assert!(info.uptime_ms > 0, "uptime");
    let status = info.containerd.expect("GetInfo reports containerd");
    eprintln!("containerd: {status:?}");
    assert_eq!(status.state(), containerd, "containerd state");

    // Pause and resume with an open connection; the guest must still answer afterwards.
    vm.pause().expect("pause");
    assert_eq!(vm.state(), VmState::Paused);
    vm.resume().expect("resume");
    assert_eq!(vm.state(), VmState::Running);
    client.ping().expect("ping after resume");

    // A second connection gets its own Hello and is served independently.
    let mut second = connect(&vm);
    second.ping().expect("ping on the second connection");
    drop(second);

    client
        .shutdown(ShutdownAction::PowerOff, Duration::from_millis(500))
        .expect("shutdown");

    let reason = vm
        .wait_for_stop(Some(STOP_TIMEOUT))
        .unwrap_or_else(|e| panic!("{e}\n--- console ---\n{}", console_log(&console)));
    assert_eq!(reason, StopReason::Guest, "the guest powered itself off");
    assert_eq!(vm.state(), VmState::Stopped);
    eprintln!("VM stopped by the guest after {:?}", booted.elapsed());

    let log = console_log(&console);
    eprintln!("--- console ---\n{log}");
    assert!(log.contains("hafen-init starting"), "console shows init");
    assert!(log.contains("goodbye"), "init powered off orderly");
    log
}

/// The container self-test (#44): boots the rootfs with a fresh ext4 data disk (`/dev/vdb`)
/// and the self-test disk (`/dev/vdc`). `hafen-init` starts containerd, runs the self-test
/// (import an image, run containers through the runc v2 shim and youki, check isolation and
/// cgroups) and powers off when it ends, stopping a still-running container before containerd.
/// A second boot from the same data disk must find the image again and a cleanly unmounted
/// file system. The same test runs under QEMU with `cargo xtask qemu-test`.
#[test]
#[ignore = "boots a real VM: needs a kernel, the rootfs and self-test images and the entitlement (cargo xtask vm-test)"]
fn runs_containers_with_containerd_and_youki() {
    let scratch = Scratch::new("selftest");
    let console = scratch.0.join("console.log");
    // A fresh copy of the empty data disk; `cp -c` clones it on APFS (instant, stays sparse).
    let data = scratch.0.join("data.ext4");
    let copied = Command::new("cp")
        .arg("-c")
        .arg(env_path("HAFEN_TEST_DATA_DISK"))
        .arg(&data)
        .status()
        .expect("run cp");
    assert!(copied.success(), "copy the data disk image");

    let cmdline = debug_cmdline()
        .with("hafen.data", "/dev/vdb")
        .and_then(|c| c.with("hafen.selftest", "/dev/vdc"))
        .expect("valid cmdline");
    let mut config = config(&rootfs(), cmdline);
    config.memory_mib = 1024;
    config.disks.push(DiskConfig {
        path: data,
        read_only: false,
    });
    config
        .disks
        .push(DiskConfig::read_only(env_path("HAFEN_TEST_SELFTEST")));
    config.console = ConsoleOutput::File(console.clone());
    let hypervisor = VzHypervisor::new().expect("Virtualization.framework is available");

    for round in ["fresh data disk", "same data disk again"] {
        let _ = fs::remove_file(&console);
        let vm = hypervisor.create_vm(&config).expect("create VM");
        let started = Instant::now();
        vm.start().expect("start");
        let reason = vm
            .wait_for_stop(Some(SELFTEST_TIMEOUT))
            .unwrap_or_else(|e| {
                panic!(
                    "{round}: {e}
--- console ---
{}",
                    console_log(&console)
                )
            });
        let log = console_log(&console);
        eprintln!("--- {round}: console ---\n{log}");
        assert_eq!(reason, StopReason::Guest, "{round}: the guest powered off");
        for line in [
            "selftest: ok: /var/lib on the data disk",
            "selftest: ok: youki manages the running container",
            "selftest: ok: container blocks no signal",
            "selftest: ok: container pipe writer dies of SIGPIPE",
            "selftest: ok: exec pipe writer dies of SIGPIPE",
            "selftest: ok: containerd restarted by hafen-init, the container kept running",
            "selftest: PASS",
            "selftest passed",
            "selftest: container stopper got SIGTERM",
            "containers stopped",
            "goodbye",
        ] {
            assert!(log.contains(line), "{round}: `{line}` missing");
        }
        let got_sigterm = log.find("container stopper got SIGTERM");
        let services = log.find("stopping services");
        assert!(
            got_sigterm < services,
            "{round}: containers stop before containerd"
        );
        if round == "same data disk again" {
            assert!(
                log.contains("image already present")
                    && log.contains("removed the container left from the previous boot"),
                "{round}: the data disk kept the image and the container"
            );
            assert!(
                !log.contains("recovery complete"),
                "{round}: ext4 was unmounted cleanly"
            );
        }
        eprintln!("{round}: self-test passed in {:?}", started.elapsed());
    }
}

/// The rootfs boot with a console, many times: #99 found that PID 1 can start without
/// `/dev/console` when device probing races with the kernel opening the console. The block
/// device adds a probe; every boot must reach `Hello`. Rounds: `$HAFEN_TEST_BOOT_ROUNDS`
/// (default 20).
#[test]
#[ignore = "needs the entitlement (cargo xtask vm-test)"]
fn boots_from_the_rootfs_with_a_console_every_time() {
    let rounds: u32 = env::var("HAFEN_TEST_BOOT_ROUNDS").ok().map_or(20, |v| {
        v.parse().expect("HAFEN_TEST_BOOT_ROUNDS is a number")
    });
    let scratch = Scratch::new("console-rounds");
    let console = scratch.0.join("console.log");
    let hypervisor = VzHypervisor::new().expect("Virtualization.framework is available");
    let mut config = config(&rootfs(), KernelCmdline::guest_defaults());
    config.console = ConsoleOutput::File(console.clone());
    let mut slowest = Duration::ZERO;
    for round in 1..=rounds {
        let _ = fs::remove_file(&console);
        let vm = hypervisor.create_vm(&config).expect("create VM");
        let started = Instant::now();
        vm.start().expect("start");
        let mut client = connect(&vm);
        slowest = slowest.max(started.elapsed());
        client.ping().unwrap_or_else(|e| {
            panic!(
                "round {round}: ping: {e}\n--- console ---\n{}",
                console_log(&console)
            )
        });
        drop(client);
        vm.stop().expect("stop");
        let log = console_log(&console);
        assert!(
            log.contains("hafen-init starting") && !log.contains("Attempted to kill init"),
            "round {round}: hafen-init did not start cleanly\n--- console ---\n{log}"
        );
    }
    eprintln!("{rounds} rootfs boots with a console, slowest Hello after {slowest:?}");
}

#[test]
#[ignore = "needs the entitlement (cargo xtask vm-test)"]
fn host_stop_ends_a_running_vm() {
    let hypervisor = VzHypervisor::new().expect("Virtualization.framework is available");
    let config = config(&rootfs(), KernelCmdline::guest_defaults());
    let vm = hypervisor.create_vm(&config).expect("create VM");
    vm.start().expect("start");
    drop(connect(&vm));
    vm.stop().expect("stop");
    assert_eq!(
        vm.wait_for_stop(Some(Duration::ZERO)).expect("stopped"),
        StopReason::Host
    );
    assert_eq!(vm.state(), VmState::Stopped);
    // A stopped VM can boot again.
    vm.start().expect("restart");
    drop(connect(&vm));
}

#[test]
#[ignore = "needs the entitlement (cargo xtask vm-test)"]
fn saves_and_restores_a_vm() {
    let scratch = Scratch::new("restore");
    let state = scratch.0.join("vm.state");
    let hypervisor = VzHypervisor::new().expect("Virtualization.framework is available");
    // With the read-only root disk attached, as hafend boots.
    let config = config(&rootfs(), KernelCmdline::guest_defaults());
    let vm = hypervisor.create_vm(&config).expect("create VM");
    vm.start().expect("start");
    let mut client = connect(&vm);
    let before = client.get_info().expect("get_info").uptime_ms;
    drop(client);
    assert!(
        matches!(vm.save_state(&state), Err(VmmError::InvalidState { .. })),
        "only a paused VM can be saved"
    );

    vm.pause().expect("pause");
    vm.save_state(&state).expect("save state");
    assert_eq!(vm.state(), VmState::Paused, "saving keeps the VM paused");
    assert!(state.metadata().expect("state file").len() > 0);
    assert!(
        matches!(vm.restore_state(&state), Err(VmmError::InvalidState { .. })),
        "only a stopped VM can be restored"
    );
    vm.stop().expect("stop");

    // Twice from the same file: a saved state is not consumed by a restore.
    for _ in 0..2 {
        vm.restore_state(&state).expect("restore state");
        assert_eq!(vm.state(), VmState::Paused, "a restored VM starts paused");
        vm.resume().expect("resume");
        let streams = Cell::new(0);
        let mut client = ControlClient::connect(&policy(), attempt(&vm, &streams))
            .expect("connect after restore");
        // The first request after a restore may need a new connection (see below).
        let after = client
            .call_or_reconnect(&policy(), attempt(&vm, &streams), ControlClient::get_info)
            .expect("get_info after restore")
            .uptime_ms;
        assert!(
            after >= before,
            "the guest kept running from its saved state"
        );
        drop(client);
        vm.stop().expect("stop after restore");
    }
}

/// Regression test for #98 and its late variant: right after a restore, the guest kernel resets
/// its vsock transport. A connection it accepted just before that dies without the host noticing,
/// so `Hello` never came (in about 1 of 10 restores); `ControlClient::connect` must notice such a
/// connection at once (probe) or after its short per-attempt timeout and reconnect. The kernel can
/// also handle the reset only after it greeted the connection, so the first request finds it
/// closed (about 1 in 100 restores with containerd in the guest); `call_or_reconnect` repeats the
/// request on a new connection. Every round boots a fresh VM, saves it right after closing the
/// control connection, restores it, reconnects and pings.
#[test]
#[ignore = "needs the entitlement (cargo xtask vm-test)"]
fn wakes_from_a_fresh_save_every_time() {
    const ROUNDS: u32 = 40;
    let scratch = Scratch::new("rounds");
    let state = scratch.0.join("vm.state");
    let console = scratch.0.join("console.log");
    let hypervisor = VzHypervisor::new().expect("Virtualization.framework is available");
    let config = VmConfig {
        console: ConsoleOutput::File(console.clone()),
        ..config(&rootfs(), debug_cmdline())
    };
    let mut retried = 0;
    let mut reconnected = 0;
    let mut slowest = Duration::ZERO;
    for round in 1..=ROUNDS {
        let vm = hypervisor.create_vm(&config).expect("create VM");
        vm.start().expect("start");
        let mut client = connect(&vm);
        client.ping().expect("ping");
        // Close and save at once, as the benchmark does: the guest may not have seen the close.
        drop(client);
        vm.pause().expect("pause");
        let _ = fs::remove_file(&state);
        vm.save_state(&state).expect("save state");
        vm.stop().expect("stop");

        vm.restore_state(&state).expect("restore state");
        vm.resume().expect("resume");
        let woke = Instant::now();
        let streams = Cell::new(0);
        let mut client = ControlClient::connect(&policy(), attempt(&vm, &streams))
            .unwrap_or_else(|error| panic!("round {round}: no control connection: {error:?}"));
        let took = woke.elapsed();
        let at_hello = streams.get();
        client
            .call_or_reconnect(&policy(), attempt(&vm, &streams), ControlClient::ping)
            .unwrap_or_else(|error| {
                panic!(
                    "round {round}: ping after restore: {error}\n--- console ---\n{}",
                    console_log(&console)
                )
            });
        let pinged = woke.elapsed();
        drop(client);
        vm.stop().expect("stop after restore");
        slowest = slowest.max(pinged);
        if streams.get() > 1 {
            // hafen-init's view: the connection that was reset, then the one that worked.
            let log = console_log(&console);
            let init: Vec<&str> = log.lines().filter(|l| l.contains("hafen_init")).collect();
            let what = if at_hello > 1 {
                retried += 1;
                format!("Hello after {took:?} on connection {at_hello}")
            } else {
                reconnected += 1;
                format!("first ping reconnected, answered after {pinged:?}")
            };
            eprintln!(
                "round {round}: {what}; hafen-init:\n{}",
                init[init.len().saturating_sub(4)..].join("\n")
            );
        }
    }
    eprintln!(
        "{ROUNDS} rounds, {retried} needed another connection before Hello, {reconnected} for \
         the first ping, slowest wake to ping {slowest:?}"
    );
    // Before the fix such a round waited the whole 30 s timeout. A reconnect costs about 2 ms
    // (probe or closed connection) or the 100 ms per-attempt timeout; allow for a loaded host.
    assert!(
        slowest < Duration::from_secs(1),
        "a restored guest answers within 1 s, slowest took {slowest:?}"
    );
}

/// A NAT network device (`Network::Nat`) end to end: the test-only `hafen-netbench` initramfs
/// (`cargo xtask vm-test` builds it) gets an address by DHCP from Virtualization.framework, and
/// the host reaches the guest's TCP server through a port that `hafen-init` publishes with
/// nftables DNAT, and directly.
#[test]
#[ignore = "boots a real VM: needs a kernel, the netbench initramfs and the entitlement (cargo xtask vm-test)"]
fn reaches_a_published_port_over_the_nat_network() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{Ipv4Addr, SocketAddrV4, TcpStream};

    use hafen_guest_api::v1::{PortMapping, PortProtocol};
    use hafen_netbench::protocol::{self, Command};
    use hafen_vmm::Network;

    const PUBLISHED: u16 = 8080;
    const BYTES: u64 = 4 * 1024 * 1024;

    let scratch = Scratch::new("nat");
    let console = scratch.0.join("console.log");
    let hypervisor = VzHypervisor::new().expect("Virtualization.framework is available");
    let root = GuestRoot::Initramfs(env_path("HAFEN_NETBENCH_INITRAMFS"));
    let mut config = config(&root, debug_cmdline());
    config.network = Network::Nat { mac: None };
    config.console = ConsoleOutput::File(console.clone());
    let vm = hypervisor.create_vm(&config).expect("create VM");
    vm.start().expect("start");
    let fail = |what: &str, error: &dyn std::fmt::Display| -> ! {
        panic!(
            "{what}: {error}\n--- console ---\n{}",
            console_log(&console)
        )
    };

    // hafen-init is PID 1 even though hafen-netbench is /init.
    let mut client = connect(&vm);

    // The guest's address, once DHCP is done.
    let deadline = Instant::now() + BOOT_TIMEOUT;
    let mut info = loop {
        match vm.connect_vsock(u32::from(protocol::PORT)) {
            Ok(stream) => break stream,
            Err(error) if Instant::now() > deadline => fail("netbench vsock", &error),
            Err(_) => thread::sleep(Duration::from_millis(10)),
        }
    };
    info.set_read_timeout(Some(BOOT_TIMEOUT))
        .expect("read timeout");
    info.write_all(&Command::Info.encode()).expect("send Info");
    let mut line = String::new();
    BufReader::new(info)
        .read_line(&mut line)
        .expect("read the Info answer");
    let address: Ipv4Addr =
        protocol::parse_info_reply(&line).unwrap_or_else(|e| fail("guest address", &e));
    eprintln!("guest address {address}");

    let applied = client
        .add_port_mappings(vec![PortMapping {
            protocol: PortProtocol::Tcp.into(),
            published_port: u32::from(PUBLISHED),
            target_address: address.to_string(),
            target_port: u32::from(protocol::PORT),
            owner: "test".into(),
        }])
        .expect("publish the port");
    assert_eq!(applied.len(), 1);

    // Only the DNAT rule leads from the published port to the server; the direct port works too.
    for port in [PUBLISHED, protocol::PORT] {
        let target = SocketAddrV4::new(address, port).into();
        let mut stream = TcpStream::connect_timeout(&target, BOOT_TIMEOUT)
            .unwrap_or_else(|e| fail(&format!("TCP connect to {target}"), &e));
        stream
            .set_read_timeout(Some(BOOT_TIMEOUT))
            .expect("read timeout");
        stream
            .write_all(&Command::Sink(BYTES).encode())
            .expect("send Sink");
        stream
            .write_all(&vec![0x5a; usize::try_from(BYTES).expect("small")])
            .expect("send data");
        let mut count = [0; 8];
        stream.read_exact(&mut count).expect("the guest's count");
        assert_eq!(u64::from_be_bytes(count), BYTES, "port {port}");

        let mut stream = TcpStream::connect_timeout(&target, BOOT_TIMEOUT).expect("connect");
        stream
            .write_all(&Command::Source(BYTES).encode())
            .expect("send Source");
        let mut received = Vec::new();
        stream.read_to_end(&mut received).expect("receive");
        assert_eq!(received.len() as u64, BYTES, "port {port}");
    }

    client
        .shutdown(ShutdownAction::PowerOff, Duration::from_millis(500))
        .expect("shutdown");
    let reason = vm
        .wait_for_stop(Some(STOP_TIMEOUT))
        .unwrap_or_else(|e| fail("stop", &e));
    assert_eq!(reason, StopReason::Guest);
    let log = console_log(&console);
    assert!(log.contains("by DHCP"), "{log}");
}

/// virtiofs (#43): a host directory shared with the guest, mounted by `hafen-init`
/// (`MountShares`). The test-only `hafen-fsbench` (in its initramfs, `cargo xtask vm-test` builds
/// it) reads a host file through the share and watches the share with inotify while the host
/// changes files; `hafen-fs`'s bridge forwards the `FSEvents` to `hafen-init`
/// (`NotifyFileChanges`), which must make the guest's watcher fire.
#[test]
#[ignore = "boots a real VM: needs a kernel, the fsbench initramfs and the entitlement (cargo xtask vm-test)"]
#[allow(
    clippy::too_many_lines,
    reason = "one VM boot covers the whole scenario: mount, read, bridge, watch"
)]
fn shares_a_directory_over_virtiofs_and_forwards_host_changes_to_inotify() {
    use std::io::{BufRead, BufReader, Write};

    use hafen_fs::{Bridge, BridgeConfig, Mapping, ShareMap};
    use hafen_fsbench::protocol::{self, Caches, FNV_OFFSET, IN_ATTRIB, Request, fnv1a};
    use hafen_guest_api::v1::Share;
    use hafen_vmm::SharedDirectory;

    const MOUNT_POINT: &str = "/mnt/share";

    let scratch = Scratch::new("virtiofs");
    let share = scratch.0.join("share");
    fs::create_dir_all(&share).expect("share dir");
    let share = fs::canonicalize(&share).expect("canonical");
    fs::write(share.join("hello.txt"), b"hello from the Mac\n").expect("write");
    let console = scratch.0.join("console.log");

    let hypervisor = VzHypervisor::new().expect("Virtualization.framework is available");
    let root = GuestRoot::Initramfs(env_path("HAFEN_FSBENCH_INITRAMFS"));
    let mut config = config(&root, debug_cmdline());
    config.console = ConsoleOutput::File(console.clone());
    config.shares = vec![SharedDirectory::new("test", &share)];
    let vm = std::sync::Arc::new(hypervisor.create_vm(&config).expect("create VM"));
    vm.start().expect("start");
    let fail = |what: &str, error: &dyn std::fmt::Display| -> ! {
        panic!(
            "{what}: {error}\n--- console ---\n{}",
            console_log(&console)
        )
    };

    let mut client = connect(&*vm);
    client
        .mount_shares(vec![Share {
            tag: "test".into(),
            mount_point: MOUNT_POINT.into(),
            read_only: false,
            transport: 0,
            read_ahead_kb: 0,
            backing_tag: String::new(),
        }])
        .unwrap_or_else(|e| fail("mount the share", &e));

    // One request on a new connection to hafen-fsbench; returns the stream for more lines.
    let request = |request: &Request| {
        let deadline = Instant::now() + BOOT_TIMEOUT;
        let mut stream = loop {
            match vm.connect_vsock(protocol::PORT) {
                Ok(stream) => break stream,
                Err(error) if Instant::now() > deadline => fail("fsbench vsock", &error),
                Err(_) => thread::sleep(Duration::from_millis(10)),
            }
        };
        stream
            .set_read_timeout(Some(BOOT_TIMEOUT))
            .expect("read timeout");
        stream
            .write_all(format!("{}\n", request.encode()).as_bytes())
            .expect("send request");
        BufReader::new(stream)
    };
    let line = |reader: &mut BufReader<VsockStream>| {
        let mut line = String::new();
        reader.read_line(&mut line).expect("read a line");
        line
    };
    let read = |path: &str| {
        let mut reader = request(&Request::Read {
            caches: Caches::Warm,
            path: path.into(),
        });
        protocol::parse_read_reply(&line(&mut reader)).unwrap_or_else(|e| fail("read", &e))
    };

    // The guest reads what the host wrote.
    let content = b"hello from the Mac\n";
    let reply = read(&format!("{MOUNT_POINT}/hello.txt"));
    assert_eq!(reply.bytes, content.len() as u64);
    assert_eq!(reply.checksum, fnv1a(FNV_OFFSET, content));

    // The bridge, with its own control connection, like hafend runs it.
    let notifier_vm = std::sync::Arc::clone(&vm);
    let mut notifier: Option<ControlClient<VsockStream>> = None;
    let bridge = Bridge::start(
        BridgeConfig::new(ShareMap::new(
            vec![Mapping {
                host: share.clone(),
                guest: MOUNT_POINT.into(),
            }],
            Vec::new(),
        )),
        move |paths| {
            let client = notifier.get_or_insert_with(|| connect(&*notifier_vm));
            client
                .notify_file_changes(paths)
                .map(drop)
                .map_err(|e| e.to_string())
        },
    )
    .expect("start the bridge");

    // A watcher in the guest sees a change made on the host: to an existing file, and a new one.
    let watch = |change: &dyn Fn()| {
        let mut reader = request(&Request::Watch {
            timeout: Duration::from_secs(10),
            dir: MOUNT_POINT.into(),
        });
        assert_eq!(line(&mut reader), "ready\n");
        change();
        protocol::parse_watch_reply(&line(&mut reader))
            .unwrap_or_else(|e| fail("no inotify event in the guest", &e))
    };
    let changed = b"changed on the Mac, longer than before\n";
    let event = watch(&|| fs::write(share.join("hello.txt"), changed).expect("write"));
    assert_eq!(event.name, "hello.txt");
    assert_ne!(
        event.mask & IN_ATTRIB,
        0,
        "IN_ATTRIB, mask {:#x}",
        event.mask
    );
    let event = watch(&|| fs::write(share.join("new.js"), b"export {}\n").expect("write"));
    assert_eq!(event.name, "new.js");

    // The guest sees the new content (the bridge refreshed its cached attributes).
    let reply = read(&format!("{MOUNT_POINT}/hello.txt"));
    assert_eq!(reply.bytes, changed.len() as u64);
    assert_eq!(reply.checksum, fnv1a(FNV_OFFSET, changed));

    drop(bridge);
    client
        .shutdown(ShutdownAction::PowerOff, Duration::from_millis(500))
        .expect("shutdown");
    let reason = vm
        .wait_for_stop(Some(STOP_TIMEOUT))
        .unwrap_or_else(|e| fail("stop", &e));
    assert_eq!(reason, StopReason::Guest);
    let log = console_log(&console);
    assert!(log.contains("share mounted"), "{log}");
}

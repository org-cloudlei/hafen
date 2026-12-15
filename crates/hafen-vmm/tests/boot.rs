//! Boots a real VM with Virtualization.framework and talks to hafen-init over vsock.
//!
//! Opt-in: needs a kernel, an initramfs and the virtualization entitlement, so it is `#[ignore]`d
//! and does not run in CI. Run it with:
//!
//! ```text
//! cargo xtask vm-test --kernel /path/to/Image
//! ```
//!
//! That builds `hafen-init`, packs it into an initramfs, and runs this test signed with the
//! entitlement. See `crates/hafen-vmm/README.md` for where to get a kernel.

#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use hafen_guest_api::client::{AttemptError, ControlClient, RetryPolicy};
use hafen_guest_api::v1::ShutdownAction;
use hafen_guest_api::{CONTROL_PORT, PROTOCOL_VERSION};
use hafen_vmm::vz::VzHypervisor;
use hafen_vmm::{
    BootConfig, ConsoleOutput, DiskConfig, Hypervisor, KernelCmdline, StopReason, VirtualMachine,
    VmConfig, VmState, VmmError, VsockStream,
};

/// How long the guest may take from `start` to sending `Hello` on the control connection.
const BOOT_TIMEOUT: Duration = Duration::from_secs(30);
const STOP_TIMEOUT: Duration = Duration::from_secs(30);

fn env_path(name: &str) -> PathBuf {
    let Some(path) = env::var_os(name) else {
        panic!("{name} is not set; run this test via `cargo xtask vm-test --kernel <Image>`")
    };
    PathBuf::from(path)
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
    connect_counting(vm).0
}

/// Like [`connect`], also counting the streams the framework handed out: more than one means a
/// connection was closed or stayed silent before `Hello` and had to be replaced.
fn connect_counting(vm: &impl VirtualMachine) -> (ControlClient<VsockStream>, u32) {
    let mut streams = 0;
    let policy = RetryPolicy {
        timeout: BOOT_TIMEOUT,
        ..RetryPolicy::default()
    };
    let client = ControlClient::connect(&policy, || match vm.connect_vsock(CONTROL_PORT) {
        Ok(stream) => {
            streams += 1;
            Ok(stream)
        }
        Err(error @ VmmError::Backend { .. }) if vm.state() == VmState::Running => {
            Err(AttemptError::retry(error))
        }
        Err(error) => Err(AttemptError::fatal(error)),
    })
    .unwrap_or_else(|error| panic!("no control connection: {error:?}"));
    (client, streams)
}

fn console_log(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

#[test]
#[ignore = "boots a real VM: needs a kernel, an initramfs and the entitlement (cargo xtask vm-test)"]
fn boots_hafen_init_and_shuts_down_over_vsock() {
    let kernel = env_path("HAFEN_TEST_KERNEL");
    let initramfs = env_path("HAFEN_TEST_INITRAMFS");
    let scratch = Scratch::new("boot");
    let console = scratch.0.join("console.log");
    // An empty disk: hafen-init does not use it yet, but the framework must accept it.
    let disk = scratch.0.join("disk.img");
    fs::File::create(&disk)
        .and_then(|f| f.set_len(16 * 1024 * 1024))
        .expect("create disk image");

    let hypervisor = VzHypervisor::new().expect("Virtualization.framework is available");
    let mut boot = BootConfig::new(&kernel);
    boot.initrd = Some(initramfs);
    // A kernel panic reboots at once, which ends the VM, instead of hanging until the timeout.
    boot.cmdline = KernelCmdline::new()
        .with("panic", "-1")
        .and_then(|c| c.with("HAFEN_LOG", "debug"))
        .expect("valid cmdline");
    let config = VmConfig {
        cpus: 2,
        memory_mib: 512,
        disks: vec![DiskConfig {
            path: disk,
            read_only: true,
        }],
        console: ConsoleOutput::File(console.clone()),
        ..VmConfig::new(boot)
    };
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
}

#[test]
#[ignore = "needs the entitlement (cargo xtask vm-test)"]
fn host_stop_ends_a_running_vm() {
    let kernel = env_path("HAFEN_TEST_KERNEL");
    let initramfs = env_path("HAFEN_TEST_INITRAMFS");
    let hypervisor = VzHypervisor::new().expect("Virtualization.framework is available");
    let mut boot = BootConfig::new(&kernel);
    boot.initrd = Some(initramfs);
    let config = VmConfig {
        memory_mib: 512,
        ..VmConfig::new(boot)
    };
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
    let kernel = env_path("HAFEN_TEST_KERNEL");
    let initramfs = env_path("HAFEN_TEST_INITRAMFS");
    let scratch = Scratch::new("restore");
    let state = scratch.0.join("vm.state");
    let hypervisor = VzHypervisor::new().expect("Virtualization.framework is available");
    let mut boot = BootConfig::new(&kernel);
    boot.initrd = Some(initramfs);
    let config = VmConfig {
        memory_mib: 512,
        ..VmConfig::new(boot)
    };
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
        let mut client = connect(&vm);
        let after = client.get_info().expect("get_info after restore").uptime_ms;
        assert!(
            after >= before,
            "the guest kept running from its saved state"
        );
        drop(client);
        vm.stop().expect("stop after restore");
    }
}

/// Regression test for #98: right after a restore, the guest kernel resets its vsock transport,
/// and a connection it accepted just before that dies without the host noticing, so `Hello`
/// never came (in about 1 of 10 restores). `ControlClient` must notice such a connection at once
/// (probe) or after its short per-attempt timeout and reconnect. Every round boots a fresh VM,
/// saves it right after closing the control connection, restores it and reconnects.
#[test]
#[ignore = "needs the entitlement (cargo xtask vm-test)"]
fn wakes_from_a_fresh_save_every_time() {
    const ROUNDS: u32 = 40;
    let kernel = env_path("HAFEN_TEST_KERNEL");
    let initramfs = env_path("HAFEN_TEST_INITRAMFS");
    let scratch = Scratch::new("rounds");
    let state = scratch.0.join("vm.state");
    let console = scratch.0.join("console.log");
    let hypervisor = VzHypervisor::new().expect("Virtualization.framework is available");
    let mut boot = BootConfig::new(&kernel);
    boot.initrd = Some(initramfs);
    boot.cmdline = KernelCmdline::new()
        .with("panic", "-1")
        .and_then(|c| c.with("HAFEN_LOG", "debug"))
        .expect("valid cmdline");
    let config = VmConfig {
        memory_mib: 512,
        console: ConsoleOutput::File(console.clone()),
        ..VmConfig::new(boot)
    };
    let mut retried = 0;
    let mut slowest = Duration::ZERO;
    for round in 1..=ROUNDS {
        let vm = hypervisor.create_vm(&config).expect("create VM");
        vm.start().expect("start");
        let (mut client, _) = connect_counting(&vm);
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
        let (mut client, streams) = connect_counting(&vm);
        let took = woke.elapsed();
        client.ping().expect("ping after restore");
        drop(client);
        vm.stop().expect("stop after restore");
        slowest = slowest.max(took);
        if streams > 1 {
            retried += 1;
            // hafen-init's view: the connection it could not greet, then the one that worked.
            let log = console_log(&console);
            let init: Vec<&str> = log.lines().filter(|l| l.contains("hafen_init")).collect();
            eprintln!(
                "round {round}: Hello after {took:?} on connection {streams}; hafen-init:\n{}",
                init[init.len().saturating_sub(4)..].join("\n")
            );
        }
    }
    eprintln!("{ROUNDS} rounds, {retried} needed another connection, slowest wake {slowest:?}");
    // Before the fix such a round waited the whole 30 s timeout. A reconnect costs about 2 ms
    // (probe) or the 100 ms per-attempt timeout; allow for a loaded host.
    assert!(
        slowest < Duration::from_secs(1),
        "a restored guest answers within 1 s, slowest took {slowest:?}"
    );
}

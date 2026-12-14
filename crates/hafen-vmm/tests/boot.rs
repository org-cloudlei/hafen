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

/// A scratch directory for console log and disk image, removed when the test passes.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let dir = env::temp_dir().join(format!("hafen-vmm-boot-{}", std::process::id()));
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
    let policy = RetryPolicy {
        timeout: BOOT_TIMEOUT,
        ..RetryPolicy::default()
    };
    ControlClient::connect(&policy, || match vm.connect_vsock(CONTROL_PORT) {
        Ok(stream) => Ok(stream),
        Err(error @ VmmError::Backend { .. }) if vm.state() == VmState::Running => {
            Err(AttemptError::retry(error))
        }
        Err(error) => Err(AttemptError::fatal(error)),
    })
    .unwrap_or_else(|error| panic!("no control connection: {error:?}"))
}

fn console_log(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

#[test]
#[ignore = "boots a real VM: needs a kernel, an initramfs and the entitlement (cargo xtask vm-test)"]
fn boots_hafen_init_and_shuts_down_over_vsock() {
    let kernel = env_path("HAFEN_TEST_KERNEL");
    let initramfs = env_path("HAFEN_TEST_INITRAMFS");
    let scratch = Scratch::new();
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

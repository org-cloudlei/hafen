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
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use hafen_guest_api::v1::{
    GetInfoRequest, GuestMessage, HostMessage, PingRequest, Request, Response, ShutdownAction,
    ShutdownRequest, guest_message, host_message, request, response,
};
use hafen_guest_api::{CONTROL_PORT, FrameDecoder, PROTOCOL_VERSION, encode_frame};
use hafen_vmm::vz::VzHypervisor;
use hafen_vmm::{
    BootConfig, ConsoleOutput, DiskConfig, Hypervisor, KernelCmdline, StopReason, VirtualMachine,
    VmConfig, VmState, VmmError, VsockStream,
};

/// How long the guest may take from `start` to accepting the control connection.
const BOOT_TIMEOUT: Duration = Duration::from_secs(30);
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);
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

/// Retries the connection while the guest boots. Polling is fine here: it only runs during boot,
/// and the guest has no way to tell the host it is ready before the channel exists.
fn connect(vm: &impl VirtualMachine) -> VsockStream {
    let deadline = Instant::now() + BOOT_TIMEOUT;
    loop {
        match vm.connect_vsock(CONTROL_PORT) {
            Ok(stream) => return stream,
            Err(VmmError::Backend { message, .. }) if Instant::now() < deadline => {
                assert_eq!(vm.state(), VmState::Running, "VM left running: {message}");
                thread::sleep(Duration::from_millis(50));
            }
            Err(error) => panic!("no control connection after {BOOT_TIMEOUT:?}: {error}"),
        }
    }
}

struct Channel {
    stream: VsockStream,
    decoder: FrameDecoder,
    next_id: u64,
}

impl Channel {
    fn new(stream: VsockStream) -> Self {
        stream
            .set_read_timeout(Some(REPLY_TIMEOUT))
            .expect("set timeout");
        Self {
            stream,
            decoder: FrameDecoder::new(),
            next_id: 1,
        }
    }

    fn receive(&mut self) -> GuestMessage {
        loop {
            if let Some(message) = self.decoder.next_frame().expect("valid frame") {
                return message;
            }
            let mut buf = [0; 4096];
            let n = self.stream.read(&mut buf).expect("read from guest");
            assert_ne!(n, 0, "guest closed the control connection");
            self.decoder.push(&buf[..n]);
        }
    }

    fn request(&mut self, kind: request::Kind) -> response::Kind {
        let id = self.next_id;
        self.next_id += 1;
        let message = HostMessage {
            message: Some(host_message::Message::Request(Request {
                id,
                kind: Some(kind),
            })),
        };
        self.stream
            .write_all(&encode_frame(&message).expect("encode"))
            .expect("write to guest");
        match self.receive().message {
            Some(guest_message::Message::Response(Response {
                id: reply_id,
                kind: Some(kind),
            })) => {
                assert_eq!(reply_id, id, "response id");
                kind
            }
            other => panic!("expected a response, got {other:?}"),
        }
    }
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

    let mut channel = Channel::new(connect(&vm));
    match channel.receive().message {
        Some(guest_message::Message::Hello(hello)) => {
            assert_eq!(hello.protocol_version, PROTOCOL_VERSION);
            assert_ne!(hello.init_version, "");
            eprintln!(
                "hello from hafen-init {} after {:?}",
                hello.init_version,
                booted.elapsed()
            );
        }
        other => panic!("expected Hello first, got {other:?}"),
    }

    assert!(matches!(
        channel.request(request::Kind::Ping(PingRequest {})),
        response::Kind::Ping(_)
    ));

    match channel.request(request::Kind::GetInfo(GetInfoRequest {})) {
        response::Kind::GetInfo(info) => {
            eprintln!(
                "guest kernel {}, uptime {} ms",
                info.kernel_release, info.uptime_ms
            );
            assert_ne!(info.kernel_release, "", "kernel release");
            assert!(info.uptime_ms > 0, "uptime");
        }
        other => panic!("expected GetInfo, got {other:?}"),
    }

    // Pause and resume with an open connection; the guest must still answer afterwards.
    vm.pause().expect("pause");
    assert_eq!(vm.state(), VmState::Paused);
    vm.resume().expect("resume");
    assert_eq!(vm.state(), VmState::Running);
    assert!(matches!(
        channel.request(request::Kind::Ping(PingRequest {})),
        response::Kind::Ping(_)
    ));

    // A second connection gets its own Hello.
    let mut second = Channel::new(connect(&vm));
    assert!(matches!(
        second.receive().message,
        Some(guest_message::Message::Hello(_))
    ));
    drop(second);

    assert!(matches!(
        channel.request(request::Kind::Shutdown(ShutdownRequest {
            action: ShutdownAction::PowerOff.into(),
            grace_period_ms: 500,
        })),
        response::Kind::Shutdown(_)
    ));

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

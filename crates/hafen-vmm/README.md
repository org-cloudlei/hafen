# hafen-vmm

Hypervisor abstraction for Hafen (`PLAN.md` chapters 6 and 7.2, ADR-004).

- `Hypervisor` / `VirtualMachine` traits: platform-independent, no macOS types. Configure CPUs,
  memory, kernel, initrd, kernel command line, disks, console, vsock, entropy and memory balloon;
  start, stop, pause, resume, save and restore the state (optional for backends: the default
  implementation returns `VmmError::NotSupported`), query the state, wait for the stop and open
  vsock streams to guest ports. Errors are `VmmError`.
- Save/restore (`vz`, macOS 14+): `save_state` writes a paused VM to a file (encrypted with a
  key bound to this Mac); after `stop`, `restore_state` brings the same `VzVm` back, paused.
  Restore into the VM object that saved the state: the framework checks that the configuration
  matches. vsock streams do not survive; connect again after `resume`.
- `vz` (macOS only): the Virtualization.framework backend via `objc2-virtualization`. Every VM
  lives on its own serial dispatch queue; all framework calls run there.

The API is blocking; async code calls it via `tokio::task::spawn_blocking`.

```rust,ignore
use hafen_vmm::{BootConfig, Hypervisor, KernelCmdline, VirtualMachine, VmConfig};
use hafen_vmm::vz::VzHypervisor;

let mut boot = BootConfig::new("/path/to/Image");
boot.initrd = Some("/path/to/initramfs.cpio".into());
// `panic=-1` and the boot-time tuning from #99; append your own parameters.
boot.cmdline = KernelCmdline::guest_defaults().with("HAFEN_LOG", "debug")?;
let vm = VzHypervisor::new()?.create_vm(&VmConfig::new(boot))?;
vm.start()?;
let stream = vm.connect_vsock(hafen_guest_api::CONTROL_PORT)?;
```

To talk to `hafen-init`, use `hafen_guest_api::client::ControlClient` (feature `client`): its
`connect` retries `connect_vsock` (every 1 ms while the guest boots) and waits for `Hello`,
reconnecting when a connection stays silent. After `restore_state`, connections from before the
save are dead and a new one can be reset by the guest right after `resume`; `connect` handles
that (see `bench/vm.md`, "Update (#98)").

The process needs the `com.apple.security.virtualization` entitlement
(`crates/hafend/entitlements.plist`, `cargo xtask sign`).

## Boot test (real VM, opt-in)

`tests/boot.rs` boots a VM with a kernel and an initramfs that contains `hafen-init` as `/init`,
connects with `hafen_guest_api::client::ControlClient` (retry, `Hello` check), sends `Ping`,
`GetInfo` and `Shutdown`, and checks that the guest
powers the VM off by itself. It also covers pause/resume, save/restore (including 40 rounds of
boot, save, restore and reconnect for #98), a host stop and a restart. The tests are `#[ignore]`d and do not run in CI, because they need a kernel and the entitlement.

```sh
cargo xtask kernel    # once: builds Hafen's guest kernel → target/kernel/Image (needs Docker)
cargo xtask vm-test   # or: cargo xtask vm-test --kernel /path/to/Image, or HAFEN_TEST_KERNEL=…
```

`vm-test` builds `hafen-init` (`cargo xtask guest`), packs the initramfs
(`cargo xtask initramfs` → `target/aarch64-unknown-linux-musl/dist/initramfs.cpio`), and runs
`cargo test -p hafen-vmm --test boot -- --ignored` with `xtask run-signed` as the cargo runner,
which signs the test binary with the entitlement before it starts. It then runs the `hafend`
lifecycle test (`crates/hafend/tests/vm.rs`): a signed copy of `hafend` boots the VM, `hafen status`
must report it running, and SIGTERM must end in an orderly guest power-off.

### Kernel

The default is Hafen's own guest kernel (`guest/kernel`, built with `cargo xtask kernel`). Any
other arm64 kernel passed with `--kernel` must

- be an **uncompressed** arm64 `Image` (Virtualization.framework does not decompress; `file` says
  "Linux kernel ARM64 boot executable Image"),
- have `CONFIG_VIRTIO_PCI`, `CONFIG_VIRTIO_CONSOLE`, `CONFIG_VSOCKETS` and
  `CONFIG_VIRTIO_VSOCKETS` **built in** (`=y`): the initramfs contains no modules,
- have `CONFIG_DEVTMPFS`, `CONFIG_TMPFS` and `CONFIG_BLK_DEV_INITRD`.

Distribution kernels such as Debian or LinuxKit build vsock as a module and do not work.

Do not commit kernels or initramfs images.

## Benchmark (real VM, opt-in)

`benches/vm/` measures VM cold start and wake (pause/resume, save/restore) through this crate,
with per-phase timings. Run it with `cargo xtask bench-vm` (same kernel lookup and signing as
`vm-test`, optimized build); options: `cargo xtask bench-vm --help`. Definitions:
`bench/methodology.md`; results and where the time goes: `bench/vm.md`. The console-log parser
of the benchmark is unit-tested by `tests/bench_vm_parse.rs`.

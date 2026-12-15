# hafen-vmm

Hypervisor abstraction for Hafen (`PLAN.md` chapters 6 and 7.2, ADR-004).

- `Hypervisor` / `VirtualMachine` traits: platform-independent, no macOS types. Configure CPUs,
  memory, kernel, initrd, kernel command line, disks (read-only or writable virtio-blk), console,
  vsock, entropy, memory balloon and a network device (`Network::Nat`: virtio-net behind the
  hypervisor's NAT, `VZNATNetworkDeviceAttachment`, no entitlement; the guest gets its address by
  DHCP; off by default) and shared directories (`SharedDirectory`: a host directory over
  virtiofs, `VZVirtioFileSystemDeviceConfiguration` with a `VZSingleDirectoryShare`, read-only
  or writable, identified by a tag of at most 35 bytes that the guest mounts with
  `mount -t virtiofs <tag> <dir>`; the framework runs the file server and has no cache settings);
  start, stop, pause, resume, save and restore the state (optional for backends: the default
  implementation returns `VmmError::NotSupported`), query the state, wait for the stop and open
  vsock streams to guest ports. Errors are `VmmError`.
- Save/restore (`vz`, macOS 14+): `save_state` writes a paused VM to a file (encrypted with a
  key bound to this Mac); after `stop`, `restore_state` brings the same `VzVm` back, paused.
  Restore into the VM object that saved the state: the framework checks that the configuration
  matches. vsock streams do not survive; connect again after `resume`.
- `GuestRoot`: what the guest boots from. `Erofs(image)` attaches Hafen's root file system image
  (`cargo xtask rootfs`) read-only as disk 0 (`/dev/vda`) and appends
  `root=/dev/vda rootfstype=erofs ro` (`KernelCmdline::push_erofs_root`); `Initramfs(cpio)` sets
  the initrd and adds nothing to the command line. `hafend` boots `Erofs` by default.
- `vz` (macOS only): the Virtualization.framework backend via `objc2-virtualization`. Every VM
  lives on its own serial dispatch queue; all framework calls run there.

The API is blocking; async code calls it via `tokio::task::spawn_blocking`.

```rust,ignore
use hafen_vmm::{BootConfig, GuestRoot, Hypervisor, KernelCmdline, VirtualMachine, VmConfig};
use hafen_vmm::vz::VzHypervisor;

let mut boot = BootConfig::new("/path/to/Image");
// `panic=-1` and the boot-time tuning from #99; append your own parameters.
boot.cmdline = KernelCmdline::guest_defaults().with("HAFEN_LOG", "debug")?;
let mut config = VmConfig::new(boot);
// rootfs.erofs as /dev/vda plus `root=/dev/vda rootfstype=erofs ro`.
GuestRoot::Erofs("/path/to/rootfs.erofs".into()).apply(&mut config);
let vm = VzHypervisor::new()?.create_vm(&config)?;
vm.start()?;
let stream = vm.connect_vsock(hafen_guest_api::CONTROL_PORT)?;
```

To talk to `hafen-init`, use `hafen_guest_api::client::ControlClient` (feature `client`): its
`connect` retries `connect_vsock` (every 1 ms while the guest boots) and waits for `Hello`,
reconnecting when a connection stays silent. After `restore_state`, connections from before the
save are dead and a new one can be reset by the guest right after `resume`; `connect` handles
that (see `bench/vm.md`, "Update (#98)").

Only a running VM accepts a new vsock connection. If the VM stops during a connect,
the stop signal wakes the waiting caller. This also covers a shutdown during early
boot, when Virtualization.framework can leave the connection callback pending.

The process needs the `com.apple.security.virtualization` entitlement
(`crates/hafend/entitlements.plist`, `cargo xtask sign`).

## Boot test (real VM, opt-in)

`tests/boot.rs` boots VMs with a kernel and the erofs root file system (`hafen-init` as
`/sbin/init`; one test boots the initramfs with `hafen-init` as `/init` instead),
connects with `hafen_guest_api::client::ControlClient` (retry, `Hello` check), sends `Ping`,
`GetInfo` and `Shutdown`, and checks that the guest
powers the VM off by itself. It also covers pause/resume, save/restore (including 40 rounds of
boot, save, restore and reconnect for #98), a host stop and a restart, and many rootfs boots with a
console attached (`HAFEN_TEST_BOOT_ROUNDS`, default 20; the console race of #99), and a NAT
network device end to end: the test-only `guest/hafen-netbench` initramfs gets an address by DHCP
and the host reaches its TCP server through a port `hafen-init` publishes with DNAT. `GetInfo`
must report containerd running on the rootfs and unavailable on the initramfs, and
`runs_containers_with_containerd_and_youki` runs the container self-test (#44) twice with a
writable ext4 data disk (`HAFEN_TEST_SELFTEST`, `HAFEN_TEST_DATA_DISK`: the `selftest.erofs` and
`data.ext4` (the data disk template) that `cargo xtask rootfs` writes next to the rootfs; `vm-test` passes them;
`guest/rootfs/README.md`, "Self-test"). A virtiofs share test: the test-only `guest/hafen-fsbench`
initramfs reads a host file through it and sees an inotify event for a host change forwarded by
`hafen_fs::Bridge`. The tests are `#[ignore]`d and do not run in CI, because they need a kernel and the entitlement.

```sh
cargo xtask kernel    # once: builds Hafen's guest kernel → target/kernel/Image (needs Docker)
cargo xtask vm-test   # or: cargo xtask vm-test --kernel /path/to/Image, or HAFEN_TEST_KERNEL=…
```

`vm-test` builds `hafen-init` (`cargo xtask guest`), packs the initramfs
(`cargo xtask initramfs` → `target/aarch64-unknown-linux-musl/dist/initramfs.cpio`) and the
network benchmark initramfs (`hafen-netbench` as `/init` plus `hafen-init`,
`HAFEN_NETBENCH_INITRAMFS`) and the file system benchmark initramfs (`hafen-fsbench`,
`HAFEN_FSBENCH_INITRAMFS`), takes the
root file system image (`--rootfs`, `HAFEN_TEST_ROOTFS`, or `target/rootfs/rootfs.erofs` from
`cargo xtask rootfs`; not rebuilt, so rebuild it after changing `hafen-init`), and runs
`cargo test -p hafen-vmm --test boot -- --ignored` with `xtask run-signed` as the cargo runner,
which signs the test binary with the entitlement before it starts. It then runs the `hafend`
lifecycle test (`crates/hafend/tests/vm.rs`): a signed copy of `hafend` boots the VM, `hafen status`
must report it running, and SIGTERM must end in an orderly guest power-off. `hafend` boots the
root file system there, as it does by default, with a data disk cloned from `data.ext4` in a
scratch directory; a second test loads an image, restarts `hafend` on the same disk and runs a
container from the image.

### Kernel

The default is Hafen's own guest kernel (`guest/kernel`, built with `cargo xtask kernel`). Any
other arm64 kernel passed with `--kernel` must

- be an **uncompressed** arm64 `Image` (Virtualization.framework does not decompress; `file` says
  "Linux kernel ARM64 boot executable Image"),
- have `CONFIG_VIRTIO_PCI`, `CONFIG_VIRTIO_CONSOLE`, `CONFIG_VSOCKETS` and
  `CONFIG_VIRTIO_VSOCKETS` **built in** (`=y`): the initramfs contains no modules,
- have `CONFIG_DEVTMPFS`, `CONFIG_TMPFS` and `CONFIG_BLK_DEV_INITRD`,
- for the root file system also `CONFIG_VIRTIO_BLK`, `CONFIG_EROFS_FS` and `CONFIG_EROFS_FS_ZIP`
  (LZ4) built in.

Distribution kernels such as Debian or LinuxKit build vsock as a module and do not work.

Do not commit kernels, root file system or initramfs images.

## Benchmark (real VM, opt-in)

`benches/vm/` measures VM cold start and wake (pause/resume, save/restore) through this crate,
with per-phase timings, booting the rootfs (`--root initramfs`: the initramfs). Run it with
`cargo xtask bench-vm` (same kernel and rootfs lookup and signing as
`vm-test`, optimized build); options: `cargo xtask bench-vm --help`. Definitions:
`bench/methodology.md`; results and where the time goes: `bench/vm.md`. The console-log parser
of the benchmark is unit-tested by `tests/bench_vm_parse.rs`.

`benches/net/` measures host ↔ guest network throughput (#22): TCP over a `Network::Nat` device
through `hafen-init`'s DNAT rule and without it, and vsock, against the test-only
`guest/hafen-netbench` server. Run it with `cargo xtask bench-net` (same kernel lookup and
signing; it boots the network benchmark initramfs, not the rootfs); options:
`cargo xtask bench-net --help`. Results and analysis: `bench/network.md`. Its scenario logic is
unit-tested by `tests/bench_net_scenario.rs`.

`benches/fs/` measures bind mounts over virtiofs (#43): a 1 GiB read and an `npm install`-like
workload in the guest against the same work natively, and `stat` hits and misses, against the
test-only `guest/hafen-fsbench` server. Run it with `cargo xtask bench-fs` (same kernel lookup and
signing; it boots the file system benchmark initramfs); options: `cargo xtask bench-fs --help`.
Results and analysis: `bench/fs.md`.

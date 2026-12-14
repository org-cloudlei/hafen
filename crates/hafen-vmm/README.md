# hafen-vmm

Hypervisor abstraction for Hafen (`PLAN.md` chapters 6 and 7.2, ADR-004).

- `Hypervisor` / `VirtualMachine` traits: platform-independent, no macOS types. Configure CPUs,
  memory, kernel, initrd, kernel command line, disks, console, vsock, entropy and memory balloon;
  start, stop, pause, resume, query the state, wait for the stop and open vsock streams to guest
  ports. Errors are `VmmError`.
- `vz` (macOS only): the Virtualization.framework backend via `objc2-virtualization`. Every VM
  lives on its own serial dispatch queue; all framework calls run there.

The API is blocking; async code calls it via `tokio::task::spawn_blocking`.

```rust,ignore
use hafen_vmm::{BootConfig, Hypervisor, KernelCmdline, VirtualMachine, VmConfig};
use hafen_vmm::vz::VzHypervisor;

let mut boot = BootConfig::new("/path/to/Image");
boot.initrd = Some("/path/to/initramfs.cpio".into());
boot.cmdline = KernelCmdline::new().with("HAFEN_LOG", "debug")?;
let vm = VzHypervisor::new()?.create_vm(&VmConfig::new(boot))?;
vm.start()?;
let stream = vm.connect_vsock(hafen_guest_api::CONTROL_PORT)?;
```

To talk to `hafen-init`, use `hafen_guest_api::client::ControlClient` (feature `client`): its
`connect` retries `connect_vsock` with backoff while the guest boots and waits for `Hello`.

The process needs the `com.apple.security.virtualization` entitlement
(`crates/hafend/entitlements.plist`, `cargo xtask sign`).

## Boot test (real VM, opt-in)

`tests/boot.rs` boots a VM with a kernel and an initramfs that contains `hafen-init` as `/init`,
connects with `hafen_guest_api::client::ControlClient` (retry, `Hello` check), sends `Ping`,
`GetInfo` and `Shutdown`, and checks that the guest
powers the VM off by itself. It also covers pause/resume, a host stop and a restart. The tests are
`#[ignore]`d and do not run in CI, because they need a kernel and the entitlement.

```sh
cargo xtask vm-test --kernel /path/to/Image   # or: HAFEN_TEST_KERNEL=/path/to/Image cargo xtask vm-test
```

`vm-test` builds `hafen-init` (`cargo xtask guest`), packs the initramfs
(`cargo xtask initramfs` → `target/aarch64-unknown-linux-musl/dist/initramfs.cpio`), and runs
`cargo test -p hafen-vmm --test boot -- --ignored` with `xtask run-signed` as the cargo runner,
which signs the test binary with the entitlement before it starts.

### Kernel

Until Hafen builds its own kernel (#12), any arm64 kernel works that

- is an **uncompressed** arm64 `Image` (Virtualization.framework does not decompress; `file` says
  "Linux kernel ARM64 boot executable Image"),
- has `CONFIG_VIRTIO_PCI`, `CONFIG_VIRTIO_CONSOLE`, `CONFIG_VSOCKETS` and
  `CONFIG_VIRTIO_VSOCKETS` **built in** (`=y`): the initramfs contains no modules,
- has `CONFIG_DEVTMPFS`, `CONFIG_TMPFS` and `CONFIG_BLK_DEV_INITRD`.

Tested with the Kata Containers guest kernel 6.18.62 from the 38 MB "substrate" release tarball
(distribution kernels such as Debian or LinuxKit build vsock as a module and do not work):

```sh
mkdir -p ~/hafen-kernel && cd ~/hafen-kernel
curl -LO https://github.com/kata-containers/kata-containers/releases/download/4.4.0/kata-static-substrate-4.4.0-arm64.tar.zst
# sha256: 227cb3de0e98da47d5d9b3c48f263aa81e232345e6b1ce56de4dc374cf178e41
zstd -dc kata-static-substrate-4.4.0-arm64.tar.zst \
  | tar xf - ./opt/kata/share/kata-containers/vmlinux-6.18.62-211
mv opt/kata/share/kata-containers/vmlinux-6.18.62-211 Image && rm -rf opt
cargo xtask vm-test --kernel ~/hafen-kernel/Image
```

Do not commit kernels or initramfs images.

# Guest kernel

The Linux kernel of the Hafen VM: a pinned Linux LTS release with a minimal config of our own
(PLAN.md 7.3), built reproducibly in Docker.

```sh
cargo xtask kernel           # → target/kernel/Image (uncompressed arm64), config, System.map
cargo xtask kernel --verify  # build twice from scratch, fail unless both Images are identical
```

Needs Docker with arm64 Linux containers (OrbStack or Docker Desktop on Apple Silicon; the
`ubuntu-24.04-arm` runner in CI). A build takes about one minute on an M-series Mac. Kernel
binaries are never committed.

## Files

| Path | Purpose |
|---|---|
| `linux.env` | Kernel version, SHA-256 of the source tarball, fixed build time |
| `Dockerfile` | Build environment: Debian trixie pinned by digest, packages from a fixed snapshot.debian.org date |
| `config/*.config` | Config fragments, each option group commented |
| `scripts/build.sh` | The build (runs in the container) |
| `scripts/check-config.sh` | Fails the build if a fragment option did not end up in the final `.config` |

## Config

`make allnoconfig` with the fragments forced on top (`KCONFIG_ALLCONFIG`); Kconfig adds the
dependencies and defaults. Kconfig silently drops options whose dependencies are missing, so
`check-config.sh` compares every fragment line against the resolved `.config` and fails the
build on any difference. Everything is built in: no modules, no `modprobe` in the guest.

| Fragment | Contents |
|---|---|
| `00-base` | SMP, tickless idle, 4K pages, `/proc/config.gz`, printk timestamps, syscalls containers need (SysV IPC, mqueue, io_uring, keyrings, ...), initramfs (gzip/zstd), PL031 RTC |
| `10-vz` | Virtualization.framework hardware: PCI (generic ECAM, MSI), virtio-pci and -mmio, virtio-blk, -net, -console (`hvc0`), -vsock, -balloon, -rng, virtiofs |
| `20-init` | What `hafen-init` mounts and uses: proc, sysfs, devtmpfs, devpts, tmpfs, signalfd/epoll/eventfd, cgroup v2 |
| `30-containers` | Namespaces, cgroup v2 controllers (including `io.weight` through iocost), seccomp, `process_vm_readv`, loop, tun |
| `40-fs` | ext4, overlayfs, erofs (the read-only root file system from `guest/rootfs`) |
| `50-net` | bridge, veth, macvlan, ipvlan, vxlan; conntrack, NAT, nftables, xtables (iptables-nft and iptables-legacy), IPVS, tc-BPF |
| `60-bpf` | BPF syscall and JIT, cgroup BPF, XDP sockets, BTF, kprobes/uprobes/tracepoints/fentry |
| `70-rosetta` | `binfmt_misc` for Rosetta |

Cross-checked with moby's
[`contrib/check-config.sh`](https://github.com/moby/moby/blob/master/contrib/check-config.sh):
all "generally necessary" options are set. With containerd + youki in the guest (#44) the
config was checked against what they use: namespaces including cgroup and time namespaces,
cgroup v2 with the memory, pids, cpu, cpuset, io, hugetlb, perf_event and misc controllers and
BPF device control, seccomp filters, overlayfs on tmpfs and ext4 (`TMPFS_XATTR`), `memfd_create`
(youki re-executes itself from a sealed memfd), `pidfd`, keyrings and SysV IPC. Two options
were missing and were added in #44: `BLK_CGROUP_IOCOST` (without it `io.weight` does not exist
and `docker run --blkio-weight` fails) and `CROSS_MEMORY_ATTACH` (`process_vm_readv`, which
Docker's seccomp profile allows and debuggers use). `cargo xtask qemu-test` runs containers on
this kernel (guest/rootfs/README.md, "Self-test"). Deliberately left out for now: LSMs (AppArmor,
SELinux), IPsec/XFRM and crypto for encrypted overlay networks, btrfs (v1.x snapshots),
FTP/TFTP conntrack helpers, ACPI (VZ's Linux boot loader passes a device tree), AArch32 compat.

To change the config, edit a fragment and run `cargo xtask kernel`. `make menuconfig` is not
part of the workflow; read `target/kernel/config` to see the resolved result.

## Reproducibility

The same inputs give a bit-for-bit identical `Image`:

- Source tarball verified against `KERNEL_SHA256` (from kernel.org's signed `sha256sums.asc`).
- Build image pinned by digest; compiler, binutils and pahole come from a fixed Debian snapshot.
- `SOURCE_DATE_EPOCH`, `KBUILD_BUILD_TIMESTAMP`, `KBUILD_BUILD_USER`, `KBUILD_BUILD_HOST` and
  `KBUILD_BUILD_VERSION` are fixed; locale, time zone, umask and build path are the same in
  every container; every build starts from a freshly extracted tree.

`--verify` runs a second build with a different number of make jobs and compares the results.
The `Guest kernel` CI workflow does the same on every change under `guest/kernel/` (or when
started by hand) and uploads the Image as an artifact.

Reference for Linux 6.18.68 with the config in this directory (#44: one build on an x86-64
host emulating arm64; the `Guest kernel` CI workflow checks reproducibility natively):

```
514b44c001e647ef2a82e3caaff8eb46b27b322d160aa65c262800bbaa688f48  Image
```

## Numbers

Input for the cold start goal (#16, ≤ 150 ms). The table is from #16, at `CONFIG_HZ=250`; the
size is unchanged at 1000 Hz (#99), the boot times are not (see below):

| Metric | Value |
|---|---|
| `Image` size (uncompressed) | 17.1 MiB (17 920 008 bytes; 17 848 328 before #44 added iocost and cross-memory attach) |
| of that `.text` / `.BTF` | 8.2 MiB / 3.0 MiB |
| Build time (M-series Mac, 18 jobs) | ~50 s (x86-64 host emulating arm64, 16 jobs: ~21 min) |
| Kernel boot to `Run /init as init process` (VZ, kernel clock) | median 62 ms (51–182 ms) |
| `hafen-init` start to "control channel listening" | 10–24 ms (the cgroup2 mount alone takes ~11 ms) |
| `Hello` on vsock, measured on the host from VM start | median 265 ms (233–370 ms) |
| VM stopped by the guest after a `Shutdown` request, from VM start | median 286 ms (273–404 ms) |

Boot numbers: seven runs of `cargo xtask vm-test` with this kernel (the VZ VM test from #15) on
an Apple Silicon Mac with other work running (Docker VM, builds), 2026-12-14; the spread is
noise from that load, not a controlled benchmark. Kernel-side times come from the printk and
hafen-init timestamps in the boot log. The console (`hvc0`) only shows messages from about
54 ms on, once virtio-console is up; earlier ones are not replayed.

Since #16, `cargo xtask bench-vm` measures this properly; results and the breakdown are in
`bench/vm.md` (cold start p50 155 ms without console and with a 1 ms connection retry). The
`Hello` figure above is higher mainly because `vm-test` used `RetryPolicy`'s old default
backoff (10 ms, doubling; 1 ms since #98) and a console. Of the kernel's time to `/init`, about
37 ms was virtio-pci probing: each device waits two jiffies (`msleep(1)`) in `vp_reset()`, 8 ms
at `CONFIG_HZ=250`. Since #99 the kernel runs at 1000 Hz (2 ms per device): kernel clock 0 to
`Run /init` with console is 22 ms p50, and the cold start 115 ms p50 (`bench/vm.md`, "Update
(#99)"). Idle cost is unchanged (`NO_HZ_IDLE`).

## Updating

1. Kernel: pick the newest longterm release on kernel.org, update `KERNEL_VERSION` and
   `KERNEL_SHA256` (from `sha256sums.asc`), set `SOURCE_DATE_EPOCH` to its release day.
2. Build image: update the digest (Dependabot does this monthly) and `SNAPSHOT` together.
3. `cargo xtask kernel --verify`, fix any `check-config.sh` failures, update the reference
   hash and the numbers above.

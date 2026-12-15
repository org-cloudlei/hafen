# Guest root file system

The root file system of the Hafen VM (PLAN.md 6 and 7.3): a read-only **erofs** image that
contains `hafen-init` and nothing it does not need, built reproducibly in Docker.

```sh
cargo xtask rootfs           # → target/rootfs/rootfs.erofs, rootfs.erofs.sha256, manifest.txt
cargo xtask rootfs --verify  # build twice from scratch, fail unless both images are identical
```

Needs Docker with arm64 Linux containers (OrbStack or Docker Desktop on Apple Silicon; the
`ubuntu-24.04-arm` runner in CI). The build compiles `hafen-init` itself, inside the container,
so the image does not depend on the host toolchain. Images are never committed.

## Boot

The rootfs is attached as the **first** virtio-blk disk, read-only, and the kernel mounts it as
`/` before it starts any user space:

```
kernel: target/kernel/Image   initrd: none   disk 0: rootfs.erofs (read-only)
cmdline: root=/dev/vda rootfstype=erofs ro
```

The kernel runs `/sbin/init` (→ `/sbin/hafen-init`) as PID 1, which mounts the kernel file
systems and tmpfs over the read-only root (`guest/hafen-init/src/mounts.rs`).

This is how `hafend` boots by default (#105): `~/.hafen/vm/Image` plus `~/.hafen/vm/rootfs.erofs`
(`--kernel`, `--rootfs`). In `hafen-vmm`, `GuestRoot::Erofs` adds the image as disk 0
(read-only) and the root parameters to the command line (`KernelCmdline::push_erofs_root`, on
top of `guest_defaults()`); `GuestRoot::Initramfs` boots the test initramfs instead, without
them. Install a fresh build for `hafend`:

```sh
cargo xtask kernel && cargo xtask rootfs     # both need Docker
mkdir -p ~/.hafen/vm && cp target/kernel/Image target/rootfs/rootfs.erofs ~/.hafen/vm/
```

The test initramfs (`cargo xtask initramfs`, no Docker) stays the quickest way to try a new
`hafen-init`: `hafend --initramfs <cpio>` boots it instead of the root disk. `cargo xtask vm-test`
and `cargo xtask bench-vm` use the image in `target/rootfs/` (or `--rootfs <image>`) and do not
rebuild it: run `cargo xtask rootfs` again after changing `hafen-init`.

Checked under Virtualization.framework (`cargo xtask vm-test`, macOS 27.2): `VFS: Mounted root
(erofs filesystem) readonly`, `Run /sbin/init as init process`, every `hafen-init` mount
succeeds, the control channel answers, pause/resume and save/restore work with the disk
attached, and 200 of 200 boots with a console attached started cleanly (no repeat of the console
race from #99). Cold start: ≈ 3 ms slower than the initramfs (120.8 vs. 117.9 ms p50), see
`bench/vm.md`, "Update (#105)". Earlier, under QEMU (`-M virt`, TCG, virtio-blk-pci +
virtconsole), the same boot worked as well.

The image must not change while a saved VM state refers to it (`hafen-vmm` save/restore): the
restored guest's page cache describes the old image. Replace it only with the VM stopped and
without restoring an older state.

## Format: why erofs, and not an initramfs or ext4

| | initramfs (cpio) | ext4 image | **erofs image** |
|---|---|---|---|
| Memory | whole tree unpacked into RAM, never reclaimable | page cache, reclaimable | page cache, reclaimable; only touched blocks are read |
| Boot cost | unpack everything on every boot | mount | mount (no journal, no replay) |
| Writable | yes (tmpfs) | yes, so it can drift or break | no: the guest cannot change its own system |
| Size | compressed archive | uncompressed, plus metadata | LZ4-compressed |
| Reproducible build | yes (our `cpio.rs`) | hard (`mke2fs -d` hash seeds, timestamps) | yes (`mkfs.erofs -T -U --all-root`) |

The deciding point is the next step (#44, containerd + youki, ADR-005/006): their binaries add
tens of MiB. In an initramfs all of that stays resident in every VM; on erofs it is ordinary
page cache that the balloon can hand back to macOS. A read-only root also keeps the guest system
identical to what was shipped; it is replaced as a whole when Hafen updates. Writable state
does not belong on it:

- `/run`, `/tmp`, `/dev/shm`: tmpfs (mounted by `hafen-init`).
- Container data (`/var/lib/containerd`, images, snapshots, volumes): a separate ext4 data
  disk, `/dev/vdb` (#44 and the storage work; ext4 and overlayfs are already in the kernel).

VZ only boots a kernel plus an optional initrd; it has no boot loader for a disk. Booting
straight from the erofs disk keeps the initrd slot empty, so there is no `switch_root` step in
`hafen-init`. The kernel needs `CONFIG_EROFS_FS` and `CONFIG_EROFS_FS_ZIP` built in
(`guest/kernel/config/40-fs.config`).

## Contents

Everything in the image, and why it is there (`target/rootfs/manifest.txt` lists the build
output):

| Path | Why |
|---|---|
| `/sbin/hafen-init` | PID 1: mounts, zombie reaping, signals, vsock control channel, power-off. Static (musl), `dist` profile, debug info stripped, symbols kept for readable panics |
| `/sbin/init` → `hafen-init` | The kernel's default init path, so the command line needs no `init=` |
| `/dev/console` (c 5:1) | The kernel opens it for PID 1's stdin/stdout/stderr **before** `hafen-init` mounts devtmpfs; without it the boot log of `hafen-init` is lost |
| `/dev`, `/proc`, `/sys`, `/run`, `/tmp` | Mount points of `hafen-init`. The root is read-only, so they must exist in the image (`/dev/pts`, `/dev/shm` and `/sys/fs/cgroup` live inside other mounts) |

**No tools yet.** `hafen-init` does everything with system calls and starts no programs, so a
shell, busybox or coreutils would only add size and attack surface. Each later addition gets a
row in the table above with its reason. Expected with #44 (not added here):

- `containerd`, `containerd-shim-runc-v2` and `youki` (static) under `/usr/bin`.
- A mount point for the data disk (e.g. `/var/lib/containerd`), since the root is read-only.
- CA certificates (`/etc/ssl/certs/ca-certificates.crt`) for registry pulls, and
  `/etc/resolv.conf` as a link into `/run` so the guest's resolver can be set at run time.
- Something that formats the data disk on first boot (`mke2fs`), unless the host ships a
  pre-formatted image; macOS has no ext4 tools.

`nft` for published ports (#21) would be another candidate; #21 decides whether it uses the
tool or talks netlink directly.

## Files

| Path | Purpose |
|---|---|
| `rootfs.env` | Fixed build time (`SOURCE_DATE_EPOCH`) and file system UUID |
| `Dockerfile` | Build environment: `rust` image pinned by digest (same Rust as `rust-toolchain.toml`), erofs-utils from a fixed snapshot.debian.org date |
| `scripts/build.sh` | The build (runs in the container): compile `hafen-init`, stage the tree, `mkfs.erofs`, `fsck.erofs` |

## Reproducibility

The same inputs give a bit-for-bit identical `rootfs.erofs`:

- `hafen-init` is compiled in the container from `Cargo.lock` (`--locked`) with the pinned
  toolchain, always into a fresh target directory, with the same source, cargo home and target
  paths in every build, so embedded paths match.
- Build image pinned by digest; erofs-utils from a fixed Debian snapshot.
- `mkfs.erofs` gets a fixed build time for the superblock and every inode (`-T`, `--all-time`),
  a fixed UUID (`-U`), root ownership for every file (`--all-root`) and no xattrs (`-x-1`).
  Directory entries are sorted by erofs itself.
- Locale, time zone and umask are fixed.

`--verify` runs a second build with a different number of jobs (cargo and mkfs workers) and
compares the images. The `Guest rootfs` CI workflow does the same on every change to the rootfs,
`hafen-init`, `hafen-guest-api` or the toolchain, and uploads the image as an artifact.

The image hash changes with every change to `hafen-init`, so the reference below documents one
point in time; CI is what enforces reproducibility.

Reference (2026-12-15: `hafen-init` as of commit 0b6f3c2, Rust 1.100.1, erofs-utils 1.8.6;
`--verify` on an Apple Silicon Mac, OrbStack):

```
a348c38037e5e3835e664fd1d89abc14cefc8993f720ee410b611fa4edc98a99  rootfs.erofs
```

## Numbers

| Metric | Value |
|---|---|
| `rootfs.erofs` (LZ4HC, 4 KiB blocks) | 900 KiB (921 600 bytes) |
| `hafen-init` in it, uncompressed | 1.52 MiB (1 598 240 bytes) |
| Build time (`--verify`, x86-64 host emulating arm64, 16 jobs) | ~9 min per build, almost all of it compiling `hafen-init` (fat LTO) |

## Updating

1. Rust: when `rust-toolchain.toml` changes, update the `rust` tag, digest and
   `RUSTUP_TOOLCHAIN` in the `Dockerfile` in the same PR. Dependabot only proposes new digests of
   the same tag.
2. erofs-utils: update `SNAPSHOT` in the `Dockerfile`.
3. `cargo xtask rootfs --verify`, then update the reference hash and the numbers above.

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
systems and tmpfs over the read-only root (`guest/hafen-init/src/mounts.rs`). `hafend` does not
boot this configuration yet; `cargo xtask vm-test` still uses the test initramfs
(`cargo xtask initramfs`), which stays the quickest way to try a new `hafen-init`.

Checked so far under QEMU (`-M virt`, TCG emulation, virtio-blk-pci + virtconsole) with the
kernel from `cargo xtask kernel`: `erofs (device vda): mounted`, `VFS: Mounted root (erofs
filesystem) readonly`, `Run /sbin/init`, then every `hafen-init` mount succeeds and the control
channel listens on vsock port 1024. The VZ boot on a Mac is still to be done.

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

Reference (2026-12-14: `hafen-init` as of commit 8544446, Rust 1.100.1, erofs-utils 1.8.6):

```
4dc4306b71569589926367e9d0baaccf15c98a89dc64d9e260f1e259e9721fe4  rootfs.erofs
```

## Numbers

| Metric | Value |
|---|---|
| `rootfs.erofs` (LZ4HC, 4 KiB blocks) | 856 KiB (876 544 bytes) |
| `hafen-init` in it, uncompressed | 1.45 MiB (1 516 424 bytes) |
| Build time (`--verify`, x86-64 host emulating arm64, 16 jobs) | ~9 min per build, almost all of it compiling `hafen-init` (fat LTO) |

## Updating

1. Rust: when `rust-toolchain.toml` changes, update the `rust` tag, digest and
   `RUSTUP_TOOLCHAIN` in the `Dockerfile` in the same PR. Dependabot only proposes new digests of
   the same tag.
2. erofs-utils: update `SNAPSHOT` in the `Dockerfile`.
3. `cargo xtask rootfs --verify`, then update the reference hash and the numbers above.

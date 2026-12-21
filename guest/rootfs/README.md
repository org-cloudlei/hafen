# Guest root file system

The root file system of the Hafen VM (PLAN.md 6 and 7.3): a read-only **erofs** image with
`hafen-init`, containerd, youki and `buildkitd` (ADR-005/006, #52) and nothing they do not
need, built
reproducibly in Docker.

```sh
cargo xtask rootfs           # → target/rootfs/rootfs.erofs, rootfs.erofs.sha256, manifest.txt,
                             #   plus the data disk template data.ext4 and the test image selftest.erofs
                             #   and selftest.tar
cargo xtask rootfs --verify  # build twice from scratch, fail unless all images are identical
cargo xtask qemu-test        # run the container self-test under QEMU (see "Self-test" below)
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

The deciding point was the next step (#44, containerd + youki, ADR-005/006): their binaries add
tens of MiB. In an initramfs all of that stays resident in every VM; on erofs it is ordinary
page cache that the balloon can hand back to macOS. A read-only root also keeps the guest system
identical to what was shipped; it is replaced as a whole when Hafen updates. Writable state
does not belong on it:

- `/run`, `/tmp`, `/dev/shm`: tmpfs (mounted by `hafen-init`). containerd's state
  (`/run/containerd`) and youki's live here.
- Container data (`/var/lib`, with containerd's root `/var/lib/containerd`: content store,
  overlayfs snapshots; volumes; `buildkitd`'s root `/var/lib/buildkit` with the build cache):
  see "Writable state" below.

VZ only boots a kernel plus an optional initrd; it has no boot loader for a disk. Booting
straight from the erofs disk keeps the initrd slot empty, so there is no `switch_root` step in
`hafen-init`. The kernel needs `CONFIG_EROFS_FS` and `CONFIG_EROFS_FS_ZIP` built in
(`guest/kernel/config/40-fs.config`).

## Writable state: data disk or tmpfs (#44, #113)

`hafen-init` mounts one writable file system on `/var/lib`, the only writable place besides the
tmpfs mounts:

| Kernel command line | `/var/lib` | Lifetime |
|---|---|---|
| `hafen.data=/dev/vdb` (what `hafend` passes) | that disk, ext4 | persistent |
| (nothing: `hafend --no-data-disk`, the test initramfs) | tmpfs | until the VM stops |

The device is named explicitly instead of probing `/dev/vdb`: the VM tests attach unrelated
scratch disks, and a guest must never mount (or format) a disk the host did not mean as its data
disk. If the disk cannot be mounted (not formatted, wrong file system), `hafen-init` logs an
error and falls back to the tmpfs, so containers still run; `GetInfo` reports it
(`DataDiskStatus`, state `FAILED` with the error) and `hafen status`/`hafen doctor` show it. At
shutdown it unmounts container mounts and then `/var/lib`, so the ext4 needs no journal recovery
at the next boot (`cargo xtask qemu-test` checks that).

**Who formats the disk: the build.** `cargo xtask rootfs` builds `data.ext4`, an empty, sparse
1 GiB ext4 image (`mke2fs` with fixed UUID, hash seed and time, so it is reproducible);
`cargo xtask install-vm` installs it as `~/.hafen/vm/data.ext4`. On its first start `hafend`
clones it to `~/.hafen/vm/data.img` (`std::fs::copy` is `clonefile` on APFS: instant, stays
sparse), sets the image's length to the configured size (`--data-size`, 64 GiB by default; only
the apparent size changes), attaches it writable after the root disk and passes `hafen.data=`.
It never replaces or reformats an existing image: one that is not ext4 is not attached. A larger
`--data-size` grows an existing image at the next start, a smaller one is ignored. The guest
needs no `mke2fs` (e2fsprogs: ~1 MiB of tools and GPL code in the image) and macOS needs no ext4
tools. Formatting in the guest on first boot was rejected: it needs `mke2fs` in the read-only
image and a rule for when a disk may be formatted, which is exactly what must never go wrong.

**Growing.** Before mounting, `hafen-init` reads the ext4 super block (block size and count) and
the disk's size (`/sys/class/block/vdb/size`); after mounting, if the disk is larger, it grows
the file system online with the `EXT4_IOC_RESIZE_FS` ioctl (no `resize2fs` in the image). The
template's `resize_inode` reserves enough group descriptor blocks for 1024 times its size.
Measured under VZ: 1 GiB → 64 GiB in 42 ms at boot. The image stays sparse: 2.8 MiB allocated
for a fresh 64 GiB disk, unchanged after two idle minutes (the inode tables of the new groups
are not written out).

**Space reclamation (PLAN.md 5.3).** Virtualization.framework's virtio-blk passes discard
through (`queue/discard_max_bytes` is non-zero under VZ) and punches holes into the image file.
`hafen-init` mounts the disk with `discard` when the device supports it, so ext4 discards freed
blocks when their transaction commits; no `fstrim` timer runs. Measured: pulling
`python:3.13-slim` grew the image from 2.8 MiB to 140 MiB on the host; after `docker rmi` it
was back at 12 MiB within ten seconds.

**Save/restore.** A saved VM state describes the disk as it was. Like `rootfs.erofs`, the image
must not change (nor be grown) between `save_state` and `restore_state`; `hafend` does not save
VM states yet. While a VM runs, Virtualization.framework holds an exclusive lock on the image,
so a second `hafend` finds it locked and does not attach it.

## Network: the uplink

`hafend` gives the VM one virtio-net device behind Virtualization.framework's NAT
(`Network::Nat`, no entitlement). `hafen-init` brings up `lo` and `eth0` on a thread of its
own, gets an IPv4 lease from macOS `bootpd` by DHCP, sets the address and netmask, the default
route via the router (option 3) and writes `/run/resolv.conf` from the DNS servers (option 6;
`/etc/resolv.conf` links there). It logs one line, for example

```
network configured interface=eth0 address=192.168.64.5/24 gateway=192.168.64.1 dns=192.168.64.1
```

and renews the lease at T1 (option 58, default half the lease time), unicast to the server until
T2 and broadcast after; failed attempts back off from 1 s to 60 s. That is enough for
containerd to pull images from Docker Hub (HTTPS, CA bundle below) and from a registry on the
Mac at the gateway address. Container networking (bridges, `docker run -p`) is separate work.

Checked under VZ (macOS 27.2): the lease arrives 0.15 to 0.3 s after boot (the first DISCOVER
is retransmitted after 250 ms); `cargo xtask vm-test` asserts the line above. In a manual run
with a throwaway self-test disk, busybox `nslookup registry-1.docker.io` resolved through
192.168.64.1, `ctr images pull docker.io/library/hello-world:latest` (HTTPS, verified against
the CA bundle) and `ctr run` worked, and so did a plain-HTTP pull from a `registry:2` on the Mac
at `192.168.64.1:5055`.

## Contents

Everything in the image, and why it is there (`target/rootfs/manifest.txt` lists the build
output):

| Path | Why |
|---|---|
| `/sbin/hafen-init` | PID 1: mounts, zombie reaping, signals, vsock control channel, power-off. Static (musl), `dist` profile, debug info stripped, symbols kept for readable panics |
| `/sbin/init` → `hafen-init` | The kernel's default init path, so the command line needs no `init=` |
| `/dev/console` (c 5:1) | The kernel opens it for PID 1's stdin/stdout/stderr **before** `hafen-init` mounts devtmpfs; without it the boot log of `hafen-init` is lost |
| `/dev`, `/proc`, `/sys`, `/run`, `/tmp` | Mount points of `hafen-init`. The root is read-only, so they must exist in the image (`/dev/pts`, `/dev/shm` and `/sys/fs/cgroup` live inside other mounts) |
| `/var/lib` | Mount point of the writable data file system (data disk or tmpfs, see above); `/var` itself stays read-only |
| `/usr/bin/containerd` | containerd (ADR-005): image store, snapshots, container lifecycle. Started and restarted by `hafen-init`. Official static arm64 release |
| `/usr/bin/containerd-shim-runc-v2` | The shim containerd starts per container; it drives the OCI runtime and stays the container's parent. Same release |
| `/usr/bin/youki` | The OCI runtime (ADR-006). Built from the official 0.8.0 source as upstream builds its static aarch64 musl release, plus four patches (see below) |
| `/usr/bin/runc` → `youki` | The runc v2 shim runs `runc` from `PATH`. The link makes youki the runtime for every client without per-client options, and there is no other runtime in the image (ADR-006: one runtime path) |
| `/usr/bin/buildkitd` | BuildKit's daemon (#52): `docker build`, `docker buildx` and Compose builds through the Docker API's `/grpc`, `/session` and `/build`. Started by `hafen-init` on the host's first connection to `BUILDKIT_PORT`, then supervised like containerd. Official static arm64 release; only this binary of it, see "BuildKit" below |
| `/etc/buildkit/buildkitd.toml` | `buildkitd`'s configuration (`files/etc/buildkit/buildkitd.toml`): the containerd worker in namespace `moby`, root on the data disk, the socket `hafen-init` relays to |
| `/etc/containerd/config.toml` | containerd's configuration (`files/etc/containerd/config.toml`): defaults plus the plugins Hafen does not use switched off (CRI, other snapshotters, NRI, tracing) |
| `/Users` (empty) | Mount point of `hafend`'s default virtiofs share. A project such as `/Users/me/app` can also be shared on its own. The guest uses a tmpfs on the empty directory to create the mount point without exposing the parent on the Mac (#43). |
| `/etc/resolv.conf` → `/run/resolv.conf` | The resolver configuration for containerd's image pulls (Go's resolver reads it). `hafen-init` writes `/run/resolv.conf` from the DHCP lease (option 6, the NAT gateway under VZ); the link keeps the root read-only |
| `/etc/hosts` | `localhost` for 127.0.0.1 and ::1 (`files/etc/hosts`). Go's resolver consults it before DNS (no `/etc/nsswitch.conf` means "files, then DNS") |
| `/etc/ssl/certs/ca-certificates.crt` | The Mozilla roots enabled by Debian's `ca-certificates` package in the pinned snapshot. Both containerd and `hafen-init`'s registry connections (`REGISTRY_PORT`, rustls) use this bundle to verify HTTPS connections to registries. |

**No shell or other tools.** `hafen-init` does everything with system calls and starts only
containerd and, on demand, `buildkitd`, so a shell, busybox or coreutils would only add size and attack surface. `ctr` (the
containerd CLI, 21 MiB) is not in the image either: nothing in the guest calls it, and the host
will talk to containerd's API (#37/#38). Each later addition gets a row in the table above with
its reason. No DHCP client or `ip` tool either: `hafen-init` configures the uplink itself
(DHCP, address, default route, `/run/resolv.conf`; `guest/hafen-init/src/uplink.rs`), and
published ports use nfnetlink directly instead of `nft` (#21).

### containerd, youki and the CA certificates

| | Version | License | Source | Verified by |
|---|---|---|---|---|
| containerd, containerd-shim-runc-v2 | 2.4.3 | Apache-2.0 | `containerd-static-2.4.3-linux-arm64.tar.gz` from the GitHub release | SHA-256 from the release's `.sha256sum` file, pinned in `rootfs.env` |
| buildkitd | 0.35.2 | Apache-2.0 | `buildkit-v0.35.2.linux-arm64.tar.gz` from the GitHub release; only `bin/buildkitd` is extracted | SHA-256 of the archive as published with the release (GitHub's asset digest), pinned in `rootfs.env` |
| youki | 0.8.0 (commit `696ed8c`) + `youki/sigpipe.patch`, `youki/exec-seccomp.patch`, `youki/paused-signal.patch` and `youki/proc-mount-check.patch` | Apache-2.0 (including patches) | GitHub's archive of the `v0.8.0` tag; its Rust dependencies from youki's `Cargo.lock` (`--locked`), libbpf from the `libbpf-sys` crate | SHA-256 of the archive and the commit in its pax header, pinned in `rootfs.env`; crates by the lock file's checksums |
| libseccomp (linked into youki) | 2.6.0 | LGPL-2.1-only | `libseccomp-2.6.0.tar.gz` from the GitHub release | SHA-256 from the release's `.SHA256SUM` file, pinned in `rootfs.env` |
| libelf of elfutils (linked into youki, for libbpf) | 0.193 | LGPL-3.0-or-later or GPL-2.0-or-later | `elfutils-0.193.tar.bz2` from sourceware.org | SHA-256 of the tarball (its SHA-512 matches the release's `sha512.sum`), pinned in `rootfs.env` |
| zlib (linked into youki, for libelf and libbpf) | 1.3.1 | Zlib | `zlib-1.3.1.tar.gz` from zlib.net | SHA-256 published by zlib.net, pinned in `rootfs.env` |
| libbpf (linked into youki, the cgroup v2 device filter) | 1.7.0 | LGPL-2.1-only OR BSD-2-Clause | Vendored in the `libbpf-sys` 1.7.1+v1.7.0 crate (its `vendored-libbpf` feature, as in the release), built by the crate | The crate's checksum in youki's `Cargo.lock` |
| musl libc (linked into youki and `hafen-init`) | Rust's self-contained musl for `aarch64-unknown-linux-musl`; the C libraries above compile against Debian's `musl-dev` 1.2.5 headers (`musl-gcc` from `musl-tools`) | MIT | Rust toolchain of the pinned build image; Debian packages from the fixed snapshot | Image digest; apt's signature check |
| CA certificates (`ca-certificates.crt`) | Debian `ca-certificates` from the `Dockerfile`'s snapshot | MPL-2.0 (Mozilla's certificate data; the package's GPL scripts are not shipped) | Debian package in the build image, from the fixed snapshot.debian.org date | apt's signature check of the snapshot's Release files |

Both are statically linked, so the image needs no libc or loader. `scripts/build.sh` downloads
every input once into `target/rootfs/cache/downloads` (crates into `target/rootfs/cache/cargo`)
and checks the pinned checksum on every build. The official youki release links the same
libraries statically (libseccomp and libbpf's libelf and zlib); the LGPL ones can be relinked
from this build, which is complete and reproducible from the pinned sources.

**youki from source (#36), until upstream fixes it.** youki is a Rust program, and the Rust
runtime ignores `SIGPIPE` when it starts; youki 0.8.0 executes the container's process (the
initial one and every `exec`) without restoring it, and an ignored signal stays ignored across
`execve`. Containers then start with `SIGPIPE` ignored, where runc (Docker) leaves the default:
a BusyBox `yes | head` writes forever after `head` is gone (Moby's
`TestLogsFollowSlowStdoutConsumer` hung on it). No youki release restores it, so
`scripts/youki.sh` builds the tagged source as upstream builds its release (`cargo build
--release --bin youki` in the workspace: seccomp, systemd, cgroup v1 and v2 and the eBPF device
filter, as in the release) with `youki/sigpipe.patch`, which resets `SIGPIPE` to its default
action in libcontainer's init process right before the payload's `execve` (a failure is logged,
as for the rest of the setup there).

**Seccomp on exec (#119).** The runtime reconstructs the Linux configuration for each
additional process. `youki/exec-seccomp.patch` keeps the container's resolved profile in
that configuration. The regular process setup then applies it just as it does at startup.
The signed VM test checks the default filter, an unconfined container and a custom profile
with and without privileged mode. Moby's `TestSeccomp` checks the same behavior through
the Docker API.

**Signals while paused.** After a signal to the init process, youki 0.8.0 saves the state as
`Stopped` even if the cgroup is still frozen. Its next status check reports the live process as
`Running` and refuses to resume it. `youki/paused-signal.patch` preserves `Paused` so that a stop
can deliver its pending signal after thawing. A dead process is still detected on refresh.
The VM exercise in `crates/hafen-api-docker/tests/containerd/pause.rs` checks both a normal
stop and a notification followed by an explicit resume.

**Mounts inside `/proc`.** runc refuses every mount inside `/proc` except a fresh procfs on
`/proc` and the entries lxcfs emulates (`checkProcMount`); youki 0.8.0 checks only proc and sysfs
mounts, and only the destination as written. `youki/proc-mount-check.patch` runs youki's own
`check_proc_mount` for every mount, and again on the target the mount is moved onto, resolved
inside the root file system, so a symbolic link in the image cannot lead a volume or bind mount
into `/proc` (Moby's `TestMountIntoProc`). `hafend` refuses such destinations before it creates
the task as well.

The C libraries come from their release tarballs, built for musl with Debian's `musl-gcc`
(only libelf of elfutils: its tools need argp, fts and obstack, which musl lacks). Upstream's
open pull request youki-dev/youki#3760 resets every signal at the same place. Remove each patch when
a release handles its case. Once a release also preserves the paused state,
restores SIGPIPE and retains seccomp on exec, return to the release binary (`youki-<version>-aarch64-musl.tar.gz` with its
SHA-256 in `rootfs.env`, as before #36), drop `scripts/youki.sh`, `youki/` and the build
packages it needs (`musl-tools`, `make`, `patch`, `gperf`, `pkg-config`, `bzip2`), and keep the
signal, pause and seccomp regression tests.

Official release binaries otherwise, instead of building from source: their checksums are published (for
containerd), they are what upstream tests, and the build stays fast. A build from source with
only the plugins Hafen uses (Go build tags) could shrink containerd by a third; it would need a
pinned Go toolchain in the build image and its own reproducibility check, so it waits until the
size matters.

How containers run: client → containerd (gRPC on `/run/containerd/containerd.sock`) →
`containerd-shim-runc-v2` → `runc` = youki → container. `hafen-init` starts containerd in the
cgroup `/system` with `PATH=/usr/sbin:/usr/bin:/sbin:/bin`, its output on the console, and
restarts it when it ends (100 ms back-off, doubling to 10 s, reset after a minute of uptime;
a timer that is only armed while containerd is down), with an empty signal mask: `hafen-init`
blocks every signal to read them from a signalfd, and a mask passed on would reach every
container through the shim and youki (#36). Container cgroups are created by youki
outside `/system` (`/default/<id>` for `ctr`, `/docker/<id>` for Docker clients). At shutdown
`hafen-init` uses that split: SIGTERM to every container process, wait for their cgroups to
empty for most of the grace period (inotify on `cgroup.events`), `cgroup.kill` for the rest,
then SIGTERM to containerd and the shims, and power-off. `GetInfo` on the control channel
reports containerd's state, PID, restart count and last exit.

## BuildKit (#52)

`buildkitd` runs only once something builds: `hafen-init` starts it on the host's first
connection to `BUILDKIT_PORT` (vsock 1029, from the host's CID only), relays each connection
byte for byte to `/run/buildkit/buildkitd.sock` (a connection waits up to 30 s while
`buildkitd` starts) and restarts it with containerd's back-off when it ends. It runs in the
`/system` cgroup like containerd. At shutdown its build containers stop with the other
containers, then it gets SIGTERM.

Its only worker is the containerd worker, in containerd's `moby` namespace with the
`overlayfs` snapshotter: built images are unpacked straight into the store the Docker API
serves (no export, no `docker load`), and build containers run through the runc v2 shim and
youki like every container (ADR-006). The OCI worker is off. The build cache and build history
live in `/var/lib/buildkit` on the data disk, so they survive VM and daemon restarts. Garbage
collection uses buildkitd's default limits, which depend on the disk's size. `docker builder prune`
(`POST /build/prune`) clears the cache on request.

**What the release brings that the image leaves out.** The release archive also has
`buildkit-runc`, CNI plugins, QEMU user-mode emulators (`buildkit-qemu-*`, GPL-2.0) and
`buildctl`. Only `buildkitd` is extracted. youki remains the only OCI runtime. Nothing in the guest
calls `buildctl` (the host speaks BuildKit's API directly). Without the CNI plugins (and the
`iptables` binary their masquerading needs), build steps share the guest's network namespace
(`networkMode = "host"`): they reach registries and the internet through the guest's uplink,
and, as with Docker's default build network, other containers' addresses. Mounts are their own
(no Docker or containerd socket, no virtiofs share, no host credentials), and the containerd
worker gives them containerd's default seccomp profile.

**Platforms.** buildkitd advertises `linux/arm64` and every emulator registered with
`binfmt_misc` when it starts; there is none yet. Multi-platform builds work as far as they need
no foreign code at build time: `COPY`, `ADD` and cross-compiling `FROM --platform=$BUILDPLATFORM`
stages produce real `linux/amd64` (or any other) images and indexes. A `RUN` step on a foreign
platform fails with `exec format error`. Emulation (Rosetta for Linux or QEMU through
`binfmt_misc`) is #53. Register it before `buildkitd` starts, and buildkitd detects it without a
configuration change.

## Self-test: containers without a network (#44)

`cargo xtask rootfs` also builds images for tests next to the rootfs, and the tests use the data
disk template. None of them ends up in `rootfs.erofs`:

| Image | Contents |
|---|---|
| `selftest.erofs` | `run` (the test script, `selftest/run`), busybox (static, Debian `busybox-static`) as its shell, `ctr` from the same containerd release, `seccomp-default.json` (Docker's default seccomp profile as `hafen-api-docker` puts it into a container's spec, kept current by its test `selftest_profile_is_current`), and a tiny OCI image `hafen.test/selftest:1` (busybox, `/etc/passwd` and `/etc/group` on one uncompressed layer, built by `scripts/oci-image.sh` with fixed timestamps) |
| `data.ext4` | The empty 1 GiB sparse ext4 data disk template (a product, see above); the self-test attaches copies of it with `hafen.data=` |
| `selftest.tar` | The same OCI image `hafen.test/selftest:1` as a plain OCI archive, for host-side tests that import it through containerd's transfer service (`crates/hafen-api-docker/tests/containerd.rs`) |

With `hafen.selftest=<disk>` on the kernel command line, `hafen-init` mounts that disk on
`/run/selftest` after starting containerd, runs `/run/selftest/run` and powers the VM off when
it ends (exit status 0 logs `selftest passed`). The script waits for containerd, imports the
image (no registry, no network) and runs containers with `ctr` through the runc v2 shim and
youki: output, exit status, PID and network namespace, an empty signal mask and `SIGPIPE` at its default action (a `yes | head` pipeline in a container and in an exec process), seccomp (Docker's default profile
blocks `unshare` with EPERM, which works without a filter), a memory limit and `io.weight`
in the container's cgroup, `youki list`/`youki state` showing the running container, a
containerd restart by `hafen-init` (SIGKILL) that the running container survives, stop and
removal. It leaves one container running that reports SIGTERM, so the following shutdown shows
containers stopping before containerd.

Two drivers boot it:

- `cargo xtask qemu-test`: QEMU (`qemu-system-aarch64`; HVF on a Mac, KVM on arm64 Linux,
  otherwise TCG emulation). Three boots: without a data disk (tmpfs), with a fresh copy of
  `data.ext4`, and with the same disk again (the image must still be there, and the
  file system must not need journal recovery). Console logs in `target/rootfs/qemu-test/`.
- `cargo xtask vm-test` on the Mac: `runs_containers_with_containerd_and_youki` in
  `crates/hafen-vmm/tests/boot.rs` does the same under Virtualization.framework (two boots with
  a data disk); `vm-test` passes the images from `target/rootfs/`. It also runs
  `runs_docker_containers_on_containerd` in `crates/hafen-api-docker/tests/containerd.rs`,
  which imports `selftest.tar` over vsock and drives the Docker container endpoints (users
  resolved from the image's `/etc/passwd` and `/etc/group`, an OOM kill included).

## Files

| Path | Purpose |
|---|---|
| `rootfs.env` | Fixed build time (`SOURCE_DATE_EPOCH`), file system UUIDs, CA bundle checksum, containerd, BuildKit and youki versions with their SHA-256, youki's commit, and the versions and SHA-256 of the C libraries youki links |
| `Dockerfile` | Build environment: `rust` image pinned by digest (same Rust as `rust-toolchain.toml`); erofs-utils, curl, ca-certificates (the image's CA bundle), musl-tools (`musl-gcc` for the C part of ring, the crypto under `hafen-init`'s rustls, and for youki's C libraries), youki's build tools, and for the test images busybox-static and e2fsprogs, from a fixed snapshot.debian.org date |
| `scripts/build.sh` | The build (runs in the container): compile `hafen-init`, fetch and verify containerd and BuildKit, build youki (`scripts/youki.sh`), stage the tree, `mkfs.erofs`, `fsck.erofs`; then the test images |
| `scripts/youki.sh` | Builds youki and the C libraries it links from their pinned sources (sourced by `build.sh`) |
| `youki/sigpipe.patch` | Restore the default signal action for container processes |
| `youki/exec-seccomp.patch` | Retain the container's seccomp profile for exec processes |
| `youki/paused-signal.patch` | Preserve a frozen container’s paused state when signaling its init process |
| `youki/proc-mount-check.patch` | Refuse mounts inside `/proc` for every mount type, as runc does |
| `files/` | Files copied into the image as they are (`/etc/containerd/config.toml`, `/etc/buildkit/buildkitd.toml`, `/etc/hosts`) |
| `selftest/run` | The container self-test script (on `selftest.erofs` only) |
| `scripts/oci-image.sh` | Builds the self-test's OCI image reproducibly |

## Reproducibility

The same inputs give a bit-for-bit identical `rootfs.erofs`:

- `hafen-init` is compiled in the container from `Cargo.lock` (`--locked`) with the pinned
  toolchain, always into a fresh target directory, with the same source, cargo home and target
  paths in every build, so embedded paths match.
- Build image pinned by digest; erofs-utils (and the test images' busybox and e2fsprogs) from
  a fixed Debian snapshot; containerd, BuildKit and youki pinned by version and SHA-256.
- Some container engines add local certificates to the builder's live trust store. The build
  runs `update-ca-certificates` in a fresh directory with empty local certificate and hook
  directories. This keeps the builder's trust store intact. The build verifies the staged
  bundle against `CA_BUNDLE_SHA256` in `rootfs.env` before making the guest image.
- `mkfs.erofs` gets a fixed build time for the superblock and every inode (`-T`, `--all-time`),
  a fixed UUID (`-U`), root ownership for every file (`--all-root`) and no xattrs (`-x-1`).
  Directory entries are sorted by erofs itself.
- Locale, time zone and umask are fixed.

`--verify` runs a second build with a different number of jobs (cargo and mkfs workers) and
compares `rootfs.erofs`, `data.ext4`, `selftest.erofs` and `selftest.tar`. The `Guest rootfs`
CI workflow does the same on every change to the rootfs, `hafen-init`, `hafen-guest-api`
or the toolchain. It uploads all four files, their checksums and the file manifest.
After unpacking the artifact, run `shasum -c rootfs.erofs.sha256 data.ext4.sha256 selftest.sha256`.

The image hash changes with every change to `hafen-init`, so the reference below documents one
point in time; CI is what enforces reproducibility.

Reference build for #36 and #119 on 2026-12-15, including nested shares and working directory creation.
`hafen-init` supervises containerd and relays the Docker socket, containerd and stdio. It supports
virtiofs shares, root file system reads, volume copy-up on worker threads, DHCP, online growth
and discard for the data disk, and bridge networks with the embedded DNS server. The image
includes the `/Users` mount point, containerd 2.4.3, youki 0.8.0 built from source with both patches,
the CA bundle and `/etc/hosts`.
Built with Rust 1.100.1 and erofs-utils 1.8.6 on an Apple Silicon Mac with OrbStack.
`--verify` compared independent builds with eight and four jobs. All four images matched byte for byte.

```
0114e1d0ab710442a86cb5dfae3cb7da8152ad776930413bdc210c28df43fd56  rootfs.erofs
73214bfbf76e43aefaddd5e44baa15181b987de68dd8ffc9e5a7b193cbe2497e  data.ext4
```

The single-job integration build on 2026-12-16 includes BuildKit 0.35.2, the paused
signal fix for youki and support for process lists, stats, file archives and exports.
These are the files used for the Mac integration exercises. The two-build comparison
above applies to the earlier revision.

```
944f50bde5d3a4f5c78506cd69c8921f232262640a6be7033fbb788643312581  rootfs.erofs
73214bfbf76e43aefaddd5e44baa15181b987de68dd8ffc9e5a7b193cbe2497e  data.ext4
```

## Numbers

| Metric | Value |
|---|---|
| `rootfs.erofs` (LZ4HC, 4 KiB blocks) | 71.2 MiB (74 706 944 bytes) with BuildKit, 29.0 MiB (30 441 472 bytes) before #52, 29.0 MiB (30 408 704 bytes) with the youki release binary (before #36), 28.2 MiB (29 548 544 bytes) before #129, 28.0 MiB (29 351 936 bytes) before #42, 28.0 MiB (29 335 552 bytes) before #41, 28.0 MiB (29 323 264 bytes) before #113, 27.9 MiB (29 302 784 bytes) before the stdio relay, 27.7 MiB (29 036 544 bytes) before the uplink, 900 KiB (921 600 bytes) before #44 |
| `hafen-init` in it, uncompressed | 3.72 MiB (3 900 960 bytes) in the integration build, 3.41 MiB (3 574 264 bytes; rustls and ring for registry connections, #129); 2.19 MiB (2 294 704 bytes) before #129, 1.88 MiB (1 967 816 bytes) before #42 |
| `/etc/ssl/certs/ca-certificates.crt`, uncompressed | 217 KiB (222 073 bytes, 148 roots) |
| `containerd`, uncompressed | 35.6 MiB (37 365 800 bytes) |
| `containerd-shim-runc-v2`, uncompressed | 7.7 MiB (8 061 088 bytes) |
| `buildkitd`, uncompressed | 72.1 MiB (75 653 961 bytes) |
| `youki`, uncompressed | 7.0 MiB (7 291 528 bytes) built from source; the release binary had 7.0 MiB (7 291 448 bytes) |
| `selftest.erofs` (tests only) | 13.7 MiB (14 319 616 bytes) |
| `selftest.tar` (tests only) | 2.1 MiB |
| `data.ext4` (data disk template) | 1 GiB apparent, 868 KiB allocated (sparse) |
| Build time (`--verify`, x86-64 host emulating arm64, 16 jobs) | ~9 min per build, almost all of it compiling `hafen-init` (fat LTO) |
| Build time (`--verify` on an Apple Silicon Mac, OrbStack, 18 and 2 jobs, warm download and crate cache) | 3 min 47 s for both builds; youki and its C libraries take about 80 s of a build with 8 jobs; one build with empty caches (all downloads and crates fetched) took 2 min 10 s |

The image is read through the page cache on demand (only touched blocks), so its size costs
disk space and download size, not resident memory up front. Under QEMU TCG emulation on an
x86-64 host, containerd reported "successfully booted in 0.45 s" (at log level `info`, with
other builds running), and one self-test boot (kernel, containerd, eight containers, a
containerd restart, shutdown) takes 12 to 16 s. VZ on Apple Silicon is much faster; `cargo
xtask bench-vm` on a Mac measures the effect of starting containerd on the cold start.

## Updating

1. Rust: when `rust-toolchain.toml` changes, update the `rust` tag, digest and
   `RUSTUP_TOOLCHAIN` in the `Dockerfile` in the same PR. Dependabot only proposes new digests of
   the same tag.
2. Update erofs-utils and the CA certificates by changing `SNAPSHOT` in the `Dockerfile`.
   If Debian changes the enabled roots, review the certificate changes and update the
   package version comment and `CA_BUNDLE_SHA256` in `rootfs.env`. Calculate the checksum
   from the isolated bundle produced by `scripts/build.sh`.
3. containerd, youki: update the version and SHA-256 in `rootfs.env` (containerd: the release's
   `.sha256sum` file; youki: `sha256sum` of the tag's source archive and the tag's commit, and
   check its license; drop the source build once all patches are obsolete,
   see above), then `cargo xtask qemu-test` (or `vm-test` on the Mac). The C libraries youki
   links follow what upstream's release links; update them with their published checksums.
4. BuildKit: update `BUILDKIT_VERSION` and `BUILDKIT_SHA256` in `rootfs.env` (the release
   asset's published SHA-256) together with `crates/hafen-buildkit/proto` (same tag), check the
   release notes for changes to the containerd worker's configuration, then run the build
   exercise (`tests/build/buildx.sh`) on the Mac.
5. `cargo xtask rootfs --verify`, then update the reference hash and the numbers above.

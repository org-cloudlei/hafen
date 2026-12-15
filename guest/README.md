# Guest VM

Everything that runs in the Linux VM. Target architecture: `aarch64-unknown-linux-musl`, statically linked.

- `hafen-init/`: PID 1 (Rust). Build: `cargo xtask guest`
  - Mounts `/proc`, `/sys`, `/dev`, `/dev/pts`, `/dev/shm`, `/run`, `/tmp` and cgroup v2 (`src/mounts.rs`), and `/var/lib` from the data disk named by `hafen.data=` (ext4) or as a tmpfs (`src/boot.rs`).
  - Starts containerd (ADR-005) in the cgroup `/system` and restarts it when it ends, with a back-off (`src/service.rs`, `src/supervisor.rs`). The runc v2 shim runs youki as `runc` (ADR-006).
  - Reaps zombies; `SIGTERM`/`SIGPWR` power off, `SIGINT` (Ctrl-Alt-Del) reboots, both after an orderly stop: containers first (SIGTERM to every container cgroup, most of the grace period, `cgroup.kill`), then containerd and its shims (SIGTERM, rest of the grace period, SIGKILL), then container mounts and the data disk are unmounted.
  - Serves the control channel on vsock port 1024 (`hafen-guest-api`, `proto/hafen/guest/v1/control.proto`): `Ping`, `GetInfo` (with containerd's status), `Shutdown`, `AddPortMappings`/`RemovePortMappings`/`ListPortMappings`.
  - Forwards vsock port 1025 byte for byte to containerd's gRPC socket `/run/containerd/containerd.sock`, so `hafend` speaks containerd's own API (`crates/hafen-containerd`). Each connection is relayed by two small threads that block in `read(2)` (`src/relay.rs`); PID 1's event loop only accepts.
  - Pairs clients of `/run/docker.sock` with connections from `hafend` on vsock port 1027 (`src/pid1/docker.rs`). A single byte signals a new client, followed by the raw Docker API stream. PID 1 waits in its existing poll loop, with relay threads only for active clients.
  - `hafen.selftest=<disk>` runs the container self-test from that disk and powers off when it ends (`rootfs/README.md`, "Self-test"; `cargo xtask qemu-test`).
  - Configures the uplink on a thread of its own: brings up `lo` and the first `eth*` interface (virtio-net behind VZ's NAT), gets an IPv4 lease by DHCP, sets address, netmask and default route (`SIOC*` ioctls) and writes `/run/resolv.conf` (`/etc/resolv.conf` links there); renews the lease at T1, failed attempts back off from 1 s to 60 s (`src/dhcp.rs`, `src/network.rs`, `src/uplink.rs`). Logs `network configured interface=eth0 address=… gateway=… dns=…`.
  - Published ports (`-p`/`-P`, TCP and UDP): nftables DNAT in table `inet hafen`, applied atomically over nfnetlink without the `nft` binary (`src/ports.rs`, `src/nftables.rs`, `src/netlink.rs`). Port 0 allocates a free port from 32768–60999.
  - Log level via the kernel command line, e.g. `HAFEN_LOG=debug`.
  - Test in a real VM: `cargo xtask vm-test` (uses `target/kernel/Image` and `target/rootfs/rootfs.erofs` by default; also packs `hafen-init` as `/init` into an initramfs, see `crates/hafen-vmm/README.md`). Rebuild the rootfs (`cargo xtask rootfs`) after changing `hafen-init`.
- `kernel/`: guest kernel (pinned Linux LTS, minimal config fragments, reproducible Docker build). Build: `cargo xtask kernel` → `target/kernel/Image`. Details in `kernel/README.md`.
- `rootfs/`: minimal root file system: a read-only erofs image with `hafen-init` as `/sbin/init`, containerd and youki, the CA bundle and `/etc/hosts`, which the kernel mounts from the first disk (`root=/dev/vda rootfstype=erofs ro`); `hafend` boots it. Build: `cargo xtask rootfs` → `target/rootfs/rootfs.erofs`. Details in `rootfs/README.md`.

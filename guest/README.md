# Guest VM

Everything that runs in the Linux VM. Target architecture: `aarch64-unknown-linux-musl`, statically linked.

- `hafen-init/`: PID 1 (Rust). Build: `cargo xtask guest`
  - Mounts `/proc`, `/sys`, `/dev`, `/dev/pts`, `/dev/shm`, `/run`, `/tmp` and cgroup v2 (`src/mounts.rs`).
  - Reaps zombies; `SIGTERM`/`SIGPWR` power off, `SIGINT` (Ctrl-Alt-Del) reboots, both after an orderly stop (SIGTERM, grace period, SIGKILL).
  - Serves the control channel on vsock port 1024 (`hafen-guest-api`, `proto/hafen/guest/v1/control.proto`): `Ping`, `GetInfo`, `Shutdown`.
  - Log level via the kernel command line, e.g. `HAFEN_LOG=debug`.
  - Test in a real VM: `cargo xtask vm-test --kernel <Image>` (packs it as `/init` into an initramfs, see `crates/hafen-vmm/README.md`).
- `kernel/`: kernel config, patches and build scripts (Phase 0)
- `rootfs/`: minimal root file system (Phase 0)

# Guest VM

Everything that runs in the Linux VM. Target architecture: `aarch64-unknown-linux-musl`, statically linked.

- `hafen-init/`: PID 1 (Rust). Build: `cargo xtask guest`
- `kernel/`: kernel config, patches and build scripts (Phase 0)
- `rootfs/`: minimal root file system (Phase 0)

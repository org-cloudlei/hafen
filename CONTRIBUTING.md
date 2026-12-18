# Contributing to Hafen

## Requirements

- Mac with **Apple Silicon** and **macOS 14** or later (ADR-001)
- Xcode Command Line Tools: `xcode-select --install`
- [rustup](https://rustup.rs) (the Rust version is installed automatically via `rust-toolchain.toml`)
- [Homebrew](https://brew.sh)

## Getting started

```sh
brew bundle          # cargo-nextest, cargo-deny, cargo-zigbuild, zig
cargo xtask setup    # enable Git hooks, check tools
cargo xtask ci       # check everything CI checks
```

## Common commands

| Command | Purpose |
|---|---|
| `cargo build` | Build host crates (default members, without guest and xtask) |
| `cargo xtask dev [--release]` | Build and open `target/Hafen.app` using an existing daemon or start one in the foreground. Missing guest files are built under `target/` using Docker. Rebuild with `cargo xtask rootfs` after guest changes. |
| `cargo run -p hafen-cli -- doctor` | Run the CLI |
| `cargo xtask sign && target/debug/hafend` then `cargo run -p hafen-cli -- status` | Start the daemon (boots the VM from `~/.hafen/vm`, installed by `cargo xtask install-vm`) and query it over gRPC |
| `DOCKER_HOST=unix://$HOME/.hafen/run/docker.sock docker info` | Query the running daemon through its Docker Engine API |
| `cargo run -p hafen-cli -- bench` | Benchmark the installed engines ([bench/methodology.md](./bench/methodology.md)) |
| `cargo run -p hafen-cli -- bench compare --base <FILE>… --head <FILE>…` | Compare two runs with the statistical regression gate (ADR-010, [bench/methodology.md](./bench/methodology.md#regression-gate)) |
| `cargo xtask guest` | Build `hafen-init` as a static Linux binary for the guest VM |
| `cargo xtask kernel [--verify]` | Build the guest kernel in Docker (OrbStack or Docker Desktop) → `target/kernel/Image`; `--verify` builds twice and compares |
| `cargo xtask rootfs [--verify]` | Build the guest root file system in Docker → `target/rootfs/rootfs.erofs` (read-only erofs image with `hafen-init`, containerd, youki and BuildKit) plus the container self-test images; `--verify` builds twice and compares |
| `cargo xtask qemu-test [--kernel <Image>]` | Boot the guest under QEMU and run the container self-test (containerd + youki, no network) without and with a data disk; see [guest/rootfs/README.md](./guest/rootfs/README.md) |
| `cargo xtask install-vm [--no-build]` | Build kernel and rootfs (as above) and install them and the data disk template `data.ext4` atomically into `~/.hafen/vm`, where `hafend` boots them from (`data.img`, the user's data, is never touched); `--no-build` installs the existing `target/` files, `--kernel`/`--rootfs`/`--data <path>` install given files, `--dir <path>` another directory. Restart a running `hafend` afterwards |
| `bench/idle-memory.sh [--no-vm] [<hafend>]` | Idle memory (`phys_footprint`, RSS) and CPU of a signed `hafend` with a running VM after 60 s (`cargo xtask sign --release` first); results in `bench/memory.md` |
| `cargo xtask initramfs` | Pack `hafen-init` into a test initramfs (cpio, built on the Mac); `hafend --initramfs <cpio>` boots it instead of the rootfs |
| `cargo xtask vm-test [--kernel <Image>] [--rootfs <image>]` | Boot real VMs from the rootfs (and once from the initramfs) and talk to `hafen-init` over vsock, then run the signed `hafend` lifecycle test with `hafen status` and the data disk restart test (opt-in; default kernel `target/kernel/Image` from `cargo xtask kernel`, default rootfs `target/rootfs/rootfs.erofs` from `cargo xtask rootfs`, which is not rebuilt automatically) |
| `cargo xtask bench-vm` | Measure VM cold start and wake through `hafen-vmm` (opt-in, signed; boots the rootfs, `--root initramfs` the initramfs; [bench/methodology.md](./bench/methodology.md), results in [bench/vm.md](./bench/vm.md)) |
| `cargo xtask bench-net` | Measure host ↔ guest network throughput through `hafen-vmm` (opt-in, signed; virtio-net NAT with and without DNAT, vsock; boots the test-only `guest/hafen-netbench` initramfs; results in [bench/network.md](./bench/network.md)) |
| `cargo xtask bench-fs` | Measure bind mounts over virtiofs through `hafen-vmm` (opt-in, signed; 1 GiB read and an npm-like workload in the guest vs. native; boots the test-only `guest/hafen-fsbench` initramfs; results in [bench/fs.md](./bench/fs.md)) |
| `release/signing/test.sh [--binary <hafend>]` | Dry-test the Developer ID signing and notarization smoke path without an Apple account (throwaway self-signed identity and keychain, stub notary service); the real run is the manual `Signing smoke test` workflow, set up per [release/signing/README.md](./release/signing/README.md) |
| `cargo xtask moby run` | Run the curated Moby integration tests against a running `hafend` (or `--docker-host`); see [tests/moby/README.md](./tests/moby/README.md) |
| `HAFEN_TEST_CONTAINERD_SOCKET=/tmp/<dir>/c.sock cargo test -p hafen-api-docker --test load_partial -- --ignored` | Load a partially saved image index with attestations (#122), its save/load round trip and broken variants through a real containerd 2.x (Linux or Mac, fresh namespaces). Use only a private, throwaway containerd; `cargo xtask vm-test` runs the same checks in the VM, with unpacking |
| `tests/images/cli.sh --docker-host unix:///path/to/docker.sock` | Check image selection, save/load, removal and Docker Hub login through the real CLI against a disposable Hafen daemon. Successful login needs a test account |
| `tests/compose/e2e.sh [--no-suite] [--load ARCHIVE]` | Run health checks and the Compose lifecycle on a private daemon. The full run includes the [upstream Compose suite](./tests/compose/README.md). Use a BusyBox 1.37.0 archive to run the exercises offline |
| `tests/build/buildx.sh --docker-host unix:///path/to/docker.sock` | Check BuildKit, multi-platform images, cache reuse, cancellation and pruning. Use a disposable Hafen daemon because pruning removes build cache |
| `cargo xtask ci` | fmt, clippy (host and guest), tests, cargo-deny (not the VM boot test) |
| `cargo xtask fuzz [--time <s>] [<target>…]` | Run the cargo-fuzz targets in `fuzz/` (every parser of untrusted input; default all, 60 s each); needs `rustup toolchain install nightly` and `cargo install cargo-fuzz`, see [fuzz/README.md](./fuzz/README.md) |
| `cargo xtask fmt` | Format |
| `cd docs && npm ci && npm run dev` | Preview the documentation site (Node version in `docs/.nvmrc`, details in [docs/README.md](./docs/README.md)) |

## Rules

- **Compatibility before speed.** An optimization needs a benchmark that shows the gain **and** green conformance tests (PLAN.md, chapter 9).
- **New features need a tier** (v1.0 / v1.x / later). Larger projects start with an RFC in `rfcs/`.
- **`unsafe`** is forbidden in the workspace. Crates with FFI (Virtualization.framework, helper, guest init) allow it selectively via `#![allow(unsafe_code)]` and justify every block with a `// SAFETY:` comment.
- **Parsers of untrusted input** (Docker API requests, registry documents, the guest control protocol, anything `hafen-init` reads) get a fuzz target in `fuzz/`, or an existing target is extended to reach them ([fuzz/README.md](./fuzz/README.md)). A crash a fuzzer finds is fixed in the parser, with a regression unit test.
- **Dependencies** are versioned only in the workspace `Cargo.toml`. Justify new dependencies in the PR; the license must satisfy `deny.toml`.
- **Commits:** [Conventional Commits](https://www.conventionalcommits.org/) (`feat(net): …`, `fix(cli): …`).
- **All frontends talk to the gRPC API** via `hafen-client`, no FFI between app and daemon (ADR-003).
- **Language:** code, comments, docs, logs and error messages are in English.

## Project layout

See [PLAN.md, chapter 14](./PLAN.md#14-repository-structure). Crates for v1.x (e.g. `hafen-machine`)
are only created once work on them begins.

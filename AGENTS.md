# AGENTS.md: Hafen

Guide for AI agents (Claude Code, Codex, Cursor, Copilot, …) and new contributors.
This file is the **single source**; `CLAUDE.md` only imports it. Make changes here.

## The project in one sentence

Hafen is an open-source container platform written in Rust (engine, CLI, GPUI desktop app) that
replaces Docker Desktop and OrbStack. **`PLAN.md` is authoritative** for scope, architecture, SLOs
and decisions (ADR-001 to ADR-011). If something here contradicts it, `PLAN.md` wins; ask instead of guessing.

Status: **Phase 0 (Foundation).** Most crates are scaffolds.

## Platform: built on the Mac, for the Mac

- v1.0 runs **only on macOS 14+ with Apple Silicon** (ADR-001). No Intel Macs, no Linux or Windows host before v2.0.
- Development happens on Apple Silicon Macs too. Host target: `aarch64-apple-darwin`, `MACOSX_DEPLOYMENT_TARGET=14.0`, `target-cpu=apple-m1` (see `.cargo/config.toml`).
- Guest code (`guest/`) is Linux: `aarch64-unknown-linux-musl`, statically linked. It does not run on the Mac.
- Platform-specific code goes behind traits (`Hypervisor`, `NetBackend`, `FsBackend`) so Linux and Windows can follow later without a rewrite. Wrap macOS code in `#[cfg(target_os = "macos")]`.

## Commands

| Purpose | Command |
|---|---|
| Install tools | `brew bundle` |
| Git hooks + tool check | `cargo xtask setup` |
| **Run every CI check** | `cargo xtask ci` |
| Format | `cargo xtask fmt` |
| Build host crates | `cargo build` |
| Test one crate | `cargo nextest run -p <crate>` |
| Run the CLI | `cargo run -p hafen-cli -- doctor --json` |
| Sign + start the daemon | `cargo xtask sign && target/debug/hafend` (boots the VM from `~/.hafen/vm/{Image,rootfs.erofs}` with the persistent data disk `~/.hafen/vm/data.img` (created from `data.ext4` on first start; `--data-size 64G`, `--data-disk`, `--data-template`, `--no-data-disk`); override with `--kernel`/`--rootfs`, `--initramfs <cpio>` boots the test initramfs instead, `--no-vm` serves the API only, `--insecure-registry <host:port>` pulls from an HTTP registry; shares `/Users` over virtiofs by default: `--share PATH[:ro]` (repeatable) replaces it, `--no-share` disables sharing, `--no-file-events` the `FSEvents` → inotify bridge; container logs go to `~/.hafen/containers`, `--containers-dir`/`HAFEN_CONTAINERS_DIR` overrides it; the guest's MAC address is kept in `~/.hafen/vm/mac-address`, `--mac-file PATH` uses another file) |
| Install the guest files for `hafend` | `cargo xtask install-vm` (builds kernel + rootfs, installs them and the data disk template `data.ext4` atomically into `~/.hafen/vm`, never touches `data.img`; `--data <path>` a given template; `--no-build` installs the existing `target/` files, `--kernel`/`--rootfs <path>` given ones) |
| Measure hafend's idle memory and CPU | `cargo xtask sign --release && bench/idle-memory.sh` (VM running, 60 s idle; results in `bench/memory.md`) |
| Query the daemon and VM state | `cargo run -p hafen-cli -- status` |
| Use the `docker` CLI against `hafend` | `DOCKER_HOST=unix://$HOME/.hafen/run/docker.sock docker version` (`docker info` too; never change the user's docker contexts for this) |
| Run Moby's integration tests against `hafend` | `cargo xtask moby run` (pinned Moby release, curated list `tests/moby/suite.txt`; on the Mac the Linux test binaries run in a container of a second engine such as OrbStack; `--area`, `--filter`, `--docker-host`; `--publish` updates the dashboard data in `docs/src/data/moby/`; see `tests/moby/README.md`) |
| Check the curated Moby test list (no engine needed) | `cargo xtask moby list` |
| Benchmark installed engines | `cargo run -p hafen-cli -- bench` (methodology: `bench/methodology.md`) |
| Compare two benchmark runs (regression gate, ADR-010) | `cargo run -p hafen-cli -- bench compare --base <FILE>… --head <FILE>…` |
| Run the regression gate on two checkouts | `bench/gate.sh <base> <head> <out-dir>` (alternating `bench-vm` rounds, then `bench compare`) |
| Build the guest init | `cargo xtask guest` → `target/aarch64-unknown-linux-musl/dist/hafen-init` |
| Build the guest kernel | `cargo xtask kernel` → `target/kernel/Image` (needs Docker; `--verify` checks reproducibility) |
| Build the guest root file system | `cargo xtask rootfs` → `target/rootfs/rootfs.erofs` with `hafen-init`, containerd and youki, plus the data disk template `data.ext4` and the test image `selftest.erofs` (needs Docker; builds `hafen-init` inside; `--verify` checks reproducibility) |
| Run the container self-test under QEMU | `cargo xtask qemu-test` (containerd + youki in the guest, three boots: tmpfs, fresh data disk, same disk again; needs `qemu-system-aarch64`, `target/kernel/Image` or `--kernel`, and the `rootfs` outputs; HVF on the Mac, TCG elsewhere takes minutes) |
| Build the test initramfs | `cargo xtask initramfs` → `target/aarch64-unknown-linux-musl/dist/initramfs.cpio` |
| Boot a real VM (opt-in) | `cargo xtask vm-test` (hafen-vmm boot tests from the rootfs and the initramfs, the container self-test, Docker container lifecycle and image endpoints on containerd (`hafen-api-docker`; the image test pulls from and tries a wrong login at Docker Hub unless `HAFEN_TEST_NO_PULL=1`), + signed `hafend` lifecycle test from the rootfs; kernel: `target/kernel/Image` from `cargo xtask kernel`, or `--kernel <Image>`; rootfs: `target/rootfs/rootfs.erofs` from `cargo xtask rootfs`, or `--rootfs <image>`) |
| Benchmark VM cold start and wake | `cargo xtask bench-vm` (signed, through `hafen-vmm`; boots the rootfs, `--root initramfs` the initramfs; results in `bench/vm.md`) |
| Benchmark host ↔ guest network throughput | `cargo xtask bench-net` (signed, through `hafen-vmm`; NAT virtio-net with and without DNAT, vsock; boots the `guest/hafen-netbench` initramfs; results in `bench/network.md`) |
| Benchmark published ports into a container | `python3 bench/container-net.py <guest-ip>` (one TCP stream, setup in `bench/network.md`) |
| Benchmark virtiofs bind mounts | `cargo xtask bench-fs` (signed, through `hafen-vmm`; 1 GiB read and an npm-like many-small-files workload in the guest vs. native, `stat` hit/miss; boots the `guest/hafen-fsbench` initramfs; `--file-events` runs the bridge too; results in `bench/fs.md`) |
| Lint guest code (and `hafen-vmm` without its macOS backend) | `cargo clippy -p hafen-init -p hafen-netbench -p hafen-fsbench -p hafen-vmm --target aarch64-unknown-linux-musl --all-targets -- -D warnings` |
| Fuzz the parsers of untrusted input | `cargo xtask fuzz [--time <s>] [<target>…]` (cargo-fuzz/libFuzzer targets in `fuzz/`, default all for 60 s each from `fuzz/seeds/`; needs `rustup toolchain install nightly` and `cargo install cargo-fuzz`; `--list` names them, `--build` only builds; one target by hand: `cargo +nightly fuzz run <target> fuzz/corpus/<target> fuzz/seeds/<target>`) |
| Build the docs site | `cd docs && npm ci && npm run build` (Node version in `docs/.nvmrc`; preview: `npm run dev`) |
| Guest Linux-only tests | `cargo test -p hafen-init --target aarch64-unknown-linux-musl` (Linux only; CI runs them on the ARM runner) |

`cargo build` and `cargo test` without `-p` only cover the `default-members` (`crates/*`), not
`guest/` and `xtask/`. `cargo xtask ci` and `--workspace` cover everything.

## Layout

| Path | Contents | Status |
|---|---|---|
| `crates/hafen-core` | Engine core, state, events, host detection (`host.rs`), paths (`paths.rs`), shared benchmark statistics, result format and regression gate (`bench/`) | started |
| `crates/hafend` | Daemon (tokio, current_thread); serves gRPC on `~/.hafen/run/hafend.sock` and the Docker API on `~/.hafen/run/docker.sock`; owns the guest VM (`src/vm.rs`: boot, stop detection, orderly shutdown, shares + file change bridge), booted from kernel + `rootfs.erofs` with a NAT network device and the data disk (`src/data_disk.rs`: clone the template, grow, never reformat); one `Containerd` handle that dials through the running VM (`src/containerd.rs`); container networking through the guest (`src/network.rs`: the `NetworkDriver` on control connections) and the `localhost` forwarder for published ports (`src/forward.rs`) | `GetInfo` with VM state, containerd version and supervision, data disk; Docker system endpoints; VM lifecycle works; `/Users` shared by default; published ports on the Mac (#42) |
| `crates/hafen-cli` | CLI `hafen` (clap), JSON output via `--json`; benchmark harness in `src/bench/` | `version`, `doctor`, `status`, `bench`, `bench compare` |
| `crates/hafen-api` | gRPC API, `proto/hafen/v1/*.proto`, codegen via `protox` (no `protoc` needed) | `SystemService` |
| `crates/hafen-client` | gRPC client over the Unix socket, used by app, CLI, TUI, MCP | works |
| `crates/hafen-containerd` | Client for containerd's gRPC API in the guest: code generated from containerd's protos (`proto/`, same release as the guest), `Containerd` handle (lazy tonic channel over a dial function, namespace `moby`, `retry` for idempotent calls) | `Version` used by hafend; all services generated |
| `crates/hafen-guest-api` | Control protocol hafend ↔ hafen-init: `proto/hafen/guest/v1/control.proto`, length-prefixed frames over vsock; host-side `ControlClient` (connect with retry, typed calls) behind feature `client` | `Ping`, `GetInfo`, `Shutdown`, port mappings, `MountShares`, `NotifyFileChanges`, `ReadRootfsFiles`, `CopyUp`, `ConfigureNetworks`/`ConfigureSandbox`/`RemoveSandbox`; client works; stdio relay protocol (`stdio.rs`, port `STDIO_PORT`) |
| `crates/hafen-api-docker` | Docker Engine API (Moby-compatible): pure request → response mapping (`Api`), JSON shapes (`types.rs`), version negotiation (`version.rs`, API 1.44–1.51), hyper HTTP/1.1 server on a Unix socket; daemon state through the `Engine` trait; containers (`containers/`: IDs, names, config validation and image merge, OCI spec, `--security-opt` (`security.rs`), Docker's default seccomp profile (`seccomp.rs`, Moby's `default.json` vendored in `seccomp/`), in-memory state, list/inspect views) on the `ContainerRuntime` trait, implemented on containerd in `containerd/` (image lookup `containerd::image::resolve`, reference normalization); images (`images/`: Docker reference grammar, `X-Registry-Auth`, pull progress, `docker save` archive layout, `/auth` request/response, request/response mapping) on the `ImageStore` trait, implemented on containerd in `containerd/images/` (pull and load through containerd's transfer service, save from the content store, login checked by containerd's resolver in the guest, sizes from snapshot usage); standard streams: stdcopy (`stdcopy.rs`), hijacked connections (`hijack.rs`), attach/logs/exec endpoints (`streaming/`), per-container output hub and `json-file` logs (`containers/stdio.rs`, `containers/logs.rs`), exec instances (`containers/exec.rs`), detach keys (`containers/detach.rs`), guest FIFOs over the stdio relay (`containerd/stdio.rs`); volumes and mounts (`volumes/`: `-v`/`--mount`/`--tmpfs`/`--volumes-from` parsing with Moby's messages (`mounts.rs`), bind sources mapped onto the virtiofs shares (`host.rs`), the volume registry and endpoints) on the `VolumeRuntime` trait, implemented on containerd in `containerd/volumes.rs` (a volume is a parentless `overlayfs` snapshot); networks (`networks/`: store and Docker's IPAM defaults (`ipam.rs`), port specs and bindings (`ports.rs`), the `NetworkDriver` trait (`driver.rs`)), per-container network modes, endpoints, `/etc/hosts`/`resolv.conf` contents and inspect views (`containers/network.rs`) | `/_ping`, `/version`, `/info`; containers: create, start, stop, kill, restart, wait, inspect, list, delete (#38), restart policies and `update --restart` (`containers/restart.rs`, #120); images: pull, load, save, list, inspect, tag, remove, login (#40, #122); attach, logs, resize, exec create/start/resize/inspect (#39); volumes: create, list, inspect, remove, prune; bind, volume and tmpfs mounts (#41); networks: create, list, inspect, remove, prune, connect, disconnect; `-p`/`-P`, `docker port` (#42) |
| `crates/hafen-vmm` | `Hypervisor`/`VirtualMachine` traits (platform-independent), Virtualization.framework backend (`vz`, objc2); `GuestRoot` (erofs root disk or initramfs); `Network::Nat` (virtio-net behind VZ's NAT, optional fixed `MacAddress`); `SharedDirectory` (virtiofs); VM cold start/wake benchmark in `benches/vm/`, network throughput benchmark in `benches/net/`, virtiofs benchmark in `benches/fs/` | boots `hafen-init` from the erofs disk, vsock, NAT network, virtiofs shares, pause/resume and save/restore work |
| `crates/hafen-fs` | `FSEvents` → inotify bridge: host FSEvents stream (`fsevents.rs`), host → guest path mapping and coalescing (`paths.rs`), echo suppression (`debounce.rs`), the bridge thread (`bridge.rs`) | works (used by `hafend`) |
| `crates/hafen-net` / `-dns` / `-k8s` / `-mcp` | Networking, domains/CA, Kubernetes, MCP | scaffold |
| `crates/hafen-helper` | Minimal privileged helper | scaffold |
| `crates/hafen-ui` / `hafen-app` | GPUI components / desktop app | scaffold, GPUI not added yet |
| `guest/hafen-init` | PID 1 inside the VM: mounts (incl. `/var/lib` on the data disk or tmpfs), reaping, signals, starts and restarts containerd, stops containers before containerd at shutdown, vsock control channel, relay from vsock port 1025 to containerd's socket (`relay.rs`), power-off, published ports (nftables DNAT over netlink), the stdio relay for container processes (`stdio.rs`: FIFOs ↔ vsock port 1026), reading files from container root file systems for user resolution (`rootfs.rs`: read-only overlay, `openat2` in-root), copying image content into new volumes (`copyup.rs`), the uplink on its own thread (DHCP on `eth0`, default route, `/run/resolv.conf`), Docker's bridge networks (`bridge.rs`: bridges, network namespaces bind-mounted under `/run/hafen/netns`, veth pairs over rtnetlink (`rtnetlink.rs`, `netdev.rs`), the container's `hosts`/`hostname`/`resolv.conf` under `/run/hafen/containers`, masquerading and isolation in the `ip hafen_net` nftables table), the embedded DNS server on `127.0.0.11` in every sandbox (`dns.rs`, `dns_server.rs`, own thread) | boots in a VZ VM (`cargo xtask vm-test`); runs containers (`cargo xtask qemu-test`) |
| `guest/hafen-netbench` | Test-only `/init` of the network benchmark initramfs: DHCP on `eth0`, sink/source on vsock and TCP, then `exec`s `hafen-init` as PID 1; never in the rootfs | works (`cargo xtask bench-net`, `vm-test`) |
| `guest/hafen-fsbench` | Test-only `/init` of the file system benchmark initramfs: reads, the npm-like workload, `stat` loops and an inotify watcher over vsock, then `exec`s `hafen-init` as PID 1; never in the rootfs | works (`cargo xtask bench-fs`, `vm-test`) |
| `guest/kernel` | Guest kernel: pinned Linux LTS, config fragments, reproducible Docker build (`README.md` there) | builds reproducibly, boots under VZ (`cargo xtask vm-test`) |
| `guest/rootfs` | Root file system: read-only erofs image with `hafen-init`, containerd and youki (ADR-005/006), CA bundle and `/etc/resolv.conf` → `/run/resolv.conf`, mounted by the kernel as `root=/dev/vda`; reproducible Docker build; container self-test disk (`README.md` there) | builds reproducibly; `hafend`, `vm-test` and `bench-vm` boot it |
| `fuzz/` | cargo-fuzz targets (own workspace, nightly only, excluded from the main one): Docker API requests end to end, container configs, query strings, image references, `X-Registry-Auth`, registry manifests and image configs, both sides of the guest control protocol, DHCP answers, `hafen-init`'s text parsers; committed seeds in `fuzz/seeds/` (`README.md` there) | 10 targets, run by `.github/workflows/fuzz.yml` |
| `xtask/` | Build automation, deliberately dependency-free | done |
| `rfcs/` | RFC process and template | done |
| `bench/` | Benchmark methodology, sources, reference hardware, VM boot results (`vm.md`), idle memory (`memory.md`, `idle-memory.sh`), network throughput results (`network.md`), virtiofs results (`fs.md`), regression gate script (`gate.sh`) | started |
| `docs/` | User docs: Astro Starlight site (npm, lockfile committed); built by the `Docs · build` CI job, deployed to GitHub Pages by `.github/workflows/docs.yml`; the Moby compatibility dashboard (`compatibility/moby.mdx`) renders the committed results in `src/data/moby/` at build time | started |
| `tests/moby` | Moby integration suite: curated list (`suite.txt`), `moby-proxy` (Go, stdlib only: loopback TCP → engine, stubs for missing setup endpoints); the harness is `xtask/src/moby/`; nightly check in `.github/workflows/moby.yml` | works (runs against Docker; first Hafen run pending) |
| `design/` | Design | empty |

Crates for v1.x (e.g. `hafen-machine`) are **only created once work on them starts**.

## Architecture rules (not negotiable without an RFC)

- **Compatibility before speed.** Nothing may break Docker semantics.
- **No FFI between app and daemon.** Every interface (app, CLI, TUI, MCP) speaks gRPC through `hafen-client` (ADR-003). If the app crashes, containers keep running.
- **One runtime path until v1.0:** containerd + youki in the guest. No fast path (ADR-006).
- **Virtualization.framework** for v1.0, no custom VMM (ADR-004).
- **Local domains** under `*.hafen.test`, never `.local` (ADR-007).
- **Respect the scope tiers** in `PLAN.md` chapter 5: do not pull v1.x or "later" features forward.
- **Performance changes** need a benchmark that shows the gain **and** green conformance tests.
- **gRPC API v1:** additive changes only, never reuse field numbers; breaking changes only in `hafen.v2`.

## Code conventions

- **Language:** code, comments, docs, logs, error messages and commit messages are in **English**.
- **Rust 2024**, toolchain pinned in `rust-toolchain.toml`. Do not change it on your own.
- **Lints:** Clippy `all` + `pedantic`, CI runs with `-D warnings`. Do not disable lints wholesale; a local `#[allow(clippy::…)]` needs a `reason = "…"`.
- **`unsafe`** is `deny` workspace-wide. Only FFI crates (`hafen-vmm`, `hafen-helper`, `hafen-init`, possibly `hafen-fs`; the test-only `hafen-netbench` for `fork` and interface ioctls, `hafen-fsbench` for `fork`; `hafen-fs` only on macOS, for `FSEvents`) opt in with `#![allow(unsafe_code)]`; every block gets a `// SAFETY:` comment.
- **Errors:** libraries use `thiserror` with their own error types, binaries use `anyhow` with `.context(…)`. No `unwrap()` outside tests; `expect` only with a meaningful message.
- **Logging:** `tracing` with structured fields (`tracing::info!(container = %id, "started")`), no `println!` except for CLI output. Log filter via `HAFEN_LOG`.
- **CLI:** every output is also available as JSON (`--json`); exit codes are meaningful.
- **Resources:** target ≤ 15 MB RAM and 0 % CPU when idle. No polling loops, no timer wakeups > 1/s, no heavy dependencies without a reason.
- **Formatting:** `rustfmt` (max width 100). The pre-commit hook checks it.

## Dependencies

- Versions **only** in `[workspace.dependencies]` of the root `Cargo.toml`; crates use `foo.workspace = true`.
- Add internal crates there only once another crate uses them (Cargo warns otherwise).
- New dependency: justify it in the PR; its license must pass `deny.toml` (`cargo deny check`); no git dependencies.
- GPUI will be pinned to an **exact version** in the spike; app code reaches it through `hafen-ui`, not directly.
- `Cargo.lock` is committed; CI builds with `--locked`.

## Tests

- Unit tests live in the module (`#[cfg(test)] mod tests`). New behavior needs tests.
- Mark platform-dependent tests with `#[cfg(all(target_os = "macos", target_arch = "aarch64"))]`.
- Keep logic testable: separate system calls from pure logic (example: `MacosVersion::parse` vs. `Host::detect` in `hafen-core/src/host.rs`).
- End-to-end tests start real binaries (example: `crates/hafend/tests/grpc.rs`). Use short socket paths under `/tmp` (104-byte limit).
- Test runner: `cargo nextest`; doc tests run separately (`cargo test --doc`).

## Definition of done

1. `cargo xtask ci` is green (fmt, clippy host + guest, tests, cargo-deny).
2. New behavior has tests.
3. Affected docs are updated (`README.md`, `CONTRIBUTING.md`, this file for new commands or rules).
4. Commit message follows [Conventional Commits](https://www.conventionalcommits.org/): `feat(net): …`, `fix(cli): …`, `chore(ci): …`.
5. The PR references its issue (`Closes #123`) so the milestone and project board stay accurate.

## Pitfalls

- **Virtualization.framework** refuses to work without the `com.apple.security.virtualization` entitlement. Start the daemon via `cargo xtask sign`, not plain `cargo run`, once VM code exists.
- Test and bench binaries that create VMs need the entitlement, too: `cargo xtask vm-test` and `cargo xtask bench-vm` sign them via a cargo runner (`xtask run-signed`). Running them with `--ignored` (or `cargo bench`) but unsigned fails with an entitlement error.
- Virtualization.framework boots only **uncompressed** arm64 kernels, and neither the rootfs nor the test initramfs has modules: virtio-vsock, virtio-console, virtio-blk and erofs must be built in. Never call a `VzVm` from its own dispatch queue (deadlock).
- The root parameters (`root=/dev/vda rootfstype=erofs ro`) belong only to a boot from the root disk: use `GuestRoot::apply` instead of adding the disk or the parameters by hand, so the erofs image is always disk 0 and an initramfs boot never carries them.
- `cargo xtask vm-test` and `bench-vm` rebuild the initramfs but not the rootfs (Docker, minutes): after changing `hafen-init`, run `cargo xtask rootfs` first, or the rootfs tests boot the old `hafen-init`.
- Do not replace `rootfs.erofs` while a saved VM state refers to it; a restored guest still describes the old image. `cargo xtask install-vm` replaces the files atomically, but a running `hafend` keeps the old ones until it restarts.
- `hafend` re-executes itself once at start with `MallocSpaceEfficient=1` (macOS allocator): without it, memory Virtualization.framework frees while creating the VM stays dirty and the idle footprint triples (`bench/memory.md`). Measure memory as `phys_footprint` (`footprint`, Activity Monitor), not RSS, which counts shared framework pages.
- `com.apple.vm.networking` (vmnet bridging) must be requested from Apple and needs a Developer ID certificate. Do not add it to the entitlements until it is granted.
- `guest/hafen-netbench` is test-only: it lives in its own initramfs (`cargo xtask bench-net`, `vm-test`), never in the rootfs. It needs `Network::Nat` on the VM and picks the first `eth*` interface (the kernel also creates `dummy0`); `hafen-init` runs its own DHCP client on the same interface at the same time (same MAC, so the same address).
- `guest/hafen-fsbench` is test-only like `hafen-netbench` (its own initramfs, `cargo xtask bench-fs`, `vm-test`). `vm-test` needs it for the virtiofs test.
- virtiofs shares: Virtualization.framework runs the file server and has no cache settings; the guest caches positive lookups but **not negative ones** (a missing path costs a host round trip every time), and every create/write/close is a round trip. Metadata-heavy work on a bind mount (`npm install`) is several times slower than native; numbers in `bench/fs.md`. Share tags are at most 35 bytes.
- `hafen-init` mounts shares at their own path (`/Users` → `/Users`); a mount point in the read-only rootfs must exist in the image (`guest/rootfs/scripts/build.sh`), others are created only if the parent is writable. Mounting `/proc`, `/sys`, `/dev`, `/run` or `/` is refused.
- File change bridge: host changes reach the guest as `IN_ATTRIB` (the guest `chmod`s the path to its current mode), not as `IN_CREATE`/`IN_MODIFY`/`IN_DELETE`; watchers (webpack, Vite, nodemon, …) react to any event on the path. A deleted path is reported on its closest existing parent. Read-only shares and symlinks get no events. `~/Library` and `~/.Trash` are excluded from the default `/Users` share.
- Container networking (#42) is CNI-free: `hafen-api-docker` owns Docker's network state (IPAM, endpoints, the file contents) and drives the guest through `NetworkDriver`; `hafen-init` builds bridges, network namespaces (bind-mounted at `/run/hafen/netns/<id>`; the OCI spec joins that path) and veth pairs, and writes `/run/hafen/containers/<id>/{hosts,hostname,resolv.conf}`, which the spec bind-mounts. All driver calls go through `Containers::net_ops`, so the guest sees them in order. Network state is in memory, like containers.
- Published ports: the guest's nftables DNAT is proxy-free (reachable from the Mac at the guest's address); `localhost` and LAN addresses go through `hafend`'s user-space forwarder (`forward.rs`) until a route helper or vmnet (#18, #19, #20) allows more. Never add the `com.apple.vm.networking` entitlement for it. Default bridge and veth MTU 65535 keeps large inbound IPv4 datagrams intact. The container default route caps egress at 1500. Throughput: `bench/network.md`.
- Containers in their own network namespace now have `lo` up: tests that need a failing network operation must take it down themselves (`ip link set lo down`), as `tests/containerd.rs` does for the capability checks.
- Running `hafen-init` on the Mac deliberately exits with an error; check guest code only via the Linux target. Its pure logic (`bridge`, `control`, `dhcp`, `dns`, `mounts`, `network`, `nftables`, `ports`, `rtnetlink`, `shutdown`) is tested on the Mac; the Linux runtime (`pid1`, `netlink`, `netdev`, `dns_server`, `uplink`) and `tests/connection.rs`, `tests/nftables.rs` only run on Linux (CI guest job). `tests/nftables.rs` loads the ruleset into a real kernel inside an unprivileged user + network namespace (`unshare`) and skips itself where user namespaces or `NETLINK_NETFILTER` (qemu-user) are unavailable; with `nft` installed it also compares the loaded ruleset with `nftables::render`.
- `cargo xtask guest` needs `cargo-zigbuild` and `zig` (`brew bundle`). CI builds natively on an ARM Linux runner instead.
- `fuzz/` is its own Cargo workspace (`exclude` in the root `Cargo.toml`): it needs nightly and libFuzzer, so `cargo xtask ci` only checks its formatting; the `Fuzz` workflow builds and runs it (30 s per target on pull requests that touch the fuzzed crates, 10 min each nightly; not part of `CI ok`). Its dependency versions mirror `[workspace.dependencies]`; keep them in step. Parsers that are private to a crate get a hook behind `#[cfg(fuzzing)]` (`cargo fuzz` sets it; see `hafen_api_docker::fuzzing`), never a public API for the fuzzer's sake. Never change `rust-toolchain.toml` for fuzzing: use `cargo +nightly fuzz` (`HAFEN_FUZZ_TOOLCHAIN` for `cargo xtask fuzz`; CI pins a dated nightly in `fuzz.yml`).
- `docs/` is a Node project, not part of the Cargo workspace or `cargo xtask ci`; CI builds it in its own job. Its `.npmrc` sets `ignore-scripts` and `save-exact`; add npm dependencies with an exact version and check their license (same allow-list spirit as `deny.toml`). Link between pages with relative links (`../cli/`), since the site may be served under a base path.
- After a VM restore the guest kernel resets its vsock transport, possibly only after it greeted a new control connection (`bench/vm.md`, "Update (#98)"). Make the first request after `restore_state` + `resume` an idempotent one through `ControlClient::call_or_reconnect` (`ping`, `get_info`); never repeat shutdown or port-mapping calls on a new connection.
- The guest's uplink is VZ's NAT (`Network::Nat` in `hafend`): `hafen-init` writes the resolver configuration to `/run/resolv.conf` (the rootfs links `/etc/resolv.conf` there; never write into `/etc`), and the CA bundle comes from Debian's `ca-certificates` in the rootfs build image. A VM without a network device still boots; `hafen-init` logs that it has no network.
- Container standard streams: `hafend` opens one vsock connection to `STDIO_PORT` (1026) per process; `hafen-init` creates FIFOs under `/run/hafen/stdio/<n>/`, hands their paths to hafend, which passes them to containerd's `tasks.Create`/`Exec`, and relays them as stdcopy-style chunks (`hafen_guest_api::stdio`) until all output FIFOs reach EOF. containerd's streaming service is not used (the shim only takes FIFO paths). Output FIFOs are opened before the shim starts, or Linux reports no hang-up later. The shim keeps its own write end on the stdin FIFO, so a process sees EOF on stdin only after `tasks.CloseIO` (the relay calls it when the client's input ends). A terminal's initial size goes into the OCI spec (`process.consoleSize`, as Moby does), not only a resize after the start, or the first output races it.
- Container logs are `json-file` logs on the host (`~/.hafen/containers/<id>/<id>-json.log`, Moby's line format and `max-size`/`max-file` rotation), written by hafend from the relayed output, so they survive the VM and the container's exit. `docker logs -f` follows through in-process notifications, never by polling. Containers still live only in hafend's memory (#45): log directories of containers from an earlier run are left behind.
- The guest's MAC address is generated once and kept in `~/.hafen/vm/mac-address` (`--mac-file`, `HAFEN_MAC_FILE`), so VZ's DHCP server (keyed by MAC) gives the guest the same lease, and address, on every boot; a random MAC per boot fills the lease pool. A corrupt file is replaced with a new address (logged as a warning); an unreadable one fails the boot instead. Tests that start `hafend` with a VM must pass their own `--mac-file`, or they share (and create) the user's file. `hafen_vmm::MacAddress` only holds unicast, locally administered addresses.
- Unix socket paths on macOS are limited to 104 bytes; `hafend` refuses longer paths.
- `hafend` binds two sockets: gRPC (`--socket`, `HAFEN_SOCKET`) and the Docker API (`--docker-socket`, `HAFEN_DOCKER_SOCKET`). Tests and scripts that start their own `hafend` must set both (and `--containers-dir`), or they collide with a running daemon on `~/.hafen/run/docker.sock`.
- Raise `hafen_api_docker::version::MAX_VERSION` only together with the JSON changes of that Moby API version; clients send the negotiated version on every request and expect its shapes.
- Moby integration suite (`cargo xtask moby`): the pinned Moby release (`xtask/src/moby/mod.rs`) is the last one with API 1.51 = `MAX_VERSION`; raise them together. Moby's test packages only compile for Linux, so on the Mac they run in a container of a second engine (the `docker` CLI's default, never `DOCKER_HOST`), which reaches `hafend` through `moby-proxy` at `host.docker.internal`. Moby's own CI runs integration-cli with docker CLI 18.06 (API 1.38, below Hafen's minimum), the harness uses CLI 28.5.2; tests that assert old CLI texts are excluded in `suite.txt`. The suite removes what its tests create, and its prune tests remove unused images, volumes and networks: never point it at an engine with data you care about. Real runs only happen on the Mac; commit `docs/src/data/moby/latest.json` + `history.jsonl` from `--publish`.
- The regression gate workflows (`bench.yml`, `bench-trend.yml`) need a self-hosted Apple Silicon runner and stay skipped until the repository variable `HAFEN_BENCH_RUNNER` names its label; they are not part of `CI ok`. Never let them run fork pull requests.
- `hafend` logs to stdout. A VM that cannot boot (missing kernel, unsigned binary) does not stop the daemon: `hafen status` shows `failed` with the reason. Use `--no-vm` for tests that only need the API.
- `hafend` reaches containerd's own gRPC API through vsock port `CONTAINERD_PORT` (1025), which `hafen-init` relays byte for byte to `/run/containerd/containerd.sock`. Use the shared `Containerd` handle (`hafen-containerd`), never a second connection; it reconnects by itself after the VM restarts. Wrap only idempotent calls in `Containerd::retry`. Everything Docker-facing lives in containerd namespace `moby` (`hafen_containerd::NAMESPACE`). When the guest's containerd is updated (`guest/rootfs/rootfs.env`), update `crates/hafen-containerd/proto` to the same tag.
- `docker login` (`POST /auth`) is checked in the guest, not on the host (no TLS stack in `hafend`): containerd has no login call, so `containerd/images/login.rs` resolves a probe reference with the credentials on a transfer's auth stream and reads the outcome (Docker Hub: `library/hello-world`; others: `hafen/login-check`, which need not exist). If containerd's resolver error texts change with a containerd update, update `verdict` and its tests there.
- `docker load` streams the tar to containerd's importer within the windows it grants (`containerd/images/load.rs`). The importer stops reading, and granting, at the tar's end-of-archive marker, so the zero padding behind it is never taken: once the transfer succeeds, the upload is stopped, never awaited (#133).
- `docker save` writes the archive itself from the content store (`containerd/images/save.rs`, layout in `images/archive.rs`), not through containerd's exporter, which would put record names like `moby-dangling@…` into `manifest.json`. The metadata files come after the blobs, so a cut-off archive has no manifest and is refused by `docker load`.
- Containers get Docker's default seccomp profile (`containers/seccomp/default.json`, vendored unchanged from moby/profiles; source and version in `seccomp/README.md`), resolved for arm64, the container's bounding capabilities and the guest kernel's release. Never edit `default.json` by hand; update it from a moby/profiles tag. `guest/rootfs/selftest/seccomp-default.json` is the resolved profile the QEMU self-test enforces: regenerate it with `HAFEN_BLESS=1 cargo nextest run -p hafen-api-docker selftest_profile` and rebuild the rootfs after changing either.
- Volumes are `overlayfs` snapshots without a parent in containerd (key `hafen-volume/NAME`, metadata in `com.hafen.volume.*` labels, `containerd.io/gc.root` against garbage collection); never remove such snapshots by hand. Which container uses which volume is kept in memory (#45). Bind sources must lie in a virtiofs share (`Api::with_shares`, from `hafend --share`); they are canonicalized on the Mac and mapped to the share's guest path, anything else fails with `Mounts denied`. Copy-up (`CopyUp`) runs on hafen-init's control loop, so it blocks other control requests while it copies.
- A container's process user is resolved at every start from its own `/etc/passwd` and `/etc/group` (`hafen_api_docker::containers::user`, Moby's rules). Only the guest can read the root file system: `ReadRootfsFiles` on a control connection mounts the snapshot read-only and resolves paths inside it. `State.OOMKilled` comes from the exited task's cgroup (`tasks.Metrics`) before `tasks.Delete`, so keep that order in the exit monitor.
- Restart policies follow Moby's restartmanager (`containers/restart.rs`, pure; the exit monitor sleeps only while a restart is pending). A task lost without an exit status (VM stopped) is not restarted at run time; `Containers::start_at_boot` brings `always`/`unless-stopped`/`on-failure` containers back and must be called once the runtime is up after a daemon or VM start (wired with persistent state, #45). `restarting` counts as running (`State.Running`, `ps` without `-a`), as in Moby.
- `hafend` waits for VM events on a dedicated thread (`wait_for_stop`) and runs other blocking `hafen-vmm` and control-channel calls via `spawn_blocking`; never call them directly on the `current_thread` runtime.
- `cargo xtask kernel` runs `docker build`; if your default buildx builder is broken or remote, pick a local one with `BUILDX_BUILDER=<name>` (e.g. `orbstack`, `desktop-linux`). Use `DOCKER=<path>` for a non-default `docker` binary.
- The rootfs is read-only at run time: every mount point `hafen-init` uses must exist in the image (`guest/rootfs/scripts/build.sh`). Anything added to it needs a reason in `guest/rootfs/README.md`.
- `hafen-init` boot options (`hafen.data=`, `hafen.selftest=`) are read from `/proc/cmdline`: the kernel passes dotted parameters neither to PID 1's argv nor to its environment. The data disk is only mounted when `hafen.data=` names it, never by probing `/dev/vdb`.
- Data disk (#113): `hafend` clones `~/.hafen/vm/data.ext4` (1 GiB, from `cargo xtask rootfs`) to `data.img` once, `set_len`s it to `--data-size` and attaches it writable as the disk after the root (`/dev/vdb`; `/dev/vda` with `--initramfs`), named by `hafen.data=`. Never replace, shrink or reformat an existing `data.img`; one that is not ext4 is not attached and reported (`hafen status`, `hafen doctor`). `hafen-init` grows the ext4 online (`EXT4_IOC_RESIZE_FS`) and mounts it with `discard` (VZ punches holes into the sparse file). VZ locks an attached image exclusively, so do not hold your own lock on it while the VM starts. Tests and scripts that start their own `hafend` with a VM must pass `--data-disk` (scratch) and `--data-template`, or `--no-data-disk`, or they use the user's `~/.hafen/vm/data.img`. `rootfs.erofs`'s rule applies to `data.img` too: never change it under a saved VM state.
- youki is the only OCI runtime (ADR-006): `/usr/bin/runc` is a link to it, so the runc v2 shim uses it without per-client options. Do not add runc or another runtime to the rootfs.
- Processes `hafen-init` starts go into the `/system` cgroup; every other top-level cgroup counts as containers and is stopped first at shutdown. A new guest service must be started through `supervisor::spawn`, or it is stopped together with the containers.
- macOS-only code (`#![cfg(target_os = "macos")]`, e.g. `hafen-vmm`'s VZ tests) can be type-checked on Linux with `cargo clippy --target aarch64-apple-darwin -p hafen-vmm --tests` (checking needs no Apple linker).
- Kernel config changes go into `guest/kernel/config/*.config`. Kconfig silently drops options with unmet dependencies; `check-config.sh` turns that into a build error, so add the missing dependency to the fragment instead of ignoring it. Update the reference hash in `guest/kernel/README.md` after a change.

## What agents must not do

- Do not commit, push, merge or create releases without an explicit request.
- Do not weaken `rust-toolchain.toml`, `deny.toml`, workspace lints, CI workflows or repository security settings to make a check pass.
- Do not put competitor numbers into the README or docs unless they are sourced in `bench/sources.md`.
- Do not build features outside the current tier or quietly bypass an ADR. Propose an RFC instead (`rfcs/0000-template.md`).

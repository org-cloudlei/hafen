# <img src="./design/brand/favicon.svg" width="36" alt=""> Hafen

[![CI](https://github.com/org-cloudlei/hafen/actions/workflows/ci.yml/badge.svg)](https://github.com/org-cloudlei/hafen/actions/workflows/ci.yml) [![CodeQL](https://github.com/org-cloudlei/hafen/actions/workflows/codeql.yml/badge.svg)](https://github.com/org-cloudlei/hafen/actions/workflows/codeql.yml) [![OpenSSF Scorecard](https://api.scorecard.dev/projects/github.com/org-cloudlei/hafen/badge)](https://scorecard.dev/viewer/?uri=github.com/org-cloudlei/hafen) [![License](https://img.shields.io/badge/license-Apache--2.0-blue)](./LICENSE)

**Hafen** is an open-source container engine, CLI and native desktop app for Apple
Silicon Macs. It uses Rust, [GPUI](https://gpui.rs) and Apple's Virtualization.framework.
Hafen is licensed under Apache-2.0 and is free for commercial use.

## Measured on Apple Silicon

| Workload | Baseline | Comparison | Scope |
|---|---:|---:|---|
| Moby v28.5.2 | 406 / 728 passed | 545 / 728 passed | Combined work on PRs #187–197 before final fixes, 16 December 2026 |
| Published port upload | 20.58 Gbit/s | 79.21 Gbit/s | Guest IP before and after the bridge MTU change, median across three boots |
| `npm ci`, 394 packages | 1.57 s on the Mac | 7.85 s on a bind mount | A named volume for `node_modules` took 2.21 s |

The [engine comparison](https://org-cloudlei.github.io/hafen/compatibility/mac-results/)
includes 172 new passes and 33 new failures. The
[performance measurements](https://org-cloudlei.github.io/hafen/benchmarks/mac-results/)
come from earlier builds on the development Mac. See [PLAN.md](./PLAN.md) for v1.0 targets
and [bench/sources.md](./bench/sources.md) for the scope of external comparisons.

## Status

Hafen runs Linux containers on Apple Silicon Macs. The engine and desktop app are ready
for local development testing. Create containers with the Docker CLI, then use the app
to start, stop and restart them or follow their logs. BuildKit runs in the VM.
Local Compose exercises cover health checks, profiles, scaling, watch restarts and file sync.
Full Compose compatibility is still in progress. See
[project status](./docs/src/content/docs/start/status.md) for supported commands, the [Docker compatibility dashboard](https://org-cloudlei.github.io/hafen/compatibility/moby/)
for test results and [PLAN.md](./PLAN.md) for the roadmap.

## Try it locally

On macOS 14 or later with Apple Silicon, install the [development tools](./CONTRIBUTING.md).
The first build uses a running Docker engine such as OrbStack to build the guest. From the
repository root, run:

```sh
cargo xtask dev
```

If you already have guest files from an earlier checkout, stop your development daemon and
rebuild them with `cargo xtask rootfs` before `cargo xtask dev`. This includes the new BuildKit
daemon and the guest support for copying files and reporting stats.

The command opens `target/Hafen.app` and starts a signed `hafend` if needed. In a second terminal,
run a container on Hafen without changing your Docker context:

```sh
DOCKER_HOST=unix://$HOME/.hafen/run/docker.sock docker run --rm alpine echo "Hello from Hafen"
```

Use ⌘1 for the engine overview and ⌘2 for containers. Tab moves between the sidebar,
toolbar, list, actions and detail tabs. Use ↑ and ↓ to select a container, Return or Space
to activate a button, and ← and → to switch between Overview and Logs. ⌘R refreshes
the current engine state or retries the connection.

Closing the app leaves containers running. Press Ctrl-C in the terminal that started the
daemon to shut it down. The next launch reuses the guest files and persistent data disk.

## Planned usage

```sh
# Installation (planned, macOS 14+ on Apple Silicon)
brew install --cask hafen

# Migration
hafen import orbstack              # or: docker-desktop, colima

# Everyday use: your usual docker just works
docker run --rm -it alpine
docker compose up

# Extras
hafen k8s create demo --version latest
hafen open web                     # opens https://web.hafen.test
hafen doctor                       # check network, DNS, VPN, certificates
hafen mcp                          # MCP server for AI agents
hafen bench                        # reproduce benchmarks locally

# After v1.0
hafen machine create dev --distro ubuntu
hafen share 3000                   # public tunnel
```

## Development

Requirements: Mac with Apple Silicon, macOS 14+, Xcode Command Line Tools, [rustup](https://rustup.rs), Homebrew.

```sh
brew bundle          # development tools
cargo xtask setup    # Git hooks, tool check
cargo xtask ci       # same checks as CI
cargo run -p hafen-cli -- doctor
```

Run the daemon with its VM (the kernel build needs Docker):

```sh
cargo xtask install-vm                          # build kernel, rootfs, data disk template → ~/.hafen/vm
cargo xtask sign && target/debug/hafend         # boots the VM; Ctrl-C shuts it down in order
cargo run -p hafen-cli -- status                # in a second terminal: daemon and VM state
DOCKER_HOST=unix://$HOME/.hafen/run/docker.sock docker run --rm alpine echo hi
                                                # the Docker API: system, image, container and
                                                # network endpoints with logs, attach and exec
```

`hafend --kernel <Image> --rootfs <erofs>` boots other files, `--initramfs <cpio>` boots a test
initramfs (`cargo xtask initramfs`, no Docker) instead of the root file system, and `--no-vm`
serves only the API.
Images live on a sparse data disk, `~/.hafen/vm/data.img` (64 GiB by default, `--data-size`),
created from the installed template on the first start and never reformatted
([docs](./docs/src/content/docs/reference/storage.md)).
`hafend` shares `/Users` with the VM over virtiofs (mounted at `/Users`) and forwards file
changes from the Mac as inotify events; `--share PATH[:ro]` shares other directories,
`--no-share` none ([docs](./docs/src/content/docs/reference/file-sharing.md)).
Trusted containers can access Hafen's Docker API with
`-v /var/run/docker.sock:/var/run/docker.sock`, even with `--no-share`.
Containers get Docker's bridge networks with name resolution on user-defined networks, and
ports published with `-p`/`-P` are reachable at `localhost` on the Mac
([docs](./docs/src/content/docs/reference/networking.md)). Bridge interfaces default to MTU 65535
for local traffic. The container default route stays at or below 1500 bytes.
The guest console goes to `~/.hafen/vm/console.log`. The guest's MAC address is generated on
the first boot and kept in `~/.hafen/vm/mac-address`, so the guest keeps its network address
across restarts.

Internal alpha (#49): `tests/alpha/smoke.sh` runs a daily `docker` workload (pull, ports, bind
mounts, volumes, a daemon restart) against a private, throw-away `hafend`; what to record and
how to triage is in the [runbook](./tests/alpha/README.md).

Details in [CONTRIBUTING.md](./CONTRIBUTING.md).

## License

Apache-2.0

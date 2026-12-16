# <img src="./design/brand/favicon.svg" width="36" alt=""> Hafen

[![CI](https://github.com/org-cloudlei/hafen/actions/workflows/ci.yml/badge.svg)](https://github.com/org-cloudlei/hafen/actions/workflows/ci.yml) [![CodeQL](https://github.com/org-cloudlei/hafen/actions/workflows/codeql.yml/badge.svg)](https://github.com/org-cloudlei/hafen/actions/workflows/codeql.yml) [![OpenSSF Scorecard](https://api.scorecard.dev/projects/github.com/org-cloudlei/hafen/badge)](https://scorecard.dev/viewer/?uri=github.com/org-cloudlei/hafen) [![License](https://img.shields.io/badge/license-Apache--2.0-blue)](./LICENSE)

> The fastest and most beautiful way to run containers and Kubernetes on the Mac.
> Open source and free, including for companies. Linux and Windows will follow.

**Hafen** is an open-source container platform for developers. It replaces
Docker Desktop and OrbStack with an engine, a CLI and a fast desktop app,
written entirely in Rust (app built with [GPUI](https://gpui.rs)).

## Why Hafen?

| | Hafen (v1.0 target) | Kiri¹ | OrbStack | Docker Desktop |
|---|---|---|---|---|
| Open source | ✅ Apache-2.0 | ✅ | ❌ | ❌ |
| Free for companies too | ✅ | ✅ | ❌ | ❌ |
| macOS / Windows / Linux | ✅ / planned / planned | ✅ / ✅ / ✅ | ✅ / ❌ / ❌ | ✅ / ✅ / ✅ |
| Port throughput (macOS) | **≥ 40 Gbit/s** | user-space proxy | – | – |
| `docker run` via the API, p50 (macOS) | **≤ 5 ms** (stretch: ≤ 1.5 ms) | 2.55 ms | – | – |
| Idle RAM (daemon) | **≤ 15 MB** | ~15 MB | – | – |
| Local domains with HTTPS | ✅ | ✅ | ✅ | ❌ |
| MCP server for AI agents | ✅ | – | – | – |
| GPU in containers (macOS) | planned (after v1.0) | ❌ | ❌ | ❌ |
| Desktop app | Rust/GPUI | native | native (Mac only) | Electron |
| Reproducible public benchmarks | ✅ CI | self-reported | – | – |

*All Hafen figures are targets, see [PLAN.md](./PLAN.md).*
*¹ Vendor figures, not yet re-measured with the Hafen harness. Figures for OrbStack and
Docker Desktop will be measured in Phase 0 and published only after that.*

## Core ideas

- **Compatible first, then fast:** Docker CLI, Compose, buildx, kubectl, Dev Containers and Testcontainers work unchanged. Optimizations land only if the conformance tests stay green.
- **Measure, don't claim:** public, reproducible benchmarks in CI and conformance tests against the Moby and OCI test suites.
- **Fast:** minimal VM, custom init process in Rust, port forwarding without a user-space proxy.
- **Beautiful:** a fast, GPU-rendered desktop app, plus a first-class CLI.
- **Focus:** macOS (Apple Silicon) done really well first, then Linux and Windows.

## Status

Hafen runs Linux containers on Apple Silicon Macs. The engine and desktop app are ready
for local development testing. Create containers with the Docker CLI, then use the app
to start, stop and restart them or follow their logs. Image builds are still planned.
Local Compose exercises cover health checks, profiles, scaling and watch restarts.
Full Compose compatibility is still in progress. See [project status](./docs/src/content/docs/start/status.md) for supported
commands, the [Docker compatibility dashboard](https://org-cloudlei.github.io/hafen/compatibility/moby/)
for test results and [PLAN.md](./PLAN.md) for the roadmap.

## Try it locally

On macOS 14 or later with Apple Silicon, install the [development tools](./CONTRIBUTING.md).
The first build uses a running Docker engine such as OrbStack to build the guest. From the
repository root, run:

```sh
cargo xtask dev
```

This opens `target/Hafen.app` and starts a signed `hafend` if needed. In a second terminal,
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

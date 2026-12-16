---
title: Getting started
description: Build Hafen from source on an Apple Silicon Mac and run the commands that work today.
---

:::caution[Development build]
Hafen has no installer or Homebrew cask yet. Use a disposable workload while testing the
engine. See [Project status](../status/) for current limitations.
:::

## Requirements

- A Mac with **Apple Silicon** (M1 or newer). Intel Macs are not supported.
- **macOS 14** (Sonoma) or later.
- Xcode Command Line Tools: `xcode-select --install`
- [rustup](https://rustup.rs). The Rust version is pinned in the repository and installed
  automatically on the first build.
- [Homebrew](https://brew.sh) for the development tools.
- A Docker CLI and a running Docker-compatible engine such as OrbStack for the first
  Linux guest build.

Linux and Windows hosts are planned after v1.0, see [System requirements](../../reference/requirements/).

## Build from source

```sh
git clone https://github.com/org-cloudlei/hafen.git
cd hafen
brew bundle          # development tools (cargo-nextest, cargo-deny, ...)
cargo xtask dev      # open Hafen and start a local daemon if needed
```

The first run builds missing guest files under `target/`. Later launches reuse those files.
The command signs `hafend` locally and opens `target/Hafen.app`. A running daemon is reused.
Closing the app leaves the engine running. Ctrl-C in the terminal that started the engine
shuts it down. Its [data disk](../../reference/storage/) persists across launches.

### Updating an existing checkout

When guest code or the guest image changes, stop the development daemon and run
`cargo xtask rootfs` before the next `cargo xtask dev`. This is required for BuildKit,
file copying and container stats on older checkouts. An independently installed
daemon uses [installed guest files](../../reference/storage/) and needs
`cargo xtask install-vm` followed by a restart. Keep your persistent data disk.

## Run a container

In another terminal, try a short command and a web server. The examples select Hafen
for one command at a time, leaving your Docker context unchanged.

```sh
DOCKER_HOST=unix://$HOME/.hafen/run/docker.sock docker run --rm alpine echo "Hello from Hafen"
DOCKER_HOST=unix://$HOME/.hafen/run/docker.sock docker run -d --rm --name hafen-demo -p 127.0.0.1:8080:80 nginx:alpine
curl http://127.0.0.1:8080
DOCKER_HOST=unix://$HOME/.hafen/run/docker.sock docker stop hafen-demo
```

Pick another host port if 8080 is already in use.

## Check your system: `hafen doctor`

```sh
cargo run -p hafen-cli -- doctor
```

`doctor` reports your operating system, macOS version and CPU architecture, and whether Hafen
supports them. It exits with `0` on a supported system and `1` otherwise. For scripts, every
command also accepts `--json`:

```sh
cargo run -p hafen-cli -- doctor --json
```

## Check the daemon

For a terminal-only session, install the guest files and sign the daemon with the
Virtualization.framework entitlement. Skip this step if `cargo xtask dev` is running.

```sh
cargo xtask install-vm
cargo xtask sign && target/debug/hafend
```

In a second terminal:

```sh
cargo run -p hafen-cli -- status
```

`status` connects to `hafend` over gRPC on its Unix socket (`~/.hafen/run/hafend.sock`, or
`$HAFEN_SOCKET` if set) and prints the daemon version, the VM's state, containerd's version and
the [data disk](../../reference/storage/) with its usage. The command exits with `1` if the
daemon is not reachable.

## Use the `docker` CLI: the Docker Engine API

`hafend` also serves the Docker Engine API, on `~/.hafen/run/docker.sock` (or
`$HAFEN_DOCKER_SOCKET`). Query the engine with:

```sh
DOCKER_HOST=unix://$HOME/.hafen/run/docker.sock docker info
```

Setting `DOCKER_HOST` for one command leaves your docker contexts alone. Details:
[CLI reference](../../reference/cli/#docker-engine-api).

## Benchmark installed engines: `hafen bench`

`hafen bench` measures container engines that are already installed on your Mac, such as
Docker Desktop, OrbStack or Colima, through their Docker Engine API. Select Hafen explicitly by passing its socket.

```sh
cargo run -p hafen-cli -- bench --list   # engines found and available scenarios
cargo run -p hafen-cli -- bench --engine "hafen=unix://$HOME/.hafen/run/docker.sock"
```

Engines that are not installed or not running are skipped. Options, exit codes and the
measurement method are described in [Benchmark methodology](../../benchmarks/methodology/).

## Next steps

- Read the [CLI reference](../../reference/cli/) for all commands available today.
- Want to help? Start with
  [CONTRIBUTING.md](https://github.com/org-cloudlei/hafen/blob/main/CONTRIBUTING.md): it covers
  the full development workflow, including the guest kernel and VM tests.

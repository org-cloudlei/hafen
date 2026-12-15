---
title: Getting started
description: Build Hafen from source on an Apple Silicon Mac and run the commands that work today.
---

:::caution[Phase 0: no release yet]
Hafen is in its foundation phase. There is **no installer, no Homebrew cask and no container
engine yet**: `docker run` does not go through Hafen today. This page shows how to build Hafen
from source and try the parts that already work. The planned user experience is described in
[Project status](../status/).
:::

## Requirements

- A Mac with **Apple Silicon** (M1 or newer). Intel Macs are not supported.
- **macOS 14** (Sonoma) or later.
- Xcode Command Line Tools: `xcode-select --install`
- [rustup](https://rustup.rs). The Rust version is pinned in the repository and installed
  automatically on the first build.
- [Homebrew](https://brew.sh) for the development tools.

Linux and Windows hosts are planned after v1.0, see [System requirements](../../reference/requirements/).

## Build from source

```sh
git clone https://github.com/org-cloudlei/hafen.git
cd hafen
brew bundle          # development tools (cargo-nextest, cargo-deny, ...)
cargo build          # builds the host crates, including the hafen CLI and the hafend daemon
```

The binaries end up in `target/debug/`. The examples below use `cargo run`, which builds on
demand.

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

## Start the daemon and query it: `hafen status`

The daemon `hafend` must be signed with the Virtualization.framework entitlement, so build and
start it through `xtask` rather than plain `cargo run`:

```sh
cargo xtask sign && target/debug/hafend
```

In a second terminal:

```sh
cargo run -p hafen-cli -- status
```

`status` connects to `hafend` over gRPC on its Unix socket (`~/.hafen/run/hafend.sock`, or
`$HAFEN_SOCKET` if set) and prints the daemon version and whether the VM is running. In Phase 0
the daemon does not start a VM yet, so the VM is always reported as stopped. The command exits
with `1` if the daemon is not reachable.

## Use the `docker` CLI: the Docker Engine API

`hafend` also serves the Docker Engine API, on `~/.hafen/run/docker.sock` (or
`$HAFEN_DOCKER_SOCKET`). So far it answers `docker version` and `docker info`:

```sh
DOCKER_HOST=unix://$HOME/.hafen/run/docker.sock docker info
```

Setting `DOCKER_HOST` for one command leaves your docker contexts alone. Details:
[CLI reference](../../reference/cli/#docker-engine-api).

## Benchmark installed engines: `hafen bench`

`hafen bench` measures container engines that are already installed on your Mac, such as
Docker Desktop, OrbStack or Colima, through their Docker Engine API. Hafen itself is not a
measurable engine yet.

```sh
cargo run -p hafen-cli -- bench --list   # engines found and available scenarios
cargo run -p hafen-cli -- bench          # every reachable engine, every scenario
```

Engines that are not installed or not running are skipped. Options, exit codes and the
measurement method are described in [Benchmark methodology](../../benchmarks/methodology/).

## Next steps

- Read the [CLI reference](../../reference/cli/) for all commands available today.
- Want to help? Start with
  [CONTRIBUTING.md](https://github.com/org-cloudlei/hafen/blob/main/CONTRIBUTING.md): it covers
  the full development workflow, including the guest kernel and VM tests.

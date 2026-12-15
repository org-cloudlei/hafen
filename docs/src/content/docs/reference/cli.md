---
title: CLI
description: Commands of the hafen CLI that are available in Phase 0.
---

The `hafen` CLI covers everything the Docker CLI does not. In Phase 0 it has four commands.
Every command accepts the global `--json` flag and then prints machine-readable output.

| Command | Purpose | Exit codes |
|---|---|---|
| `hafen version` | Print the CLI version. | `0` |
| `hafen doctor` | Check whether this system can run Hafen (macOS version, architecture). | `0` supported, `1` not supported |
| `hafen status` | Show whether the `hafend` daemon is running, its version, the VM state and the version of containerd in the VM. | `0` running, `1` not reachable |
| `hafen bench` | Benchmark container engines through their Docker Engine API. | `0` success, `1` a scenario failed, `2` usage error, `3` a requested engine is not available or no engine is reachable |
| `hafen bench compare` | Compare two benchmark runs with the statistical regression gate (Mann-Whitney U test plus effect size). Prints Markdown. | `0` no regression (warnings included), `1` regression, `2` usage error, `3` a result file is unreadable or invalid |

Until there is a release, run the CLI from a source checkout with
`cargo run -p hafen-cli -- <command>`, see [Getting started](../../start/getting-started/).

## Environment variables

| Variable | Meaning |
|---|---|
| `HAFEN_SOCKET` | Path of the daemon's gRPC socket. Default: `~/.hafen/run/hafend.sock`. |
| `HAFEN_DOCKER_SOCKET` | Path of the daemon's Docker Engine API socket (read by `hafend`). Default: `~/.hafen/run/docker.sock`. |
| `HAFEN_LOG` | Log filter, for example `HAFEN_LOG=debug`. |

## Docker Engine API

`hafend` serves the Docker Engine API on `~/.hafen/run/docker.sock`. Point the `docker` CLI or
any Docker SDK at it with `DOCKER_HOST`:

```sh
export DOCKER_HOST=unix://$HOME/.hafen/run/docker.sock
docker version
docker info
```

It supports API versions **1.44 to 1.51**; clients negotiate the version through `/_ping` and
then prefix every path with it (`/v1.51/info`). A version outside that range gets
`400 Bad Request` with a Docker-style JSON error (`{"message": "client version 1.99 is too new.
Maximum supported API version is 1.51"}`).

| Endpoint | Status |
|---|---|
| `GET`/`HEAD /_ping` | Works: `OK`, with the `Api-Version`, `Ostype` and `Docker-Experimental` headers. |
| `GET /version` | Works: Hafen version, API versions, `linux`/`arm64`, the guest kernel once the VM runs. |
| `GET /info` | Works: VM CPUs and memory, guest kernel, VM state as label `com.hafen.vm.state`, a warning while the VM is not running. Container and image counts are `0` until containers can run. |
| Everything else | Not yet: `404` with `{"message": "page not found"}`. |

Options of `hafen bench` and `hafen bench compare` are listed in [Benchmark methodology](../../benchmarks/methodology/).

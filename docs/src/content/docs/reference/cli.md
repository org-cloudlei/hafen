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
| `hafen status` | Show whether the `hafend` daemon is running, its version and the VM state. | `0` running, `1` not reachable |
| `hafen bench` | Benchmark container engines through their Docker Engine API. | `0` success, `1` a scenario failed, `2` usage error, `3` a requested engine is not available or no engine is reachable |
| `hafen bench compare` | Compare two benchmark runs with the statistical regression gate (Mann-Whitney U test plus effect size). Prints Markdown. | `0` no regression (warnings included), `1` regression, `2` usage error, `3` a result file is unreadable or invalid |

Until there is a release, run the CLI from a source checkout with
`cargo run -p hafen-cli -- <command>`, see [Getting started](../../start/getting-started/).

## Environment variables

| Variable | Meaning |
|---|---|
| `HAFEN_SOCKET` | Path of the daemon's gRPC socket. Default: `~/.hafen/run/hafend.sock`. |
| `HAFEN_LOG` | Log filter, for example `HAFEN_LOG=debug`. |

Options of `hafen bench` and `hafen bench compare` are listed in [Benchmark methodology](../../benchmarks/methodology/).

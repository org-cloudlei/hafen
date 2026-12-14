# Benchmark methodology

How `hafen bench` measures, and how to reproduce a run. Background: PLAN.md, chapter 1
(principle 2, "Measure, don't claim"), chapter 4 (SLOs) and chapter 12 (benchmarks, regression
gate, ADR-010).

## Running it locally

```sh
cargo build -p hafen-cli
target/debug/hafen bench --list                 # engines found and scenarios
target/debug/hafen bench                        # every reachable engine, every scenario
target/debug/hafen bench --engine orbstack --scenario run-api -n 100
target/debug/hafen --json bench -o bench/results/$(date +%s).json
```

| Option | Default | Meaning |
|---|---|---|
| `-e, --engine` | all known engines | `docker-desktop`, `orbstack`, `kiri`, `colima`, `podman`, `context:<name>` or `[name=]unix:///path/docker.sock`; repeatable or comma-separated |
| `-s, --scenario` | all | `run-api`, `run-cli` |
| `-n, --iterations` | 30 | measured iterations per engine and scenario |
| `--warmup` | 5 | unmeasured iterations before measuring |
| `--order` | `interleaved` | `interleaved` or `sequential` (see below) |
| `--image` | `alpine:latest` | image for the `run` scenarios |
| `--timeout` | 60 | seconds per iteration |
| `-o, --output` | `~/.hafen/bench/<UTC timestamp>.json` | results file (`bench/results/` is git-ignored) |
| `--json` | off | print the result document instead of the table |

Exit codes: `0` success, `1` at least one scenario failed (the results file is still written),
`2` usage error, `3` a requested engine is not available or no engine is reachable.

Without `--engine`, engines that are not installed or not running are **skipped**: they appear
in the result with `status: "skipped"` and a reason, and the run still succeeds. An engine named
with `--engine` must be reachable, otherwise the run aborts with exit code 3 before measuring.

The Docker CLI scenario needs `docker`; it is looked up on `$PATH`, then in
`~/.orbstack/bin`, `/usr/local/bin`, `/opt/homebrew/bin` and Docker Desktop's app bundle.

### Tests

- `cargo nextest run -p hafen-cli` covers the pure logic (statistics, schema, engine
  resolution, scheduling) and runs the binary end to end against a fake Docker API.
- `cargo nextest run -p hafen-cli --run-ignored only` additionally measures a real engine
  (5 iterations). It uses `orbstack` unless `HAFEN_BENCH_ENGINE` names another engine.

## Engines

Every engine is measured through its Docker Engine API endpoint (a Unix socket), so the same
suite runs unchanged against Docker Desktop, OrbStack, Kiri, Colima, Podman and, once its
Docker API exists (#37), Hafen. Discovery, in this order per engine:

1. a Docker CLI context with the engine's name (`~/.docker/contexts`, or `$DOCKER_CONFIG`),
2. the engine's well-known socket path.

| Engine | Context | Socket |
|---|---|---|
| `docker-desktop` | `desktop-linux` | `~/.docker/run/docker.sock` |
| `orbstack` | `orbstack` | `~/.orbstack/run/docker.sock` |
| `kiri` | `kiri` | `~/.kiri/run/docker.sock` |
| `colima` | `colima` | `~/.colima/default/docker.sock`, `~/.config/colima/default/docker.sock` |
| `podman` | `podman` | `$TMPDIR/podman/podman-machine-default-api.sock`, `~/.local/share/containers/podman/machine/podman.sock` |

An engine counts as reachable if it answers `GET /_ping` within 5 s. Only `unix://` endpoints are
supported.

## Scenarios

| Id | What is timed | v1.0 target (PLAN.md, ch. 4) |
|---|---|---|
| `run-api` | `run alpine true` via the API: `POST /containers/create`, `POST /containers/{id}/start`, `POST /containers/{id}/wait?condition=not-running`; the timer stops when `wait` returns | p50 ≤ 5 ms, p99 ≤ 10 ms |
| `run-cli` | wall time of the process `docker --host <endpoint> run --rm alpine true`, from spawn to exit | p50 ≤ 20 ms |

Not timed:

- Pulling the image. Before measuring, each engine is checked for the image and pulls it if it
  is missing. The image ID is recorded per engine.
- Removing the container of a `run-api` iteration (`DELETE /containers/{id}?force=true`).
  `run-cli` uses `--rm`, so removal is part of what the user waits for and is timed.
- Connecting to the socket: the API client keeps one HTTP/1.1 connection alive across requests,
  like the Docker CLI and the SDKs.

Every container the harness creates through the API carries the label `dev.hafen.bench`.

An iteration fails if a request fails, the container exits non-zero or the timeout is hit. The
first failure stops that engine/scenario pair (`status: "failed"` with the error), because a
partial sample would bias the statistics; other pairs keep running. The run then exits with 1.

### Not measured yet

These SLOs from PLAN.md, chapter 4 get their scenarios with the work that makes them measurable.
`hafen bench --list` prints the same list.

| Metric | v1.0 target | Issue |
|---|---|---|
| Published-port throughput | ≥ 40 Gbit/s | #22 |
| VM cold start to ready | ≤ 150 ms | #16 |
| Wake from sleep | ≤ 100 ms | #16 |
| Daemon RAM while the VM sleeps | ≤ 15 MB | #79 |
| Idle CPU | 0.0 % | #79 |
| Bind mount read, 1 GB (virtiofs) | ≥ 2 GB/s | #43 |
| Bind mount, `npm install` on a large repo | ≤ 1.5× native | #43 |
| Kubernetes cluster ready (warm / cold) | ≤ 10 s / ≤ 20 s | #73 |
| 10 idle containers, host RAM | ≤ 400 MB | #79 |
| App: cold start to first frame | ≤ 300 ms | #30 |
| App: idle RAM | ≤ 80 MB | #30 |
| Install size (without k3s) | ≤ 150 MB | #70 |

## Iterations, warm-up and order

- **Warm-up:** 5 iterations per engine and scenario by default. They fill caches (image layers,
  page cache, the engine's own state) and wake the VM. They are recorded in `warmup` but never
  enter the statistics.
- **Iterations:** 30 by default, the minimum the regression gate needs (ADR-010). For a stable
  p99, use more: with n = 30 the p99 is interpolated between the two largest values, so it is
  close to the maximum. Use `-n 100` or more for published p99 figures.
- **Interleaving (default):** iterations run round-robin over all engine/scenario pairs, one
  iteration per pair per round, and the starting pair rotates each round. Slow drift (thermal
  throttling, Spotlight, background updates) then hits every pair equally instead of
  penalizing whichever ran last. Warm-up rounds run first, the same way.
- **Engine order:** known engines in the order of the table above, engines given with
  `--engine` in command-line order; within that, rotation as described. With `--order sequential`
  each pair runs all its iterations in a block, in table order; use this only to isolate one
  engine's behavior.
- All engines that are running stay running during the whole benchmark. For a clean comparison,
  quit engines that are not being measured.

## Statistics

All raw values are nanoseconds from the monotonic clock (`std::time::Instant`, i.e.
`mach_absolute_time` on macOS).

- **Percentiles:** linear interpolation between closest ranks, Hyndman & Fan type 7 (the default
  of R and NumPy). For the ascending sample `x[0..n]`: `h = (n − 1) · p`, then
  `x[⌊h⌋] + (h − ⌊h⌋) · (x[⌊h⌋ + 1] − x[⌊h⌋])`.
- **Mean**, **min**, **max**, and the **sample standard deviation** (divisor `n − 1`).
- The regression gate (#9) does not use the summary: it compares the raw `samples` of two runs
  with the Mann-Whitney U test plus effect size.

## Host isolation

Results are only comparable when the host is quiet and stable:

- Connect power. On battery, macOS throttles; `hafen bench` warns and records
  `environment.power_source`.
- Turn off Low Power Mode (recorded as `environment.low_power_mode` where `pmset` reports it).
- Quit other apps, pause Time Machine, and wait until Spotlight indexing has finished. The 1, 5
  and 15 minute load averages at the start are recorded in `environment.load_average`.
- Do not use the machine while the benchmark runs; keep it awake (`caffeinate -dims hafen bench`).
- Reference runners are listed in `hardware.md`.

## What every result records

Engine name and version (`/version` and `/info`: engine version, API version, kernel, VM CPUs and
memory), the image ID, the host (model, chip, CPUs, memory, macOS version), the power state,
Hafen's version and the Git revision (`HEAD` of the checkout `hafen bench` runs in, plus whether
tracked files were modified; `HAFEN_BENCH_REVISION` overrides it, e.g. in CI), start and end time
in UTC, the full configuration and every raw value.

## Result format (schema v1)

A JSON document with `"format": "hafen-bench"` and `"schema_version": 1`. Additive changes keep
the version; renaming, removing or re-typing a field bumps it. Abridged example:

```json
{
  "format": "hafen-bench",
  "schema_version": 1,
  "hafen_version": "0.1.0",
  "revision": { "commit": "3e363b1…", "dirty": false },
  "started_at": "2026-12-14T21:05:09Z",
  "finished_at": "2026-12-14T21:05:40Z",
  "host": { "os": "macos", "arch": "aarch64", "macos_version": { "major": 26, "minor": 2 },
            "model": "Mac14,3", "chip": "Apple M2", "cpus": 8, "memory_bytes": 17179869184 },
  "environment": { "power_source": "AC Power", "low_power_mode": false,
                   "load_average": [1.5, 1.25, 1.0] },
  "config": { "iterations": 30, "warmup": 5, "order": "interleaved", "image": "alpine:latest",
              "timeout_secs": 60, "scenarios": ["run-api", "run-cli"] },
  "engines": [
    { "id": "example", "name": "Example", "status": "available", "reason": null,
      "endpoint": "unix:///Users/me/.example/docker.sock",
      "source": { "kind": "context", "value": "example" },
      "version": { "version": "29.0.0", "api_version": "1.52", "os": "linux", "arch": "arm64",
                   "kernel_version": "6.12.0", "operating_system": "Example", "cpus": 8,
                   "memory_bytes": 8589934592 },
      "image_id": "sha256:…" },
    { "id": "colima", "name": "Colima", "status": "skipped",
      "reason": "not installed (no Docker context or socket found)", "endpoint": null,
      "source": null, "version": null, "image_id": null }
  ],
  "results": [
    { "engine": "example", "scenario": "run-api", "status": "ok", "reason": null, "unit": "ns",
      "warmup": [ … 5 values … ],
      "samples": [ … 30 values, in the order they ran … ],
      "summary": { "n": 30, "min": …, "max": …, "mean": …, "stddev": …, "p50": …, "p99": … } }
  ]
}
```

| Field | Meaning |
|---|---|
| `engines[].status` | `available` or `skipped` (with `reason`) |
| `engines[].source.kind` | `context` (with the context name as `value`), `socket` or `explicit` |
| `results[]` | one entry per available engine and scenario |
| `results[].status` | `ok`, `skipped` (e.g. no Docker CLI for `run-cli`) or `failed`, with `reason` |
| `results[].unit` | always `ns` in v1; applies to `warmup`, `samples` and `summary` |
| `results[].samples` | every measured iteration in chronological order |
| `results[].summary` | statistics over `samples`; `null` unless `status` is `ok` |

## Publishing numbers

Measurements of other products stay local until they are entered in `sources.md` with version,
hardware and date (AGENTS.md). Runs on a developer laptop prove that the harness works; they are
not comparison figures.

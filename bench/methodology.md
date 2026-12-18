# Benchmark methodology

How `hafen bench` measures, and how to reproduce a run. Background: PLAN.md, chapter 1
(principle 2, "Measure, don't claim"), chapter 4 (SLOs) and chapter 12 (benchmarks, regression
gate, ADR-010).

## Running it locally

```sh
cargo build -p hafen-cli
target/debug/hafen bench --list                 # engines found and scenarios
target/debug/hafen bench                        # every reachable engine, latency suite
target/debug/hafen bench --engine orbstack --scenario run-api -n 100
target/debug/hafen bench --engine orbstack --suite io --check   # set up and verify only
target/debug/hafen --json bench -o bench/results/$(date +%s).json
target/debug/hafen bench versus bench/results/<file>.json        # Hafen vs. the others
bench/engine-compare.sh --engine orbstack --suite all            # with a private hafend
```

| Option | Default | Meaning |
|---|---|---|
| `-e, --engine` | all known engines | `hafen`, `docker-desktop`, `orbstack`, `kiri`, `colima`, `podman`, `context:<name>` or `[name=]unix:///path/docker.sock`; repeatable or comma-separated |
| `--suite` | `latency` | `latency` (`run-api`, `run-cli`), `io` (`read-cold`, `read-warm`, `tcp-upload`, `tcp-download`), `install` (`npm-ci`) or `all` |
| `-s, --scenario` | the suite's | scenarios instead of a suite (see "Scenarios") |
| `-n, --iterations` | 30 | measured iterations per engine and scenario |
| `--warmup` | 5 | unmeasured iterations before measuring |
| `--order` | `interleaved` | `interleaved` or `sequential` (see below) |
| `--image` | `alpine:3.23` (pinned by digest) | image for the `run` scenarios |
| `--timeout` | 60 | seconds per iteration |
| `--baseline` | `hafen` | engine the comparison in the result is made against |
| `--work-dir` | `~/.hafen/bench` | where the run creates its private test data directory `run-<run id>` (or `work-<run id>` in the default) |
| `--keep-work-dir` | off | keep that directory |
| `--read-mib` | 1024 | size of the shared read file |
| `--tcp-mib` | 1024 | bytes per TCP sample |
| `--npm-project` | `docs` | project whose `package.json`, `package-lock.json` and `.npmrc` `npm-ci` installs |
| `--settle` | 2 | seconds between removing `node_modules` and a timed `npm-ci` |
| `--check` | off | pull and verify the images, set up and verify the test data, the TCP server and the npm cache on every engine, then clean up; nothing is measured |
| `-o, --output` | `~/.hafen/bench/<UTC timestamp>.json` | results file (`bench/results/` is git-ignored) |
| `--json` | off | print the result document instead of the table |

Exit codes: `0` success, `1` at least one scenario failed or the run was interrupted (the results
file is still written), `2` usage error, `3` a requested engine is not available or no engine is
reachable.

Without `--engine`, engines that are not installed or not running are **skipped**: they appear
in the result with `status: "skipped"` and a reason, and the run still succeeds. An engine named
with `--engine` must be reachable, otherwise the run aborts with exit code 3 before measuring.

The Docker CLI scenario needs `docker`; it is looked up on `$PATH`, then in
`~/.orbstack/bin`, `/usr/local/bin`, `/opt/homebrew/bin` and Docker Desktop's app bundle.

### Tests

- `cargo nextest run -p hafen-cli` covers the pure logic (statistics, schema, engine
  resolution, scheduling, image layer checks, tree manifests, the comparison) and runs the binary
  end to end against a fake Docker API. The fake runs the container side of the read and TCP
  scenarios (`guest.py`) as host processes, so these tests need `python3` (3.8 or newer); they
  check setup, timing, cleanup, the layer check, `--check` and `hafen bench versus`.
- `cargo nextest run -p hafen-cli --run-ignored only` additionally measures a real engine
  (5 iterations). It uses `orbstack` unless `HAFEN_BENCH_ENGINE` names another engine.

## Engines

Every engine is measured through its Docker Engine API endpoint (a Unix socket), so the same
suite can address Docker Desktop, OrbStack, Kiri, Colima, Podman and Hafen. For comparisons,
measure a private, disposable `hafend` (`bench/engine-compare.sh`, see "Engine comparison")
rather than the daemon that holds your containers. Automatic discovery checks the engines below
in this order per engine:

1. a Docker CLI context with the engine's name (`~/.docker/contexts`, or `$DOCKER_CONFIG`),
2. the engine's well-known socket path.

| Engine | Context | Socket |
|---|---|---|
| `hafen` | `hafen` | `~/.hafen/run/docker.sock` |
| `docker-desktop` | `desktop-linux` | `~/.docker/run/docker.sock` |
| `orbstack` | `orbstack` | `~/.orbstack/run/docker.sock` |
| `kiri` | `kiri` | `~/.kiri/run/docker.sock` |
| `colima` | `colima` | `~/.colima/default/docker.sock`, `~/.config/colima/default/docker.sock` |
| `podman` | `podman` | `$TMPDIR/podman/podman-machine-default-api.sock`, `~/.local/share/containers/podman/machine/podman.sock` |

An engine counts as reachable if it answers `GET /_ping` within 5 s. Only `unix://` endpoints are
supported.

## Scenarios

| Id | What is timed | Clock | v1.0 target (PLAN.md, ch. 4) |
|---|---|---|---|
| `run-api` | `run alpine true` via the API: `POST /containers/create`, `POST /containers/{id}/start`, `POST /containers/{id}/wait?condition=not-running`; the timer stops when `wait` returns | host | p50 ≤ 5 ms, p99 ≤ 10 ms |
| `run-cli` | wall time of the process `docker --host <endpoint> run --rm --label … alpine true`, from spawn to exit | host | p50 ≤ 20 ms |
| `read-cold` | one sequential read of the shared file (1 GiB) through a read-only bind mount in 1 MiB `read`s, from before `open` to after `close`; before the timer the file's pages are dropped from the guest page cache (`posix_fadvise(DONTNEED)`) | container | ≥ 2 GB/s (bind mount read) |
| `read-warm` | the same read right after an untimed read of the whole file (guest page cache warm) | container | none (reference) |
| `tcp-upload` | host → container: 1 GiB through the engine's published port on `127.0.0.1`, from writing the command until the container's byte count arrived | host | ≥ 40 Gbit/s (published-port throughput) |
| `tcp-download` | container → host: 1 GiB through the same port, from writing the command until the last byte was read | host | ≥ 40 Gbit/s |
| `npm-ci` | `npm ci --offline --ignore-scripts --no-audit --no-fund` from a warm cache into a bind-mounted private project copy, without network, from spawning npm until it exits (Node's `process.hrtime`, as `bench/npm-install.sh`) | container | ≤ 1.5× native, measured by `bench/npm-install.sh`; here the engines are compared with each other |

"Container" clock: the same program from the same image layers times itself inside the
container (`time.perf_counter_ns` in Python, `process.hrtime` in Node, both the guest's monotonic
clock) and prints the nanoseconds; starting and removing the sample container is outside the
timer on every engine. The container side is `crates/hafen-cli/src/bench/guest.py` (read, TCP)
and `npm_timer.js`, passed in the container's command, so nothing is built or loaded into an
engine.

Not timed:

- Pulling the images (by digest, for `linux/arm64`), and checking their layers (see "Engine
  comparison").
- Removing the container of a `run-api` iteration (`DELETE /containers/{id}?force=true`).
  `run-cli` uses `--rm`, so removal is part of what the user waits for and is timed.
- Connecting to the socket: the API client keeps one HTTP/1.1 connection alive across requests,
  like the Docker CLI and the SDKs. For TCP, opening the connection to the published port.
- Per-engine setup before the first iteration: writing the read file, the TCP server container,
  the npm cache. For `npm-ci`, removing the previous `node_modules` (in the sample container)
  and waiting `--settle` seconds.

Every container and volume the harness creates carries the labels `dev.hafen.bench=1` and
`dev.hafen.bench.run=<run id>` (`<UTC start>-<pid>`); `run-cli` passes them with `--label`.

An iteration fails if a request fails, the container exits non-zero or the timeout is hit. The
first failure stops that engine/scenario pair (`status: "failed"` with the error), because a
partial sample would bias the statistics; other pairs keep running. The run then exits with 1.

### Not measured yet

These SLOs from PLAN.md, chapter 4 get their scenarios with the work that makes them measurable.
`hafen bench --list` prints the same list.

| Metric | v1.0 target | Issue |
|---|---|---|
| Daemon RAM while the VM sleeps | ≤ 15 MB | #79 |
| Idle CPU | 0.0 % | #79 |
| Bind mount, `npm install` on a large repo | ≤ 1.5× native | #43 (`bench/npm-install.sh`, outside `hafen bench`) |
| Kubernetes cluster ready (warm / cold) | ≤ 10 s / ≤ 20 s | #73 |
| 10 idle containers, host RAM | ≤ 400 MB | #79 |
| App: cold start to first frame | ≤ 300 ms | #30 |
| App: idle RAM | ≤ 80 MB | #30 |
| Install size (without k3s) | ≤ 150 MB | #70 |

VM cold start and wake from sleep are measured by `cargo xtask bench-vm`, see the next section.
Published-port throughput is measured as far as the path exists today by
`cargo xtask bench-net`, see "Network throughput".

## Engine comparison (`hafen bench versus`, `bench/engine-compare.sh`)

PLAN.md, chapter 12: `hafen bench` runs the same suite against every reachable engine. This
section is about making that comparison fair and checkable, and about what it may and may not
claim.

### Same work on every engine

- **Same bytes, not the same tag.** Every image is pinned by its index digest and pulled for
  `linux/arm64` (`POST /images/create?fromImage=<repo>@sha256:…&platform=linux/arm64`). After
  pulling, the engine's `GET /images/{ref}/json` must report `Os: linux`, `Architecture: arm64`
  and exactly the uncompressed layer digests (`RootFS.Layers`) of the registry's arm64 image
  config. Otherwise that engine's scenarios of that image fail with the difference and are not
  measured. With a custom `--image` (no known layers) every engine must report the layers of the
  first engine that has it. The checks are recorded per engine in `engines[].images`.

  | Role | Image | Index digest | arm64 diff IDs |
  |---|---|---|---|
  | `run` | `alpine:3.23` | `sha256:469c9ea4…` | `4154419d…` |
  | `io` | `python:3.13-slim-bookworm` (Python 3.13.18) | `sha256:f0fa218d…` | `dffde27e…`, `29f61ae2…`, `d73f7307…`, `1cbd9333…` |
  | `install` | `node:26.15.0-bookworm-slim` (as `npm-install.sh`) | `sha256:4a580776…` | `dffde27e…`, `1095c22a…`, `d31c93e0…`, `fb236837…` |

  Full digests: `crates/hafen-cli/src/bench/images.rs` (read from the registry on 2026-12-16).
  Pulling by digest creates no tag, so no image name on an engine is moved; the harness never
  removes an image.
- **Same timer boundaries, same paths.** See the table in "Scenarios": the same program, the
  same container path (`/data/read.bin`, `/app`, port 5201 published on `127.0.0.1` with a port
  the engine chooses), the same host-side client for every engine. One Docker CLI (the first
  found) runs `run-cli` for every engine, each addressed with `--host`; its path and version are
  in `config.workload.docker_cli`.
- **CLI vs. API.** `run-cli` is what a user waits for (`docker run --rm`: CLI start, API version
  negotiation, attach, auto-remove); `run-api` is the engine alone (create, start, wait; removal
  untimed). The two are separate metrics and never mixed.
- **Shared read file, warm host cache.** One file of `--read-mib` MiB of incompressible,
  deterministic data, written once per run into the private work directory, `fsync`ed, mode
  0644, and read once on the host (SHA-256) so the Mac's page cache holds it. Every engine
  bind-mounts the same directory read-only. Before measuring, each engine's container reports
  size, permission bits and SHA-256 of what it sees (`guest.py verify`); a difference fails the
  engine's read scenarios. Every sample checks the byte count.
- **TCP per direction over localhost.** One server container per engine (`guest.py serve`,
  default network, `5201/tcp` published on `127.0.0.1`), one connection per sample, 1 MiB
  chunks on both sides. Upload ends when the container confirms the exact byte count, download
  when the host has read every byte; a short transfer fails the sample. On the Linux check below
  the instrument itself (Python server, host client, loopback) reached 69–83 Gbit/s, above the
  40 Gbit/s target; this has to be confirmed on the Mac with the same check.
- **Real offline installs in private directories.** `npm-ci` installs `--npm-project`'s
  lockfile. The npm cache is filled once, online and untimed, in a container of the first engine
  into the private work directory; every engine gets a byte-identical copy in a volume of its
  own (`hafen-bench-<run id>-npm-cache-<n>`, created only if no volume of that name exists).
  Every sample runs without network in a project copy of its own engine. After every sample the
  tree in the bind mount is listed **on the Mac** (relative path, type, permission bits, size,
  link target) and hashed; a tree that differs from the first sample of the run (on any engine)
  fails that engine's scenario with the first differences.
- **Interleaving and warm-up** as for every scenario (next section): all engines and scenarios
  rotate round by round; warm-up rounds run first and are kept apart.
- **Versions and resources** are recorded per engine: engine version, API version, kernel, OS,
  storage driver, CPUs and memory of the VM (`/version`, `/info`). Hafen's VM is 2 vCPUs and
  1 GiB (hafend's default); other engines run with their own settings. Where the product allows
  it, give it the same size for a like-for-like row (e.g. a Colima profile with `--cpu 2
  --memory 1`); otherwise the comparison states the difference next to every verdict.

### Isolation and cleanup

- The run writes test data only below its own directory (`<--work-dir>/run-<run id>`, created
  new; the run aborts if it exists) and removes only that directory.
- The run tracks its own container IDs. Cleanup also checks both `dev.hafen.bench=1` and
  `dev.hafen.bench.run=<run id>` on every container returned by a label search, even if an engine
  ignores the filter. Leftovers from `docker run --rm` fail `run-cli` on that engine. Cache volumes
  must match the name and both labels at creation and again before removal.
  Ctrl-C stops measuring and still cleans
  up. If cleanup fails, the result names the engine (`engines[].cleanup`) and the label to look
  for.
- The harness never changes a Docker context, never writes the user's Docker configuration and
  never installs, starts or stops an engine. `bench/engine-compare.sh` points `DOCKER_CONFIG` to an
  empty private directory, so not even the contexts are read; engines are named explicitly.
- Hafen is measured as a private, disposable daemon: `bench/engine-compare.sh` starts its own
  signed `hafend` with private sockets, state, logs, MAC file, a scratch data disk cloned from
  the template and one share, the test data directory, as `npm-install.sh` does.
- For the other engines, prefer a disposable instance where the product has one (a separate
  Colima profile, a separate Podman machine), created by you beforehand; OrbStack and Docker
  Desktop have a single engine per user, which the harness then shares with your own containers
  (it touches only its labeled resources).

### The comparison

`hafen bench` adds a `comparison` object to the result whenever the baseline (`--baseline`,
default `hafen`) was measured, and prints it after the table; `hafen bench versus <files…>`
computes it from saved results (several runs on one machine are pooled).

One row per metric and other engine:

| Metric | Statistic | Better | Target |
|---|---|---|---|
| `run-api p50` | median latency | lower | ≤ 5 ms |
| `run-api p99` | 99th percentile | lower | ≤ 10 ms (descriptive only) |
| `run-cli p50` | median latency | lower | ≤ 20 ms |
| `read-cold p50` | median throughput, GB/s | higher | ≥ 2 GB/s |
| `read-warm p50` | median throughput, GB/s | higher | – |
| `tcp-upload p50`, `tcp-download p50` | median throughput, Gbit/s | higher | ≥ 40 Gbit/s |
| `npm-ci p50` | median duration, s | lower | ≤ 1.5× native (`npm-install.sh`) |

Columns: the baseline's value and n, whether it meets the target, the other engine's value and
n, the **gap** (how many times faster or higher the baseline is; below 1× it is behind), the
two-sided Mann-Whitney U p-value and Cliff's delta on the durations (negative: the baseline
tends to be faster), and the **verdict**:

| Verdict | When |
|---|---|
| better / worse | comparable samples and p < 0.01 (`--alpha`); the sign of the Hodges–Lehmann shift decides |
| no significant difference | comparable samples, p ≥ 0.01 |
| no verdict | the samples are not comparable; the row lists why |

Comparable means: both engines have samples from the same runs, at least 30 each
(`--min-samples`), **equal sample sizes**, all runs on one machine, and the scenario's image
verified with identical layers on both engines. A tail percentile (`run-api p99`) is never
tested. Differing VM resources do not withhold the verdict but are stated next to it. The
target column judges the baseline's own samples only. There is no overall score or winner:
each row stands for itself, and a row without a verdict claims nothing.

Results of other products stay local until they are entered in `sources.md` (see "Publishing
numbers").

### On the Mac, step by step

Each step can be stopped after it; nothing in it changes a context, an image tag or a container
of yours.

```sh
cargo build -p hafen-cli && cargo xtask rootfs && cargo xtask sign   # once
target/debug/hafen bench --list                                      # what is reachable (ping only)
bench/engine-compare.sh --engine orbstack --suite all --check -n 1   # pull, verify layers and data
bench/engine-compare.sh --engine orbstack -s run-api -n 3 --warmup 1 # smoke test
bench/engine-compare.sh --engine orbstack --engine docker-desktop --suite latency -n 100
bench/engine-compare.sh --engine orbstack --engine docker-desktop --suite io -n 30
bench/engine-compare.sh --engine orbstack --engine docker-desktop --suite install -n 30
target/debug/hafen bench versus bench/results/compare-*.json         # one table over all runs
```

Add `--engine colima`, `--engine podman`, `--engine kiri` (or `name=unix:///…` for a disposable
instance) for every engine that is installed; one that is not reachable aborts the run with
exit code 3 and the reason, rather than being dropped silently. Quit engines that are not being
measured, keep the Mac on power and idle ("Host isolation").

### Checked on Linux (not a Mac result)

`bench/fake-engine.py` is a fake Docker API that runs the container side of the read and TCP
scenarios as host processes (no VM, no isolation). With it the whole pipeline runs anywhere, and
it shows the ceiling of the instrument itself:

```sh
work=$(mktemp -d /tmp/hafen-fake.XXXXXX)
python3 -I bench/fake-engine.py "$work/api.sock" &
pid=$!
trap 'kill "$pid" 2>/dev/null || true; rm -rf "$work"' EXIT
target/debug/hafen bench -e "fake=unix://$work/api.sock" --baseline fake --suite io \
    -n 30 --warmup 3 --work-dir target/bench-work
```

On 2026-12-16, Linux x86_64 development server (16 CPUs, 64 GiB, work directory on an md RAID
volume, not tmpfs), revision `c320943` plus this change, debug build, 1 GiB per sample, n = 30
after 3 warm-up rounds:

| Scenario | p50 | p50 throughput |
|---|---:|---:|
| `read-cold` | 375.88 ms | 2.86 GB/s |
| `read-warm` | 71.25 ms | 15.07 GB/s |
| `tcp-upload` | 124.21 ms | 69.15 Gbit/s |
| `tcp-download` | 103.67 ms | 82.86 Gbit/s |

`read-cold` falls to the disk's speed while `read-warm` is served from memory, so dropping the
file's pages with `posix_fadvise(DONTNEED)` works. The TCP client and the Python server move
well above 40 Gbit/s over loopback, so on this machine they do not cap the metric. Both still
have to be confirmed on the Mac: run the same check there with `-s read-warm,tcp-upload,tcp-download`
(macOS has no `posix_fadvise`). `bench/engine-compare.sh` was run on Linux with a mock `hafend`
serving this fake and a second fake engine. **No engine has been compared on a Mac yet.**

## VM cold start and wake (`cargo xtask bench-vm`)

These SLOs are measured below the daemon, through `hafen-vmm` directly: a VM booting
`hafen-init` from the erofs root disk as `hafend` does (`--root initramfs`: from the test
initramfs), talked to over vsock with the host `ControlClient` of `hafen-guest-api`. Results and
analysis: `vm.md`.

```sh
cargo xtask kernel                                  # once; or pass --kernel <Image>
cargo xtask bench-vm                                # all three scenarios, 30 + 5 iterations
cargo xtask bench-vm -s cold-start -n 100 -o bench/results/vm.json
cargo xtask bench-vm --help                         # all options
```

**Why a separate entry point.** Booting a VM needs the `com.apple.security.virtualization`
entitlement, so the measuring binary must be signed, and the CLI must not link the hypervisor
(ADR-003: every interface talks to `hafend` over gRPC). The benchmark is therefore a
`harness = false` bench target of `hafen-vmm` (`crates/hafen-vmm/benches/vm/`), built with the
optimized bench profile and run by `cargo xtask bench-vm` the same way `cargo xtask vm-test` runs
the boot test: it builds `hafen-init` and the initramfs, picks the kernel (`--kernel`,
`$HAFEN_TEST_KERNEL`, then `target/kernel/Image`) and the root file system image (`--rootfs`,
`$HAFEN_TEST_ROOTFS`, then `target/rootfs/rootfs.erofs`), and signs the binary through the cargo runner
`xtask run-signed`. It shares statistics, environment detection and the document format with
`hafen bench` (`hafen_core::bench`). `hafen bench --list` points to it. Once `hafend` manages
the VM (#89), an end-to-end variant through the daemon belongs in `hafen bench`.

### Definitions

| Scenario | Starts | Ends | Not timed |
|---|---|---|---|
| `vm-cold-start` | before `Hypervisor::create_vm` (no VM object exists, no VM process runs) | the first `Ping` on the control channel is answered | stopping the VM; the `GetInfo` call that reads the guest clock |
| `vm-resume` | before `VirtualMachine::resume` of a VM that was paused for `--idle-ms` (100 ms) | a `Ping` is answered on the control connection opened before the pause | the pause and the idle time |
| `vm-restore` | before `VirtualMachine::restore_state` into the stopped VM | a new control connection delivered `Hello` and a `Ping` is answered | booting, pausing and saving the state once before all iterations (save time and state size are recorded); stopping after each iteration |

- **Cold start** = from nothing to a guest that answers requests: VM creation, the
  Virtualization.framework start, kernel boot, `hafen-init` up to its vsock listener, connection,
  `Hello`, one round trip. It is the SLO "VM cold start to ready" (≤ 150 ms).
- **Wake from sleep** = from a sleeping VM to a guest that answers requests again. Sleep means
  a paused VM (vCPUs frozen, no guest CPU time, memory kept), so the SLO (≤ 100 ms) is measured by
  `vm-resume`. `vm-restore` measures the deeper alternative that releases the memory (state
  saved to a file, VM stopped) and is reported alongside, not as the SLO, until the daemon's sleep
  design (#79, #89) settles which one Hafen uses.
- **Host sleep** (the Mac sleeping and waking) is not measured: a process cannot put the host to
  sleep and wake it on a schedule fine enough to time it.
- The VM: 2 vCPUs, 1024 MiB (`VmConfig` defaults), vsock, virtio-rng and virtio-balloon, no
  console, no disk, the kernel command line `hafend` uses (`KernelCmdline::guest_defaults()`:
  `panic=-1 rcupdate.rcu_expedited=1`; `--bare-cmdline` boots with only `panic=-1`, the state
  before #99). While the guest boots, the host retries the
  vsock connection with `RetryPolicy::default()`, as `hafend` does: every 1 ms, so the
  measurement shows when the guest is ready, not the retry schedule. `--retry-delay-ms <n>` uses
  a fixed delay of n ms instead.
- Each scenario runs its warm-up and measured iterations in one block (sequential order): the
  cold start creates a new VM per iteration, resume and restore reuse one VM each. No other VM of
  the benchmark runs at the same time.

### Phases

Every result has a `phases` object: per measured iteration, in order, the time of each step.
The steps of a scenario add up to its total. `vm-cold-start`: `create`, `start` (until
Virtualization.framework reports the VM running), `hello` (connection attempts until `Hello`),
`ping`. `vm-resume`: `resume`, `ping`. `vm-restore`: `restore`, `resume`, `hello`, `ping`.

Extra values, not part of the total:

| Phase | Meaning |
|---|---|
| `guest_clock_start` | time from the start of the iteration until the guest kernel's clock started, estimated as host time of the `GetInfo` answer minus the guest uptime it reports (`/proc/uptime`: 10 ms resolution, truncated) |
| `kernel_to_run_init` | with `--console`: guest kernel time at `Run /init as init process` |
| `init_to_listening` | with `--console`: time from hafen-init's start to `control channel listening` (its own log clock) |

`--console` attaches a virtio console and logs hafen-init at debug level. That slows the boot
(about 10 ms), so use it to see where time goes, not for the headline number. `--keep-logs`
keeps the console logs. `--append <param>` adds kernel command line parameters, and
`--no-entropy` / `--no-balloon` drop devices. Use them to try an optimization before changing a
default. `--memory-mib` and `--cpus` change the VM size.

### Result document

Schema v1 (see below), written to `~/.hafen/bench/vm-<timestamp>.json` unless `-o` is given, with
these differences: there is one engine, `hafen-vmm`, whose `version` names the hafen-init version
and the guest kernel. `config` has `suite: "vm"` and a `vm` object (CPUs, memory, kernel and
guest root (`root`: `erofs` or `initramfs`, `root_path`, `root_bytes`; before #105
`initramfs` and `initramfs_bytes`), command line, devices, retry delay, idle time) instead of
`image`.
`order` is always `sequential`. Results have `phases`, and `vm-restore` also has `state_bytes`
and `save_ns`. An iteration fails if any step fails or a connection does not deliver `Hello`
within 30 s. As with `hafen bench`, the first failure ends that scenario, the other scenarios
still run, and the exit code is 1.

## Network throughput (`cargo xtask bench-net`)

The published-port SLO (≥ 40 Gbit/s) is measured below the daemon, through `hafen-vmm` directly,
on the part of the path that exists today: host → guest over virtio-net behind
Virtualization.framework's NAT (`Network::Nat`), through the nftables DNAT rule `hafen-init`
installs for a published port (`AddPortMappings`, #21). The host side without a user-space
proxy (#18) and containers (#44) do not exist yet; `network.md` lists what they will add.
Results and analysis: `network.md`.

```sh
cargo xtask kernel                                  # once; or pass --kernel <Image>
cargo xtask bench-net                               # 12 scenarios, 30 samples of 1 GiB each
cargo xtask bench-net -p dnat -d h2g --streams 1 -n 100 -o bench/results/net.json
cargo xtask bench-net --help                        # all options
```

**Guest side.** The test-only binary `guest/hafen-netbench` is `/init` of a separate initramfs
(`target/aarch64-unknown-linux-musl/dist/initramfs-netbench.cpio`, built by `bench-net` and
`vm-test`) that also contains `hafen-init`. It forks: the parent `exec`s `hafen-init`, which runs
as PID 1 exactly as in production; the child configures the first `eth*` interface by DHCP
(Virtualization.framework's NAT runs the server) and serves a minimal protocol on vsock port 5201
and TCP port 5201 (all addresses): report the address, sink `n` bytes and confirm the count, or
send `n` bytes (`hafen_netbench::protocol`). Nothing is added to the production rootfs, and no
third-party tool (iperf) is needed: the guest side is ≈ 500 lines of Rust plus tests, with no
dependency but `nix`.

**Setup (untimed).** One VM per run: boot, control connection to `hafen-init`, the guest's
address over vsock, then `AddPortMappings` publishes TCP port 8080 (`--published-port`) → the
guest's address, port 5201.

### Definitions

| Path | Host connects to | What it adds over the previous row |
|---|---|---|
| `vsock` | vsock port 5201 (VZ's socket device, a Unix socket on the host) | transport baseline |
| `tcp-direct` | `<guest address>:5201` over the NAT network | virtio-net, vmnet, both TCP/IP stacks |
| `tcp-dnat` | `<guest address>:8080`, the published port | the DNAT rule (the published-port path as far as it exists) |

| Direction | Timed from | Timed to |
|---|---|---|
| `h2g` (upload) | all streams released (after connecting) | the guest confirmed it received every byte (8-byte count) |
| `g2h` (download) | all streams released | the host has read every byte |

- A **sample** moves `--mib` (default 1024 MiB) over `--streams` parallel connections (default
  `1,4`; the bytes are split evenly). Connecting is not timed; sending the 9-byte command header
  is. Scenario ids: `<path>-<direction>-<streams>x`, e.g. `tcp-dnat-h2g-1x`.
- **Order:** interleaved: each round runs every scenario once, starting one scenario further
  each round; 3 warm-up rounds (`--warmup`), then 30 measured (`-n`). All scenarios share one
  VM. The first failure ends that scenario; the others keep running (exit code 1).
- The VM: 2 vCPUs, 1024 MiB (`--cpus`, `--memory-mib`), vsock, virtio-rng, balloon, NAT network,
  the production kernel command line (`KernelCmdline::guest_defaults()`), no console unless
  `--console <file>`.
- The host reads and writes in 1 MiB chunks with default socket options; the guest in 256 KiB.

### Result document

Schema v1 like `bench-vm`, engine `hafen-vmm`, `config.suite: "net"`, `config.order:
"interleaved"`, `config.net` (bytes per sample, guest address, ports, time from VM start to the
guest's address) and `config.vm`. **`samples` are the nanoseconds one sample took**, so smaller is
better as in every other suite, and `hafen bench compare` and the regression gate work unchanged.
Each result adds `bytes` (per sample), `streams` and `gbit_per_s` (`median`, `p5`, `p95`, `min`,
`max` over the samples; Gbit/s = 10⁹ bit/s = bytes · 8 / seconds / 10⁹). Since throughput is
the inverse of time, the median throughput is the throughput of the median time, and the
throughput `p5` (95 % of samples were faster) is that of the time's p95.

## Bind mounts over virtiofs (`cargo xtask bench-fs`)

The bind mount SLOs (PLAN.md, chapter 4: reading 1 GB ≥ 2 GB/s, `npm install` ≤ 1.5× native)
are measured below the daemon, through `hafen-vmm` directly: a host directory shared with the VM
over virtiofs (`SharedDirectory`, Virtualization.framework's `VZVirtioFileSystemDeviceConfiguration`
with a `VZSingleDirectoryShare`), mounted by `hafen-init` (`MountShares`) at `/mnt/bench`.
Containers (#44) do not exist yet, so the guest works on the mount directly; a bind mount into a
container is the same mount seen through the container's mount namespace. Results and analysis:
`fs.md`.

```sh
cargo xtask bench-fs                                 # 9 scenarios, 10 samples each
cargo xtask bench-fs -s virtiofs-npm,native-npm --threads 1 -n 20
cargo xtask bench-fs -s virtiofs-npm,native-npm --file-events   # with the FSEvents bridge
cargo xtask bench-fs --help                          # all options
```

**Guest side.** The test-only binary `guest/hafen-fsbench` is `/init` of a separate initramfs
(`target/aarch64-unknown-linux-musl/dist/initramfs-fsbench.cpio`, built by `bench-fs` and
`vm-test`) that also contains `hafen-init`. Like `hafen-netbench` it forks: the parent `exec`s
`hafen-init` (PID 1 as in production), the child serves a line protocol on vsock port 5202
(`hafen_fsbench::protocol`): read a file, run the workload, `stat` a path n times, or watch a
directory with inotify. Nothing is added to the production rootfs.

**Setup (untimed).** The shared directory is a new directory under `~/.hafen/bench` (`--dir`),
on the volume a project in `~` lives on; it is removed afterwards. The read file (1 GiB of
incompressible data, `--read-mib`) is written and `fsync`ed first, so **the host's page cache
holds it**: every read measures the virtiofs path, not the Mac's SSD.

### Definitions

| Scenario | What one sample is |
|---|---|
| `virtiofs-read-cold` | the guest drops its caches (`sync`, `drop_caches = 3`), then reads the file in 1 MiB `read`s |
| `virtiofs-read-warm` | the guest reads the file again without dropping caches |
| `native-read` | the host reads the same file the same way (reference) |
| `virtiofs-npm` | the guest runs the workload in a new directory in the share |
| `native-npm` | the host runs the same workload in the share directory natively |
| `virtiofs-stat`, `native-stat` | 10 000 `stat`s of the existing read file (`--stats`); the sample is the time per call |
| `virtiofs-stat-miss`, `native-stat-miss` | the same for a path that does not exist (a negative lookup) |

**The workload** (`hafen_fsbench::workload`) stands in for `npm install` with a warm npm cache:
the file system work only, no downloads and no JavaScript. It is deterministic (`--packages`
1500, seed 1: ≈ 20 000 files, ≈ 180 MB) and runs on 4 threads
(`--threads`, libuv's pool) in three timed phases: **extract** (per file `create` + `write` +
`fchmod` + `close`, like `node-tar`; `package.json` last), **resolve** (Node's module resolution
for three dependencies per package, with two missing `node_modules` candidates each) and
**scan** (`readdir` + `lstat` over the tree, like npm's tree loading). The same code runs in the
guest and natively, so the ratio compares like with like; because the CPU-heavy parts of a real
install are left out, **the ratio is a pessimistic bound** for a real `npm install`. Removing
the tree after a sample is done natively and not timed.

- **Order:** sequential per round (a cold read always before the warm one); 1 warm-up round
  (`--warmup`), then 10 measured (`-n`). All scenarios share one VM. The first failure ends that
  scenario; the others keep running (exit code 1). Every read checks the size and a checksum.
- The VM: 4 vCPUs, 2048 MiB (`--cpus`, `--memory-mib`: enough to keep the file in the guest's
  cache), vsock, virtio-rng, balloon, the share, `KernelCmdline::guest_defaults()`, no console
  unless `--console <file>`.
- Without `--file-events` the `FSEvents` → inotify bridge is off. With it, the bridge runs on
  the share as in `hafend` (50 ms latency, echo suppression), so the guest's own writes come back
  as host events; the document records how many paths it forwarded.

### Result document

Schema v1 like `bench-vm`, engine `hafen-vmm`, `config.suite: "fs"`, `config.fs` (read size,
workload parameters, mount point, `file_events`) and `config.vm`. `samples` are nanoseconds per
sample (per call for the `stat` scenarios), so `hafen bench compare` and the regression gate work
unchanged. Read results add `bytes` and `gb_per_s` (GB/s = 10⁹ bytes per second; `median`, `p5`,
`p95`, `min`, `max`), workload results `files`, `bytes` and `phases_median_ms`. The table at the
end prints the SLO verdicts: the median cold read against 2 GB/s and the ratio of the workload
medians against 1.5.

## Real `npm ci` on a bind mount (`bench/npm-install.sh`)

The `npm install` SLO measured end to end: the real npm, a real lockfile, in a container on
`hafend`, against the same npm on the Mac. `bench-fs` above stays the synthetic, below-the-daemon
view of the same path. Results and analysis: `fs.md`, "Real `npm ci`".

```sh
cargo xtask rootfs && cargo xtask sign        # once: guest files and a signed hafend
bench/npm-install.sh                          # docs/ lockfile, 10 samples per side
bench/npm-install.sh -n 5 --trace /tmp/fuse.txt   # plus a FUSE request trace of one run
bench/npm-install.sh --help                   # all options
```

**Input.** `package.json`, `package-lock.json` and `.npmrc` of a project (`--project`, default
`docs/`: Astro + Starlight, 394 packages, ≈ 11 700 files, 155 MB installed), copied into fresh
trees below `~/.hafen/bench/npm.XXXXXX` (the volume a project in `~` lives on); the originals
are never written. Node and npm must have the same versions on both sides; the container image
is pinned by digest (`node:26.15.0-bookworm-slim`, matching `docs/.nvmrc`). The script stops if
the versions differ.

**Caches.** Both sides install from a warm npm cache, never from the network: an online
`npm ci` (untimed) fills it once natively, for the Mac's and the container's platform packages,
and the container gets a byte-identical copy in a named volume (on the VM's data disk, as
`~/.npm` is on the Mac's disk). Samples run `npm ci --offline --ignore-scripts --no-audit
--no-fund`, the container with `--network none`. `--offline` silently skips an optional
package that is missing from the cache, which is why the cache must hold both platforms.

**Same work on both sides.** By default the native install selects the container's platform
packages (`--os linux --cpu arm64 --libc glibc`), so both sides write the same tree;
`--native-platform host` installs the Mac's own packages instead (different files and sizes).
After every sample the tree is listed (relative path, type, mode, size, link target) and hashed;
the run fails if any sample of either side produced a different tree. Nothing is moved to a
volume and no step is skipped: `node_modules` is written to the bind mount.

**The daemon.** The script starts its own signed `hafend` with private sockets, state database,
container logs, MAC file, a scratch data disk cloned from `target/rootfs/data.ext4`, and exactly
one share (the bench directory), with the `FSEvents` → inotify bridge on, as by default
(`--hafend-arg --no-file-events` turns it off). The VM has `hafend`'s default size (2 vCPUs,
1 GiB). All container samples run in one container (`docker exec`), started once.

### Definitions

| Side | One sample |
|---|---|
| `native` | `npm ci …` in `native/app` on the Mac |
| `container` | `npm ci …` in the container's `/app`, a bind mount of `share/app` |
| `container-volume` (`--modules-volume`) | the usual workaround, **not the SLO**: `npm ci …` in a second container with the project bind-mounted at `/app` and `node_modules` in a named volume (`-v "$PWD:/app" -v modules:/app/node_modules`), so the packages land on the VM's disk, not on the Mac |

- **Timed:** the same Node snippet on both sides, from spawning `npm` until it exits
  (`process.hrtime`): npm's own start, reading the lockfile and cache, extracting every package.
  In the container it also records how busy the guest's CPUs were (`cpu_busy`, from
  `/proc/stat`).
- **Not timed:** removing the previous `node_modules`, natively on the Mac (as `bench-fs`
  does; for `container-volume` inside the container, where the volume is), then `--settle` seconds (3) so the bridge has forwarded the removal before the next
  sample; listing the tree; `docker exec`'s own overhead.
- **Order:** native and container alternate within each round (native first), after 1 warm-up
  round (`--warmup`); 10 measured rounds (`-n`). The summary reports median, minimum and maximum
  per side and the ratio of the medians, the SLO's measure.
- **`--variant NAME=CMD`** compares guest settings in one VM: each round runs the native sample
  and then one container sample per variant, each after `CMD` ran in a `--privileged`
  container (for example writing `/sys/module/…/parameters`). Used for the kernel experiments
  in `fs.md`; interleaving keeps the host's load drift out of the comparison.
- **`--trace FILE`** runs one more, unmeasured container install in a `--privileged` container
  with the guest kernel's `fuse_request_send` / `fuse_request_end` tracepoints on, and
  summarizes the requests per FUSE opcode (`bench/fuse-trace.js`: count, errors, mean and total
  latency, the time at least one request was in flight). Tracing slows the run down; its
  timings only compare opcodes with each other.

The summary is one line of JSON on stdout; `--out FILE` also writes every sample.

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
- The regression gate does not use the summary: it compares the raw `samples` of two runs
  with the Mann-Whitney U test plus effect size (next section).

## Regression gate

ADR-010 (PLAN.md, chapter 12): for latencies in the millisecond range a fixed threshold is too
noisy, so the gate tests statistically whether a revision is slower, and by how much.

```sh
hafen bench compare --base main-*.json --head pr-*.json           # Markdown summary
hafen --json bench compare --base main.json --head pr.json        # the same as JSON
bench/gate.sh <base-checkout> <head-checkout> <out-dir>           # measure both alternately, then compare
```

`hafen bench compare` reads `hafen-bench` v1 documents of either harness (`hafen bench` or
`cargo xtask bench-vm`). Each side may be several files, e.g. the rounds of an alternating run;
their samples are pooled per engine and scenario.

| Option | Default | Meaning |
|---|---|---|
| `--base <FILE>…` | required | result files of the base revision (e.g. `main`) |
| `--head <FILE>…` | required | result files of the revision under test (e.g. the pull request) |
| `--alpha` | 0.01 | significance level of the one-sided test "head is slower" |
| `--max-regression` | 5 | slowdown in percent above which a significant change blocks |
| `--min-samples` | 30 | samples per side below which a regression only warns |
| `--json` | off | print the result as JSON instead of Markdown |

Exit codes: `0` no regression (warnings included), `1` regression, `2` usage error, `3` a file
is unreadable or not a `hafen-bench` v1 document.

### Statistics

Per engine and scenario, with the head sample `x` (n₁ values) and the base sample `y` (n₂):

- **Mann-Whitney U test**, one-sided, alternative "head values tend to be larger" (slower). `U`
  counts the pairs with `x > y`, ties as ½. Values are ranked in the pooled sample, ties get the
  average rank. The p-value is **exact** (null distribution of `U` from the Gaussian binomial
  coefficients, in integer arithmetic) when there are no ties and min(n₁, n₂) ≤ 8; otherwise it
  uses the **normal approximation** with tie correction, `σ² = n₁n₂/12 · ((n + 1) − Σ(t³ − t) /
  (n(n − 1)))`, and continuity correction, `z = (U − n₁n₂/2 − ½) / σ`. This is SciPy's
  `mannwhitneyu(x, y, method="auto")`; the unit tests check against SciPy reference values.
  If all values are equal, every p-value is 1.
- **Change**: the Hodges–Lehmann shift (median of all n₁·n₂ differences `x − y`) relative to the
  base median. It is robust against outliers and consistent with the U test.
- **Cliff's delta** `P(x > y) − P(x < y)` (= rank-biserial correlation `2U/(n₁n₂) − 1`), with the
  usual magnitudes: negligible < 0.147 ≤ small < 0.33 ≤ medium < 0.474 ≤ large.

### Verdict

| Significant (p < 0.01) | Change > +5 % | Verdict |
|---|---|---|
| yes | yes | **regression**: blocks the merge |
| yes | no | warning: a maintainer decides |
| no | yes | warning: a maintainer decides |
| no | no | pass; **faster** if significantly faster (`p < 0.01` for "head is faster") by more than 5 % |

Both thresholds are strict (`p = 0.01` or exactly 5 % do not count). With fewer than 30 samples
on either side a regression is reported as a warning. A scenario that is missing, failed or
skipped on only one side cannot be compared and counts as a warning, as do results from
different machines or several revisions on one side. Pairs skipped on both sides (e.g. no
Docker CLI) are left out. The overall outcome is `fail` if any scenario regressed, otherwise
`warn` if anything warned, otherwise `pass`.

### Measuring for the gate

Both revisions run on **the same machine, alternating**: `bench/gate.sh` runs
`cargo xtask bench-vm` in rounds in ABBA order (base, head, head, base, …), so slow drift
(thermal state, background work) hits both sides equally. Defaults: 3 rounds of 10 iterations
after 3 warm-up iterations, i.e. 30 samples per side (`HAFEN_GATE_ROUNDS`,
`HAFEN_GATE_ITERATIONS`, `HAFEN_GATE_WARMUP`). Before the rounds, one untimed run per checkout
builds and signs everything. The guest kernel comes from `$HAFEN_TEST_KERNEL` for both sides
if set; otherwise each checkout builds its own (`cargo xtask kernel`, needs Docker), so kernel
changes are measured too (a leftover `target/kernel/Image` in a checkout is reused). The root
file system likewise comes from `$HAFEN_TEST_ROOTFS`, otherwise from each checkout's
`target/rootfs/rootfs.erofs`, which `gate.sh` does not build (`cargo xtask rootfs`). The
comparison uses the head's `hafen` CLI. Today the gate covers the VM scenarios; the Docker API
scenarios join once Hafen has its own Docker API (#37). `cargo xtask bench-net` results can be
compared the same way, but `gate.sh` does not run them yet: their single-stream upload flips
between two modes per VM (`network.md`), which needs several VMs per side first.

### In CI

GitHub-hosted macOS runners are VMs without nested virtualization, so the VM benchmarks cannot
run there. The workflows below need a self-hosted Apple Silicon runner, and **there is none**:
no dedicated benchmark host exists, so both stay skipped and the gate is run locally on the
baseline Mac (`hardware.md`, "Reproducing a baseline run"). What the workflows do once a runner
exists:

- `.github/workflows/bench.yml` (**Bench gate**) runs `bench/gate.sh` for every pull request
  from this repository (not forks: untrusted code must not run on a persistent machine; not
  drafts) against its base commit, writes the summary to the run, uploads the raw results and
  posts or updates one comment on the pull request (from a separate job, so the job running
  pull request code has a read-only token). A regression fails the job; a warning is an
  annotation. It can also be started by hand for any two revisions.
- `.github/workflows/bench-trend.yml` (**Bench trend**) is the weekly trend report: every
  Monday it compares `main` with `main` of seven days earlier, measured fresh and alternately
  on the same runner (5 rounds, 50 samples per side), so many small regressions that each passed
  the gate do not add up unnoticed. Measuring both now, rather than comparing stored results of
  different weeks, keeps changes of the machine itself out of the comparison. The report is the
  run summary, the raw results are kept for 90 days, and a regression fails the run.
- Both are **off** until the repository variable `HAFEN_BENCH_RUNNER` is set; their jobs are then
  skipped, which fails nothing. Neither is part of the required `CI ok` check.

Setting up a runner, should a dedicated one be added later (do not register a developer Mac):

1. Register the Mac as a self-hosted runner of this repository with a custom label, e.g.
   `hafen-bench` (it also carries the default labels `self-hosted`, `macOS`, `ARM64`). Use it
   for nothing else, keep it on AC power, prevent sleep, and keep the host quiet (see "Host
   isolation").
2. Install the tools of `cargo xtask bench-vm`: Xcode command line tools (`codesign`), rustup,
   `brew bundle` (zig, cargo-zigbuild, …), and Docker for `cargo xtask kernel`, or set
   `HAFEN_TEST_KERNEL` in the runner's environment (`.env` of the runner) to a prebuilt kernel;
   then kernel changes in a pull request are not measured.
3. In the repository settings, keep "Require approval for all outside collaborators" for fork
   pull requests, and set the variable `HAFEN_BENCH_RUNNER` to the custom label.
4. Once the gate has run reliably for a while, add **Bench gate** as a required check of the
   `main` ruleset (a skipped job counts as passed).

## Host isolation

Results are only comparable when the host is quiet and stable:

- Connect power. On battery, macOS throttles; `hafen bench` warns and records
  `environment.power_source`.
- Turn off Low Power Mode (recorded as `environment.low_power_mode` where `pmset` reports it).
- Quit other apps, pause Time Machine, and wait until Spotlight indexing has finished. The 1, 5
  and 15 minute load averages at the start are recorded in `environment.load_average`.
- Do not use the machine while the benchmark runs; keep it awake (`caffeinate -dims hafen bench`).
- The baseline Mac all published results come from is described in `hardware.md`.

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
  "config": { "iterations": 30, "warmup": 5, "order": "interleaved", "image": "alpine:3.23",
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
| `results[].bytes` | bytes per sample of a throughput scenario (absent otherwise) |
| `engines[].images[]` | per image role: `reference`, `pulled`, `info` (`id`, `os`, `architecture`, `variant`, `layers`) and `error` if the image cannot be used |
| `engines[].cleanup` | why removing the run's containers or volumes failed (absent if it worked) |
| `config.workload` | `run_id`, `platform`, the wanted `images` with their expected layers, `docker_cli` (path, version), `work_dir`, `read` (file name, size, mode, SHA-256), `tcp_bytes`, `npm` (project, lockfile SHA-256, packages), `npm_settle_secs` |
| `comparison` | the comparison of "Engine comparison" (`baseline`, `alpha`, `min_samples`, `engines`, `notes`, `rows[]` with `metric`, `unit`, `direction`, `target`, `target_met`, `baseline`/`other` (`engine`, `value`, `n`, `status`), `gap` (`factor`, `relative`), `test` (`p_two_sided`, `cliffs_delta`, `magnitude`, `shift_ns`), `verdict` (`baseline_better`, `baseline_worse`, `no_significant_difference`, `withheld`), `reasons`, `notes`) |

These fields were added after the first v1 documents; older documents without them still parse.

## Publishing numbers

Measurements of other products stay local until they are entered in `sources.md` with version,
hardware and date (AGENTS.md). Runs on a developer laptop prove that the harness works; they are
not comparison figures.

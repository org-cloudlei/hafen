# Container start latency (`run alpine true`, #79)

Where the time of `run alpine true` goes on the v1.0 path (Docker API → `hafen-api-docker` →
containerd and `hafen-init` in the guest), what was changed to shorten it, what is measured so
far and how to accept it on the baseline Mac. Scenarios and SLOs: `methodology.md` (`run-api`:
`create`, `start`, `wait?condition=not-running`; `run-cli`: `docker run --rm`), PLAN.md
chapters 4, 9 and 12.

**Status.** The combined Mac build passed the regression gate in a short comparison.
Both median latencies improved in this run. All three latency targets remain open.

## Mac integration check, 2026-12-18

The [baseline Mac](hardware.md) ran signed release builds of `c320943` and the combined
changes in PRs #200–#205. This comparison includes all six PRs. The Mac used battery
power, with one-minute load averages of 2.09–3.17 at the start of the four runs.
Each fresh VM had two vCPUs and 1 GiB of RAM, the same kernel and its build's own rootfs.
The same CLI measured both daemons. It verified the linux/arm64 layer of Alpine 3.23
(`sha256:4154419d13c4db5f2e910214abf684812a6cc507f3e8d77e793da4ce07adedfd`).

| Metric | Baseline | Combined | Target |
|---|---:|---:|---:|
| API p50 | 83.01 ms | 79.89 ms | ≤ 5 ms |
| API p99 | 101.09 ms | 98.12 ms | ≤ 10 ms |
| CLI p50 | 113.94 ms | 106.51 ms | ≤ 20 ms |
| CLI p99 | 138.00 ms | 127.38 ms | — |

Two boots per build in ABBA order, five warm-ups and 30 measured iterations per scenario
and boot gave 60 samples per cell. The p99 values are descriptive at this sample size.
`hafen bench compare` reported a Hodges–Lehmann shift of −3.6% for the API and −4.4% for
the CLI, relative to each baseline median. Both passed the regression gate. Repeat the
longer run on external power below before accepting #79.

## The path, call by call

Every line is one round trip from `hafend` to containerd (gRPC over vsock) or to `hafen-init`
(a control request, or the stdio port). Before: c320943. After: #204 (change 7 below removes the
connection setup in front of each control request, not a request).

| Step | Calls before | After |
|---|---|---|
| `create` | image resolved twice (`images.Get`, 3 × `content.Read` each: index, manifest, config), `content.Info`, `leases.Create`, `snapshots.Prepare`, `containers.Create`, `leases.Delete`: 13 in a row | image resolved once (the runtime hands its record to `create`): 9 in a row |
| `start` | `GetInfo`, `ConfigureNetworks` (rebuilt the nftables table every time), `ConfigureSandbox`, then `snapshots.Mounts` + `ReadRootfsFiles` (user), then `containers.Get` + `containers.Update` (user into the spec), `snapshots.Mounts`, `MakeWorkdir` (not for `/`), stdio connection, `tasks.Create`, `tasks.Start`: all in a row | the sandbox and the user's files at the same time; the stdio connection while the spec is updated; `ConfigureNetworks` with unchanged networks no longer touches the kernel |
| exit (until `wait` returns) | `tasks.Wait`, `tasks.Metrics` (OOM), output drained, `tasks.Delete`, then `RemoveSandbox` | `tasks.Delete` and `RemoveSandbox` at the same time; both still end before the state changes |
| `rm` (`--rm`, timed in `run-cli`) | `containers.Delete`, then `snapshots.Remove` | both at the same time |

Unchanged on purpose: every call above still happens, in Docker's order of effects and errors
(the sandbox's error wins over the user's, as in Moby's `containerStart`; the working directory
is created only after the network is up; the state changes and `wait` returns only after the
task is deleted and the sandbox removed). Nothing moved out of the timed window, nothing is
special-cased for an image or a command, and no v1.x fast path is involved.

## Changes

1. **One image resolution per `create`** (`containerd/mod.rs`, `containerd/image.rs`,
   `containers/runtime.rs`): `Image` carries an `ImageSource` (stored name, config digest) from
   `image_for_platform` to `create`. The content-addressed config digest pins exactly the image
   whose config the container was merged from; `content.Info` on it still checks that it is
   unpacked. Recreating a container that the runtime lost resolves its reference as before.
2. **Unchanged networks are not re-applied in the guest** (`guest/hafen-init/src/bridge.rs`):
   the host sends every network before each start; `hafen-init` replaced the whole `ip hafen_net`
   table each time (delete and re-create, base chains included). It now remembers the bridges it
   last applied successfully and skips an identical request; any change or a failed apply
   applies again. Moby also sets up network rules when networks change, not per container;
   like `dockerd`, `hafen-init` therefore no longer restores rules that something else in the
   guest removed (e.g. `nft flush ruleset` in a privileged host-network container) at the next
   start, only at the next network change or VM start.
3. **Start: independent steps overlap** (`containers/mod.rs`, `containerd/mod.rs`): the sandbox
   (`setup_network`) and the process user (`ReadRootfsFiles`) run concurrently; in the runtime,
   the stdio FIFOs are created while containerd updates the spec. Errors are reported in the
   previous order.
4. **Exit: task deletion and sandbox removal overlap** (`containers/mod.rs`): independent (the
   network namespace is a bind mount that outlives the exited process). Both end before the
   state changes, so `stop`, `restart`, `rm` and `wait` see the same order as before.
5. **`rm`: container record and snapshot are deleted concurrently** (`containerd/mod.rs`).
6. **Step timings for profiling** (`containers/phase.rs`): `hafend --log
   info,hafen_phase=debug` logs, per container, `start` (network and user, task) and `exit`
   (drain, task and network, state) with `step_us` and `total_us`. Off by default; a disabled
   mark costs a clock read.

7. **Control connections are reused** (`hafend/src/containerd.rs`, after `93e37be`): every
   control request (`GetInfo`, `ConfigureNetworks`, `ConfigureSandbox`, `ReadRootfsFiles`,
   `MakeWorkdir`, `RemoveSandbox`) opened its own vsock connection and waited for the guest's
   `Hello` first: five or six connections per `run alpine true`, four of them one after the
   other. `GuestLink` now keeps up to two idle control connections to the attached VM. The
   requests themselves, their order and their errors are unchanged. A connection is kept only
   after its request succeeded (never after a timeout, an error or a cancelled caller), is
   checked locally (no round trip) for an end of file or unread bytes before it is reused, and
   is closed when a VM is attached or detached, including a connection that was in use during
   the change. `hafen-init` already served several requests
   per connection (the file-change bridge keeps one open).

Not changed (would change behavior or needs Mac data first): see "Next steps".

## Measurements on Linux (not the Mac, not the guest kernel)

### Guest network steps on a real kernel

`guest/hafen-init/tests/network_cost.rs` runs the guest's own code (`LinuxNet`, nftables
batches) in a fresh user, network and mount namespace:

```sh
cargo test -p hafen-init --release --test network_cost -- --ignored --nocapture
```

Linux development server, 16 cores, kernel 6.12.121 (Debian, `HZ=250`, normal RCU grace
periods), shared with other jobs, 2026-12-16:

| Step (as `hafen-init` does it) | n | p50 | p99 | max |
|---|---|---|---|---|
| Forwarding rules replaced, 1 bridge (before every start until now) | 300 | 23 981 µs | 31 934 µs | 40 004 µs |
| Forwarding rules replaced, 4 bridges | 300 | 23 925 µs | 32 032 µs | 32 130 µs |
| `ConfigureNetworks`, unchanged (now) | 300 | 0.2 µs | 0.2 µs | 0.3 µs |
| `ConfigureSandbox`, default bridge | 200 | 2 172 µs | 2 391 µs | 2 403 µs |
| `RemoveSandbox`, default bridge | 200 | 53 278 µs | 81 798 µs | 81 994 µs |
| … of it: delete the veth pair | 200 | 49 870 µs | 81 820 µs | 82 075 µs |
| … of it: delete the namespace | 200 | 92.5 µs | 136.4 µs | 220.5 µs |

The rules and the veth deletion wait for RCU grace periods in the kernel. The guest kernel runs
with `HZ=1000` and boots with `rcupdate.rcu_expedited=1` (`hafen-vmm`, `cmdline.rs`), so these
waits are much shorter there; **the guest's numbers are unknown** until the phase logs on the
Mac show them. They are big enough on a stock kernel to matter: the rule rebuild sat in every
start, the veth deletion sits in every exit before `wait` returns.

### The call path with a fake containerd

`crates/hafen-api-docker/tests/run_path.rs` drives the API (`create`, `start`, `wait`, `rm`) on
`ContainerdRuntime` against a fake containerd, guest and network driver that answer every call
after a fixed delay. With 10 ms per call, the time of each step in call times (a model of the
round trips, not a latency; same test file on both revisions, `cargo test -p hafen-api-docker
--test run_path -- --nocapture`, range of 5 runs each, Linux development server):

| Step | c320943 | This change |
|---|---|---|
| `create` | 13 calls in 15.6–15.9 | 9 calls in 10.8–10.9 |
| `start` | 11 calls in 13.0–13.3 | 11 calls in 9.6–9.8 |
| exit until `wait` returns | 4 calls in 4.7–4.8 | 4 calls in 3.6 |
| `rm` | 2 calls in 2.4–2.5 | 2 calls in 1.2 |
| `run-api` window (create to wait) | 33.5–33.9 | 24.0–24.2 |

The same file checks the calls and their order, exit codes, output, failed starts (sandbox,
user, task) and their cleanup, 12 parallel runs, a restart after an exit and `AutoRemove` with
`wait?condition=removed`; the behavior tests pass on both revisions.

### Control connections per run (change 7)

`containerd::tests::control_cost` in `hafend` sends the guest requests of one start and exit
on the default bridge (`uplink`, `configure_networks`, `configure_sandbox` while
`read_rootfs_files` runs, `remove_sandbox`) through the real `GuestNetwork` and `GuestLink`.
The fake guest runs in the same process and uses socket pairs, with one thread per connection.
`HAFEN_CONNECT_DELAY_US` adds a fixed delay to each connect. That delay is a model, not a
measured vsock connect time. Use the same test source on both sides:

```sh
cargo test -p hafend --release --bin hafend -- --ignored --nocapture control_cost
```

Linux development server (AMD Ryzen 7 PRO 8700GE, 16 threads, shared with other jobs),
2026-12-21. Base `93e37be`, ABBA order, 500 runs after 20 warm-ups, two passes per cell:

| Connect delay | Base: connects per run | Base p50 / p99 | Head: connects per run | Head p50 / p99 |
|---|---:|---:|---:|---:|
| 0 µs | 5.00 | 207–223 µs / 325–328 µs | 0.00 | 76–77 µs / 126–146 µs |
| 1000 µs (model) | 5.00 | 4702–4773 µs / 4988–5007 µs | 0.00 | 76 µs / 108–116 µs |

The base pays four connects in a row per run (two run concurrently during the start). The head
pays none after its first two. The Mac's saving per run is therefore about four times the
vsock connect and `Hello` time. That time is not measured yet, and the guest work behind the
requests stays.

## Acceptance on the Mac

Use two sibling checkouts, `base` at c320943 and `head` at the candidate. To measure change 7
alone, put `base` at `93e37be` instead. Prepare the guest kernel in
`head/target/kernel/Image`. Build a root file system for each guest and sign both release
daemons. Use the same CLI from `head` for both.

```sh
set -e
for side in base head; do
  (cd "$side" && cargo xtask rootfs && cargo xtask sign --release)
done
cd head
cargo build --release --locked -p hafen-cli
```

On the baseline Mac (`hardware.md`), use external power and leave the machine otherwise
idle. From `head`, alternate the two builds. Each invocation starts a private daemon with
a fresh disk and stops it before the next boot. The script keeps the same engine name
(`hafen`) so `bench compare` can match the samples, and checks the pinned arm64 layers.

```sh
set -eu
base=$(cd ../base && pwd)
results=$(mktemp -d "$PWD/target/start-latency.XXXXXX")
for run in base-1 head-1 head-2 base-2 base-3 head-3; do
  case $run in
    base-*) side="$base" ;;
    head-*) side="$PWD" ;;
  esac
  test -z "$(git -C "$side" status --porcelain --untracked-files=no)"
  HAFEN_BENCH_REVISION=$(git -C "$side" rev-parse HEAD) \
    bash bench/engine-compare.sh -s run-api,run-cli --warmup 5 -n 100 \
    --hafen target/release/hafen --hafend "$side/target/release/hafend" \
    --kernel "$PWD/target/kernel/Image" --rootfs "$side/target/rootfs/rootfs.erofs" \
    --data-template "$side/target/rootfs/data.ext4" --out "$results/$run.json"
done
target/release/hafen bench compare --base "$results"/base-*.json --head "$results"/head-*.json
```

- For a separate diagnostic run, set `HAFEN_LOG=info,hafen_phase=debug` and add `--keep`
  to the script. It prints the private log path and directories to remove after inspection.
  Use `grep hafen_phase` on that log for the split of start and exit per container.
- Conformance: `cargo xtask vm-test` on `head` (the real containerd and guest: lifecycle, exit
  codes, failed starts, restart policies, auto-remove, streams, networking).
- Record p50/p99 of both scenarios here, with the image ID and the `hafen bench` environment.

## Next steps

Leads, roughly by expected gain; each needs the phase logs first, and none changes the v1.0
path's semantics without a conformance run:

- **veth deletion at the exit.** On a stock kernel it dominates `RemoveSandbox`. If the guest
  shows the same, options are deleting several interfaces in one `unregister_netdevice_many`
  batch, or (with #55, which owns Moby semantics) changing the state before the sandbox is gone
  while the operation lock keeps `start` and `rm` waiting, if Moby's `handleContainerExit` order
  allows it.
- **`GetInfo` per start** only reads the uplink (subnet, gateway, name servers) for the sandbox
  files; caching it needs an invalidation when DHCP changes the uplink.
- **Overlay mount per start.** `ReadRootfsFiles` mounts and unmounts an overlay for the user's
  files. For a container whose root file system is unchanged since `create` (no start, no
  `docker cp` yet), the files equal the image's and could come from a per-image cache.
- **`snapshots.Mounts` twice per start** (for the user and for the task): one round trip.
- **The task itself** (`tasks.Create`/`Start`/`Delete`: shim start, youki create/start/delete)
  is the remaining fixed cost per container on the v1.0 path; the phase logs show its share.

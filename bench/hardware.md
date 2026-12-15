# Benchmark hardware

There are **no dedicated benchmark hosts and no self-hosted CI runners**. Every result in
`bench/` (`vm.md`, `network.md`, `fs.md`, `memory.md`) was measured on one local developer Mac,
which is the project's benchmark baseline. The regression gate workflows (`bench.yml`,
`bench-trend.yml`) stay skipped because no runner exists (`methodology.md`, "In CI"); the gate
runs locally on this Mac instead.

## Baseline machine

| | |
|---|---|
| Model | MacBook Pro (`Mac17,9`) |
| Chip | Apple M5 Pro |
| CPU cores | 18 (6 Super and 12 Performance) |
| Memory | 64 GB |
| Storage | internal SSD, APFS |
| macOS | 27.2.1 (26B131) on 2026-12-15 |

Each results file names the macOS version it ran on: `vm.md`, `network.md` and `fs.md` were
measured on 27.2, `memory.md` on 27.2.1. Every `hafen-bench` JSON document records the host
itself (`host`: model identifier, chip, CPUs, memory, macOS; `environment`: power source, Low
Power Mode, load average), so a result file carries its machine with it.

To read the same facts on a Mac (nothing identifying; do not paste the full `system_profiler`
output, it contains the serial number and hardware UUIDs):

```sh
sysctl -n hw.model machdep.cpu.brand_string hw.memsize
sw_vers                                       # macOS version and build
system_profiler SPHardwareDataType | grep -E 'Model Name|Total Number of Cores'
pmset -g batt | head -n 1                     # power source
```

## What the baseline is good for

- **Comparing revisions on this machine.** `bench/gate.sh` measures two checkouts alternately on
  the same Mac and `hafen bench compare` tests the difference statistically (ADR-010); that
  comparison does not depend on the machine being a reference model.
- **Checking the SLOs of PLAN.md, chapter 4, as an indication.** A laptop is not a quiet,
  dedicated host: thermal behavior, battery operation and other open sessions vary, and each
  results file lists its power state, load and caveats. Absolute numbers from it are not
  release figures, and numbers from another Mac are not comparable with them.

## Reproducing a baseline run

Run on AC power with as little else running as possible (`methodology.md`, "Host isolation"),
from a clean checkout, and keep the JSON files (`bench/results/` is git-ignored):

```sh
cargo xtask kernel && cargo xtask rootfs                       # guest kernel and rootfs (Docker)
caffeinate -dims cargo xtask bench-vm  -o bench/results/vm.json   # VM cold start and wake (vm.md)
caffeinate -dims cargo xtask bench-net -o bench/results/net.json  # host ↔ guest network (network.md)
caffeinate -dims cargo xtask bench-fs  -o bench/results/fs.json   # virtiofs bind mounts (fs.md)
cargo xtask sign --release && bench/idle-memory.sh             # hafend idle memory and CPU (memory.md)
```

Comparing two revisions locally (the gate as in CI, `methodology.md`, "Measuring for the gate"),
for example `main` against the current checkout, with the current kernel and rootfs for both
sides (so kernel and rootfs changes are not part of the comparison):

```sh
git worktree add --detach ../hafen-gate-base main
HAFEN_TEST_KERNEL=$PWD/target/kernel/Image HAFEN_TEST_ROOTFS=$PWD/target/rootfs/rootfs.erofs \
  caffeinate -dims bench/gate.sh ../hafen-gate-base . bench/results/gate
git worktree remove ../hafen-gate-base
```

`bench/results/gate/gate.md` is the summary; the exit code is `hafen bench compare`'s (`0` no
regression, `1` regression).

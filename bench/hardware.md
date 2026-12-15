# Benchmark hardware

Hafen uses one development Mac to measure VM startup, networking, file sharing and memory.
Run the statistical regression gate locally on that Mac. The optional [benchmark workflows](methodology.md#in-ci)
stay idle without a dedicated runner.

## Baseline machine

| Component | Local baseline |
|---|---|
| Model | MacBook Pro (`Mac17,9`) |
| Chip | Apple M5 Pro |
| CPU cores | 18 (6 Super and 12 Performance) |
| Memory | 64 GB |
| Storage | internal SSD, APFS |
| macOS | 27.3 (26C62) after the update on 2026-12-15. Earlier runs that day used 27.2.1 (26B131). |

See the individual results for the macOS version at measurement time. The `host` and
`environment` fields of the benchmark JSON record hardware, OS, power source, Low Power
Mode and load average.

Use these commands to record the machine configuration. The full `system_profiler` output
contains serial numbers and hardware UUIDs, so share only the filtered lines.

```sh
sysctl -n hw.model machdep.cpu.brand_string hw.memsize
sw_vers                                       # macOS version and build
system_profiler SPHardwareDataType | grep -E 'Model Name|Total Number of Cores'
pmset -g batt | head -n 1                     # power source
```

## What the baseline is good for

- **Comparing revisions.** `bench/gate.sh` measures two checkouts alternately on the same Mac.
  `hafen bench compare` tests the difference statistically (ADR-010).
- **Checking progress toward the SLOs.** Temperature, battery operation and other applications
  affect results. Record the conditions with the measurements and avoid comparing absolute
  numbers across machines.

## Reproducing a baseline run

Use a clean checkout on AC power with as little else running as possible
([host isolation](methodology.md#host-isolation)). Git ignores the JSON files in `bench/results/`.

```sh
cargo xtask kernel && cargo xtask rootfs                       # guest kernel and rootfs (Docker)
caffeinate -dims cargo xtask bench-vm  -o bench/results/vm.json   # VM cold start and wake (vm.md)
caffeinate -dims cargo xtask bench-net -o bench/results/net.json  # host ↔ guest network (network.md)
caffeinate -dims cargo xtask bench-fs  -o bench/results/fs.json   # virtiofs bind mounts (fs.md)
cargo xtask sign --release
HAFEN_KERNEL="$PWD/target/kernel/Image" HAFEN_ROOTFS="$PWD/target/rootfs/rootfs.erofs" \
  HAFEN_DATA_TEMPLATE="$PWD/target/rootfs/data.ext4" bench/idle-memory.sh
```

To isolate host changes, compare `main` with the current checkout using the same kernel
and root file system on both sides.

```sh
git worktree add --detach ../hafen-gate-base main
HAFEN_TEST_KERNEL=$PWD/target/kernel/Image HAFEN_TEST_ROOTFS=$PWD/target/rootfs/rootfs.erofs \
  caffeinate -dims bench/gate.sh ../hafen-gate-base . bench/results/gate
git worktree remove ../hafen-gate-base
```

Read the summary in `bench/results/gate/gate.md`. The gate returns `0` for no regression
and `1` for a regression.

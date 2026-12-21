# Benchmarks

Benchmark suite and runner for `hafen bench`. The suite measures every installed engine through
its Docker API: the competition first, then Hafen itself. Regression gate: PLAN.md, chapter 12.

```sh
cargo run -p hafen-cli -- bench --list    # engines found, scenarios
cargo run -p hafen-cli -- bench           # measure every reachable engine
cargo xtask bench-vm                      # VM cold start and wake (signed, through hafen-vmm)
bench/idle-memory.sh                      # hafend idle memory and CPU (signed release build)
cargo xtask bench-net                     # host ↔ guest network throughput (NAT + DNAT, vsock)
python3 bench/container-net.py <guest-ip> # published TCP ports (setup in network.md)
cargo xtask bench-fs                      # virtiofs bind mounts: 1 GiB read, npm-like workload
bench/fuse-linux.sh --relay               # Linux only: experimental FUSE server
bench/fuse-reopen.sh --base A --candidate B   # Linux only: FUSE reopens under a memory limit
bench/npm-install.sh                      # real `npm ci` on a bind mount vs. native (signed hafend)
bench/engine-compare.sh --engine orbstack --suite all   # private hafend vs. other engines
cargo run -p hafen-cli -- bench versus result.json      # Hafen vs. each engine, per metric
cargo run -p hafen-cli -- bench compare --base a.json --head b.json   # regression gate
bench/gate.sh <base> <head> <out>         # measure two checkouts alternately, then compare
```

- `methodology.md`: how and what is measured, options, result format (schema v1), regression
  gate (statistics, local use, CI)
- `gate.sh`: the regression gate's measuring script (CI workflows `bench.yml`, `bench-trend.yml`)
- `vm.md`: VM cold start and wake: results, where the time goes, optimization leads
- `app.md`: the desktop app (GPUI spike): first frame, 100,000-line scroll, idle CPU and memory,
  PLAN.md 8.3 conditions and the manual checks left
- `idle-memory.sh`, `memory.md`: hafend's idle memory (footprint, RSS) and CPU with a running VM:
  script, results, where the memory goes
- `network.md`: host ↔ guest network throughput: results, gap to the published-port SLO, leads
- `fs.md`: virtiofs bind mounts: read throughput, the npm-like workload and a real `npm ci` vs.
  native, where the requests go, metadata caching, the `FSEvents` → inotify bridge
- `fuse-linux.sh` measures `npm ci` and a 1 GiB read natively and through `crates/hafen-fuse`
  on Linux. `--baseline BIN` runs a second build of the server in the same rounds (A/B). See
  `fs.md` for the request counts per profile and RFC 0001 for the experiment.
- `fuse-reopen.sh` reads files several times through `validated+backing` FUSE mounts of two
  builds, each run in its own memory cgroup, with a hash check of every pass: how much of a
  file a reopen reads again and the memory it takes (`fs.md`, issue #43). Linux proxy only.
- `npm-install.sh`, `fuse-trace.js`: the real `npm ci` benchmark and its FUSE trace summary
- `forward-ab.sh`: published ports on `localhost` (#79), alternating disposable daemons as A/B
  (copy modes, two builds, or the experimental threaded NAPI switch on the guest's uplink);
  `forward-ab-report.py` evaluates it (switch check, per-boot guest CPU, verdict) and
  `forward-ab-check.sh` checks the script without a VM
- `engine-compare.sh`: `hafen bench` with a private, disposable `hafend` against the engines you
  name (latency, bind mount read, TCP per direction, offline `npm ci`); `fake-engine.py`: a fake
  Docker API that checks the harness and its ceiling without any engine
- `fuse-create.md`: synchronous requests per new file on the FUSE server (#43): which ones the
  server can drop, direct writes for new files, Linux A/B results, drawbacks, Mac acceptance
- `start-latency.md`: `run alpine true` on the v1.0 path: the calls per step, what overlaps,
  guest network costs on Linux, the fake-containerd model, the acceptance run on the Mac
- `sources.md`: origin of all third-party figures (vendor claims, version, hardware)
- `hardware.md` describes the local baseline Mac and how to reproduce a run.
- `results/`: local results (not versioned); pass `--output bench/results/<name>.json`

The harness lives in `crates/hafen-cli/src/bench/`, the VM benchmark in
`crates/hafen-vmm/benches/vm/`, the network benchmark in `crates/hafen-vmm/benches/net/` (guest
side: `guest/hafen-netbench`), the virtiofs benchmark in `crates/hafen-vmm/benches/fs/` (guest
side: `guest/hafen-fsbench`); all share `hafen_core::bench` (statistics, environment, format,
and the regression gate in `compare.rs` and `gate.rs`).

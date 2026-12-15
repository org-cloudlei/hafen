# Benchmarks

Benchmark suite and runner for `hafen bench`. The suite measures every installed engine through
its Docker API: the competition first, then Hafen itself. Regression gate: PLAN.md, chapter 12.

```sh
cargo run -p hafen-cli -- bench --list    # engines found, scenarios
cargo run -p hafen-cli -- bench           # measure every reachable engine
cargo xtask bench-vm                      # VM cold start and wake (signed, through hafen-vmm)
```

- `methodology.md`: how and what is measured, options, result format (schema v1)
- `vm.md`: VM cold start and wake: results, where the time goes, optimization leads
- `sources.md`: origin of all third-party figures (vendor claims, version, hardware)
- `hardware.md`: reference hardware of the benchmark runners
- `results/`: local results (not versioned); pass `--output bench/results/<name>.json`

The harness lives in `crates/hafen-cli/src/bench/`, the VM benchmark in
`crates/hafen-vmm/benches/vm/`; both share `hafen_core::bench` (statistics, environment, format).

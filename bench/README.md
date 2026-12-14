# Benchmarks

Benchmark suite and runner for `hafen bench`. The suite measures every installed engine through
its Docker API: the competition first, then Hafen itself. Regression gate: PLAN.md, chapter 12.

```sh
cargo run -p hafen-cli -- bench --list    # engines found, scenarios
cargo run -p hafen-cli -- bench           # measure every reachable engine
```

- `methodology.md`: how and what is measured, options, result format (schema v1)
- `sources.md`: origin of all third-party figures (vendor claims, version, hardware)
- `hardware.md`: reference hardware of the benchmark runners
- `results/`: local results (not versioned); pass `--output bench/results/<name>.json`

The harness lives in `crates/hafen-cli/src/bench/`.

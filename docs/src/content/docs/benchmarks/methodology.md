---
title: Benchmark methodology
description: How hafen bench measures container engines, and how to reproduce a run.
---

Hafen follows the principle "measure, don't claim": performance figures are only published
together with a reproducible method.

The full methodology for `hafen bench` (scenarios, iterations, warm-up, statistics, engine
discovery and the result format) lives next to the code, in
[bench/methodology.md](https://github.com/org-cloudlei/hafen/blob/main/bench/methodology.md).
Sources for any third-party figures are listed in
[bench/sources.md](https://github.com/org-cloudlei/hafen/blob/main/bench/sources.md).

## Quick start

```sh
cargo build -p hafen-cli
target/debug/hafen bench --list                 # engines found and scenarios
target/debug/hafen bench                        # every reachable engine, every scenario
target/debug/hafen bench --engine orbstack --scenario run-api -n 100
```

:::note
No benchmark results are published yet. Public results from fixed reference hardware are
planned; until then, run the benchmarks on your own machine.
:::

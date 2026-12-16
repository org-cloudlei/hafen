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

See [Mac measurements](../mac-results/) for the recorded VM, app, network and
file-sharing results, including the conditions of each run.

## Quick start

```sh
cargo build -p hafen-cli
target/debug/hafen bench --list                 # engines found and scenarios
target/debug/hafen bench                        # every reachable engine, every scenario
target/debug/hafen bench --engine orbstack --scenario run-api -n 100
```

## Comparing two runs

`hafen bench compare` decides whether one run is slower than another with the statistical
regression gate. It combines a one-sided Mann-Whitney U test on the raw
samples plus an effect size (the Hodges–Lehmann shift relative to the base median, and Cliff's
delta). A scenario counts as a regression if it is slower with p < 0.01 **and** by more than
5 %; if only one of the two holds, it is a warning.

```sh
target/debug/hafen --json bench -o before.json
# … change something …
target/debug/hafen --json bench -o after.json
target/debug/hafen bench compare --base before.json --head after.json
```

Run both on the same machine under the same conditions, with at least 30 iterations each.
Details, including the CI setup, are in the
[regression gate section](https://github.com/org-cloudlei/hafen/blob/main/bench/methodology.md#regression-gate)
of the methodology.

:::note
Hafen currently uses a [local Apple Silicon Mac](https://github.com/org-cloudlei/hafen/blob/main/bench/hardware.md)
as the baseline. The VM benchmarks require hardware virtualization. Run them locally with
`bench/gate.sh` using two trusted checkouts. The optional self-hosted CI jobs stay idle
without a dedicated runner.
:::

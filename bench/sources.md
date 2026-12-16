# Sources for comparison figures

Every competitor figure in README.md and PLAN.md needs an entry here. Until it has been re-measured
with our own harness, it counts as a vendor claim.

| Product | Metric | Value | Source (URL) | Version | Hardware | Retrieved | Re-measured |
|---|---|---|---|---|---|---|---|
| Docker Engine – Community | Moby v28.5.2, 731 passed / 18 failed / 229 skipped | [Recorded run](../docs/src/data/moby/reference.json) | 28.5.2, API 1.51 | Linux amd64, host model unrecorded | 2026-12-15 | yes, compatibility only |
| Kiri | `run alpine true` via API, p50 / p99 | 2.55 / 4.72 ms | TODO | TODO | TODO | TODO | no |

The Docker Engine run is a harness reference. Its architecture and skipped cases differ
from Hafen's Apple Silicon runs. It cannot establish a Docker Desktop performance figure.
The Kiri row lacks source and hardware details and must remain out of public comparisons.
No same-machine latency, throughput or memory comparison against Docker Desktop or
OrbStack is published here. The [Mac results](../docs/src/content/docs/benchmarks/mac-results.md)
compare Hafen configurations and native workloads.

# Sources for comparison figures

Every competitor figure in README.md and PLAN.md needs an entry here. Until it has been re-measured
with our own harness, it counts as a vendor claim.

| Product | Metric | Value | Source (URL) | Version | Hardware | Retrieved | Re-measured |
|---|---|---|---|---|---|---|---|
| Docker Engine – Community | Moby v28.5.2 | 731 passed / 18 failed / 229 skipped | [Recorded run](../docs/src/data/moby/reference.json) | 28.5.2, API 1.51 | Linux amd64, host model unrecorded | 2026-12-15 | yes, compatibility only |
| OrbStack | Container latency, file reads, published TCP ports and npm ci | [Measured values](#same-mac-comparison) | [Local protocol](#same-mac-comparison) | 2.2.5 (2020500), Engine 29.8.2 | [Apple M5 Pro](hardware.md), macOS 27.3 | 2026-12-16 | yes, interleaved samples |
| Kiri | `run alpine true` via API, p50 / p99 | 2.55 / 4.72 ms | TODO | TODO | TODO | TODO | no |

The Docker Engine run is a harness reference. Its architecture and skipped cases differ
from Hafen's Apple Silicon runs. It cannot establish a Docker Desktop performance figure.
The Kiri row lacks source and hardware details and must remain out of public comparisons.

## Same-Mac comparison

On 16 December 2026 the [development Mac](hardware.md) ran the release build of
[Hafen `c320943`](https://github.com/org-cloudlei/hafen/commit/c320943aaf0e3cf4c8f0c6596a315c9c2a2b90d8)
and OrbStack 2.2.5 on AC power. The engines reported different guest resources.
Hafen reported 2 vCPUs and 1 GiB, OrbStack 18 vCPUs and 15.7 GiB. This comparison
does not isolate the effect of the engines
from their resource settings or establish performance across multiple boots.

| Metric | Hafen | OrbStack | [Hafen v1.0 target](../PLAN.md#4-measurable-goals-slos) |
|---|---:|---:|---:|
| API run, median | 97.73 ms | 183.39 ms | ≤ 5 ms |
| API run, p99 | 117.31 ms | 242.39 ms | ≤ 10 ms |
| Docker CLI run, median | 114.50 ms | 220.02 ms | ≤ 20 ms |
| Bind mount, offline `npm ci`, median | 3.301 s | 1.394 s | ≤ 1.332 s (1.5× native) |
| Bind mount read, median | 4.52 GB/s | 7.97 GB/s | ≥ 2 GB/s |
| Mac to container, median | 55.91 Gbit/s | 46.85 Gbit/s | ≥ 40 Gbit/s |
| Container to Mac, median | 61.43 Gbit/s | 68.42 Gbit/s | ≥ 40 Gbit/s |

The start, read and TCP scenarios used the same Linux ARM64 Alpine root filesystem
(`sha256:f9f9b7ca103292ac81a8ccdb82a3874cc27a33f3a46f479da289acf3af0fc871`).
The image was local before timing. Each scenario alternated the engines.

- [Container runs](methodology.md#scenarios) used `hafen bench` with 5 warm-ups
  and 100 measured iterations per engine and scenario. The API timed create, start
  and wait. The CLI timed the complete `docker run --rm alpine true` process.
- For reads, each guest read a fresh 1 GiB APFS clone with a warm host cache in
  1 MiB blocks. The guest timed the read loop. One warm-up preceded 10 samples.
- For TCP, [the measurement loop](container-net.py) used one stream on a published
  IPv4 localhost port with a 1 MiB buffer. Each direction had one warm-up and
  eight two-second samples. The [earlier guest-IP measurement](network.md)
  bypassed the host forwarder and exercises a different path.

### Installing dependencies on a bind mount

A separate series rotated the starting side among native macOS, Hafen and OrbStack.
Each ran the [same Node timer and install](npm-install.sh) with Node 26.15.0,
npm 11.21.3 and the [pinned docs lockfile](https://github.com/org-cloudlei/hafen/blob/c9f7d964dd450f2309ea81ca698ea97f08f1d022/docs/package-lock.json).
Both containers used the script's pinned ARM64 image. Native npm selected the same
Linux ARM64 glibc packages. All runs used the same offline package cache and
ignored lifecycle scripts. Removing the old tree, settling for three seconds and
checking the output happened outside the timer.

| Environment | Median of 10 runs after warm-up | Range | Relative to native |
|---|---:|---:|---:|
| Native Mac | 888 ms | 877–909 ms | 1.00× |
| Hafen | 3,301 ms | 3,202–3,417 ms | 3.72× |
| OrbStack | 1,394 ms | 1,339–1,430 ms | 1.57× |

Across all 33 installs including warm-ups, content hashes, paths and symlink
targets matched for 11,669 files, 1,179 directories and 13 links. The host
reported different permission bits on OrbStack (0666/0777 compared with
0644/0755 for the Mac and Hafen). The times reflect these defaults. Host load
varied. Compare the three medians within this series separately from the
[15 December measurements](fs.md).

Local samples for both series are in `bench/results/2026-12-16-mac/` (ignored by Git).

## Docker Engine compatibility

Match the [Hafen integration run](../docs/src/data/engine-2026-12-16/integration.json)
and [Docker Engine reference](../docs/src/data/moby/reference.json) by package and
test name. Both selected the same 978 cases. Excluding the 253 skipped on at least
one engine leaves 725 shared cases. Hafen passed 544 (75.0%) and Docker Engine
passed 710 (97.9%). Of those, 539 passed on both, 171 only on Docker and 5 only
on Hafen. Ten failed on both.

The Hafen run used the combined ARM64 working tree before the final fixes and
merges, with an empty response for the `GET /plugins` setup request. The
[project targets](../docs/src/content/docs/compatibility/mac-results.mdx) use all
728 cases executed by Hafen, including three skipped by Docker. At 545 passes
Hafen needs another 111 to exceed 90% and another 169 to exceed 98%, assuming
the same set of cases.

## Same-Mac comparison after PRs #211–#218

On 21 December 2026 the Apple M5 Pro development Mac (64 GiB, macOS 27.3)
ran [Hafen `bdfaef1`](https://github.com/org-cloudlei/hafen/commit/bdfaef15ef977e455895bd0b8a5c6dc20ad5b8ad) and OrbStack 2.2.5
(build 2020500, Engine 29.8.2) on battery. Low Power Mode was off. The sampled
thermal states were nominal. Hafen used 2 vCPUs and 1 GiB by default.
OrbStack reported 18 vCPUs and 15.7 GiB. Resource limits differ.

| 1 GiB transfer | Hafen default | Hafen optional | OrbStack | Hafen v1.0 target |
|---|---:|---:|---:|---:|
| First read, GB/s | 7.20 | 7.81 | 7.14 | ≥ 2 |
| Reopen, GB/s | 6.98 | 31.83 | 23.53 | — |
| Mac to container, Gbit/s | 46.68 | 49.87 | 41.15 | ≥ 40 |
| Container to Mac, Gbit/s | 56.36 | 63.94 | 62.48 | ≥ 40 |

| Elapsed time in ms | Hafen default | OrbStack | Hafen v1.0 target |
|---|---:|---:|---:|
| API run, median | 96.02 | 175.33 | ≤ 5 |
| API run, p99 | 120.65 | 235.29 | ≤ 10 |
| Docker CLI run, median | 111.77 | 213.26 | ≤ 20 |
| Offline npm ci, median | 3,394.19 | 1,365.92 | ≤ 1,406.46 |

The optional column uses 4 vCPUs, 2 GiB and `--experimental-fuse-shares=validated+backing`
with `--forward-offload 2`. These are experimental settings for measurements.
The forwarding settings use the blocking engine, 4096 KiB chunks, 256 KiB
upload chunks, two buffers and a 4096 KiB threshold.
The comparison covers those profiles on this Mac. It cannot separate the effects
of memory, vCPU count and forwarding settings.

The release CLI interleaved pinned Linux ARM64 workloads on the same host.
Each throughput cell shows the median of four per-boot medians. Each boot had
30 timed samples after three warm-ups. Hafen used fresh VMs with disposable
data disks and OrbStack stayed up for the session. Only one timed workload ran
at a time. The first read requested guest page eviction with a warm host cache. The reopen followed an untimed
read. TCP used a single connection through a published loopback port per
sample. GB/s and Gbit/s are decimal. Container starts pool two sets of
100 samples per engine and method after five warm-ups each. The API p99 is
descriptive only.

Offline `npm ci` ran ten times per environment after one warm-up, using
Node 26.15.0, npm 11.21.3, the same docs lockfile and a prefilled cache.
Network access and lifecycle scripts were disabled in the containers.
The native median was 937.64 ms. The target is 1.5 times that median.
All installs matched on file contents, paths and link targets. OrbStack exposed
different permission bits. Its npm timing includes that behavior.

The four optional-profile upload medians ranged from
43.21 to 57.03 Gbit/s. The optional profile had a higher
median than OrbStack for each of the four metrics in all four runs. In 15 of
the 16 comparisons the two-sided Mann–Whitney test gave p < 0.01. One upload
comparison was inconclusive. These tests have no multiple-comparison correction.

See the [comparison protocol](methodology.md).
The local samples, per-boot tests and manifest checks are in
`bench/results/2026-12-21-vs-orbstack.mmtfriPg/` (ignored by Git).

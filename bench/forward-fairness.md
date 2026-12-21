# Forwarder fairness under bulk load (#79)

How long a bulk transfer through `hafend`'s published-port forwarder
(`crates/hafend/src/forward.rs`) keeps other connections waiting, and what was tried on the
default copy loop before. The throughput background is in [network.md](network.md),
"Published ports on localhost (#79)".

All numbers below are **Linux measurements of the forwarder alone**, not of the Mac path: no
VZ, no vmnet, and the stand-in guest, the forwarder and the clients share one process and
the loopback interface. They show mechanisms, not Mac figures.

| | |
|---|---|
| Machine | AMD Ryzen 7 7700 (8 cores, 16 threads), 61 GiB, Debian, Linux 6.12, shared with other jobs (load average 0.7–5) |
| Build | rustc 1.100.1, release profile, base `93e37be` (includes #209 and #210) |
| Date | 2026-12-21 |
| Method | each variant in its own process, processes in ABBA order, one stream unless noted, 2 s samples, 1 MiB client buffer; medians, Mann-Whitney U p-values |

## The measurement

`forward_latency` (an ignored test) now takes `FWD_LOAD`: that many downloads from a stand-in
source run through the same forwarder while short connections (connect, 64 bytes there and
back, close) and 64-byte round trips on one kept-alive connection are timed. Each line also
reports the rate the downloads reached meanwhile.

```sh
FWD_LOAD=1 FWD_CONFIGS=inline,offload2 FWD_ROUNDS=2 FWD_SHORT=500 FWD_PINGS=5000 \
  cargo test --release -p hafend -- --ignored --nocapture forward_latency
```

## Result: the default copy holds the daemon's thread for milliseconds

One process per load, two rounds each (ABBA), µs:

| Downloads meanwhile | Copy | Short connection p50 / p99 | Round trip p50 / p99 | Download rate meanwhile (Gbit/s) |
|---:|---|---|---|---|
| 0 | inline (default) | 82–84 / 158–171 | 24 / 29–30 | – |
| 0 | `offload2` | 85–86 / 134–145 | 24–25 / 30–31 | – |
| 1 | inline (default) | 129–577 / **8041–8257** | 29–37 / 61–**5179** | 48.8–51.5 |
| 1 | `offload2` | 97–108 / 145–192 | 25–27 / 33–36 | 74.3–76.3 |
| 4 | inline (default) | **28456–31246** / **34891–39769** | **9696–10779** / **16014–19076** | 50.8–51.7 |
| 4 | `offload2` | 91–94 / 156–184 | 26 / 32–35 | 70.8–73.8 |

The ranges are the two rounds. Without load both copies are within each other's ranges. With
load, the inline short-connection p99 is 43–255 times offload's in every round, and the
inline round-trip p99 is 157–596 times offload's in three of four rounds. The fourth (one
download, 61 µs) shows that the waits come in bursts. These differences are far beyond the
spread between rounds.

Why: by default every connection is copied on the daemon's single-threaded runtime
([network.md](network.md)). A transfer whose sockets stay ready is polled until tokio's budget
of 128 socket operations is used up, which is 16 MiB with 256 KiB buffers, a few milliseconds at
this rate. A short connection needs several turns of the runtime (accept, connect to the guest,
each direction's data), so it waits for several such slices. With four downloads each turn
waits for up to four. The daemon's API runs on the same runtime. With `--forward-offload`, bulk
downloads move to their own threads after 4 MiB, so the daemon's thread is free again, and the
downloads are faster.

Idle: 256 kept-alive connections after one round trip each caused no forwarder wakeups in 5 s,
in every run above. Their RSS lines are not compared here: only the configuration measured
first in a process gives a comparable value (network.md).

## What did not help the default copy's throughput

Single stream, inline, prototype builds that read the setting from the environment, so that
both sides of each comparison ran one binary.

**Buffer size** (`TCP_BUFFER`), 12 samples per size and direction:

| Buffer | Upload | Download | CPU s/GB down | Download vs. 256 KiB |
|---:|---:|---:|---:|---|
| 64 KiB | 35.60 | 35.17 | 0.226 | −25.1 %, p = 3·10⁻⁵ |
| 128 KiB | 38.89 | 39.52 | 0.201 | −15.8 %, p = 9·10⁻⁵ |
| 256 KiB (current) | 44.44 | 46.95 | 0.169 | – |
| 512 KiB | 45.13 | 48.08 | 0.165 | +2.4 %, p = 0.56 |
| 1 MiB | 46.34 | 49.12 | 0.163 | +4.6 %, p = 0.33 |

Smaller buffers cost clearly (system calls). Larger ones are not significantly faster, with an
interquartile range of about ±5 % in this run, which had the most background load. The earlier
1–2 MiB result in network.md points the same way. 256 KiB stays.

**`TCP_NODELAY` off** on both sockets: download 47.19 → 46.76 Gbit/s (−0.9 %, p = 0.91), upload
−1.3 % (p = 0.33). No effect, and Nagle would delay the last bytes of interactive replies. Not
kept.

The inline forwarder thread is fully busy: 0.153 CPU seconds per GB at about 6.5 GB/s is one
core. The two copies per byte (from the guest's socket, into the client's) take turns on that
thread. Rate needs the copies to overlap,
which only a second thread gives (`--forward-threads`, `--forward-offload`, network.md).

## Yielding every few MiB (prototype, not kept)

The inline copy returned to the runtime with `tokio::task::yield_now` after writing a fixed
number of bytes in one poll (the slice), instead of after 128 socket operations. This bounds
how long other tasks wait, and the semantics stay those of the inline copy. Same binary, slice
set from the environment, 0 = without:

| Slice | n per side | Download vs. without | Upload vs. without |
|---:|---:|---|---|
| 128 KiB | 16 | −2.0 %, p = 0.0002 | −1.3 %, p = 0.02 |
| 256 KiB | 16 | −1.6 %, p = 0.0002 | −1.4 %, p = 0.0004 |
| 512 KiB | 16 | −1.2 %, p = 0.02 | −1.0 %, p = 0.01 |
| 1 MiB | 32 | −1.4 %, p = 0.0005 | −0.4 %, p = 0.04 |
| 2 MiB | 32 | −0.6 %, p = 0.11 | +0.1 %, p = 1.0 |

Each yield costs a poll of the runtime's sockets and a new poll of the connection, about
1–2 µs. The loss shrinks with the slice size, as that cost predicts. Under one download
(4 samples per side, µs):

| | Short connection p50 / p99 | Round trip p50 / p99 |
|---|---|---|
| without slice | 4073 / 9130 | **36** / 5282 |
| 2 MiB slice | 1050 / 1136 | **656** / 724 |

The tail drops by a factor of 7–8, but the typical round trip on a kept-alive connection gets
18 times slower. A likely reason: without the slice, each 16 MiB burst fills the client's
socket, the download then waits for the client, and most messages pass in those pauses. With
2 MiB slices the download hardly waits, so every message waits for about one slice per turn. Smaller slices improve both percentiles (256 KiB:
round trip 93 / 115 µs, short connection 186 / 275 µs) but cost 1.6 % of the rate. That is a
trade-off, not an improvement, so it is not in the tree. Offload has neither cost (table above).

## Four streams

`forward_throughput` with `FWD_STREAMS=4`, 8 samples per configuration and direction, download
(container → Mac direction) in Gbit/s: inline 47.84, `offload2` 68.53, `offload4` 101.53,
`offload2-blocking` 122.08 (114–164). Upload stays inline in every offload configuration
(45–48). Inline, all streams share the daemon's one thread. The pool engine shares its N
threads among all moved connections. The blocking engine gives each moved connection threads of
its own, within its bounds of 64 connections and 256 MiB.

## Noise

- The same copy code in two different builds differed by −0.7 % (n = 12, p = 0.23) and −0.4 %
  (n = 6, p = 1.0) on download, in two runs. Run-to-run inline download medians ranged from 46.8 to 52.5 Gbit/s on this shared
  machine. Upload is bimodal (about 44 or 52 Gbit/s) in every configuration.
- So a throughput difference below about 1 % between builds needs a same-binary comparison and
  n ≥ 32 per side. The latency differences above are far outside this range.
- `offload2` with other configurations in one process showed the known bimodal download (35 or
  75–78 Gbit/s, network.md caveats). One configuration per process avoids it.

## Consequences for #79

- On this evidence, the default copy cannot get faster on one thread. Rate and fairness under
  load both come from moving bulk transfers off the daemon's thread, which `--forward-offload`
  does, and it is opt-in. Whether it becomes the default is decided on the Mac (network.md,
  "Status").
- The latency check adds a criterion to that decision: on Linux, offload removes the
  millisecond waits of other connections during downloads, at the CPU cost reported in
  network.md.

## Mac acceptance (to do)

The same benchmark on the Mac, forwarder alone (about 5 minutes after the build, no VM; the
inline runs under load are the slow part):

```sh
for load in 0 1 4; do
  FWD_LOAD=$load FWD_CONFIGS=inline,offload2 FWD_ROUNDS=2 FWD_SHORT=500 FWD_PINGS=5000 \
    cargo test --release -p hafend -- --ignored --nocapture forward_latency
done
```

Record per load: short connection and round-trip p50 / p99 per configuration, the download rate
meanwhile, and the kept-alive RSS (`n/a` on macOS; use `footprint <pid>` by hand if needed).
Expect, if the mechanism carries over: without load both configurations equal; with load,
inline in the millisecond range and `offload2` within a few hundred µs. A Mac result that
differs from this is a finding to report, not to tune away. Then, for the full path, run the
offload acceptance in network.md ("Mac acceptance") and, during a `bench/container-net.py`
download, time a few `docker ps` calls against the private daemon (inline, then offload).

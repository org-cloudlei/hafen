# Network throughput: results and analysis

Results of `cargo xtask bench-net` (#22). What is measured and how: `methodology.md`, section
"Network throughput". SLO (PLAN.md, chapter 4): published-port throughput **≥ 40 Gbit/s**
(stretch ≥ 60 Gbit/s), with forwarding **without a user-space proxy** (chapters 5.2 and 9).

## What exists of the published-port path today

The v1.0 path (PLAN.md, chapter 9) and which parts this benchmark covers:

| Hop | v1.0 design | Today | Measured |
|---|---|---|---|
| 1. Client on the Mac → port | `localhost:<port>` or the guest/container IP, no user-space proxy; route helper (#18) | guest IP: no proxy. Container IPs: routed through the guest by the route helper prototype (#20, opt-in `hafend --route-helper`, `crates/hafen-helper/README.md`). `localhost`/LAN: `hafend`'s user-space forwarder (#42), which stays the fallback: a route cannot carry loopback traffic, and a `pf` redirect breaks Docker's bind semantics (see the helper's README) | `bench-net`: no (guest IP); container variant below: yes |
| 2. Host ↔ guest link | vmnet (bridged/host mode, #18) | `Network::Nat`: virtio-net behind `VZNATNetworkDeviceAttachment` (vmnet shared mode), new in this change | **yes** |
| 3. Guest kernel: DNAT | nftables DNAT, `hafen-init` (#21) | exists (`AddPortMappings`) | **yes** (`tcp-dnat` vs `tcp-direct`) |
| 4. Guest bridge + veth → container network namespace | Docker's bridge network | exists (#42: `hafen-init` bridges, veth pairs, DNAT to the container) | `bench-net`: no; container variant below: yes |
| 5. Server | the container's process | `hafen-netbench` (test-only) on the guest's own address | stand-in |

So the `bench-net` numbers below are an **upper bound for hops 2 + 3**. Hops 1 and 4 add work
(see "Gap to the SLO" and "Published ports into a container (#42)").

## Run

| | |
|---|---|
| Date | 2026-12-15, 11:30–12:00 UTC |
| Host | Mac17,9, Apple M5 Pro (18 cores), 64 GiB, macOS 27.2 |
| Power | AC power; load average at the start 3.4–7.3 (falling after a `cargo xtask ci` build; the benchmark itself adds ≈ 2–3) |
| Revision | `0abbd8e` plus the uncommitted changes of #22 |
| Guest kernel | Linux 6.18.68-hafen, `Image` SHA-256 `9277fae0…` (the reference in `guest/kernel/README.md`; `CONFIG_VIRTIO_NET=y` was already set) |
| Guest root | network benchmark initramfs: `hafen-netbench` as `/init` + `hafen-init` (dist profile) |
| VM | 2 vCPUs, 1024 MiB (`VmConfig` defaults), vsock, virtio-rng, balloon, `Network::Nat`, no console |
| Samples | 1 GiB each, 30 per scenario after 3 warm-up rounds, all 12 scenarios interleaved |

Caveats: measured on the local baseline Mac (`hardware.md`; there are no dedicated benchmark
hosts), a laptop with other sessions open. Earlier runs the same day overlapped with
`mediaanalysisd` using 2–3 cores; they are only used where noted.

## Results

Two full runs, each in its own VM (same configuration); Gbit/s = 10⁹ bit/s. **Median** of the 30
samples, and **p5**: 95 % of the samples were at least this fast (the throughput at the p95 of
the transfer time).

| Scenario | Run A median | Run A p5 | Run B median | Run B p5 | SLO ≥ 40 / stretch ≥ 60 |
|---|---|---|---|---|---|
| `tcp-dnat-h2g-1x` | **85.4** | 79.4 | **52.3** | 50.9 | met / A: met, B: missed |
| `tcp-dnat-h2g-4x` | **80.3** | 77.4 | **74.8** | 71.7 | met / met |
| `tcp-dnat-g2h-1x` | **147.5** | 144.7 | **144.3** | 141.3 | met / met |
| `tcp-dnat-g2h-4x` | **161.7** | 155.7 | **155.1** | 149.1 | met / met |
| `tcp-direct-h2g-1x` | 93.6 | 89.6 | 53.4 | 51.3 | (no DNAT, for comparison) |
| `tcp-direct-h2g-4x` | 80.2 | 76.6 | 74.2 | 67.1 | |
| `tcp-direct-g2h-1x` | 149.0 | 145.5 | 145.2 | 139.5 | |
| `tcp-direct-g2h-4x` | 163.3 | 154.9 | 155.3 | 150.4 | |
| `vsock-h2g-1x` | 6.3 | 6.2 | 6.0 | 5.4 | (transport baseline) |
| `vsock-h2g-4x` | 7.5 | 7.4 | 7.5 | 7.5 | |
| `vsock-g2h-1x` | 11.9 | 11.7 | 12.3 | 11.9 | |
| `vsock-g2h-4x` | 14.1 | 13.8 | 13.7 | 13.4 | |

`h2g` = the host sends, the guest receives (a client uploading to a published port); `g2h` = the
guest sends (a client downloading from it, the common case for HTTP). `1x`/`4x`: one or four
parallel connections sharing the 1 GiB.

**Verdict for the part that exists:** the published-port path up to the guest (hops 2 + 3) is
far above the v1.0 target: 52–85 Gbit/s upload and 144–162 Gbit/s download through DNAT. The
stretch target (60) is missed only by single-stream upload, in about 5 of 8 VMs (next section).

## Where the limits are

**Single-stream upload is bimodal: ≈ 55 or ≈ 89 Gbit/s, fixed per VM.** Fresh VMs, `tcp-dnat`,
n = 10 each: 8 VMs with 2 vCPUs gave 55.4, 55.1, 89.9, 89.3, 55.6, 55.5, 89.2, 55.2 Gbit/s; 3 VMs
with **1 vCPU always ≈ 55** (55.2, 55.4, 55.1); 3 VMs with **4 vCPUs always ≈ 90** (90.4, 91.3,
89.3). Download did not change (146–150 in all of them). So the limit is the guest's receive
path on one vCPU: virtio-net's receive softirq (TCP/IP processing, GRO) and the copy into the
receiving thread cost about one full vCPU at 55 Gbit/s. With 2 vCPUs it depends on whether the
scheduler puts the receiving thread on the vCPU that takes the virtio-net interrupt (≈ 55) or on
the other one (≈ 89). Four streams spread the work and land at 75–80 Gbit/s either way. This is
on our side of the VM boundary (guest configuration), not VZ's NAT.

**DNAT costs little.** `tcp-dnat` vs `tcp-direct`, same VM: upload −9 % in run A (85.4 vs 93.6),
−2 % in run B; download −1 % (both runs). Only the first packet of a connection traverses the
NAT chain; the rest is conntrack lookup and header rewriting. Conntrack runs in both cases (the
`inet hafen` NAT table loads it), so `tcp-direct` is not a guest without netfilter.

**Download (≈ 145–162 Gbit/s) is bound on the host side.** It does not change with 1, 2 or 4
vCPUs. During a download Virtualization.framework's per-VM process
(`com.apple.Virtualization.VirtualMachine`) used ≈ 177 % CPU (≈ 125 % during an upload), the
benchmark process 15–30 %; the VZ process includes the guest's vCPU threads, so its own share
for virtio-net and vmnet cannot be separated with `ps`. Neither number is something we can
change in our code with VZ (ADR-004).

**vsock is 10–25× slower than virtio-net** (6–14 Gbit/s). It is VZ's socket device bridged to a
host Unix socket. Consequence for the design: a user-space proxy that carries published ports
over vsock (the fallback in PLAN.md chapter 9) would be capped at ≈ 6 Gbit/s upload, far below
the SLO. Published ports must go over the network device, as planned.

**Noise.** Within one VM the samples are tight (p5 within 3–10 % of the median), but between VMs
the upload mode flips (above), and host load matters: while `mediaanalysisd` used 2–3 cores,
earlier runs saw 58 Gbit/s upload with 4 GiB samples (n = 100), and an A/A comparison of two runs
of the same revision (`hafen bench compare`) reported changes of −7 % to +4 % (some
"significant"). Use alternating rounds (ABBA, as `bench/gate.sh` does for the VM suite) and more
than one VM per side before trusting a small change; `--cpus 4` removes the bimodality if a
stable number matters more than the default configuration. Larger samples give somewhat higher
numbers (4 GiB: 96 Gbit/s median upload in an 89-mode VM vs ≈ 85–89 with 1 GiB), because the
per-sample costs (slow start, the confirmation round trip) weigh less.

## Published ports into a container (#42)

Historical baseline with MTU 1500. See the [follow-up measurements](#published-port-upload-after-142) for the current defaults.

A hand measurement of the full path, until `bench-net` has a container path (lead 6). Setup: a
signed debug `hafend` with the default VM (2 vCPUs, rootfs), M-series reference Mac; in the guest
an `alpine` container with `socat -b 1048576` as sink (`TCP-LISTEN … OPEN:/dev/null`) and source
(`OPEN:/dev/zero TCP-LISTEN …`), published with `-p 15001:15001 -p 15002:15002`; on the Mac a
Python client (`socket.sendall`/`recv_into` with 1 MiB buffers, 4 s per sample) with 1 or 4
parallel streams, summed. Three rounds; round 1 (warm-up) was noisy and is left out of the
medians. Gbit/s:

| Path | Upload (Mac → container), 1 / 4 streams | Download (container → Mac), 1 / 4 streams |
|---|---|---|
| Guest IP, socat with `--network host` (hops 2, no DNAT, no veth: baseline) | 69–85 / 70–83 | 68 / 100–115 |
| Guest IP → DNAT → bridge → veth → container (hops 2–4, no proxy) | 17–18 / 15–16 | 74–98 / 114–125 |
| `localhost:<port>` → `hafend` forwarder → guest IP → container (hops 1–4) | 17–18 / 16 | 53–59 / 57–58 |

Findings:

- **Upload into a container misses the SLO** (≈ 17 vs ≥ 40 Gbit/s) and the loss is in the guest,
  not in the forwarder: the same socat in the guest's own network namespace takes 70–85. Bridge +
  veth + DNAT cost ≈ 4× on the upload path; more streams do not help, so it is per-packet work on
  one vCPU. First suspects: GRO/TSO lost when forwarding from `eth0` onto the bridge and veth
  (checksum and segmentation offloads on the veth pair, `rx-udp-gro-forwarding`/GRO on `eth0`),
  then conntrack. Lead 7.
- **Download is fine** (≥ 50 everywhere). The forwarder caps it at ≈ 55–58 (one copy through
  `hafend`'s `current_thread` runtime), the proxy-free guest-IP path reaches 74–125.
- **The forwarder is not the bottleneck today** for upload (same 16–18 as the proxy-free path),
  but it is a user-space proxy, which the v1.0 design excludes: it is the documented fallback for
  `localhost`/LAN until #18/#19/#20 allow routing or a `pf` redirect. The guest IP (e.g.
  `192.168.64.x:<port>`) is reachable from the Mac without it.
- The Python client is a weak load generator; the baseline row shows it reaches ≥ 70 Gbit/s, so it
  does not explain the container numbers.

## Published-port upload after #142

VZ delivers IPv4 datagrams much larger than the uplink's nominal MTU during a Mac upload.
With a 1500-byte bridge, Linux fragments them on the way to the container. In an exploratory
two-second upload/download pair, the guest's `Ip: FragCreates` in `/proc/net/snmp` increased
by 3,531,125. Enabling GRO on the container veth alone left upload near 19 Gbit/s.

Hafen now sets the bridge and both ends of each veth pair to MTU 65535 by default. This fits
a complete IPv4 datagram. The container's default route gets an unlocked MTU of 1500 when
the interface MTU exceeds the VZ uplink's. Same-subnet traffic can use the full link MTU.
An explicit `com.docker.network.driver.mtu` still takes precedence on the link. Setting it to
1500 reproduces the fragmentation cost. Rebuild both the daemon and the guest rootfs.

Measured 2026-12-15 on the M5 Pro above, macOS 27.2, two vCPUs, signed debug daemon,
Linux 6.18.68 (Image SHA-256 `514b44c0…`), disposable rootfs boots without shares or data disk. Alternated baseline
`f56c2aa` and the change three times. Each cell is the median of three two-second samples
after a warm-up pair, one stream to the guest IP, in Gbit/s.

| Round | Upload before | Upload after | Download before | Download after |
|---|---:|---:|---:|---:|
| 1 | 18.40 | 42.38 | 64.08 | 61.10 |
| 2 | 20.58 | 79.21 | 95.63 | 70.98 |
| 3 | 20.81 | 84.36 | 71.89 | 71.62 |
| Median of boot medians | 20.58 | 79.21 | 71.89 | 70.98 |

Every changed boot median cleared 40 Gbit/s. The first round overlapped builds and VM tests.
One upload sample there reached only 29.65 Gbit/s. Including warm-ups, the guest created
12.3–14.0 million IPv4 fragments per baseline boot and zero on each changed boot. Download
medians differed by −1.3% overall, small relative to the variation between boots.

To check boot-to-boot variation, a separate run used two user-defined networks on the
same changed VM. One specified MTU 1500 and one used the new default. Seven pairs after
warm-up, alternating order, gave median upload 20.33 → 56.26 Gbit/s and download
70.39 → 98.97 Gbit/s. Different containers can land on different vCPUs, so this check
does not establish a download speedup.

Idle check with `bench/idle-memory.sh`, signed release binaries, three simultaneous pairs
of 60-second runs with distinct MAC files. Median daemon physical footprint went from
4272 to 4048 KiB. Median CPU time was 110 ms on both sides, with zero reported idle wakeups.
An earlier unpaired run during development ranged from 3968 to 6656 KiB. These are local
measurements, below the sample count for the formal regression gate.

### Reproduce the container variant

Use a disposable Hafen daemon and set `DOCKER_HOST` to its Docker socket. Load an arm64
Alpine image containing socat (here tagged `h142bench:local`) into that daemon. Use the
guest IP from the console's `network configured` line. The benchmark counts application
bytes, waits for the upload sink to close, and excludes the first pair from the medians.
The source serves zeros continuously, so run this only on a trusted network and remove
the container afterwards.

```sh
docker run -d --name netbench -p 127.0.0.1:15001:15001 -p 127.0.0.1:15002:15002 h142bench:local sh -c '
  socat -u -b 1048576 TCP-LISTEN:15001,reuseaddr,fork OPEN:/dev/null &
  exec socat -u -b 1048576 OPEN:/dev/zero TCP-LISTEN:15002,reuseaddr,fork'
python3 bench/container-net.py "$GUEST_IP" --samples 3 --seconds 2
docker rm -f netbench
```

## Published ports on localhost (#79)

`localhost:<port>` and the Mac's LAN addresses always go through `hafend`'s forwarder
(`crates/hafend/src/forward.rs`); the guest-IP numbers above bypass it and are no reference for
this path. An internal same-Mac comparison against another product (not published here, see
`sources.md`) found the forwarder path behind in the container → Mac direction.

**Where the time goes.** By default each connection is one task on `hafend`'s single-threaded
runtime (`copy_bidirectional`, 256 KiB per direction). Per direction one thread alternates
`read` (socket → buffer, one kernel copy) and `write` (buffer → socket, the second copy, plus
the loopback receive work on Linux): the two copies never overlap. Larger buffers do not change
that (below).

**Candidate: `hafend --forward-threads <n>`** (or `HAFEN_FORWARD_THREADS`; 0, the default, keeps
the inline copy). A pool of `n` threads (at least 2), each a single-threaded tokio runtime that
waits in the kernel without timers, started with the first published TCP port. Each socket of a
connection is registered on its own pool thread, round-robin; a direction's reader (thread of
its source socket) fills a 1 MiB chunk with what is there and hands it over a bounded channel to
the writer (thread of the destination socket), which returns the buffer. So reading the next
chunk overlaps writing the previous one.

- Backpressure: at most 2 chunks per direction; when both are with the writer the reader stops
  reading, and TCP flow control reaches the sender. The forwarder holds back at most 2 MiB per
  direction (inline: 256 KiB). Buffers are allocated on the first data in a direction and kept
  until the connection closes, so an actively used connection costs up to 4 MiB, an idle one none.
- Docker semantics as with `copy_bidirectional`: EOF on one side becomes a write shutdown on the
  other while the other direction continues; the first error (e.g. a reset) closes both
  sockets; stopping the container aborts its listener and every open connection, and the port
  can be bound again. Bind addresses, port allocation, routes and UDP are unchanged.
- The connect to the guest and the accept loop stay on the daemon's runtime.

Tests (`cargo test -p hafend forward::`, every copy mode each, including `--forward-offload`
below): echo and port release after stop,
8 parallel connections with 3 MiB of patterned data each way, half-close in both orders, reset
on either side, stop with open connections, an unreachable guest port, and a guest that does not
read (backpressure, then every byte arrives).

### Linux results (forwarder only)

These are **Linux** numbers for the forwarder alone, not the Mac path: AMD Ryzen 7 7700
(8 cores, 16 threads), 61 GiB, Debian, Linux 6.12, rustc 1.100.1, release profile, revision
`c320943` plus this change, measured 2026-12-16 on a server shared with other jobs (load average
2.3–6.6). Benchmark: the ignored test `forward::tests::forward_throughput`. A stand-in guest
(a sink that reads to EOF and a source that writes zeros, on `127.0.0.1`) is published once per
mode on a single-threaded runtime of its own thread, as in `hafend`. One client stream per
sample with a 1 MiB buffer for 2 s. Upload waits until the sink has closed. The two modes
alternate ABBA per round after a warm-up pair. "Inline" is the unchanged default path. CPU is
the forwarder threads' user + system time per GB moved (`/proc/self/task`). Medians in Gbit/s:

| Configuration | Rounds | Inline up / down | Threads up / down | Threads faster (paired rounds) | CPU s/GB inline → threads |
|---|---:|---:|---:|---:|---:|
| 1 stream, 2 threads, run A | 10 | 44.73 / 52.83 | **77.45 / 76.98** | 10/10 / 10/10 | 0.159 → 0.171 |
| 1 stream, 2 threads, run B | 10 | 46.14 / 51.68 | **75.07 / 74.36** | 10/10 / 10/10 | 0.159 → 0.173 |
| 1 stream, 2 threads, run C (load 6.6) | 10 | 42.37 / 44.59 | **64.80 / 67.23** | 10/10 / 10/10 | 0.178 → 0.190 |
| 1 stream, 4 threads | 10 | 44.15 / 52.04 | 74.07 / **55.53** (29–77) | 10/10 / **5/10** | 0.157 → 0.174 / 0.206 |
| 4 streams, 2 threads | 6 | 49.36 / 49.35 | **71.42 / 71.06** | not recorded | 0.162 → 0.193 |
| 4 streams, 4 threads | 6 | 47.82 / 48.75 | **107.17 / 108.27** | 6/6 / 6/6 | 0.165 → 0.28 |

Up = client → stand-in guest (the Mac → container direction), down = the reverse. In runs A and B
the slowest threads sample per direction was 1.03× and 1.26× the inline sample of the same
round, the median ratio 1.45–1.72×.

Chunk size, 1 stream, 2 threads, 6–8 rounds, threads medians up / down: 256 KiB 60.51 / 52.89
(CPU 0.21 s/GB), 512 KiB 68.25 / 69.04, 1 MiB 74.66 / 74.85 (0.18), 2 MiB 74.84 / 76.59 (0.17).
1 MiB is kept: 2 MiB adds memory for little. Two or three chunks of 1 MiB measured the same.
The inline path with 1 or 2 MiB buffers stayed at 43–50 / 49–50, so buffer size is not its limit.

Idle: 256 open connections without data, each mode first in its own process
(`FWD_ROUNDS=0`, `FWD_IDLE_FIRST`): RSS +5.1–5.4 MiB inline, +1.7–1.9 MiB with threads (pool
start included). The forwarder threads had **0** context switches in 5 s in both modes.

**Caveats.**

- **4 threads, one stream is bimodal on Linux.** Download samples were ≈ 75 or 29–46 Gbit/s,
  some below inline. The slow samples moved ≈ 70–130 KiB per chunk instead of ≈ 1 MiB, with an
  idle writer. The reader keeps up with the source, so every few segments cost a wakeup. It
  appeared only with more pool threads than one connection uses, i.e. with threads idle between
  samples; the cause in the scheduler is not established. Restricting the process to one thread
  per core did not change it, and neither did fixed thread pairs. With
  2 threads no sample was slower than inline. Scheduling on macOS differs; measure both counts there.
- More CPU per byte (≈ +8 % with 2 threads at one stream, more with parallel streams). This is
  spread over more cores, so throughput is higher.
- Up to 4 MiB per connection that carried data instead of 512 KiB, held from its first data
  until it closes; connections without data use less than inline.
- Linux loopback is not the Mac path: no VZ, no vmnet, and both ends run in the same process.
  The gain shows that the copy loop overlaps; it does not prove a Mac figure.

### Mac integration check, 2026-12-18

The combined release build of PRs #200–#205 ran on the baseline M5 Pro, macOS 27.3,
on battery. `bench/forward-ab.sh --image-tar FILE --threads 2 --boots 2 --samples 2 --seconds 1`
used four private VMs in ABBA order. Each boot had one warm-up pair and two measured
samples per direction. Each cell below is the median for that boot.

| Boot | Copy mode | Upload (Gbit/s) | Download (Gbit/s) |
|---|---|---:|---:|
| 1 | Inline | 53.81 | 60.31 |
| 2 | Two threads | 50.02 | 68.83 |
| 3 | Two threads | 55.03 | 59.44 |
| 4 | Inline | 48.40 | 59.78 |

The median of the two boot medians rose from 51.11 to 52.53 Gbit/s on upload and from
60.05 to 64.13 Gbit/s on download. The second threaded boot had the lowest download rate
of all four boots. CPU time during the samples, including warm-up, was 4.59–4.72 seconds
inline and 5.80–7.20 seconds with two threads.

### Candidate: `hafend --forward-offload <n>`

`--forward-threads` moves every connection to the pool, including short and interactive ones,
and starts its threads with the first published port. `--forward-offload <n>` (or
`HAFEN_FORWARD_OFFLOAD`; 0, the default, keeps the inline copy; not together with a non-zero
`--forward-threads`) targets the overlap to the transfers that need it:

- Every connection starts on the inline path: one task on the daemon's runtime, 256 KiB per
  direction, as the default. Requests, responses and interactive traffic stay there, without a
  thread handoff per message.
- A connection moves to a pool of `n` threads (as with `--forward-threads`) once its download
  (guest → client, the container → Mac direction) has read 4 MiB in consecutive reads of at least
  64 KiB each. Data was waiting at every read, so the single thread is what limits the transfer.
  A smaller read resets the count. Uploads never trigger the move, however large: the threads
  gave uploads no repeatable gain on the Mac (below). After a move, both directions of the
  connection run on the threads. The move
  happens between two system calls: bytes read but not yet written are written first by the
  destination's pool thread, then the source is read again. A direction that already reached EOF
  is not read again, and a write side that is already shut down is not shut down twice.
  Backpressure stays as in both other modes: at most 2 chunks per direction.
- The pool starts with the first moved connection and stops when the last moved connection
  has closed. Daemons whose ports carry no bulk transfer run no forwarding threads.
- Each move is logged at debug level (`moving a bulk connection to the forwarding threads`).

Also fixed for the pooled copy (both modes): tokio can report a socket readable right after
it is registered, without data. Before, every idle connection then allocated its buffer: 1 MiB
per direction with threads, 256 KiB with offload. Once the allocator reuses memory (after a bulk
transfer), calloc has to zero that memory, and it counts as resident. A one-byte `peek` now comes
before the first buffer of a direction.

Tests: every forwarder test above also runs with offload twice. With a threshold of 0, every
connection moves at its first read from the guest, with that read's data not yet written, so
echo, 8 parallel connections, half-close in both orders, resets and stop cross the handover. The
other run uses a threshold of 256 KiB. The tests assert how many connections moved: a guest that
does not read (backpressure on the upload) moves none, and a client that does not read
(backpressure on the download, every byte arrives afterwards) moves its connection. Also tested:

- a pure 32 MiB upload stays inline, and a pure 32 MiB download moves, at the default threshold
  and at 0;
- a download moves the connection while the upload is backed up, with bytes read from the client
  and not yet written to the guest. These arrive first and intact, both with the client sending
  on after the move and with its EOF before it (half-close). A variant of the code that drops
  them fails this test;
- the client's EOF passed on inline before the download moves; the guest's EOF before an upload,
  which then stays inline;
- at the default threshold, 200 small echo messages stay inline and a 64 MiB echo moves, and the
  threads stop after the last moved connection.

`hafend --forward-offload` and `--forward-threads` together are rejected.

**Linux results (forwarder only, not the Mac path).** Same machine and benchmark as above,
release profile, `69c3e7d` plus this change, 2026-12-18, load average 2.2–3.9 from other jobs.
1 stream, 2 s samples, 10 rounds ABBA after a warm-up pair, two configurations per process
(`FWD_CONFIGS`). Medians in Gbit/s, forwarder CPU and context switches per GB moved:

| Run | Configuration | Up | Down | CPU s/GB up / down | Wakeups/GB up / down |
|---|---|---:|---:|---:|---:|
| 1 | inline | 44.48 | 52.31 | 0.160 / 0.153 | 2996 / 10 |
| 1 | `offload2` | **75.95** | **75.55** | 0.171 / 0.173 | 7632 / 9049 |
| 2 | inline | 44.77 | 52.89 | 0.159 / 0.151 | 3043 / 11 |
| 2 | `threads2` | 75.93 | 76.68 | 0.171 / 0.171 | 8438 / 8395 |

The bench holds the offload pool open while it runs, because `/proc/self/task` drops the CPU
time of exited threads. Thread start-up per moved connection (two threads, tens of µs) is
therefore not in these numbers. Offload's lowest samples were 73.95 Gbit/s up and 64.14 Gbit/s
down. In a run with all three configurations in one process, four pool threads existed. Both
pooled modes then showed the known bimodal download (threads 32–77, offload 30–73 Gbit/s; see
the caveats above).

Idle check, 256 open connections without data, the configuration measured first in its process:
offload +172 KiB RSS (inline +5.4 MiB, threads +2.2 MiB including the pool), 0 forwarder
wakeups in 5 s in every mode. After one round of transfers (the case the `peek` fix is for):
offload +12 KiB, threads +1.4 MiB, inline +5.0 MiB. Before the fix, the same check gave
+60 MiB for offload.

Where the pooled copy spends its extra CPU, Linux: during an upload sample, the thread that
writes to the destination switched context about 34,000 times per second, the reading thread
about 150 times. The overhead is the writer waiting for space in the destination's send buffer,
not the reader waiting for data. A reader that batched partly filled chunks while the writer was
busy did not lower the wakeups or the CPU per GB in an A/B on Linux, so it was dropped.

**Mac results with the earlier symmetric trigger, 2026-12-18.** This version moved a connection
when either direction backed up; it is not the one kept. M5 Pro on battery, macOS 27.3, signed release daemon, VM with 2 vCPUs
and 1 GiB. `hafen bench` scenarios `tcp-upload`/`tcp-download` (1 GiB through
`127.0.0.1:<port>`, `methodology.md`), 30 measured iterations after 3 warm-ups per setup. The
Hafen setups were interleaved in one run with another setup that is not reported here. Then a
fresh boot ran the setups in reverse order. Medians in Gbit/s and `hafend` CPU time for the
series:

| Boot | Setup | Upload | Download | `hafend` CPU |
|---|---|---:|---:|---:|
| 1 | inline (default) | 53.33 | 59.51 | 7.8 s |
| 1 | `--forward-threads 2` | 50.57 | 63.96 | 8.93 s |
| 1 | `--forward-offload 2` | **63.91** | **63.80** | 10.2 s (+31 %) |
| 2 | inline (default) | 52.52 | 59.79 | 7.77 s |
| 2 | `--forward-threads 2` | 50.24 | 64.14 | not reported |
| 2 | `--forward-offload 2` | 50.19 | **63.57** | 8.99 s (+16 %) |

All 66 bulk transfers per offload series moved to the threads (debug log). Download gained 6–7 %
over inline on both boots: boot 1 at p = 3·10⁻¹¹, and the upload gain on boot 1 at p = 0.00045.
The upload gain did not repeat on boot 2. CPU per byte went up by 16–31 %. In the same session:

- 192 open idle sockets, close after shutdown, and 4 parallel full-duplex connections with
  backpressure passed, as did a SHA-256 check of uploaded data.
- A selected Moby v28.5.2 smoke run (64 cases: volumes, mounts, binds, published ports) gave the
  same status for every case on the default and on offload (27 passed, 14 failed, 23 skipped).

A later run (n = 30) of the symmetric trigger measured upload 43.90 Gbit/s against 54.00
inline, with download 63.45 against 59.35. That upload loss is why only the download triggers
the move now.

**Mac results with the download-only trigger, 2026-12-18** (this change). Same machine and VM.

- `hafen bench`, one mixed session, 30 measured iterations after 3 warm-ups per setup: 33 of the
  66 transfers per series moved, exactly the downloads. Download 59.02 Gbit/s inline, 63.27 with
  the download-only trigger (p = 3.0·10⁻¹¹ against inline) and 62.90 with the symmetric one.
  `hafend` CPU for the session: 9.06 s inline, 8.64 s download-only, 10.81 s symmetric. Upload
  was 63.30 inline, 51.82 download-only and 63.30 symmetric. Uploads do not move with the
  download-only trigger, so that gap points at where the VM's interrupt landed, checked next.
- Controlled, exploratory: the stand-in server confined to guest vCPU 1, 1 GiB per transfer from
  a minimal client on the Mac, 9 paired samples per setup, the guest's `eth0` interrupt put on
  vCPU 0 or vCPU 1 in turn (restored afterwards; no product setting). Medians, upload / download
  in Gbit/s:

  | Interrupt on | Inline | Download-only | Symmetric |
  |---|---:|---:|---:|
  | vCPU 0 | 63.22 / 60.28 | 63.51 / **66.32** | 62.80 / 65.56 |
  | vCPU 1 | 51.21 / 60.78 | 51.37 / **66.38** | 49.50 / 65.92 |

  At matched interrupt placement, upload is unchanged by the download-only trigger, and
  download gains about 9–10 %. The placement alone moves upload by about 12 Gbit/s in every
  setup, which explains the upload spread between boots above.
- `bench/forward-ab.sh --threads 2 --offload --boots 3 --samples 3 --seconds 1` (socat in the
  container, placement not fixed), median of 3 boots per variant: inline 52.02 / 60.07, download-only
  49.94 / 68.08 Gbit/s. `hafend` CPU per timed boot, warm-up included: 6230 ms inline, 7360 ms
  download-only (+18 %).

Risks that keep it opt-in: more CPU per downloaded byte when the transfer moves (the
`forward-ab.sh` boots), upload results that depend on interrupt placement and so need matched
runs to compare, and a pool of threads that runs while a moved download does. Short and
interactive connections and uploads take the default path unchanged.

**Socket buffers (not kept).** Fixed `SO_SNDBUF`/`SO_RCVBUF` on both sockets of a forwarded
connection, instead of the kernel's autotuning, were tried on the Mac with the inline copy
(256 KiB to 4 MiB), exploratory (n = 9 + 2, concurrent host load). No size beat autotuning in
both directions. 256 KiB to 1 MiB lost up to half the throughput, and 2–4 MiB came out equal
within noise. With `--forward-threads 2`, 1, 2 and 4 MiB did not improve download either. Linux
caps unprivileged sizes at `net.core.rmem_max`/`wmem_max` (208 KiB by default), so it gives no
reference for this.

**Next lead.** On Linux, the pooled writer's wait for send-buffer space is where the extra CPU
goes. On macOS, a socket counts as writable once 2 KiB of its send buffer are free (the default
`SO_SNDLOWAT`), so the writer can wake for small amounts of space; whether that dominates there
is not measured. A larger send low-water mark or `TCP_NOTSENT_LOWAT` on the destination socket
could cut these wakeups. Neither `socket2` nor `rustix`
exposes `SO_SNDLOWAT`, and the project allows no unsafe code here, so this needs a dependency
decision first.

### Offload tunables and the blocking engine (experimental)

For Mac A/B runs, `hafend --forward-offload <n>` reads five more variables from its environment.
Each is checked against its bounds at start (an invalid value stops the daemon with a message).
They have no effect without offload, so `bench/forward-ab.sh --offload` passes them to the
candidate only. Unset, everything stays as above.

| Variable | Values (default) | What it changes |
|---|---|---|
| `HAFEN_FORWARD_ENGINE` | `pool` (default), `blocking` | how a moved connection is copied, below |
| `HAFEN_FORWARD_CHUNK_KIB` | 64–8192 (1024) | buffer size per chunk of a moved connection, both directions |
| `HAFEN_FORWARD_UP_CHUNK_KIB` | 64–8192 (as `CHUNK_KIB`) | the same for the upload (client → guest) only |
| `HAFEN_FORWARD_CHUNKS` | 2–4 (2) | chunks per direction: what is held back is at most size × count |
| `HAFEN_FORWARD_OFFLOAD_AFTER_KIB` | 0–1048576 (4096) | backed-up download that moves a connection |

**The blocking engine** (`crates/hafend/src/forward/bulk.rs`): a moved connection gets four
threads of its own, a reader and a writer per direction, with blocking sockets. The copies still
overlap as on the pool. The difference is where a thread waits: a blocking `write` that does not
fit the send buffer waits for space in the kernel and goes on there, and a blocking `read` sleeps
until data is there. The pool returns to user space and the event queue (`epoll`/`kqueue`) for
every wakeup. On macOS a socket counts as writable once 2 KiB of its send buffer are free
(`SO_SNDLOWAT`), so the pool's writer may wake for small amounts. That is the Mac cost this engine
targets; it is not measured yet.

- The same semantics as the pool, and the same tests: every forwarder test runs with this engine
  at the thresholds 0 and 256 KiB (half-close in both orders, resets, stop with open connections,
  backpressure each way, the handover of bytes read but not yet written).
- EOF becomes a write shutdown of the other socket while the other direction continues. The
  first error, or the connection's end or abort (the container stops), shuts both sockets down,
  which wakes every blocked thread, and the threads exit.
- Bounds: at most 64 connections at once on blocking threads (256 threads with 128 KiB stacks).
  Further bulk connections move to the pool. A direction allocates its first chunk only after a
  1-byte `peek` returns, so an idle direction holds no buffer.

**Memory bounds (HFTCP02).** Chunks up to 8 MiB raise no bound:

- Per connection, `count × (download chunk + upload chunk)` may be at most 32 MiB, what 4 chunks
  of 4 MiB per direction allowed before. A chunk smaller than the inline copy's 256 KiB buffer
  counts as 256 KiB, because that buffer is handed over. 8 MiB chunks need a count of 2, or a
  smaller upload chunk: `HAFEN_FORWARD_CHUNK_KIB=8192 HAFEN_FORWARD_UP_CHUNK_KIB=256` allows a
  count of up to 3. Larger combinations stop the daemon at start.
- All moved connections of the daemon together, both engines, may reserve at most 256 MiB: 64
  connections at the default chunks, 16 at 4 MiB × 2, 15 at 8 MiB down and 256 KiB up × 2. A
  connection reserves its maximum before it moves. One that finds no room stays on the inline
  copy, correct and bounded, and asks again after its next backlog of `…_OFFLOAD_AFTER_KIB`.
  `--forward-threads` is not affected.
- A handed-over inline buffer is freed before its replacement is allocated, so a direction never
  holds more than `count` buffers.

**Lifecycle (HFTCP02).** In HFTCP01, the blocking engine's place among the 64 was given back when
the connection's task ended or was aborted. Its threads could still be running then, with their
buffers, until they noticed the shutdown, so churn could exceed the bound for a moment. A panic
in a copy thread neither closed the sockets nor reported, so its partner could see a closed
channel, end quietly and leave one direction dead while the other ran on. Now:

- The reservation (the bytes and the place) belongs to the connection's shared state, which every
  copy thread holds. It is given back when the last thread has ended. With the pool, both of the
  connection's tasks hold it until the runtime drops them, also after an abort.
- Every copy thread ends through a guard that also runs while unwinding from a panic. On an
  error or a panic it shuts both sockets down, waking the threads blocked on them, and reports.
  The connection then ends with an error. A thread that ends because its partner in the same
  direction is gone also reports an error instead of success.
- Tests: an aborted connection whose download writer is blocked gives its reservation back only
  after all four threads have ended (`an_aborted_copy_keeps_its_lease_until_its_threads_end`). A
  panicking thread wakes a sibling blocked in `read` and the client sees EOF
  (`a_panicking_copy_thread_closes_the_connection`). That test fails, by timing out, when the
  guard does not close the sockets on a panic. A used-up budget keeps a 16 MiB echo inline and
  intact for both engines, and frees room for the next connection to move
  (`offload_waits_inline_while_the_budget_is_used_up`). Every behavior test also runs both
  engines with 8 MiB download chunks and 64 KiB upload chunks.

**Linux results (forwarder only, not the Mac path).** AMD Ryzen 7 PRO 8700GE (8 cores, 16
threads), Linux 6.12, release profile, `69c3e7d` plus the offload candidate plus this change,
2026-12-20, load average 1.7–5.6 from other jobs. One process, `FWD_CONFIGS=inline,offload2,
offload2-blocking`, 1 stream, 2 s samples, 10 rounds ABBA after a warm-up. The CPU and wakeups
of copy threads that exit are counted as they exit. Medians:

| Configuration | Up (Gbit/s) | Down (Gbit/s) | CPU s/GB down | Wakeups/GB down |
|---|---:|---:|---:|---:|
| inline | 37.97 | 39.19 | 0.204 | 11 |
| `offload2` (pool) | 37.92 | **60.03** | 0.222 | 9734 |
| `offload2`, `HAFEN_FORWARD_ENGINE=blocking` | 37.87 | 56.40 | **0.210** | **1104** |

Upload stays inline in both offload variants. On download, the blocking engine had 89 % fewer
forwarder wakeups and 5 % less CPU per GB. Its median was 6 % slower, faster than the pool in 4
of 10 paired rounds. Both offload variants had slow outliers of 35 Gbit/s, from host load. So on
Linux the engine is no throughput gain, and only the Mac can show whether fewer wakeups pay off
there.

Where the time goes on Linux, from per-thread CPU over 4 s of a pooled download: the pool thread
that reads the guest's socket ran at 100 % with few context switches. The stand-in source ran at
100 % too, and the writer at 69 % with 74,000 context switches per second. So the single copy out
of the source socket bounds a stream, and Linux loopback also bills the receive processing of
both ends to these threads. A per-direction proxy cannot split that copy.

Chunk sweeps on Linux, pool engine, 4 rounds each (medians down, Gbit/s): 128 KiB × 16: 41.7;
256 KiB × 8: 47.2; 512 KiB × 4: 53.2; 1 MiB × 2: 59.8; 1 MiB × 3: 58.0; 2 MiB × 2: 58.2;
4 MiB × 2: 51.9. A blocking prototype with a single thread per direction (read, then write,
no overlap) reached 45.2 against 39.5 inline. The overlap matters more than the system calls.

**Mac feedback on HFTCP01 (parent's runs, M5 Pro, 2 vCPUs, 1 GiB, published ports; not
reproduced here).** Blocking at 1 MiB × 2 matched the pool at about 63–64 Gbit/s download, with less
CPU. Blocking at 4096 KiB × 2 reached 65–69 Gbit/s with 12–18 % less daemon CPU than the pool;
3072 KiB was not as good. The threshold (128 vs 4096 KiB) changed little.

**Linux, HFTCP02** (same machine, release, load average 3–7 from other jobs; one process, 10
rounds ABBA, 1 stream, 2 s samples). Medians, download:

| Configuration | Down (Gbit/s) | CPU s/GB | Wakeups/GB |
|---|---:|---:|---:|
| `offload2` (pool, 1 MiB × 2) | 59.33 | 0.223 | 8609 |
| `offload2-blocking` (1 MiB × 2) | 58.88 | 0.203 | 973 |
| `offload2-blocking+chunk=4096+count=2` | 47.09 | 0.175 | 685 |
| `offload2-blocking+chunk=8192+up=256+count=2` | 47.25 | 0.175 | 709 |

On Linux loopback, chunks of 4 and 8 MiB cost about 20 % throughput and save about 22 % CPU per GB
against the pool. The throughput trend is the opposite of the Mac's, so the defaults stay at
1 MiB × 2 and the Mac decides. The 1 MiB engines are within 1 % of each other. Uploads stay
inline in every offload configuration (about 38 Gbit/s).

Still not possible without a decision: `SO_SNDLOWAT`/`TCP_NOTSENT_LOWAT` on the client socket.
`socket2` and `rustix` do not expose them, and `hafend` may not use `unsafe` (see "Next lead").

**Status.** Threading and offload (download-only trigger) stay opt-in. To switch the default, Mac
results must show, for the configured mode and thread count, every boot median ahead of the
inline boots in both directions, at least 40 Gbit/s, no idle CPU or wakeups, a footprint within the SLO,
and a passing conformance suite.

### Inline copy without idle buffers (HFTCP03)

**What changed.** The default copy (`TcpCopy::Inline`) no longer uses tokio's
`copy_bidirectional`, which allocates 256 KiB per direction when a connection opens. It now uses
the same per-direction `Pump` as the inline phase of `--forward-offload`, with three changes that
apply to both modes:

- A direction without a buffer reads into 16 KiB on the stack (`SMALL_READ`, uninitialized, no
  memset). A message that small that the destination takes at once is passed on without a heap
  buffer. A read that fills the 16 KiB, or a destination that does not take everything, gives
  the direction its 256 KiB buffer, kept until the connection closes, as before. This replaces
  the 1-byte `peek` that came before the first buffer.
- Reads and writes go through `poll_read`/`poll_write`, as in `copy_bidirectional`: a short read
  or write marks the socket not ready without a further `EWOULDBLOCK` system call.
- While the destination is full, the free end of the buffer is topped up from the source (as
  `copy_bidirectional` does), so the next write is larger.

Semantics are unchanged: EOF becomes a write shutdown while the other direction continues, and
the first error closes both sockets. Every forwarder test runs on the new path, and the new
`the_inline_copy_takes_buffers_for_bulk_data_only` test covers the buffer rule. That test checks
`Pump` directly. It would not fail if `proxy_tcp` went back to `copy_bidirectional`; the memory
rows below show the difference.

**Result: less memory, no throughput gain.** Linux, forwarder only (not the Mac path).
AMD Ryzen 7 PRO 8700GE (8 cores, 16 threads), 61 GiB, Debian, Linux 6.12, rustc 1.100.1, release
profile. Base `38cc110` against `38cc110` plus this change. Run on 2026-12-21, load average
0.4–3.3 from other jobs. Each variant ran in its own process, with processes alternating ABBA. 1 stream
per sample, 2 s samples, 1 MiB client buffer. Medians in Gbit/s, IQR in brackets, Mann-Whitney U
p-values:

| Comparison | n per side | Up (Mac→ctr) | Down (ctr→Mac) | CPU s/GB down |
|---|---:|---|---|---:|
| Same binary, `copy_bidirectional` vs. new copy | 32 | 37.88 → 37.88 (+0.03 %, p = 0.96) | 39.31 → 39.24 (−0.19 %, p = 0.24) | 0.204 → 0.204 |
| Base build vs. candidate build | 32 | 37.84 → 37.87 (+0.08 %, p = 0.86) | 39.49 [39.38–39.67] → 39.19 [38.96–39.38] (−0.77 %, p = 4·10⁻⁵) | 0.203 → 0.204 |
| Layout control: base build vs. candidate build, both on `copy_bidirectional` | 32 | 37.89 → 37.89 (p = 0.67) | 39.49 → 39.28 (−0.53 %, p = 0.007) | – |
| 4 parallel streams, base vs. candidate build | 12 | 37.59 → 37.75 (+0.41 %, p = 0.36) | 37.61 → 37.76 (+0.40 %, p = 0.033) | 0.212 → 0.212 |
| `--forward-offload 2` (inline phase changed), base vs. candidate build | 16 | 37.98 → 37.80 (−0.47 %, p = 0.45) | 59.33 → 59.64 (+0.54 %, p = 0.68) | 0.223 → 0.222 |

The candidate build is 0.77 % slower on download than the base build. The same
`copy_bidirectional` code differs by 0.53 % between the two builds (code layout). In one binary,
the two copy loops are within 0.2 % (not significant). This is below the gate's 5 % threshold. By
chapter 12 it is a warning to review, not a gain. Four parallel streams (+0.4 %) and offload's
download (+0.5 %) stay within the same noise: **no throughput gain is claimed.** The offload
rows also show that the inline phase still hands over correctly: the download moved and reached
its usual 59–60 Gbit/s, with idle RSS unchanged (+200 KiB per 256 connections).

Memory and latency, same machine, base vs. candidate build:

| Check | n per side | Base | Candidate |
|---|---:|---:|---:|
| 256 open connections without data, after a round of transfers: RSS growth | 8 | +5212 KiB | **+108 KiB** |
| 256 kept-alive connections after one 64-byte round trip each: RSS growth (the stand-in guest's 256 echo threads included in both) | 8 | +9252 KiB | **+3962 KiB** |
| Forwarder wakeups in 5 s with these connections idle | 8 | 0 | 0 |
| Short connection (connect, 64 B there and back, close), p50 / p99 µs | 16 | 50.0 / 94.0 | 50.0 / 92.5 |
| 64-byte round trip on one connection, p50 / p99 µs | 16 | 99.0 / 225.3 | 99.0 / 214.6 |

(`forward_latency`, 8 alternating process pairs × 2 rounds; 2000 short connections and 20,000
round trips per round.) On this machine, p50 latency falls on fixed steps of about 50 µs, so only
p99 can show small differences, and its ranges overlap (base 93.1–99.7, candidate 91.1–98.4 µs).
Latency is unchanged, not improved. The memory saving is about 20 KiB per connection with
glibc. On macOS, freed 256 KiB blocks can be reused and must then be zeroed by `calloc`, so
the saving there may be larger, up to 512 KiB per connection. That is not measured yet (Mac
acceptance, step 5).

**Discarded variants** (same setup):

- `peek` before the first buffer (the offload pump as it was): throughput equal, p99 of short
  connections +2.5 % (two extra system calls per connection).
- A stack buffer zeroed on every pass of the loop, even with a heap buffer present: −1.0 %
  download and +1 % CPU/GB. Fixed by touching the stack buffer only without a heap buffer, uninitialized.
- `try_read`/`try_write` instead of `poll_read`/`poll_write` (an extra `EWOULDBLOCK` call after
  each short read or write): no difference measurable on Linux. Kept the tokio behavior.
- `SO_RCVLOWAT` against small reads in the pooled reader: rejected without measurement. A message
  smaller than the low-water mark is not reported readable and would stall without a timer.
- Modeling the guest's receive path (below) with veth and network namespaces on Linux: the veth
  receive runs on the sender's CPU, unlike the guest's fixed virtio interrupt, so it is no evidence.

**Upload (Mac → container): where the time goes, and a pilot instead of code.** The forwarder
does not limit the upload. With the guest interrupt fixed, `--forward-threads`/symmetric offload
did not raise it ("Mac results with the download-only trigger" above). The upload instead
depends on whether the receiving process shares a vCPU with the virtio-net receive softirq
(63.43 vs. 47.71 Gbit/s with the receiver bound to vCPU 1). With 2 vCPUs, an unbound receiver
can easily land there. TCP wakes the reader from softirq with a sync hint, and softirq time does
not count as a runnable task, so the scheduler sees the interrupt vCPU as free. Hypothesis:
**threaded NAPI** (`/sys/class/net/eth0/threaded = 1`) moves the uplink's receive processing into
a kernel thread. The scheduler sees that thread and can place it and the receiver on different vCPUs.
This needs no CPU or IRQ pinning, no timer and no polling. Risks: one more thread wakeup per
receive batch (latency), and the TX completion NAPI becomes threaded too (download). Whether it
helps cannot be measured without the Mac's VZ guest. It is therefore **not the default**, only an
explicit switch for the A/B below.

### Threaded NAPI switch for the upload A/B (experimental, off by default)

**Why the first pilot was not usable as is.** `forward-ab.sh --napi-threaded` used to write `1` to
`/sys/class/net/eth*/threaded` from a privileged container on the guest's host network, after the
container was up. Checked against the code and a real kernel:

- *Network namespace and uplink detection.* With `--network host` the container's `/sys/class/net`
  is the guest's root namespace, so the write reached the right device. But `eth*` is a guess (a
  second NIC would be switched too, a renamed uplink not at all), and nothing checked which
  device carries the default route.
- *Permissions.* It needed a privileged container (a writable `/sys`) for a benchmark setting.
- *Kernel support.* The guest kernel is 6.18 (`guest/kernel/linux.env`): `threaded` exists for
  every interface, writing it fails for a driver without NAPI instances, and newer kernels also
  accept `2` (busy-polling threads, which spin a vCPU). The pilot checked only that it read back
  `1` once, on the candidate side; base boots were never checked, and neither was the value after
  the samples.
- *NET_RX per CPU is no proof of the switch.* With threaded NAPI the uplink's poll no longer raises
  NET_RX, but the bridge and veth hop to the container still do (`netif_rx` backlog, on the CPU of
  the NAPI thread). The counter moves, it does not drop to zero, and it does not show what the
  receive work cost.

**What exists now.** `hafend --experimental-threaded-napi` (`HAFEN_EXPERIMENTAL_THREADED_NAPI=1`)
boots the guest with `hafen.uplink_napi=threaded`. `hafen-init` (`guest/hafen-init/src/napi.rs`)
then writes `1` to the uplink's `threaded` file once, right after bringing up the interface it
configures by DHCP, before the first packet of the lease. It changes only `0` to `1`, reads the
value back, writes `0` again if it did not stick, and logs `threaded NAPI on uplink <dev>` with
the NAPI threads' PIDs and the online CPUs to the console log, or a warning with the reason. No
privileged container, no timer, nothing after boot; without the option nothing is written.

`bench/forward-ab.sh --threads 0 --napi-threaded` starts candidate daemons with the variable at
1 and base daemons with it at 0, on the same build. On every boot, before and after the samples,
an unprivileged container on the guest's host network reads the default route's device, its
`threaded` value, NET_RX per vCPU and `/proc/stat` per vCPU. The run stops (`switch check failed`)
unless candidate boots read `1` with hafen-init's log line for that device and base boots read `0`
without it. Per boot it adds the slowest upload sample, the samples below `--floor` (40 Gbit/s),
and per vCPU the NET_RX count, busy % and softirq % between the two probes. The summary per
side adds the slowest sample, the count below the floor and the guest's CPU, and prints a verdict
(`bench/forward-ab-report.py`: REJECT if upload or download median loses more than 5 % or more
samples fall below the floor; PROMISING only if, in addition, the candidate is ahead on upload in
every ABBA round and gains at least 5 % or has fewer samples below the floor; INCONCLUSIVE with
fewer than 3 boots per side).

**Checked on Linux (no VZ, no virtio-net, not a throughput result).** No KVM was available on the
development server, so no virtio-net guest was booted. Instead:

- `guest/hafen-init/tests/napi.rs` runs the switch against the host kernel (Linux 6.12) in a user,
  network and mount namespace. A veth pair with GRO stands in for the uplink: a dummy device and
  veth without GRO refuse the write and stay at `0`; with GRO the switch reads back `1`, starts a
  `napi/<dev>-<id>` kernel thread, and that thread's CPU time grows while 1 GiB crosses the pair
  (18 clock ticks in three runs). The sender sits in its own network namespace with TSO off, so
  the data goes through the receiver's NAPI and not through loopback.
- `bench/forward-ab-check.sh` runs `forward-ab.sh` itself with a fake daemon, Docker CLI and
  `footprint` and Python servers in place of the container: a working switch, a candidate that
  ignores it, a base boot with it on, and a switch reset during the samples. The last three must
  stop the run with `switch check failed`, and every case must leave no process and no scratch
  directory behind. The probe script itself also ran under BusyBox (`awk`, `grep`, `sh`) against
  the real `/proc` and `/sys` of the server.

### Mac acceptance (to do)

1. The forwarder alone on the Mac's loopback, both thread counts:

   ```sh
   for t in 2 4; do
     FWD_THREADS=$t FWD_ROUNDS=10 cargo test --release -p hafend -- --ignored --nocapture forward_throughput
   done
   FWD_STREAMS=4 FWD_THREADS=4 cargo test --release -p hafend -- --ignored --nocapture forward_throughput
   FWD_CONFIGS=inline,offload2 FWD_ROUNDS=10 cargo test --release -p hafend -- --ignored --nocapture forward_throughput
   FWD_CONFIGS=inline,offload2,offload2-blocking FWD_ROUNDS=10 cargo test --release -p hafend -- --ignored --nocapture forward_throughput
   ```

   `offload<N>-blocking` and `offload<N>-pool` pick the engine; the other `HAFEN_FORWARD_*`
   tunables apply to every `offload` configuration of the run, unless a configuration sets its
   own: `offload2-blocking+chunk=8192+up=256+count=2` (`chunk`, `up`, `after` in KiB).

   CPU and idle wakeups print `n/a` there. Watch the test process with `top -pid <pid> -stats cpu,idlew`.
2. Run the full path with alternating disposable daemons. Use one stream each way, 1 MiB buffers,
   and 2 s samples. Inline is A and the thread pool is B. The script records `hafend` CPU time and
   `phys_footprint` per boot. The script uses private sockets, state and a scratch data disk.
   Build the kernel and rootfs first (including the empty data template), or set
   `HAFEN_KERNEL`, `HAFEN_ROOTFS` and `HAFEN_DATA_TEMPLATE` to equivalent files.

   ```sh
   cargo xtask sign --release
   docker save h142bench:local -o /tmp/h142bench.tar   # from a daemon that has the image
   caffeinate -dims bench/forward-ab.sh --image-tar /tmp/h142bench.tar --threads 2 --boots 3 --samples 5
   caffeinate -dims bench/forward-ab.sh --image-tar /tmp/h142bench.tar --threads 4 --boots 3 --samples 5
   caffeinate -dims bench/forward-ab.sh --image-tar /tmp/h142bench.tar --offload --threads 2 --boots 3 --samples 5
   HAFEN_FORWARD_ENGINE=blocking caffeinate -dims bench/forward-ab.sh --image-tar /tmp/h142bench.tar --offload --threads 2 --boots 3 --samples 5
   ```

   The engine comparison (`bench/engine-compare.sh`) passes the environment on to its `hafend`,
   so `HAFEN_FORWARD_OFFLOAD=2 bench/engine-compare.sh …` measures offload with `hafen bench`.

3. Check the idle cost of a started pool. `bench/idle-memory.sh` publishes no port, so the pool
   never starts there. By hand: a disposable daemon with `HAFEN_FORWARD_THREADS=2`, a container
   with `-p 127.0.0.1:8080:80`, then 60 s of `top -pid <hafend> -stats cpu,idlew` and
   `footprint <hafend>`. Compare this with the same steps at `HAFEN_FORWARD_THREADS=0`. With
   `HAFEN_FORWARD_OFFLOAD=2` no forwarding thread exists while no bulk transfer runs: check
   that the `hafend-fwd-*` threads are gone after one (`sample <hafend>`).
4. Run the conformance suites as for any default change (PLAN.md, chapter 9) with
   `HAFEN_FORWARD_THREADS` or `HAFEN_FORWARD_OFFLOAD` set.
5. HFTCP03, default copy (a build of `main` as base against this build, both inline):

   ```sh
   caffeinate -dims bench/forward-ab.sh --image-tar /tmp/h142bench.tar --threads 0 \
     --base-hafend /path/to/main/target/release/hafend --boots 3 --samples 5
   FWD_ROUNDS=6 cargo test --release -p hafend -- --ignored --nocapture forward_latency   # each build
   ```

   Pass if every candidate boot median is within the gate (no significant loss above 5 %).
   Report the `phys_footprint` column, and `footprint <hafend>` with 256 kept-alive connections
   (step 3, by hand), per build.
6. Threaded NAPI switch for the upload (same build on both sides, default resources: 2 vCPUs,
   1 GiB). The rootfs must contain this tree's `hafen-init`:

   ```sh
   cargo xtask kernel && cargo xtask rootfs && cargo xtask sign --release
   bench/forward-ab-check.sh                      # the script itself, no VM (about a minute)
   caffeinate -dims bench/forward-ab.sh --image-tar /tmp/h142bench.tar --threads 0 \
     --napi-threaded --boots 5 --samples 5 | tee /tmp/napi-ab.tsv
   ```

   The run stops on its own if the switch did not take effect on a candidate boot or is on in a
   base boot. Read the last lines: the verdict, both sides' medians, the slowest upload sample and
   the samples below 40 Gbit/s. Per boot, `guest_busy_pct` and `guest_softirq_pct` show the cost:
   on candidate boots the softirq share of the interrupt vCPU should fall and the busy total
   should not rise by more than the gain. Only after PROMISING: repeat with `--boots 5` once more
   on another day, run `hafen bench` 3 boots × 30 with `HAFEN_EXPERIMENTAL_THREADED_NAPI=1`,
   check idle CPU and wakeups (`top -pid <hafend> -stats cpu,idlew` against a VM without the
   switch), and only then propose a default in a separate change. REJECT or NO EFFECT: leave the
   switch off and record the result here.

## What the final path adds (#18)

The SLO is measured from a client on the Mac to a server in a container. Compared with this
benchmark that adds:

1. **Host side (hop 1).** Reaching the container from `localhost:<port>` without a user-space
   proxy means redirecting on the host (e.g. a `pf` rule installed by the privileged helper) or
   routing to the guest/container IP. A `pf` redirect adds per-packet work in the host kernel;
   not measured yet. Connecting to the guest IP, as here, is the "directly routable" case.
   Update (#20): the route helper prototype routes container networks via the guest; the reply
   direction (guest → Mac with a container source address) was verified to pass VZ's NAT
   without the entitlement, the forward direction needs a root route and is still to be
   validated and measured on a device (`crates/hafen-helper/README.md`). `localhost` stays on the
   forwarder; the README explains why a `pf` redirect is not used.
2. **vmnet mode (hop 2).** With the entitlement (#19), the device uses a vmnet attachment in
   bridged or host mode instead of VZ's NAT. Both go through vmnet and VZ's virtio-net; we expect
   the same order of magnitude, but this has to be measured once the entitlement is granted.
3. **Container networking (hop 4).** DNAT to a container address routes the packet over the
   guest's bridge and a veth pair into the container's network namespace. The container variant
   above includes this path. The initramfs benchmark still ends in the guest namespace.
4. **A real server** (e.g. nginx, a Node service) does more per byte than `hafen-netbench`, which
   only reads or writes a buffer.

## Optimization leads

Further changes need separate before/after measurements.

| # | Lead | Where | Expected effect / notes |
|---|---|---|---|
| 1 | Spread guest receive processing: RPS/RFS on `eth0`, or IRQ affinity, so the receiving thread does not share a vCPU with virtio-net's softirq | guest (`hafen-init` or sysctl at boot) | turns the 55-mode into the 89-mode for single streams; costs a second vCPU per stream |
| 2 | More vCPUs by default (4) | `VmConfig` / `hafend` | 4 vCPUs: ≈ 90 Gbit/s single-stream upload in 3 of 3 VMs; check idle cost (0 % CPU goal) and cold start first |
| 3 | Check the guest's virtio-net offloads (TSO/GSO/GRO, checksum) and MTU | guest, VZ | VZ's NAT runs at MTU 1500; larger frames would cut per-packet cost. In the bindings we use (`objc2-virtualization` 0.3.2) only `VZFileHandleNetworkDeviceAttachment` has an MTU setting, not the NAT or vmnet attachments |
| 4 | Socket buffer sizes / congestion control (BBR vs CUBIC) in the guest | guest sysctl | single-stream upload; probably small |
| 5 | Keep published ports off vsock | design | vsock is 10–25× slower (above); already the plan (no user-space proxy) |
| 6 | Add hops 1 and 4 to this benchmark | this benchmark | container variant covers hop 4; `pf` redirect (#18) still missing |
| 7 | Avoid IPv4 fragmentation on published uploads | bridge and veth MTU, container default route | implemented in #142, measured above |

## Reproduce

```sh
cargo xtask kernel                         # or --kernel <Image> below
caffeinate -dims cargo xtask bench-net -o bench/results/net.json      # all 12 scenarios, 30 × 1 GiB
cargo xtask bench-net -p dnat --streams 1 -n 10 --cpus 1              # the 55-mode
cargo xtask bench-net -p dnat --streams 1 -n 10 --cpus 4              # the 89-mode
cargo xtask bench-net -p dnat -d h2g --mib 4096 -n 100                # larger samples
cargo xtask bench-net --console /tmp/console.log                      # guest log (DHCP, hafen-init)
hafen bench compare --base a.json --head b.json                       # gate, as for bench-vm
```

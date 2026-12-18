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

Tests (`cargo test -p hafend forward::`, both modes each): echo and port release after stop,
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

**Status.** Threading stays opt-in. To switch the default, Mac
results must show, for the configured thread count, every boot median ahead of the inline boots
in both directions, at least 40 Gbit/s, no idle CPU or wakeups, a footprint within the SLO,
and a passing conformance suite.

### Mac acceptance (to do)

1. The forwarder alone on the Mac's loopback, both thread counts:

   ```sh
   for t in 2 4; do
     FWD_THREADS=$t FWD_ROUNDS=10 cargo test --release -p hafend -- --ignored --nocapture forward_throughput
   done
   FWD_STREAMS=4 FWD_THREADS=4 cargo test --release -p hafend -- --ignored --nocapture forward_throughput
   ```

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
   ```

3. Check the idle cost of a started pool. `bench/idle-memory.sh` publishes no port, so the pool
   never starts there. By hand: a disposable daemon with `HAFEN_FORWARD_THREADS=2`, a container
   with `-p 127.0.0.1:8080:80`, then 60 s of `top -pid <hafend> -stats cpu,idlew` and
   `footprint <hafend>`. Compare this with the same steps at `HAFEN_FORWARD_THREADS=0`.
4. Run the conformance suites as for any default change (PLAN.md, chapter 9) with
   `HAFEN_FORWARD_THREADS` set.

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

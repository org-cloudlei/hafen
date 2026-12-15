# Network throughput: results and analysis

Results of `cargo xtask bench-net` (#22). What is measured and how: `methodology.md`, section
"Network throughput". SLO (PLAN.md, chapter 4): published-port throughput **≥ 40 Gbit/s**
(stretch ≥ 60 Gbit/s), with forwarding **without a user-space proxy** (chapters 5.2 and 9).

## What exists of the published-port path today

The v1.0 path (PLAN.md, chapter 9) and which parts this benchmark covers:

| Hop | v1.0 design | Today | Measured |
|---|---|---|---|
| 1. Client on the Mac → port | `localhost:<port>` or the guest/container IP, no user-space proxy; route helper (#18) | does not exist: the vmnet entitlement is pending (#19) | no: the benchmark connects to the guest's IP |
| 2. Host ↔ guest link | vmnet (bridged/host mode, #18) | `Network::Nat`: virtio-net behind `VZNATNetworkDeviceAttachment` (vmnet shared mode), new in this change | **yes** |
| 3. Guest kernel: DNAT | nftables DNAT, `hafen-init` (#21) | exists (`AddPortMappings`) | **yes** (`tcp-dnat` vs `tcp-direct`) |
| 4. Guest bridge + veth → container network namespace | Docker's bridge network | does not exist (no containers yet, #44) | no |
| 5. Server | the container's process | `hafen-netbench` (test-only) on the guest's own address | stand-in |

So the numbers below are an **upper bound for hops 2 + 3**. Hops 1 and 4 add work (see "Gap to
the SLO").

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

Caveats: a developer laptop, not a reference runner (`hardware.md` is still TODO), with other
sessions open. Earlier runs the same day overlapped with `mediaanalysisd` using 2–3 cores; they
are only used where noted.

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

## Gap to the SLO: what the final path adds (#18)

The SLO is measured from a client on the Mac to a server in a container. Compared with this
benchmark that adds:

1. **Host side (hop 1).** Reaching the container from `localhost:<port>` without a user-space
   proxy means redirecting on the host (e.g. a `pf` rule installed by the privileged helper) or
   routing to the guest/container IP. A `pf` redirect adds per-packet work in the host kernel;
   not measured yet. Connecting to the guest IP, as here, is the "directly routable" case.
2. **vmnet mode (hop 2).** With the entitlement (#19), the device uses a vmnet attachment in
   bridged or host mode instead of VZ's NAT. Both go through vmnet and VZ's virtio-net; we expect
   the same order of magnitude, but this has to be measured once the entitlement is granted.
3. **Container networking (hop 4).** DNAT to a container address routes the packet over the
   guest's bridge and a veth pair into the container's network namespace: two more devices per
   packet in the guest and a namespace crossing. On the 2-vCPU upload path, which is already
   bound by one vCPU, this lowers the single-stream number; how much must be measured once
   containers exist (#44). Add a `tcp-container` path to this benchmark then.
4. **A real server** (e.g. nginx, a Node service) does more per byte than `hafen-netbench`, which
   only reads or writes a buffer.

With today's margins (download ≥ 140, upload ≥ 50 in the worst mode) the SLO looks reachable;
the single-stream upload in the 55-mode is the number to watch once hops 1 and 4 exist.

## Optimization leads

None of these is applied (AGENTS.md: each needs its own change with this benchmark before and
after).

| # | Lead | Where | Expected effect / notes |
|---|---|---|---|
| 1 | Spread guest receive processing: RPS/RFS on `eth0`, or IRQ affinity, so the receiving thread does not share a vCPU with virtio-net's softirq | guest (`hafen-init` or sysctl at boot) | turns the 55-mode into the 89-mode for single streams; costs a second vCPU per stream |
| 2 | More vCPUs by default (4) | `VmConfig` / `hafend` | 4 vCPUs: ≈ 90 Gbit/s single-stream upload in 3 of 3 VMs; check idle cost (0 % CPU goal) and cold start first |
| 3 | Check the guest's virtio-net offloads (TSO/GSO/GRO, checksum) and MTU | guest, VZ | VZ's NAT runs at MTU 1500; larger frames would cut per-packet cost. In the bindings we use (`objc2-virtualization` 0.3.2) only `VZFileHandleNetworkDeviceAttachment` has an MTU setting, not the NAT or vmnet attachments |
| 4 | Socket buffer sizes / congestion control (BBR vs CUBIC) in the guest | guest sysctl | single-stream upload; probably small |
| 5 | Keep published ports off vsock | design | vsock is 10–25× slower (above); already the plan (no user-space proxy) |
| 6 | Measure hops 1 and 4 as soon as they exist | this benchmark | `pf` redirect (#18) and container veth path (#44) |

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

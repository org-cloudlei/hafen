# VM cold start and wake: results and analysis

Results of `cargo xtask bench-vm` (#16). What is measured and how: `methodology.md`, section
"VM cold start and wake". SLOs (PLAN.md, chapter 4): cold start to ready **≤ 150 ms**, wake from
sleep **≤ 100 ms**.

The sections "Run" to "Wake" are the state of #16. Changes since then: "Update (#98)" (connection
retry, restore race), "Update (#99)" (cold start p50 155 → 115 ms, p95 under 150 ms) and
"Update (#105)" (boot from the erofs root disk instead of the initramfs: +3 ms).

## Run

| | |
|---|---|
| Date | 2026-12-14, 23:16–23:24 UTC |
| Host | Mac17,9, Apple M5 Pro (18 cores), 64 GiB, macOS 27.2 |
| Power | **battery** (see caveats), load average 1.7–2.5 |
| Revision | `8544446` plus the uncommitted changes of #16 |
| Guest kernel | Linux 6.18.68-hafen, `Image` SHA-256 `0c352e46…37d6dd` (the reference build in `guest/kernel/README.md`), 17.0 MiB |
| Initramfs | `hafen-init` 0.0.0 (dist profile, not stripped) as `/init`, 4.9 MiB |
| VM | 2 vCPUs, 1024 MiB, devices: vsock, virtio-rng, virtio-balloon, no console, no disk; cmdline `panic=-1` |
| Connection retry | fixed 1 ms between vsock connection attempts |
| Iterations | 100 after 5 warm-up (cold start, resume, restore); 30 after 3 (breakdown runs) |

Caveats: measured on the local baseline Mac (`hardware.md`; there are no dedicated benchmark
hosts), a laptop that ran on battery with other sessions open. The numbers show where the time
goes; they are not release figures. Rerun on AC power before quoting them.

## Results

| Scenario | p50 | p95 | p99 | min | max | Target |
|---|---|---|---|---|---|---|
| `vm-cold-start` | **154.8 ms** | 172.9 ms | 177.1 ms | 148.6 ms | 183.9 ms | ≤ 150 ms: **missed** (p50 by 5 ms) |
| `vm-resume` | **0.74 ms** | 0.83 ms | 0.84 ms | 0.30 ms | 0.90 ms | ≤ 100 ms: met |
| `vm-restore` | **191.1 ms** | 193.1 ms | 193.8 ms | 178.9 ms | 193.9 ms | ≤ 100 ms: missed (see "Wake") |

With the connection retry that `ControlClient` used by default at the time (10 ms, doubling up to
500 ms; `--retry-delay-ms 0`, n = 30), cold start was **202.1 ms** p50 / 207.1 ms p95. Since #98
the default `RetryPolicy` retries every 1 ms while the guest boots (see "Update (#98)").

## Where the cold start time goes

Phases of `vm-cold-start` (p50, n = 100, no console) and the guest-side split from the
breakdown runs:

| Phase | Time | Source |
|---|---|---|
| `create`: configuration, validation, `VZVirtualMachine` object | 0.16 ms | host clock |
| `start`: `startWithCompletionHandler` until its completion handler runs | **74.4 ms** (p95 76.5) | host clock |
| `start` returned → guest kernel clock starts (vCPU start, early boot before the timer: `setup_arch`, page tables, memblock) | ≈ 20–30 ms | `guest_clock_start` (103.9 ms) − 74.6 ms; `/proc/uptime` has 10 ms resolution |
| Kernel clock 0 → `Run /init` | ≈ 46 ms without console, 53.4 ms with | `/dev/kmsg` dump (one boot, see below); `--console` runs |
| … of which virtio-pci probing of 4 devices | **36.6 ms** | `initcall_debug`: `virtio_pci_driver_init` |
| hafen-init start → control channel listening | 11.8 ms | `--console` runs (n = 30) |
| … of which mounting cgroup2 | ≈ 11 ms | hafen-init debug log |
| Listening → `Hello` on the host | ≤ 1 ms | 1 ms retry interval plus handshake |
| `ping`: first request/response | 0.05 ms | host clock |

The host-side `start` (74 ms) and the guest's virtio probing (37 ms) are three quarters of the
total.

**Virtualization.framework `start` (≈ 74 ms).** Constant across everything we varied: memory
512–4096 MiB (76.8 / 76.1 ms), 1–4 vCPUs (74.7 / 75.6 ms), without rng and balloon (73.5 ms), and
a 64 MiB larger initramfs (79.6 ms, so loading the boot files is not the cost). Creating the VM
object early and starting it 0.3–1 s later does not help (72–103 ms). Each running VM gets its
own `com.apple.Virtualization.VirtualMachine` XPC process; launching it and setting up the
hypervisor VM is the likely cost, but it is inside the framework and not visible to us.

**virtio-pci probing (≈ 37 ms).** Each device takes 8–12.6 ms to probe: vsock, rng, balloon and
console all the same. `vp_reset()` (`drivers/virtio/virtio_pci_modern.c`) writes status 0 and
then polls `while (vp_modern_get_status(mdev)) msleep(1);`. Virtualization.framework does not
complete the reset synchronously, so the first poll sees a non-zero status and `msleep(1)` sleeps
two jiffies, 8 ms at `CONFIG_HZ=250`. The devices are probed one after another.

**cgroup2 mount (≈ 11 ms).** Disappears with `rcupdate.rcu_expedited=1` (0.4 ms): the mount
waits for an RCU grace period. During boot the kernel expedites RCU, but it stops doing so right
before it starts `/init`.

How the kernel numbers were taken: one boot with a throwaway `/init` that copied `/dev/kmsg` to
the console and powered off, with `initcall_debug`. The console itself only shows messages from
≈ 40–50 ms on, once virtio-console is up. The throwaway init is not part of the repository.

## Wake

Virtualization.framework (macOS 14+) offers two ways to put a VM to sleep:

| | `vm-resume`: pause / resume | `vm-restore`: save / stop / restore / resume |
|---|---|---|
| While asleep | vCPUs frozen, guest memory stays allocated | state in a file, VM process gone, memory released |
| Wake, p50 / p95 | **0.74 / 0.83 ms** (resume 0.44 ms + first ping 0.28 ms) | **191.1 / 193.1 ms** (restore 190.6 ms, resume 0.13 ms, reconnect 0.34 ms) |
| Control connection | stays open | must be reopened |
| Cost to fall asleep | pause < 1 ms | pause + save: 126 ms, 16 MiB state file (idle guest, 1 GiB) |

- Pause/resume does not depend on how long the VM slept (2 s instead of 100 ms: 0.74 ms p50,
  n = 10).
- Restore depends on the configured memory, not only on the state size: 4096 MiB took 398 ms p50
  (n = 10, 37 MiB state, save 422 ms). With 1 GiB a restore (191 ms) is slower than a cold boot
  (155 ms). It only pays off when the guest holds state a cold boot would lose (running
  containers).
- **Reliability** (fixed in #98, see "Update (#98)" for the root cause; the analysis below was
  the state before): in 3 of 22 runs of the whole suite (cold start, resume, restore), the first
  restore after the save gave a guest whose kernel accepted the vsock connection
  (`connectToPort` succeeded) but hafen-init never saw it, so `Hello` never came and the run
  failed after 30 s. Runs of the restore scenario alone did not fail (0 of 9). In the one failing run with a console log, hafen-init had accepted one more
  connection just before the save, and greeting it failed with `ENOTCONN`. That was a
  connection the host had already given up on during the boot-time retries. It happened in no
  successful run. Hypothesis, not confirmed: the guest keeps the closed socket for up to 8 s
  (`VSOCK_CLOSE_TIMEOUT`) waiting for the host's reset. The saved state contains it, and the
  restored device reuses the host port, so the first new connection lands on the dead socket.
  Waiting 9 s before saving gave 10 of 10 clean runs, but the trigger did not occur in those
  runs, so that proves nothing. The benchmark keeps failing loudly instead of hiding this.
- **Host sleep** (the Mac itself sleeping and waking) is not measured. A benchmark process
  cannot put the host to sleep and wake it on a schedule fine enough to time (`pmset schedule
  wake` has one-minute granularity), and the time is dominated by macOS. It needs a manual
  protocol once `hafend` handles sleep notifications.

## Update (#98): silent connection after restore, connection retry

**Root cause.** The dead connection is not a leftover from the boot-time retries. The guest's
clock stands still while the state is saved, so the console timestamps that looked like "just
before the save" are right after the restore. After a restore, Virtualization.framework sends the
guest a vsock transport reset (`VIRTIO_VSOCK_EVENT_TRANSPORT_RESET`; correct, since every
connection of the old device is gone). The guest kernel handles it in
`virtio_vsock_event_handle()` (`net/vmw_vsock/virtio_transport.c`): it sets **every** connected
socket to `TCP_CLOSE` and sends nothing to the host. Receive and event processing are separate
work items, so when the host connects right after `resume`, the guest kernel can accept the new
connection (the host's `connectToPort` succeeds) and only then process the reset, which kills the
new connection too. hafen-init accepts it, gets `ENOTCONN` when it sends `Hello`, and closes it;
the host hears nothing and waited 30 s. Checked with a connection kept open across save and
restore: the guest reads `ENOTCONN` on it right after `resume`. The race is in the device/driver
protocol, not in our code: the host cannot know when the guest has processed the reset.

**Workaround** (`hafen_guest_api::client`):

- **Probe.** Right after connecting, the host sends an empty `HostMessage` (4 zero bytes, which
  every guest ignores). On a reset connection the guest kernel answers it with RST, so the host
  sees the connection close at once and reconnects. In `wakes_from_a_fresh_save_every_time`
  (`crates/hafen-vmm/tests/boot.rs`, 3 × 40 rounds of boot, save, restore, reconnect), 7 of 120
  restores hit the race; each reconnected within 2.1 ms of `resume`.
- **Per-attempt `Hello` timeout** (100 ms, doubling per silent connection) catches the case where
  the probe itself arrives before the reset. Before, one silent connection used up the whole
  timeout.
- A connection that is open across a save and restore is dead afterwards; reconnect.
- **Late reset (#44).** The guest kernel processes the reset on a per-CPU workqueue
  (`virtio_vsock_workqueue`), unordered with the receive work that accepts connections. With
  containerd in the guest (busier right after `resume`) the reset sometimes runs only after
  hafen-init has greeted the new connection: `Hello` arrives, then hafen-init's next read fails with
  `ENOTCONN` and the first request finds the connection closed (about 1 in 100 restores). The guest
  cannot hold back the reset or know that one is pending, so the host handles it:
  `ControlClient::call_or_reconnect` runs an idempotent first request (`ping`, `get_info`) again on
  a new connection when the connection is closed. There is one reset per restore, and the host only
  sees the closed connection after the guest processed it, so the new connection is safe.
  Requests that change state (shutdown, port mappings) are never repeated blindly.
  In 17 complete runs of `cargo xtask vm-test` (680 restores), 2 first pings reconnected, each answered
  within 1.2 ms of the reset; 76 restores needed another connection before `Hello`.

**Connection retry.** The default `RetryPolicy` now retries every 1 ms for the first 2 s (lead 1),
then doubles the delay every 100 ms up to 100 ms, within the 30 s total. A booting guest costs
≈ 150 attempts.

Measured on the same laptop as above (2026-12-15, on battery, load average 5–13 from other
sessions), 20 iterations after 3 warm-up, old (`main` at `538e59d`) and new runs interleaved, two
rounds each:

| Scenario | Before | After |
|---|---|---|
| `vm-cold-start`, `hafend`'s default policy (old: 10 ms backoff) | 200.0 / 207.4 ms p50 | **165.9 / 163.6 ms p50** |
| `vm-cold-start`, fixed 1 ms retry (old benchmark default) | 162.4 / 165.8 ms p50 | same as the new default |
| `vm-restore` | 181.6 ms p50; round 2: **failed** (30 s, no `Hello`) | 182.3 / 183.5 ms p50, `Hello` 0.32 ms after `resume` |

The cold start still misses 150 ms; the remaining leads (2–10) are for #99 and later.

## Update (#99): cold start under 150 ms

Two changes, both on top of #98's connection retry:

- **`CONFIG_HZ=1000`** (was 250; `guest/kernel/config/00-base.config`, lead 3). virtio-pci's
  `vp_reset()` waits for each device with `msleep(1)`, which sleeps two jiffies: 8 ms at 250 Hz,
  2 ms at 1000 Hz. Four devices are probed one after another, so this saves ≈ 24 ms of kernel
  boot; the rest comes from other jiffy-bound waits. Kernel clock 0 → `Run /init` with console:
  22.2 ms p50 (#16: ≈ 53 ms).
- **`rcupdate.rcu_expedited=1`** on the kernel command line (lead 4), now part of
  `KernelCmdline::guest_defaults()` (`crates/hafen-vmm/src/cmdline.rs`), which `hafend`, the
  boot tests and the benchmark use. The cgroup2 mount in hafen-init no longer waits for a normal
  RCU grace period: hafen-init start → listening is 0.36 ms p50 (#16: 11.8 ms). The mount order
  in hafen-init stays as it is, so the guest still has cgroup2 when it says `Hello`.

**Measured** on the same laptop as above: 2026-12-15, **on battery** (no AC power available for
this run), load average 1.4–2.7 unless noted, `cold-start` only, n = 100 after 5 warm-up per
run. Baseline = the #16 kernel (250 Hz, `Image` `58eff500…`) with `--bare-cmdline` (only
`panic=-1`).

Each change alone and together, before #98 was merged (fixed 1 ms retry), four rounds with the
order of the variants reversed every round, pooled (n = 400 each):

| Variant | p50 | p95 | p99 | `hello` phase p50 |
|---|---|---|---|---|
| Baseline: 250 Hz, `panic=-1` | 153.4 ms | 170.8 ms | 175.4 ms | 80.0 ms |
| + `rcupdate.rcu_expedited=1` | 137.0 ms | 142.0 ms | 144.2 ms | 64.5 ms |
| 1000 Hz alone | 119.6 ms | 125.3 ms | 136.5 ms | 48.1 ms |
| **1000 Hz + `rcu_expedited`** (this change) | **114.6 ms** | **116.9 ms** | 120.0 ms | 43.1 ms |

Final, rebased onto #98 (`RetryPolicy::default()`, as `hafend` connects), two interleaved rounds
(baseline n = 200, new n = 300 including the suite run below):

| | p50 | p95 | p99 | min | max |
|---|---|---|---|---|---|
| Baseline | 155.4 ms | 174.6 ms | 183.2 ms | 145.2 ms | 186.2 ms |
| **New** | **115.6 ms** | **125.6 ms** | 130.0 ms | 112.5 ms | 133.7 ms |

Full suite with the new defaults (`cargo xtask bench-vm -n 100`, one run):

| Scenario | p50 | p95 | p99 | min | max | Target |
|---|---|---|---|---|---|---|
| `vm-cold-start` | **114.6 ms** | 116.7 ms | 117.6 ms | 112.5 ms | 118.3 ms | ≤ 150 ms: **met** |
| `vm-resume` | **0.48 ms** | 0.69 ms | 0.73 ms | 0.30 ms | 0.78 ms | ≤ 100 ms: met |
| `vm-restore` | 190.7 ms | 193.1 ms | 194.7 ms | 179.8 ms | 195.0 ms | none (deep sleep) |

Of the 114.6 ms, Virtualization.framework's `start` is 71.8 ms (63 %, lead 9). With the console
(n = 30) the cold start is 117.2 ms p50.

Under heavy load from other sessions (load average 10–27, earlier the same day) the new defaults
still gave p95 124–150 ms, the baseline up to 192 ms.

**Idle cost of 1000 Hz.** The guest stays tickless when idle (`NO_HZ_IDLE`). `hafend` with each
kernel, 60 s idle after boot, CPU time of the VM's XPC process: 0.04 s at 250 Hz and 0.04 s at
1000 Hz (two runs each, ≈ 0.07 %). The tick costs more only while a vCPU is busy. Expedited RCU
interrupts only CPUs that are not idle, so it does not wake an idle guest either; at run time it
trades IPIs for shorter `synchronize_rcu()` waits (namespace and cgroup teardown), which helps
container start latency.

**Not applied: `driver_async_probe=virtio-pci`** (lead 2). It is fast (with expedited RCU:
118–128 ms p50 at 250 Hz, 112–119 ms at 1000 Hz without console), but it is **unsafe with a
console**. The kernel opens `/dev/console` for PID 1 in `console_on_rootfs()`, before it waits
for async probes (`async_synchronize_full()` in `kernel_init`). If virtio-console has not
registered `hvc0` yet, PID 1 starts with fds 0–2 closed. The crash matches what follows from
that (inferred from the code paths, not traced): Rust's runtime reopens closed standard fds on
`/dev/null` before `main`, which the initramfs (and the rootfs) do not have, so it aborts, and
for PID 1 musl's `abort()` ends in a forced SIGSEGV. The console shows `Attempted to kill init!
exitcode=0x0000000b` from a user-mode data abort right after `Run /init`, before hafen-init's
first log line; `panic=-1` reboots and the loop repeats. With 250 Hz and a console it happened in 396 of 397 and 609 of 610
boots; `hafend` always attaches a console (to a file). 1000 Hz made it disappear in short tests,
but that only shrinks the window. Applying lead 2 later needs either `/dev/null` in the image
plus hafen-init reattaching `/dev/console` once it runs (all probes are done by then), or a
kernel-side fix. The same window exists for the rootfs boot (#105): the console is opened before
`prepare_namespace()` waits for the root device.

## Update (#105): boot from the erofs root disk

`hafend` now boots kernel + root file system image (`rootfs.erofs`, `guest/rootfs/README.md`)
attached read-only as the first virtio-blk disk, with `root=/dev/vda rootfstype=erofs ro`
appended to `KernelCmdline::guest_defaults()` (`GuestRoot::Erofs` in `hafen-vmm`); no initrd.
The benchmark boots the same by default (`--root erofs`); `--root initramfs` gives the boot of
#16–#99 for comparison.

**Measured** on the same laptop as above: 2026-12-15, **on AC power**, load average 4–7 from
other sessions, revision `0b6f3c2` plus this change, kernel `9277fae0…` (the #99 reference,
1000 Hz), `rootfs.erofs` `a348c380…` (900 KiB) vs. the test initramfs (5.4 MiB, `hafen-init`
not stripped). `cold-start`, n = 100 after 5 warm-up per run, two rounds with the order reversed
(erofs, initramfs, initramfs, erofs), pooled (n = 200 each):

| Root | p50 | p95 | p99 | min | max | `create` p50 | `hello` p50 |
|---|---|---|---|---|---|---|---|
| initramfs (before) | 117.9 ms | 120.0 ms | 121.9 ms | 115.0 ms | 128.9 ms | 0.14 ms | 43.5 ms |
| **erofs disk** (this change) | **120.8 ms** | **123.1 ms** | 129.1 ms | 117.9 ms | 138.7 ms | 2.23 ms | 44.8 ms |

The root disk costs **≈ 3 ms** and stays well inside the 150 ms SLO:

- **`create` +2.1 ms**: creating the `VZDiskImageStorageDeviceAttachment` (it opens and checks the
  image) on the host. The caching mode does not change it (automatic, uncached, cached: 2.24 /
  2.24 / 2.25 ms, n = 30 each), so the default (automatic) stays.
- **Guest +1–1.5 ms**: one more virtio-pci device to probe (≈ 2 ms reset wait at 1000 Hz, see
  #99) and the erofs mount, partly offset by not unpacking a 5.4 MiB initramfs. With the console
  (n = 30 each), kernel clock 0 → `Run … as init process` is 24.7 ms (erofs) vs. 23.5 ms
  (initramfs); hafen-init start → listening is unchanged (0.36 / 0.34 ms).
- VZ `start` is unchanged (73.6 vs. 74.1 ms p50).

Full suite with the new default (`cargo xtask bench-vm -n 100`, one run):

| Scenario | p50 | p95 | p99 | min | max | Target |
|---|---|---|---|---|---|---|
| `vm-cold-start` | **120.2 ms** | 122.8 ms | 123.9 ms | 116.6 ms | 125.6 ms | ≤ 150 ms: **met** |
| `vm-resume` | **0.44 ms** | 0.67 ms | 0.72 ms | 0.30 ms | 0.74 ms | ≤ 100 ms: met |
| `vm-restore` | 187.2 ms | 189.2 ms | 190.0 ms | 173.6 ms | 191.5 ms | none (deep sleep) |

**Save/restore with the disk attached** works (checked on macOS 27.2 only; the framework did not
reject the virtio-blk disk image attachment): 15.0 MiB of state, saved in 122.5 ms, restore
unchanged. A restore needs the same configuration, so the image must stay at the same path, and
it must not change between save and restore: the restored guest's page cache and erofs metadata
describe the old image. A Hafen update that replaces `rootfs.erofs` must discard saved states
and cold boot.
`wakes_from_a_fresh_save_every_time` (40 rounds, rootfs) passes, with 2–3 rounds per run that
needed the #98 reconnect (slowest wake 2.2 ms).

**Console race (#99).** With the console attached, as `hafend` always boots, the rootfs boot
started cleanly in **200 of 200** boots (`boots_from_the_rootfs_with_a_console_every_time` with
`HAFEN_TEST_BOOT_ROUNDS=200`, running in parallel with the other boot tests). Without
`driver_async_probe`, virtio-pci (console and block device alike) probes synchronously before
the kernel opens `/dev/console`, so the block device adds no window.

## Optimization leads

As of #16, none of these was applied (1, 3 and 4 are now, see the updates above). Each needs its own PR with this benchmark before and after
(AGENTS.md). Effects are from exploratory runs (n = 20 after 3 warm-up, same session). Baseline
in those runs: p50 155–161 ms.

| # | Lead | Measured effect on p50 | Notes |
|---|---|---|---|
| 1 | **Done in #98** (fixed 1 ms retry, −36 to −44 ms). **Do not poll for readiness.** Let hafen-init connect to the host when it listens (host side: `VZVirtioSocketListener`), or retry at a fixed 1–2 ms during boot | default backoff costs **+47 ms** (202 vs 155 ms) | Touches `hafend` (#89) and the guest protocol. A guest-initiated connection also removes the stale connections the retry loop leaves behind (see restore) |
| 2 | **Rejected in #99 (unsafe with a console, see "Update (#99)").** `driver_async_probe=virtio-pci` on the kernel command line: probe the virtio devices in parallel | **−25 ms** (131.3 ms) | vsock was always ready (probes finish before `/init`), but the console is opened before they finish |
| 3 | **Done in #99** (`CONFIG_HZ=1000`, −34 ms). `CONFIG_HZ=1000`, or poll the virtio reset without `msleep` | not measured; expected −20 to −30 ms | `msleep(1)` would be 1–2 ms instead of 8 ms. HZ affects idle wakeups (0 % CPU goal), so `NO_HZ_IDLE` must stay. An upstream patch to `vp_reset` is the cleaner fix |
| 4 | **Done in #99** (`rcupdate.rcu_expedited=1`, −16 ms alone). `rcupdate.rcu_expedited=1`, or mount cgroup2 after the control channel listens | **−15 ms** (141.7 ms) | Expedited RCU costs IPIs at runtime; mounting later only moves the cost off the critical path |
| 2+4 | both command line parameters | **−38 ms** (117.6 ms p50, 123.6 ms p95) | Meets the SLO with margin; host `start` is then 62 % of the total |
| 5 | Fewer devices at boot: no virtio-rng, no balloon | −20 ms (135.1 ms) | Each device costs one reset sleep. Overlaps with 2 and 3. The balloon is needed for memory reclaim (#79) |
| 6 | Smaller boot memory (grow later via balloon / hotplug) | 512 MiB: −2 ms; 4096 MiB: **+14 ms** | Struct page and memory map init scale with memory |
| 7 | Strip hafen-init (debug info) | not measured; estimate ≈ −5 ms | The guest unpacks the initramfs at ≈ 1.6 ms/MiB (measured with 64 MiB of padding: +105 ms) |
| 8 | Keep the console off in production | console costs ≈ +10 ms (164.4 vs 154.8 ms) | Already off by default (`ConsoleOutput::None`) |
| 9 | Virtualization.framework `start` (74 ms) | — | Outside our control with VZ (ADR-004). The stretch target (≤ 80 ms) assumes an own VMM (PLAN.md 7.2). Alternatively avoid cold starts: keep the VM paused instead of stopped |
| 10 | 1 vCPU at boot | −17 ms (140.7 ms) | Secondary CPU bring-up and more RCU work. Not a goal in itself; check whether lead 4 removes most of it |

For wake: pause/resume meets the SLO by two orders of magnitude. Save/restore cannot meet
≤ 100 ms with 1 GiB on this hardware (the framework call alone takes 190 ms) and must not become
the default sleep path. Use it for long idle periods or host sleep, and restore ahead of need.
Its reliability issue is understood and worked around since #98.

## Reproduce

```sh
cargo xtask kernel                        # or --kernel <Image> below
caffeinate -dims cargo xtask bench-vm -n 100 -o bench/results/vm.json
cargo xtask bench-vm -s cold-start --console -n 30          # breakdown (adds the console)
cargo xtask bench-vm -s cold-start --retry-delay-ms 10      # a slower fixed retry
cargo xtask bench-vm -s cold-start -n 100 --bare-cmdline  # without the #99 command line
cargo xtask bench-vm -s cold-start -n 20 --append driver_async_probe=virtio-pci  # lead 2
cargo xtask rootfs                        # the root disk (needs Docker); or --rootfs <image>
cargo xtask bench-vm -s cold-start -n 100 --root initramfs  # the boot before #105
```

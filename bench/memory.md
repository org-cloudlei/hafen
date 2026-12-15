# hafend idle memory: results and analysis

Results of `bench/idle-memory.sh` (#100). SLO (PLAN.md, chapter 4): daemon RAM **≤ 15 MB**
(stretch ≤ 8 MB), idle CPU **0.0 %** with no timer wakeups above 1/s.

```sh
cargo xtask install-vm --no-build    # or without --no-build: builds kernel and rootfs first
cargo xtask sign --release
bench/idle-memory.sh                 # target/release/hafend, VM running, 60 s idle → JSON
bench/idle-memory.sh target/debug/hafend
bench/idle-memory.sh --no-vm         # baseline without Virtualization.framework
MallocSpaceEfficient=0 bench/idle-memory.sh   # without the allocator setting below
```

## What is measured

The script starts `hafend` on a private socket, waits until `hafen status` reports the VM as
`running`, lets it idle for 60 s (`--idle`), then reads:

- **`phys_footprint`** (`footprint`): memory the process owns, dirty plus compressed. This is
  what Activity Monitor shows as "Memory" and what the kernel's memory-pressure handling
  (jetsam) acts on.
- **RSS** (`ps`): resident pages. On macOS it also counts clean pages of the system frameworks
  that every process maps from the shared cache, and malloc pages that were handed back to the
  kernel as reusable but are not reclaimed yet. It overstates what the daemon costs the system.
- CPU time (`ps`, 10 ms resolution) and idle wakeups (`top`) during the idle period, thread
  count, and the boot time `hafend` logs.

## Run

| | |
|---|---|
| Date | 2026-12-15, 11:00–11:30 UTC |
| Host | Mac17,9, Apple M5 Pro, 64 GiB, macOS 27.2.1, on AC power, other sessions open |
| Guest | kernel `Image` SHA-256 `9277fae0…`, `rootfs.erofs` SHA-256 `a348c380…` (900 KiB), 2 vCPUs, 1024 MiB |
| hafend | signed (`cargo xtask sign [--release]`), `HAFEN_LOG=info` |
| Runs | 3 per configuration, idle 60 s; several configurations ran at the same time |

## Results

Median of 3 runs, in MiB (spread of the footprint: ≤ 0.1 MiB with the space-efficient allocator, up to 1 MiB with the default one):

| Build | Allocator | VM | phys_footprint | RSS | CPU in 60 s | Wakeups | Threads |
|---|---|---|---|---|---|---|---|
| release | default (`MallocSpaceEfficient=0`) | running | 9.8 | 20.1 | 0–10 ms | 0 | 4 |
| release | **space-efficient (new default)** | running | **3.4** | 19.0 | 0 ms | 0 | 4 |
| debug | default | running | 10.4 | 21.9 | 0 ms | 0 | 4 |
| debug | space-efficient | running | 3.5 | 20.2 | 0 ms | 0 | 4 |
| release | space-efficient | `--no-vm` | 1.8 | 9.0 | 0 ms | 0 | 1 |

CPU time has a 10 ms resolution; one tick in 60 s appeared in two of the default-allocator runs
(≤ 0.02 %). The footprint is flat over time: sampled from 2 s to 300 s after the start, it stays
at 9.6–9.7 MiB with the default allocator; with the space-efficient one it drops from 8.0 to
3.5 MiB about 10 s after the boot (when tokio's idle blocking threads exit) and stays there.

The target applies to the **release** build (shipped builds use the `dist` profile, which
inherits from `release`). Debug and release differ by 0.1 MiB footprint and 1.2 MiB RSS (more
code pages), so a debug measurement is a valid upper bound.

## Where the memory goes

Without a VM (`--no-vm`), tokio, tonic, tracing and the binary itself need 1.8 MiB footprint.
Booting a VM adds about 8 MiB, almost all of it inside Virtualization.framework:

- The live heap after the boot is only about 860 KiB (`heap`, `vmmap` "MALLOC ZONE" table). With
  the default allocator the zone holds 8 MiB, **90 % of it free but dirty**: memory the framework
  allocated while creating the VM and freed again. One example from `MallocStackLogging`:
  `VZDiskImageStorageDeviceAttachment` probes the disk image format through DiskImages2, which
  reads the image file (`-[NSConcreteFileHandle readDataOfLength:]`) twice, each into its own
  4 MiB allocator segment.
- The allocator keeps freed pages dirty for reuse, so they stay in the footprint.
  `malloc_zone_pressure_relief` released 0 bytes (tried and dropped). With
  `MallocSpaceEfficient=1` the allocator returns freed pages to the kernel; they are then
  "reclaimable" (about 5 MiB) instead of dirty.
- Thread stacks: 96–144 KiB dirty in total (main thread, `hafen-vm-watch`, framework dispatch
  threads). The blocking-pool threads used for the boot exit after tokio's 10 s keep-alive.
  Smaller stacks or a smaller blocking pool would save nothing measurable.
- Page tables 0.4 MiB, `__DATA_DIRTY` of the loaded frameworks 0.4 MiB, malloc metadata 0.5 MiB.

RSS with the space-efficient allocator (one run, `footprint` categories: RSS 18.3 MiB) splits into
the 3.4 MiB footprint, 5.2 MiB of reclaimable malloc pages (counted until the kernel takes them
back) and 9.8 MiB of clean pages: the text and constant data of Virtualization.framework and what it links (Foundation,
Network, CoreGraphics, SkyLight, …), which are shared with every other process that uses them,
plus mapped files such as the ICU data. Even without a VM, RSS is 9.0 MiB for a 1.8 MiB footprint.

## Change in #100

`hafend` re-executes itself once at start with `MallocSpaceEfficient=1` unless the variable is
already set (`crates/hafend/src/main.rs`); the allocator only reads it at process start. The
footprint drops from 9.8 to 3.4 MiB, below the stretch target of 8 MB. Cost: one extra `exec`
at daemon start. VM boot time through `hafend`, 10 interleaved runs each: median 137 ms
(default) vs. 140 ms (space-efficient), within the noise of the runs (131–174 ms). The daemon
allocates little once the VM is up, so slower reuse of freed memory does not matter.
`MallocSpaceEfficient=0` turns it off.

## RSS vs. the 15 MB target

RSS **cannot** reach ≤ 15 MB with a running VM: about 10 MiB are clean framework pages shared
with other processes, and the rest depends on when the kernel reclaims reusable pages. Neither is
under the daemon's control, and neither is memory the daemon costs the system. Proposed wording
for PLAN.md chapter 4 (to be decided, not changed here):

> **Daemon RAM** while the VM sleeps (and while it idles): ≤ 15 MB **physical footprint**
> (`phys_footprint`, as reported by `footprint` and Activity Monitor), release build, measured
> with `bench/idle-memory.sh` after ≥ 60 s idle. RSS is not used: on macOS it counts shared
> framework pages and reusable malloc pages.

"While the VM sleeps" cannot be measured yet: `hafend` does not put the VM to sleep (save state
or pause). The running, idle VM measured here is the upper bound for it.

## Docker Engine API socket (#37)

`hafend` now also serves the Docker Engine API on a second Unix socket (hyper HTTP/1.1, one
accept task, one task per connection; no timers). Same host and guest files as above, release
builds of `origin/main` (246bc4b) and the branch, 3 runs per configuration, 60 s idle, base and
branch running at the same time. Median, KiB:

| VM | Build | phys_footprint | RSS | CPU in 60 s | Wakeups | Threads |
|---|---|---|---|---|---|---|
| running | main | 3536 | 19504 | 0 ms | 0 (one run: 1) | 4 |
| running | with Docker API | 3520 | 19648 | 0 ms | 0 | 4 |
| `--no-vm` | main | 1904 | 9248 | 0 ms | 0 | 1 |
| `--no-vm` | with Docker API | 1904 | 9424 | 0 ms | 0 | 1 |

The footprint is unchanged within the spread of the runs; RSS grows by about 150 KiB of clean
code pages (hyper's HTTP/1 server). After 100 `docker info` and `docker version` calls against a
daemon with a running VM, the footprint was 3.4 MiB again 60 s later, with no CPU time used
while idle.

## virtiofs shares and the file change bridge (#43)

`hafend` now shares `/Users` with the VM over virtiofs by default and runs the `FSEvents` →
inotify bridge on it: one `FSEvents` stream (on a dispatch queue) and one bridge thread that
blocks on a channel; no timers. Release build of the branch (rebased on a84d236) with the new
rootfs (`f5ac9ff8…`, `HAFEN_ROOTFS`), 3 runs per configuration, 60 s idle, alternating. Median,
KiB:

| VM | Configuration | phys_footprint | RSS | CPU in 60 s | Wakeups | Threads |
|---|---|---|---|---|---|---|
| running | `--no-share` | 3472 | 19792 | 0 ms | 0 | 4 |
| running | default: `/Users` shared, bridge on | 3648 | 20128 | 50 ms (40–70) | 0 | 5 |

The share and the bridge cost about 175 KiB of footprint and one thread. Virtualization.framework
runs the file server itself; it does not show up in `hafend`'s footprint.

**The CPU time is not idle work but forwarded changes.** "Idle" means hafend is idle, not the
Mac: on this machine other sessions were building and writing under `/Users` the whole time. A
70 s run with `HAFEN_LOG=hafen_fs=trace` forwarded 11 598 changed paths in 751 batches (≈ 11 per
second) into the guest. Without changes under `/Users` the bridge sleeps; each batch costs a
`lstat` per path on the host and a `chmod` per path in the guest. 50 ms per minute is 0.08 % of
one core. `--no-file-events` turns the bridge off; a later change could forward only paths the
guest watches (the guest knows its inotify watches) instead of every change under the share.

## Standard streams, logs and exec (#39)

The stdio relay adds no work while idle: each running process has one vsock connection and two
tokio tasks that wait on the socket, the log follower waits on a `watch` channel, and nothing uses
a timer (only `docker logs --until` with `-f` sleeps until its deadline). Release build of the
branch with its rootfs (`9db713f0…`) and kernel (`514b44c0…`) via `HAFEN_ROOTFS`/`HAFEN_KERNEL`,
default configuration (`/Users` shared, bridge on), 3 runs, 60 s idle. KiB:

| VM | Configuration | phys_footprint | RSS | CPU in 60 s | Wakeups | Threads |
|---|---|---|---|---|---|---|
| running | default | 3728 (3696–3744) | 20576 (20528–20672) | 30 ms (30–40) | 0 | 5 |

About 80 KiB above the #43 measurement of the same configuration, within the 15 MB target. The
CPU time is again the file change bridge forwarding changes other sessions made under `/Users`.

## Data disk (#113)

`hafend` now attaches the persistent data disk (a fresh 64 GiB sparse clone of `data.ext4` per
run; the script puts it in its temporary directory) and `hafen-init` grows it at boot. Release
build of the branch before its rebase onto #39 (same data disk code), rootfs `2bee05b5…`, kernel `514b44c0…`, 60 s idle, data disk and no data
disk (`--no-data-disk`) alternating. KiB:

| VM | Configuration | phys_footprint | Peak | RSS | CPU in 60 s | Wakeups | Threads |
|---|---|---|---|---|---|---|---|
| running | `--no-share`, data disk (2 runs) | 3552, 3632 | 12 928, 13 040 | 23 816 | 0 ms | 0 | 4 |
| running | `--no-share`, `--no-data-disk` | 3696 | 8992 | 20 384 | 0 ms | 0 | 4 |
| running | default share, data disk (3 runs) | 4384–8256 | ≈ 13 300 | 25 456–31 424 | 150–420 ms | 0 | 5 |
| running | default share, `--no-data-disk` (3 runs) | 4192–7280 | 9152–11 696 | 21 632–25 104 | 90–310 ms | 0 | 5 |

Without the share, where nothing else disturbs the measurement, the data disk costs nothing
while idle: the same footprint (3.5–3.6 MiB), no CPU time and no wakeups. ext4 runs with
`discard` and no timer; the guest's work on the disk happens in Virtualization.framework's
process, not in `hafend`. The peak during start is about 4 MiB higher (Virtualization.framework
opens and probes a second disk image), and the boot takes about 60 ms longer here, since every
run grows a fresh 1 GiB file system to 64 GiB (42 ms; later starts of the same disk skip that).

With the default `/Users` share, both configurations spread widely because other sessions
building under `/Users` drove the file change bridge during the runs (see the previous
section); the spread overlaps between them.

## Volumes, bind mounts and tmpfs (#41)

Volumes add no idle work: the registry is a map behind a mutex, the shares a list, and copy-up
runs only during `docker create`. Release build of the branch and of `main` (`5abbfa7`), both with
the branch's rootfs (`56d56dc4…`) and kernel (`514b44c0…`) via `HAFEN_ROOTFS`/`HAFEN_KERNEL`,
default configuration (`/Users` shared, bridge on), 60 s idle, runs alternating between the two
(plus three runs of the branch before). KiB:

| Build | Runs | phys_footprint | RSS | CPU in 60 s | Wakeups | Threads |
|---|---|---|---|---|---|---|
| `main` | 3 | 3936–6432 | 21216–24288 | 60–210 ms | 0 | 5 |
| #41 | 6 | 3712–4752 | 20752–22432 | 40–170 ms | 0 | 5 |

Other sessions were building under `/Users` during these runs, and the footprint follows the
file change bridge's CPU time (changes forwarded into the guest) in both builds, not the build:
the quietest runs of the branch (3712 and 3728 KiB at 40–50 ms) match the #39 measurement.

## Bridge networks and published ports (#42)

Networking adds no idle work in `hafend`: networks and endpoints are maps, the `localhost`
forwarder has tasks only for published ports (none while idle), and every guest call is a
request on its own control connection. In the guest, `hafen-init`'s embedded DNS thread sleeps in
`poll` without a timeout while no query is pending. Release build of the branch on `main`
(`3b6084f`), the branch's rootfs (`6cbe3ef6…`) and kernel (`514b44c0…`) via
`HAFEN_ROOTFS`/`HAFEN_KERNEL`, default configuration (`/Users` shared, bridge on), 60 s idle.
KiB:

| Build | Runs | phys_footprint | Peak | RSS | CPU in 60 s | Wakeups | Threads |
|---|---|---|---|---|---|---|---|
| #42 | 3 | 3616–6352 | 12 992–13 488 | 24 672–28 224 | 60–260 ms | 0 | 5 |

Within the range of #41 and #113 with the default share; other sessions were building under
`/Users` during the runs, and the spread again follows the file change bridge's CPU time (the
quietest run, 3616 KiB at 60 ms, matches the quiet runs before).

## State database and event bus (#45)

`hafend` now keeps containers in a SQLite database in WAL mode (`rusqlite` with bundled SQLite,
256 KiB page cache) and runs an event bus (a broadcast channel plus the last 256 events). Both
are idle without subscribers: SQLite has no background thread, and the bus holds no timers.
Release build of the branch rebased on `3b6084f`, with its rootfs (`2811c42b…`), kernel
(`514b44c0…`) and data disk template via `HAFEN_KERNEL`/`HAFEN_ROOTFS`/`HAFEN_DATA_TEMPLATE`,
default configuration (`/Users` shared, bridge on, data disk), private `--state`, 60 s idle,
3 runs each. KiB:

| VM | phys_footprint | Peak | RSS | CPU in 60 s | Wakeups | Threads |
|---|---|---|---|---|---|---|
| running | 4032, 4480, 6240 | 13 312–19 136 | 26 272–33 952 | 40, 160, 380 ms | 0 | 5 |
| `--no-vm` | 2256 (2240–2288) | 2320 | 12 352 | 0 ms | 0 | 1 |

Without the VM, where nothing else disturbs the measurement, the database and the bus cost about
350 KiB of footprint (1904 KiB in the #37 measurement): the open connection, its page cache and
the WAL index mapping. RSS grows by about 2.5 MiB of clean code pages (SQLite's code). With the
VM, the runs spread with the file change bridge's CPU time again (other sessions were building
under `/Users`); the quietest run (4032 KiB at 40 ms) is about 300 KiB above the quietest #41
runs, the same difference as without the VM. Still far below the 15 MB target.

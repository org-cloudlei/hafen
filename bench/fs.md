# Bind mounts over virtiofs: results and analysis

Results of `cargo xtask bench-fs` (#43). What is measured and how: `methodology.md`, section
"Bind mounts over virtiofs". SLOs (PLAN.md, chapter 4): reading 1 GB from a bind mount
**≥ 2 GB/s**, `npm install` on a bind mount **≤ 1.5× native**.

## What exists of the bind mount path today

| Hop | v1.0 design | Today | Measured |
|---|---|---|---|
| 1. Host directory → VM | virtiofs, Virtualization.framework's file server (ADR-004) | `SharedDirectory` in `hafen-vmm`; `hafend` shares `/Users` by default | **yes** |
| 2. Guest mount | `hafen-init` mounts the share at the same path | `MountShares` | **yes** (at `/mnt/bench`) |
| 3. Bind mount into the container | `-v /Users/me/app:/app` through the container's mount namespace | does not exist (no containers yet, #44) | no; a bind mount of a mounted directory adds no per-operation cost |
| 4. File change events | `FSEvents` → inotify bridge | `hafen_fs::Bridge` in `hafend` | yes, with `--file-events` |

## Run

| | |
|---|---|
| Date | 2026-12-15, 12:44–13:10 UTC |
| Host | Mac17,9, Apple M5 Pro (18 cores), 64 GiB, macOS 27.2, APFS on the internal SSD |
| Power | AC power; load average 4.8–6.4 (other sessions open) |
| Revision | `f4f998a` plus the uncommitted changes of #43 |
| Guest kernel | Linux 6.18.68-hafen (the reference in `guest/kernel/README.md`; `CONFIG_FUSE_FS=y` and `CONFIG_VIRTIO_FS=y` were already set) |
| Guest root | file system benchmark initramfs: `hafen-fsbench` as `/init` + `hafen-init` (dist profile) |
| VM | 4 vCPUs, 2048 MiB, vsock, virtio-rng, balloon, one virtiofs share, no console |
| Samples | 10 per scenario after 1 warm-up round; read file 1 GiB; workload 1500 packages (20 906 files, 184 MB), 4 threads |

Caveat: measured on the local baseline Mac (`hardware.md`; there are no dedicated benchmark
hosts), a laptop with other sessions open.

## Results

Median, worst and best of 10 samples.

| Scenario | Median | Worst | Best | |
|---|---|---|---|---|
| `virtiofs-read-cold` | **5.20 GB/s** | 4.43 | 5.48 | the guest dropped its caches |
| `virtiofs-read-warm` | 4.34 GB/s | 2.34 | 4.80 | second read, caches kept |
| `native-read` | 25.4 GB/s | 19.3 | 26.2 | host page cache |
| `virtiofs-npm` | **4468 ms** | 6390 | 3980 | extract 3663 / resolve 339 / scan 445 ms |
| `native-npm` | **661 ms** | 719 | 611 | extract 561 / resolve 34 / scan 66 ms |
| `virtiofs-stat` | 0.21 µs | 0.24 | 0.21 | `stat` of an existing file |
| `native-stat` | 0.59 µs | 1.01 | 0.56 | |
| `virtiofs-stat-miss` | 17.7 µs | 24.4 | 15.6 | `stat` of a missing path |
| `native-stat-miss` | 0.38 µs | 0.49 | 0.38 | |

| SLO | Target | Measured | Verdict |
|---|---|---|---|
| Read 1 GB from a bind mount | ≥ 2 GB/s | **5.20 GB/s** (cold guest cache; worst sample 4.43) | **met** |
| `npm install` on a bind mount | ≤ 1.5× native | **6.76×** (workload medians 4468 / 661 ms) | **missed** |

More workload runs (5 samples each unless noted, same day, separate VMs):

| Threads | virtiofs | native | Ratio | Note |
|---|---|---|---|---|
| 1 | 7360 ms | 1343 ms | 5.48× | extract 5788 vs 1137 ms |
| 4 (n = 10) | 4468 ms | 661 ms | 6.76× | the run above |
| 4 (n = 10), bridge on | 4619 ms | 684 ms | 6.75× | `--file-events`: the bridge forwarded ≈ 89 000 paths per round |
| 8 | 3427 ms | 564 ms | 6.07× | |

## Why reading meets the SLO and the workload does not

**Large reads are fast.** A 1 MiB `read` becomes few virtio-fs requests that Apple's server
answers from the host's page cache: 4.4–5.5 GB/s, more than twice the target. The guest does not
keep the file in its own page cache between reads (warm ≈ cold): without DAX the FUSE client
apparently drops the cached pages when the file is opened again (Apple's server gives it no
cache lifetime to rely on). That costs nothing against the SLO.

**Small-file work pays a round trip per operation.** Each file of the workload is a lookup (a
miss), `create`, `write`, `setattr` (`fchmod`), `flush` and `release`: six requests to the host.
Single-threaded, extract takes 5788 ms for 20 906 files, ≈ 277 µs per file in the guest
against ≈ 54 µs natively, so roughly 35–40 µs per request beyond the native cost. Extract is
80 % of the guest's time. Caching cannot remove those requests: they create or change files,
and the host must see them. More threads help both sides about equally (the ratio stays at
5.5–6.8×), so the server is not stuck on a single queue.

**Metadata caching: positive lookups are cached, negative ones are not.** `stat` of an existing
file is served from the guest's dentry and attribute cache and is faster than native (0.21 vs
0.59 µs, no system call into APFS). A missing path costs a full host round trip every time
(17.7 µs vs 0.38 µs, 46×): evidently Virtualization.framework's server answers misses without
a negative entry lifetime, so the guest does not cache them. PLAN.md chapter 5 lists
negative-lookup caching for v1.0; with VZ's server it is not available. Node's module resolution misses a lot (two of
three `node_modules` candidates in this workload), which is why `resolve` is 10× native. Resolve
and scan together are 18 % of the guest's time.

**The bridge costs little time, but forwards a lot.** With the `FSEvents` → inotify bridge on
(as in `hafend`), the median moved from 4468 to 4619 ms (+3 %, within the spread of the runs).
Every file the guest creates comes back from `FSEvents` as a new path; the echo suppression only
recognizes the bridge's own `chmod`s, so each of them is forwarded once (a `chmod` in the guest,
one extra `IN_ATTRIB` for watchers there). The native samples in the shared directory and the
clean-up between samples add the rest of the ≈ 89 000 paths per round.

## What was tried

- **Cache options.** Virtualization.framework has no settings for the file server (no
  attribute or entry timeouts, no DAX window, no cache mode), and the Linux `virtiofs` file
  system accepts only `dax` as an option, which needs a DAX window the device does not offer.
  `hafen-init` mounts with the defaults.
- **Threads** (1, 4, 8): the ratio stays between 5.5× and 6.8×; see above.
- **Guest side.** The VM size (4 vCPUs, 2 GiB) does not limit the workload: the vCPUs wait for
  the host.

## Leads to reach the `npm install` target

None of these is in this change; each needs a decision or an RFC.

1. **Measure a real `npm install`** once containers exist (#44). This workload leaves out
   downloads, decompression and JavaScript, which cost the same in the guest and natively, so a
   real install will show a lower ratio. How much lower is unknown; do not assume it closes the
   gap.
2. **Our own virtio-fs server.** Virtualization.framework's server is the limit: no negative
   entry caching, no DAX, a round trip per operation. A server in `hafend` could set entry and
   attribute timeouts, cache negative lookups and serve reads through a DAX window. Whether a
   custom virtio device is possible on macOS 14+ (or only on newer releases) needs a spike, and
   emulating our own device inside Virtualization.framework goes beyond ADR-004, so it is an
   RFC.
3. **Negative dentry caching in the guest kernel** for virtiofs (a small patch to the FUSE
   client to keep negative entries for a short time). Would remove most of `resolve`'s cost
   (≈ 7 % of the total), not the extract cost. Risk: a file created on the host stays invisible
   to the guest until the entry expires, unless the bridge invalidates it.
4. **Sync mode** (a guest-local copy kept in sync with the host): the "later" tier in PLAN.md
   chapter 5, out of scope for v1.0.

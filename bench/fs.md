# Bind mounts over virtiofs: results and analysis

Results of `cargo xtask bench-fs` (synthetic, below the daemon) and `bench/npm-install.sh`
(a real `npm ci` in a container on `hafend`), #43. What is measured and how: `methodology.md`,
sections "Bind mounts over virtiofs" and "Real `npm ci` on a bind mount". SLOs (PLAN.md,
chapter 4): reading 1 GB from a bind mount **≥ 2 GB/s**, `npm install` on a bind mount
**≤ 1.5× native**.

## What exists of the bind mount path today

| Hop | v1.0 design | Today | Measured |
|---|---|---|---|
| 1. Host directory → VM | virtiofs, Virtualization.framework's file server (ADR-004) | `SharedDirectory` in `hafen-vmm`; `hafend` shares `/Users` by default | **yes** |
| 2. Guest mount | `hafen-init` mounts the share at the same path | `MountShares` | **yes** (at `/mnt/bench`) |
| 3. Bind mount into the container | `-v /Users/me/app:/app` through the container's mount namespace | works (#41) | **yes**, by `bench/npm-install.sh` (below); `bench-fs` works on the guest mount directly |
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
keep the file in its own page cache between reads (warm ≈ cold). The FUSE client drops a file's
pages on every open without `FOPEN_KEEP_CACHE`. `mincore` on the Mac shows exactly that, so
Apple's server evidently does not set the flag (inferred, see "Read-ahead for virtiofs shares"
below). That costs nothing against the SLO.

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

## Real `npm ci` (`bench/npm-install.sh`)

### Run

| | |
|---|---|
| Date | 2026-12-15, 20:58–21:03 UTC |
| Host | Mac17,9, Apple M5 Pro (18 cores), 64 GiB, macOS 27.2, APFS on the internal SSD |
| Load | **not quiet:** load average 11–21 during the run (other builds on the same Mac) |
| Revision | `c9f7d96` plus the changes of #43 (`hafen-init` share fix; no change to the file path) |
| Input | `docs/package-lock.json` of `c9f7d96`, SHA-256 `0357f0f0…a3a19` (394 packages); installed tree 11 669 files, 1 179 directories, 13 links, 155 MB |
| Node / npm | v26.15.0 / 11.21.3 on both sides; image `node@sha256:4a580776…119ba2f` (`node:26.15.0-bookworm-slim`) |
| Guest | Linux 6.18.68-hafen (stock config), `hafend`'s default VM (2 vCPUs, 1 GiB), file change bridge on |
| Samples | 10 per side after 1 warm-up round, alternating; every sample produced the same tree |

Full lockfile hash: `0357f0f077dfaadfd4d60850d46a7fb3814328cd6095bbe60e2da3b4741a3a19`.

### Results

| Side | Median | Best | Worst | Ratio | |
|---|---|---|---|---|---|
| `native` | **1568 ms** | 1232 | 2782 | – | `npm ci` on the Mac, same packages (`--os linux …`) |
| `container` | **7848 ms** | 5480 | 11 168 | **5.01×** | `node_modules` on the bind mount: **the SLO** |
| `container-volume` | 2213 ms | 2007 | 2714 | 1.41× | workaround, not the SLO: `node_modules` in a named volume |

| SLO | Target | Measured | Verdict |
|---|---|---|---|
| `npm install` on a bind mount (real `npm ci`) | ≤ 1.5× native | **5.01×** (7848 / 1568 ms) | **missed** |

The ratio moves with the Mac's load, because the container side waits on Apple's file server
much more than native npm waits on APFS: in the earlier runs of the same day it was 3.29×
(load ≈ 17, interleaved A/B below), 4.6–5.7× (load 20–35) and 3.2–5.5× (load 8–15, the vCPU
runs). The bind mount side spread from 5.5 to 11.2 s in this run, native from 1.2 to 2.8 s. A
measurement on a quiet Mac remains open. None of these runs achieved 1.5×.

**The workaround** (`-v "$PWD:/app" -v modules:/app/node_modules`) puts `node_modules` on the
VM's disk instead of the Mac: 1.41× native here (2.0–2.7 s), with the project files still on the
bind mount. The packages are then not visible on the Mac (editors, `node_modules/.bin` tools
run on the Mac). It is a usage recommendation, not a fix for the bind mount.

### Where the time goes

A traced install (`--trace`, same run) sends **171 963 FUSE requests** to Apple's server,
≈ 14.7 per installed file, each one synchronous for the calling thread; at least one is in
flight for 82 % of the run:

| Opcode | Count | Per file | Failed | Mean (traced) | Why |
|---|---|---|---|---|---|
| `LOOKUP` | 49 533 | 4.2 | 25 735 `ENOENT` | 97 µs | path walks; misses are never cached |
| `WRITE` | 29 030 | 2.5 | | 110 µs | file contents (no write-back cache) |
| `GETXATTR` | 20 867 | 1.8 | all `ENODATA` | 109 µs | the kernel checks `security.capability` before each write |
| `GETATTR` | 18 223 | 1.6 | | 91 µs | times are invalid after a write |
| `SETATTR` | 14 327 | 1.2 | | 112 µs | `chmod`/`utimes` by npm's tar |
| `CREATE` | 11 669 | 1 | | 182 µs | |
| `RELEASE`, `FLUSH` | 11 693 each | 1 + 1 | | 120 / 83 µs | every `close`; virtiofs makes `RELEASE` synchronous |
| others | 4 921 | | | | `STATX`, `MKDIR`, directory reads, `SYMLINK`, `READ` |

Measured with a kprobe on `fuse_change_entry_timeout`: Apple's server answers lookups with an
**entry and attribute timeout of 1 s**. Inferred from the trace (the `INIT` reply itself was
not captured): it does not enable `WRITEBACK_CACHE` (writes go out synchronously, attributes
are fetched again after them) or `HANDLE_KILLPRIV_V2` (which makes the kernel set `SB_NOSEC`;
forcing `SB_NOSEC` in the experiment below removed 9 000 `GETXATTR`s, so it was not set), and
it implements `FLUSH` (the kernel stops sending it after an `ENOSYS`). Virtualization.framework
has no setting for any of this.

The guest's CPUs are not the limit: 31–50 % busy on 2 vCPUs during the bind mount install
(`cpu_busy`), 55–66 % for the volume install, which does the same CPU work faster.

### Synthetic vs. real

`cargo xtask bench-fs -s virtiofs-npm,native-npm -n 10` right after the real run (21:03–21:06
UTC, load average 15–23, its own VM with 4 vCPUs and 2 GiB):

| Workload | Guest | Native | Ratio |
|---|---|---|---|
| synthetic (`bench-fs`, 1500 packages, 20 906 files, 4 threads) | 9049 ms (extract 7437 / resolve 692 / scan 889) | 972 ms | **9.31×** |
| real `npm ci` (`npm-install.sh`, 394 packages, 11 669 files) | 7848 ms | 1568 ms | **5.01×** |

Both miss the target by far. The real install's ratio is lower, as expected: npm also reads and
decompresses tarballs from its cache, checks integrity and runs JavaScript, which costs the same
in the guest and natively, and it writes fewer, larger files. The synthetic workload stays the
pessimistic bound and the cheap regression check; the real install is the SLO's measure. (The
synthetic ratio was 6.76× at load 4.8–6.4 in the first run above; both depend on the load.)

### Guest-side experiments (not shipped)

To see what the guest can do against Apple's server, an experimental kernel (the pinned one
plus runtime switches in `fs/fuse`, all off by default; not in the repository) was measured
with `--variant`: one VM, every round the native install and one container install per
variant, 5 rounds, load average ≈ 17 (21:20–21:24 UTC):

| Variant | Median | Ratio | Requests |
|---|---|---|---|
| native | 1425 ms | – | – |
| stock behavior | 4695 ms | 3.29× | 171 001 |
| asynchronous `RELEASE` + `SB_NOSEC` (cache the absent `security.capability` until the next attribute refresh) | 4905 ms | 3.44× | 161 310 |
| + negative entries cached for 1 s | 4585 ms | 3.22× | 147 277 |
| + entry/attribute timeouts raised to 10 s | 4634 ms | 3.25× | 146 790 |

They remove up to 14 % of the requests and **do not change the time** beyond the spread of the
samples. Longer timeouts remove almost nothing: most lookups are for names the guest has not
seen before, not expired ones. What remains are the requests that create and change files,
whose number only the server decides. Negative caching would also need an invalidation from
the file change bridge (a file created on the Mac after a miss would stay invisible), which is
not worth its risk without a gain. Nothing of this is shipped.

**More vCPUs:** 6 instead of 2 (a temporary build, same kernel, alternating runs of 3 samples)
gave 8035 / 6840 ms against 8111 / 7540 ms; the guest was 15–17 % busy with 6 vCPUs and
26–48 % with 2. No gain.

## Spike: Hafen's own FUSE server (RFC 0001), Linux measurements

**Linux results only.** This section was measured on a Linux workstation, not on a Mac: no VM,
no vsock and no Apple server. The experimental server (`crates/hafen-fuse`) was mounted with
the Linux kernel's own FUSE client. What carries over to the Mac is the **number of synchronous
requests per file**, which the server's choices decide. The times do not carry over: a local
FUSE request costs a few µs here, while one to Apple's server costs ≈ 50–180 µs (above). The
Mac acceptance run is prepared in [RFC 0001](../rfcs/0001-own-file-server.md) but **has not
been run**.

### Run

| | |
|---|---|
| Command | `bench/fuse-linux.sh --node <node-v26.15.0>/bin -n 10 --warmup 1 --read-mib 1024 --relay --out …` |
| Date | 2026-12-16, 17:09–17:16 UTC |
| Host | AMD Ryzen 7 PRO 8700GE (8 cores, 16 threads), Linux 6.12.121 x86_64 (Debian 13); the scratch directory and the host side of every share on tmpfs |
| Load | load average 0.04 at the start. Other sessions share this machine, and a short `cargo test` overlapped npm round 10, so that round may be disturbed |
| Revision | `c320943` plus the uncommitted changes of #43 |
| Workload | `docs/` at `c9f7d96`, Node 26.15.0, npm 11.21.3, `npm ci --offline` from a warm cache, lockfile `0357f0f0…a3a19`. Every side runs as root in a user namespace (`unshare -rm`) |
| Check | after every sample the tree is listed with the mode, size, link target and SHA-256 of every file. **All 70 samples produced the same tree**: 11 669 files, 1 179 directories, 13 links, 161 443 852 bytes |
| Read | one fresh 1 GiB file per sample with a warm host cache, `dd bs=1M` in the mount |

Sides: `native` writes to tmpfs. `fuse:<profile>` serves `/dev/fuse` in the same process,
with 8 worker threads. `relay:<profile>` sends the same traffic through the stream relay that
`hafen-init` uses (`/dev/fuse` ↔ a byte stream ↔ the server). This is the vsock path, here over
a Unix socket pair. The profiles (`hafen_fuse::Profile`):

- `apple` copies what Apple's server does: 1 s entry and attribute timeouts, misses not cached,
  `FLUSH` answered.
- `lean` adds cached misses (1 s), `HANDLE_KILLPRIV_V2`, `FLUSH` answered with `ENOSYS` once,
  and `READDIRPLUS`.
- `notified` is `lean` with 10 s timeouts and `keep_cache`. It is coherent only through
  invalidation.

### Results (median of 10)

| Side | `npm ci` | Ratio | Worst | Synchronous requests per file | Read 1 GiB |
|---|---|---|---|---|---|
| native | 1360 ms | – | 1577 | – | 11.8 GB/s |
| `fuse:apple` | 1816 ms | 1.34× | 2151 | 10.96 | 4.00 GB/s |
| `fuse:lean` | 1708 ms | **1.26×** | 1889 | **7.95** | 4.08 GB/s |
| `fuse:notified` | 1708 ms | 1.26× | 1971 | 7.93 | 4.02 GB/s |
| `relay:apple` | 2253 ms | 1.66× | 2693 | 10.97 | 2.93 GB/s |
| `relay:lean` | 2029 ms | 1.49× | 2380 | 7.93 | 2.96 GB/s |
| `relay:notified` | 1979 ms | 1.46× | 2411 | 7.91 | 2.94 GB/s |

"Synchronous requests per file" counts every request except `FORGET`, `BATCH_FORGET`,
`RELEASE`, `RELEASEDIR`, `INTERRUPT` and `INIT`. Outside virtiofs the guest does not wait for
those. Requests per install, from the server's counters:

| Opcode | `apple` | `lean` | Why it changed |
|---|---|---|---|
| `LOOKUP` | 46 297 | 33 725 | misses cached for 1 s |
| `GETXATTR` | 21 261 | 11 666 | `HANDLE_KILLPRIV_V2`: one `security.capability` per new inode instead of one per write |
| `FLUSH` | 11 693 | 1 | `ENOSYS` once, then the kernel stops sending it |
| `GETATTR` | 5 048 | 3 841 | attributes come with `READDIRPLUS` |
| `WRITE` | 29 814 | 29 814 | |
| `CREATE` | 11 669 | 11 669 | |
| `RELEASE` | 11 693 | 11 693 | asynchronous here; synchronous on virtiofs |
| `MKDIR`, `SETATTR`, `SYMLINK`, directory reads | 2 296 | 2 027 | |

### What the spike found

- **Requests:** `lean` removes 27 % of the synchronous requests: 10.96 → 7.95 per file, 3.0 per
  file fewer. On Linux that saves 6 % of the time (1.34× → 1.26×), because a local request
  costs a few µs. At Apple's ≈ 100 µs per request the saving would be larger, but the Mac
  number is missing. On top of that, `RELEASE` becomes asynchronous on the Mac too: one
  synchronous request per file that virtiofs adds and this transport does not.
- **Write-back cache rejected:** with `FUSE_WRITEBACK_CACHE` the Linux kernel takes neither
  the size nor the mtime of a cached regular file from the server again. It does not even do so
  after `FUSE_NOTIFY_INVAL_INODE`. A file the Mac changes while the guest has it cached keeps
  its old size in the guest (`tests/mount.rs`, `writeback_keeps_a_stale_size`, kernel 6.12).
  That is a silent coherence loss, so the profiles in `hafend` never enable it, and the RFC's
  write-back proposal is withdrawn.
- **Longer timeouts gain nothing:** `notified` (10 s, invalidated from the bridge) is not
  faster than `lean`. This matches the guest-side experiment above. Most lookups are for new
  names, not expired ones.
- **What remains is not the server's choice:**
  - 11 669 `LOOKUP`s are the misses of new files (`lstat` before `open`).
  - ≈ 21 000 `LOOKUP`s come from npm's tar. It calls `mkdir` on the existing parent directory
    for every file. `mkdir` makes the kernel revalidate the dentry with `LOOKUP_EXCL`, which a
    cached entry does not satisfy.
  - `CREATE` and the `WRITE`s carry the data.
  - The ≈ 1 `GETXATTR` per new inode stays even with `HANDLE_KILLPRIV_V2`.
- **The relay costs ≈ 300 ms** per install here: two extra copies and context switches per
  request through the stream. On the Mac, vsock replaces the Unix socket, and its latency per
  request is the first thing to measure.
- **Reading through the transport is slower:** 2.9 GB/s through the relay against 4.0 GB/s
  served directly, and vsock is slower still. `bench/network.md` measures 6–14 Gbit/s, which
  is 0.75–1.75 GB/s. That is below what virtiofs reads today (4.52 GB/s with the release build,
  5.20 GB/s with `bench-fs`). A share on this transport would **read slower** than on virtiofs.
  It therefore cannot reach the read target, and it does not touch virtiofs reads.

### Mac bind-mount smoke test, 2026-12-18

The combined build of PRs #200–#205 passed the VM bind-mount tests with both transports.
One offline install per transport also checked the actual `docs` tree. On the baseline
M5 Pro (macOS 27.3, battery power), each signed release daemon used its own VM and disk.
The host and guest used Node 26.15.0, npm 11.21.3 and the Linux arm64 package selection
with lockfile SHA-256 `9cddd31ff7e6452da334a2d522827abdd6b27da7317cd305951a2d5b320a8eb2`.

| Transport | Native | Container | Container / native |
|---|---:|---:|---:|
| Experimental FUSE | 946 ms | 3,049 ms | 3.22× |
| Default virtiofs | 910 ms | 3,429 ms | 3.77× |

Both runs produced the same 11,659 files, 1,177 directories and 13 links as their native
controls. All four tree manifests, including file content hashes, had the same SHA-256
(`bf4e750059aae96668571b6877285f77b5baf58951748340d11f97e6a75b87ba`).
Reproduce with `bench/npm-install.sh --warmup 0 -n 1 --settle 1 --hafend target/release/hafend`,
adding `--hafend-arg --experimental-fuse-shares` for FUSE. This checks correctness.
One sample per transport on battery cannot establish a performance advantage.

### Verdict for #43

- **`npm ci` ≤ 1.5× native on the Mac:** not shown. The transport removes ≈ 3 of 11 synchronous
  requests per file here; on the Mac add `RELEASE` and possibly `SETATTR`, see the ownership
  question in RFC 0001. With Hafen at 3.72× (3300.6 / 888.2 ms), the target needs about 60 %
  less time. Cutting a quarter to a third of the requests is unlikely to reach it, unless one
  vsock round trip costs much less than one request to Apple's server. Only the Mac run
  answers that.
- **Reading faster:** not reachable with this transport (above). Reads stay on virtiofs. The
  guest-side read-ahead window is now the default (512 KiB), see the next section.
- **Default unchanged:** virtiofs stays the default. The transport exists only behind
  `hafend --experimental-fuse-shares` (see RFC 0001 for profiles).

## Read-ahead for virtiofs shares (#79)

`hafend` asks the guest to raise the read-ahead window of every virtiofs share from the
kernel's 128 KiB to **512 KiB** (`--share-read-ahead-kb`, default 512; `0` keeps the kernel's
window). `hafen-init` sets `/sys/class/bdi/<major>:<minor>/read_ahead_kb` of the mount after
the mount. That BDI belongs to the mount alone and disappears with it. Nothing on the host and
no global guest setting changes.

### Why the window limits virtiofs reads

Kernel 6.18.68, `fs/fuse` and `mm/readahead.c`:

- FUSE gives each mount a BDI with the kernel's default window, 128 KiB. The `INIT` reply can
  only lower it (`process_init_reply`: `min(ra_pages, max_readahead)`), and a large `read(2)`
  does not raise it, because `io_pages` is also 128 KiB. So a reader using 1 MiB chunks gets
  128 KiB of read-ahead.
- `fuse_readahead` turns the window into `READ` requests of at most `max_pages`. With an
  asynchronous-read server they go out in the background, up to `max_background` at a time.
  A wider window keeps several requests in flight to the host instead of about one.
- **Reopening:** `fuse_open` calls `invalidate_inode_pages2` on every open whose reply lacks
  `FOPEN_KEEP_CACHE` (`fs/fuse/file.c`). That Apple's server does not set it is an
  **inference** for this macOS version (27.3), not observed wire traffic. On the Mac, `mincore`
  showed 100 % of a file resident after a full read and 0 % after reopening it. That is the
  behavior of an open without the flag. In the same diagnostic (256 MiB file, kernel window
  128 KiB), a second pass over the same descriptor ran at 25.1 GB/s, against 4.8 GB/s after
  reopening. "Warm" reads in a new process therefore come from the host every time, and the
  window speeds them up as much as cold ones.
- **Ordering:** virtiofs sends `INIT` in the background (`virtio_fs_fill_super` →
  `fuse_send_init`). A window written right after `mount(2)` could be lowered again when the
  reply arrives. `hafen-init` first calls `statfs`, which waits for `INIT`, then writes the
  window, then reads it back. It only raises: a window already at least as large is kept. If
  setting it fails, the share stays mounted with the kernel's window and the guest logs a
  warning. The window changes only speed, never what a read returns. The `share mounted` log
  line shows the window in effect.

**What it does not change:** what is cached, for how long and when it is invalidated. The
entry and attribute timeouts and the invalidation on every open stay with Apple's server. No
write-back cache, no `FOPEN_KEEP_CACHE`, no host setting. Read-ahead only fetches data
earlier for the open file. A file the host changes is read again at the next open, as
before.

### Mac measurements (2026-12-18)

#### This change against stock

Measured by a second session on the baseline Mac17,9 (M5 Pro), macOS 27.3, **on battery**,
with each Hafen VM at 2 vCPUs and 1 GiB:

- **Stock:** release `hafend` of `69c3e7d`.
- **Patched:** release `hafend` with this change (ad hoc signed, SHA-256 `598d0943ce85…`) and
  a freshly built rootfs with the new `hafen-init` (`9e498c50d473…`).
- **Shared by both:** the same guest kernel and the unmodified `hafen bench`, run as
  `hafen bench -s read-cold,read-warm --order interleaved -n 30 --warmup 3` on 1 GiB, with the
  digest-pinned arm64 Python image.

| Scenario | Stock (128 KiB) | This change (512 KiB) | Change |
|---|---:|---:|---:|
| `read-cold` | 4.83 GB/s | **7.21 GB/s** | +49.4 % |
| `read-warm` (after reopening) | 4.31 GB/s | **6.68 GB/s** | +55.1 % |

Medians of 30. p = 3.0 × 10⁻¹¹ for each. `hafend`'s CPU time: 0.27 s stock, 0.28 s with the
change. Both sysfs and the `hafen-init` log line showed 512 KiB. With
`--share-read-ahead-kb 0` the window stayed at 128 KiB.

Both builds passed the same 11 coherence checks on the bind mount:

- host writes of the same size with the mtime set back;
- truncation and append;
- replace by rename: visible after 696 ms with the change, 636 ms stock;
- unlink: visible after 959 ms with the change, 941 ms stock;
- re-creation;
- a guest write seen on the host;
- a read-only share.

The visibility times stay within the 1 s timeouts of Apple's server.

#### Window sweep and first comparison (stock build, window set by hand)

Measured by the same second session on the baseline Mac17,9 (M5 Pro), macOS 27.3, **on battery**.
These runs used the release `hafend` of `69c3e7d` (main, with #200–#205), the stock VM
(2 vCPUs, 1 GiB) and the stock guest kernel. The window was changed **by hand** through the
mount's sysfs file in the VM, not by this change. The sweep ran `hafen bench`'s guest script
directly (`guest.py read`: 1 MiB `read`s, Python, digest-pinned arm64 image), on data already
in the host's page cache. `read-cold` drops the file's guest pages with `POSIX_FADV_DONTNEED`
first. `read-warm` reads it once, then again after reopening.

Window sweep, median GB/s of 7 per window, order rotated:

| `read_ahead_kb` | 1 GiB cold | 1 GiB warm | 256 MiB cold | 256 MiB warm |
|---:|---:|---:|---:|---:|
| 128 (kernel) | 4.85 | 4.44 | 4.97 | 4.48 |
| 256 | 6.11 | 5.51 | 6.29 | 5.52 |
| 384 | 7.10 | 6.27 | | |
| **512** | **7.66** | **6.72** | **7.90** | **6.74** |
| 640 | 7.50 | 6.54 | | |
| 768 | 7.22 | 6.45 | | |
| 1024 | 7.25 | 6.50 | 7.53 | 6.51 |
| 1536 | 6.39 | 5.67 | | |
| 2048 | 6.45 | 5.75 | 7.01 | 6.08 |
| 4096 | | | 5.49 | 4.92 |
| 8192 | | | 4.05 | 3.75 |

Controlled comparison with the window set by hand: `hafen bench -s read-cold,read-warm --order
interleaved -n 30 --warmup 3`, 1 GiB, 128 against 512 KiB:

| Scenario | 128 KiB | 512 KiB | Change |
|---|---:|---:|---:|
| `read-cold` | 4.85 GB/s | **7.20 GB/s** | +48.6 % |
| `read-warm` (after reopening) | 4.42 GB/s | **6.59 GB/s** | +48.8 % |

p = 3.0 × 10⁻¹¹ for each. `hafend`'s CPU time was 0.27 s with both windows. Larger windows
lose again. A plausible cause is more pages in flight than the server and a 1 GiB guest
handle well. This is not measured. 512 KiB is the best measured value and the default.

**Moby subset on the Mac:** Moby v28.5.2's integration tests selected by the names `bind`,
`mount` and published ports (64 tests). They ran against a `hafend` with this guest (and
the adaptive port forwarder of a parallel change) and against `69c3e7d`. Every test had the
same outcome on both: 27 passed, 14 failed (failures that already exist on `69c3e7d`) and 23
were skipped. This is a no-regression check on that subset, not a green full suite.

### Linux control (machine-1, not a Mac)

**Linux results only:** Linux 6.12.121 x86_64, Ryzen 7 PRO 8700GE, no VM, no virtiofs, no
Apple server. The FUSE server of `crates/hafen-fuse` played an Apple-like server: profile
`apple` (no `FOPEN_KEEP_CACHE`, 1 s timeouts), `READ`s limited to 128 KiB, 8 workers and
optionally a delay before each reply. The host file was on tmpfs. The window was raised as
`hafen-init` does it (`statfs`, then the mount's BDI). The reader was the same Python loop
with 1 MiB reads, for the second of two opens of a 1 GiB file. 7 rounds, interleaved, load
average 2.9–3.8 (2026-12-18, 13:42 UTC):

```sh
cargo build --release -p hafen-fuse --example mount
sudo unshare --mount --propagation private target/release/examples/mount --profile apple \
    --max-request-kib 128 --reply-delay-us 30 --read-ahead-kb 512 SHARE MNT -- READER
```

| Reply delay | 128 KiB | 512 KiB | 1024 KiB | 4096 KiB |
|---|---:|---:|---:|---:|
| none | 3.37 GB/s | 4.12 | 3.96 | 3.88 |
| 30 µs | 1.65 GB/s | **3.48** | 3.93 | 3.96 |

The server counted 16 384 `READ`s of 128 KiB per sample, which is 2 GiB for two opens of
1 GiB. The reopen read everything again, as on the Mac. The longer each reply takes, the
more the window gains (2.1× at 30 µs), because it keeps more requests in flight. These times
do not carry over to the Mac.

**Tests:**

- `hafen-init`: the window is validated (virtiofs only, a multiple of 4 up to 16 384), mapped
  to the mount's own BDI, raised and read back, never lowered.
- `hafend`: default 512, `0` and explicit values.
- `crates/hafen-fuse/tests/mount.rs`, `a_raised_read_ahead_window_keeps_host_changes_visible`:
  with an Apple-like server and a 512 KiB window, a reopen reads from the host again. A host
  change in place is visible at once. A replace by rename, a truncation and an extension
  become visible within the 1 s timeouts, as without the window. A second mount keeps 128 KiB.
  The window needs real root, so under `cargo test` (user namespace) the test runs with the
  kernel's window. It passed both ways on machine-1.

### The warm path

A real warm read, from the guest's page cache across opens, needs `FOPEN_KEEP_CACHE` and an
invalidation that is still coherent. Apple's server sets neither. Two ways remain, and
neither is part of this change:

- A guest kernel change: keep the pages on open only if a fresh `GETATTR` (ignoring the
  attribute timeout) shows the same inode, size, mtime and ctime as when they were read.
  That is close-to-open coherence, as NFS has it. It needs protection against changes within
  the timestamp granularity (keep nothing for files changed in the last seconds, like Git's
  "racily clean" check). It would be our first kernel patch.
- Our own server (RFC 0001), which can decide `FOPEN_KEEP_CACHE` with `FSEvents`. Its vsock
  transport reads more slowly than virtiofs cold.

Either way, a 1 GiB file does not fit in the page cache of the default 1 GiB VM. A warm read
across opens can only help files that fit. `hafend --memory-mib` (default 1024, unchanged)
makes 1024 vs 2048 MiB comparisons reproducible. More memory is not a default.

### Experimental: a validated cache in our own server

`hafend --experimental-fuse-shares=validated` tries the second way with no events, delays
or timeouts. It is off by default, only on the experimental FUSE transport, and makes no
claims about latency. The decision is in `crates/hafen-fuse/src/cache.rs`:

- The validator is APFS's data generation (`ATTR_CMN_GEN_COUNT`), read with `fgetattrlist` on
  the open descriptor (`crates/hafen-fs/src/generation.rs`). It changes with every data change
  through any descriptor or hard link, also with restored timestamps. It stays the same on
  `chmod` and is unknown (0) while the file is mapped writable.
- An open keeps the guest's pages only if its descriptor's (device, inode, generation)
  equals a *confirmed* version. A version is confirmed only by a read whose `pread` saw the
  same generation before and after. That read must come on the handle of the open that
  dropped the pages, because only then is the drop known to be done. Any other version,
  unknown generation, guest write or writable open withholds `FOPEN_KEEP_CACHE` until the
  next confirmation. Without a validator nothing is kept.
- The profile caches no entries or attributes (timeouts 0, no negative entries). Every open
  looks the path up again and sees a replacement or a new size at once.

The first version (`hafen-cache-01`) confirmed a version at the open itself. On the Mac, 148 of
2001 synchronized reopens after a hidden 256-byte change returned stale bytes. A parallel
open's keep reply could reach the guest before another open's drop. A replacement behind a
hard-linked alias, and a regrow within the 1 s attribute timeout, were also stale. The
current version fixes all three. See the Mac checks below. The Linux tests
(`tests/mount.rs`, `validated_cache_*`) use a test-controlled generation source. On a local
mount the parallel-open race window is too narrow to hit, so the unit test
`only_a_read_on_the_pending_handle_confirms` checks the rule deterministically.

Limits: the FUSE transport reads cold at ≈ 0.75 GB/s on the Mac, against ≈ 7 GB/s for
virtiofs. The guest only sees virtiofs's own inode numbers, so it cannot cross-check against
the host. A writable mapping on the Mac changes neither mtime nor ctime. A 1 GiB file does not
fit in a 1 GiB VM.

### Experimental: verified backing reads for cold data (`validated+backing`)

The validated cache answers reopens from the guest's pages. A cold read still crosses the
vsock stream, and VZ's vsock carries ≈ 6 Gbit/s from host to guest on one connection and
≈ 7.5 Gbit/s on four (`bench/network.md`). The FUSE transport's cold read of ≈ 0.74 GB/s is
exactly that limit, so more read-ahead, pipelining or more vsock channels cannot get past
≈ 1 GB/s. The bytes need another way into the guest.

`hafend --experimental-fuse-shares=validated+backing` (off by default) adds a second,
read-only virtiofs device per share (`hafenb<N>`). The guest mounts it with the new mount API
(`fsopen`/`fsmount`, read-only, `nosuid`, `nodev`, `noexec`) and attaches the mount to no
path, so only the relay's descriptor reaches it (`crates/hafen-fuse/src/backing.rs`). The
host stays authoritative for every byte:

1. For a `READ` of 64 KiB or more, the host reads the data from the guest's own handle as
   before, inside the validated cache's generation bracket. It then sends a hint instead of
   the data. The hint holds the file's path in the share, the number of bytes read, the
   descriptor's size, mtime and ctime after the read, and an XXH3-128 digest with a fresh
   seed.
2. The host sends a hint only if each component of the path, looked up again now without
   following symbolic links, is still the node it knows, and the last one is the handle's
   file. A file that was renamed, replaced or unlinked, or reached through a moved directory,
   is answered over the stream.
3. The relay opens the path below its backing root with `openat2(RESOLVE_BENEATH |
   RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS | RESOLVE_NO_XDEV)` and `O_NOFOLLOW`, using
   `O_DIRECT` where possible so the backing's data does not fill the guest's page cache. The
   file must be regular, and its size and times must equal the host's exactly, before and
   after the read. Only then are the bytes compared with the digest. The digest is a second,
   independent check, not the only one.
4. On any difference, the relay asks for the data with `HAFEN_READ_DIRECT` and the host sends
   it over the stream. Differences include a stale lookup in the backing, another file,
   different times, a short read or a digest mismatch. So the guest always gets the host's
   bytes, or the read fails exactly as it did before.

Negotiation fails closed. The relay offers backing reads once, with a version, and only if it
mounted the backing. The host sends hints only after accepting that exact version, and only
if it was configured for them. A guest without a backing, or an older guest, never sees a
hint. The relay reads the backing with up to 16 threads per share, started with the first
hint, so an idle share has none. The window is 16 MiB, enough for 16 `READ`s of 1 MiB in
flight. A Mac probe of Apple's server with `O_DIRECT` reads grew with concurrency up to about
12 to 16 reads of 0.5 to 1 MiB. Reopens answered from the validated cache read nothing and
digest nothing.

The second version (`hafen-transport-02`) keeps every check and shortens each `READ`:

- **Early reads.** Once a hint has named a handle's file, the relay starts reading a later
  large `READ` on that handle from the backing as soon as the request goes to the host. The
  host's read and the guest's read then overlap instead of following each other. The early
  bytes are delivered only if the handle, offset and path equal the hint's, the identity
  before and after the read equals the host's, enough bytes were read and the digest matches.
  Otherwise the hint is served by a fresh read, as before. No thread waits for another: the
  hint waits in the request's slot, and whichever side comes second finishes it. A reply
  other than a hint frees the slot. At most 16 early reads are pending per share.
- **XXH3 with SIMD.** Without its `std` feature, `twox-hash` never chooses NEON (or
  AVX2/SSE2) and always runs its scalar code. The feature adds no dependency. On x86-64 here
  it doubled the digest speed for 1 MiB; on arm64 the gain is unmeasured.
- **No allocation per `READ`.** The host's hinted reads use one buffer per worker thread. The
  relay's reads use a pool of at most 32 buffers, freed when the share has no backed file
  open.
- **`O_NONBLOCK` on backing opens.** A FIFO put at the path after the host's checks cannot
  block the open; it is refused as before. Reads of regular files ignore the flag.

Two teardown races, both present before this change, were fixed with it. A reply the host
could no longer deliver because the guest had closed the connection counted as a session
error; it now ends the session like the end of the stream. And a host that went away after
taking `INIT` left the relay waiting in `/dev/fuse` forever; the relay now also wakes when
the host's stream ends, and the mount fails with `ENOTCONN`
(`a_host_lost_after_init_fails_requests_instead_of_hanging`).

When the host session ends it logs, at debug level, the `READ`s, hints and fallbacks
(`backing reads of the session`). The relay logs what became of its hints, including how
many were early (`backing reads of the FUSE relay`).

What it does not change: writes, metadata, `mmap` and the cache decisions all go through our
server as before. The backing device is read-only, and a privileged container could already
read the share through the FUSE mount.

Assumptions still to check on the Mac:

- VZ's virtiofs reports the same size and nanosecond mtime and ctime as the host's `fstat`.
  If it does not, every hint falls back to the stream. The relay logs its counts when the
  share disconnects (`backing reads of the FUSE relay`).
- `O_DIRECT` keeps the backing's pages out of the guest.

Linux tests (`tests/mount.rs`, `backed_reads_*`, with a local directory as the backing) check
matching reads, refusal of everything else (other bytes, a symbolic link, a missing file, a
directory, identical bytes in another file), renamed open files, hidden changes with
concurrent reopens, and concurrent host writes. No Linux throughput figures: a local backing
says nothing about Apple's server. See the Mac measurements below for the combined path.

The alternative, considered and not built: an APFS clone (`fclonefileat`) of the open
descriptor into a private directory, read through its own virtiofs device. It would bind
the bytes to the descriptor without digests, but it needs a host directory outside the
share, cleanup after crashes, and space for each clone's metadata. The clone also reads from
the SSD rather than the host's page cache. It stays a fallback if the backing reads above
reach a ceiling.

## Fewer hand-offs per request (2026-12-21)

The Linux measurements below use a Ryzen 7 PRO 8700GE on Linux 6.12.121, Debian 13, with
a Unix socket in place of vsock. The separate Mac measurements use the actual VM and vsock.

### What a small request cost

A `stat` of a 4-deep path on a `validated` mount is 9 synchronous requests (4 `LOOKUP`, 5
`GETATTR`, zero timeouts). The server spent 0.6 µs (`GETATTR`) to 1.2 µs (`LOOKUP`) on each,
by its own counters. The round trip took 11.1 µs served directly and 21.1 µs through the relay.
The difference was not the host file system. Before this change, a request woke two threads
on the host: the session's reader, which read the request and passed it through a channel,
and then a worker, which answered it. The reader's hand-off was on the critical path of every
request.

### The change

`hafen_fuse::serve` (`crates/hafen-fuse/src/session.rs`) now lets its workers take turns at
the source (leader/follower). The worker holding the source reads one message, releases the
source to the next worker, and answers the message itself. A request wakes only the thread
already waiting for it. `hafend` serves every FUSE share this way, with 8 workers as before,
through `serve_socket`. The guest's relay already had no such hand-off. Nothing else
changes: the same requests and replies, the same profiles, timeouts and checks, and the same
parallelism (up to 8 requests at a time). A message is still read whole before the next one
starts. Barrier acknowledgements and the backing offer are handled before the source is
released, so no later request overtakes them.

How a session ends:

- At the end of the stream, workers answer outstanding requests. Once they join,
  `serve_socket` shuts down writes so that the peer sees EOF even if a notifier still
  holds a duplicate descriptor.
- A read error ends the session with that error.
- A reply that cannot be written, or a panicking worker, ends the session early.
  `serve_socket` then shuts down the socket's receiving side, which wakes a worker blocked
  reading at once, without polling. Replies other workers are writing are not cut off.
- After each read, a worker checks for cancellation before handling a request or error.
  A partial frame caused by a local shutdown cannot mask the original failure.
- A source poisoned by a panic while reading is not read again.
- If no worker can be started, the session fails. If some start, it runs with those.

The generic `serve` has no way to wake a reader blocked inside its source. There, an early
end takes effect when the source next returns.

Also: `StreamSource` and `MessageFd` read a message straight into the worker's buffer. A
1 MiB `WRITE` (host) or `READ` reply (relay) is no longer zeroed or copied once more. On a
stream, as in `hafend`, a worker keeps its buffer between messages only up to a capacity of
64 KiB. A larger one is freed after its message, so an idle session holds no 1 MiB buffers.
`/dev/fuse` needs room for the largest message in every read, so a worker reading it keeps
`MAX_MESSAGE` (1.06 MiB) of capacity. That applies to the Linux bench's direct sides and to
the guest's relay, which has one such buffer. Without this, leader/follower alone lost ≈ 4 %
on 1 MiB writes through the relay (median 1.22 against 1.27 GB/s, 5 rounds). With it, writes
are back at the old build's speed (table below).

A stream that ends inside a length prefix (1–3 bytes) is now an error, not a clean end. A
clean end has no byte of the next message. The normal path still reads the prefix with one
`read`.

Rejected: reading the stream through a 64 KiB buffer (several messages per `read`). It did not
help one thread (153.8 against 155.0 µs per `stat`) and hurt four (45.4 against 40.5 µs), as
in the earlier attempt.

### Results

`bench/fuse-linux.sh --node <node-v26.15.0>/bin --rev 38cc110 --profiles "lean validated"
--relay --baseline <mount example of 38cc110> -n 10 --warmup 1 --read-mib 1024`. The `docs`
lockfile is `9cddd31f…a8eb2`, the same as in the Mac smoke test. Node 26.15.0 and npm 11.21.3
ran on both sides. Every round ran each side once, the old build (`base-`) right before the
new one. Load average was 1.1–2.7, with other sessions on the machine. **All 90 samples
produced the same tree**: 11 659 files, 1 177 directories and 13 links, with modes, link
targets and the SHA-256 of every file.

| Side | Old build | This change | New / old per round | Faster in |
|---|---:|---:|---:|---:|
| native | 1211 ms | | | |
| `fuse:lean` | 1531 ms (1.26×) | 1487 ms (1.23×) | 0.979 (0.929–1.011) | 9 of 10 |
| `relay:lean` | 1814 ms (1.50×) | **1714 ms (1.42×)** | **0.949** (0.918–0.987) | 10 of 10 |
| `fuse:validated` | 4095 ms (3.38×) | 3393 ms (2.80×) | 0.836 (0.814–0.847) | 10 of 10 |
| `relay:validated` | 6483 ms (5.35×) | **5668 ms (4.68×)** | **0.873** (0.867–0.885) | 10 of 10 |

Medians of 10. The quartiles of the two `relay` sides do not overlap: lean 1793–1828 against
1702–1747 ms, validated 6466–6504 against 5661–5685 ms. The synchronous requests per file are
unchanged: 7.93 (`lean`) and 69.69 (`validated`).

| Per request (`stat` loop, 20 000 per sample, 7 samples) | Old build | This change |
|---|---:|---:|
| served directly, 1 thread | 100.0 µs per `stat` (11.1 µs per request) | 69.0 µs (7.7 µs) |
| through the relay, 1 thread | 189.6 µs (21.1 µs) | **158.0 µs (17.6 µs)** |
| through the relay, 4 threads | 47.9 µs | 40.7 µs |

Large files, `lean` profile, 1 GiB in 1 MiB blocks, host on tmpfs. The read medians come from
the 10 rounds above, the write medians from 5 extra rounds:

| | Old build | This change |
|---|---:|---:|
| read, through the relay | 3.24 GB/s | 3.39 GB/s |
| read, served directly | 4.20 GB/s | 4.51 GB/s |
| write, through the relay | 1.30 GB/s | 1.28 GB/s (within the spread: 1.27–1.33) |

Reads do not get slower. Virtiofs reads, the default and the read SLO, do not use this code.

The failure handling (`serve_socket`, control messages under the source's lock, the checks
after reading) was measured again against the first version of this change. That ran 6
rounds through the relay, plus 5 `stat` samples. `relay:lean` took 1729 against 1711 ms
(quartiles 1692–1749 against 1695–1729), `relay:validated` 5668 against 5644 ms, and `stat`
157.7 against 156.7 µs. The differences are within the spread, and all samples produced the
same tree.

### Mac measurements on battery (2026-12-21)

A signed release build on an M5 Pro, macOS 27.3, 64 GiB, compared the change against
`38cc110` with matching options and each build's own guest. The standard configuration
still uses virtiofs. These results cover experimental profiles on one machine.

| Offline `npm ci`, `lean`, 2 vCPUs and 1 GiB | `38cc110` | Candidate |
|---|---:|---:|
| Elapsed time, median | 3009.29 ms | 2933.40 ms |
| Host `hafend` CPU time, median | 3195.64 ms | 2784.11 ms |

Ten measured rounds after one warm-up, alternating the two builds. The candidate used
less daemon CPU time in all ten rounds (12.9% lower median). This excludes VM CPU time.
It finished sooner in eight rounds, with a 2.5% lower median elapsed time. The project
comparison returned p = 0.162 for elapsed time. The sample falls short of the 30 rounds
for a regression decision. The install still took 3.20× the native median of 915.38 ms.
The 1.5× target is 1373.07 ms. Standard virtiofs took 3091.88 ms.

Node 26.15.0 and npm 11.21.3 used the same pinned cache and lockfile, offline, with scripts,
audit and funding disabled. The native and Hafen trees matched including permissions,
11,659 files, 1,177 directories and 13 symbolic links.

A separate `validated+backing` install run stopped when the Mac left its nominal thermal
state. It contributes no timings. Across seven completed installs including warm-up, the
candidate averaged 814,559 `LOOKUP` and `GETATTR` calls per install (91.4% of requests).
`lean` averaged 57,854 over eleven installs. The counts include setup and cleanup.
This suggests investigating metadata round trips while keeping host changes visible.

| 1 GiB read, median | `38cc110` | Candidate | p, duration |
|---|---:|---:|---:|
| `lean`, first pass | 0.74 GB/s | 0.75 GB/s | 0.258 |
| `lean`, reopen | 0.74 GB/s | 0.74 GB/s | 0.264 |
| `validated+backing`, first pass | 8.61 GB/s | 8.47 GB/s | 0.217 |
| `validated+backing`, reopen | 34.04 GB/s | 33.95 GB/s | 0.579 |

The read driver interleaves 30 samples after three warm-ups per case. The first pass
requests eviction of guest file pages. The host can still cache the file. The second pass
reopens it. `lean` uses 2 vCPUs and 1 GiB, `validated+backing` uses 4 vCPUs and 2 GiB.
Compare the two builds within each row. The high reopen rate was already present on
`38cc110`. Standard virtiofs reached 7.48 and 7.03 GB/s in the backing run.

All 20 VM tests passed, as did 25 bulk checks and 28 cache checks per profile. All 977
parallel opens in the backing test matched the expected data and size. In a selected
Moby v28.5.2 suite against `lean` the same 27 cases passed, 14 failed and 23 skipped on
both builds. Setup stubbed `GET /plugins`. Full conformance and AC acceptance remain open.

### Remaining Mac acceptance on external power

Use a quiet Mac, signed releases of both builds and the matching guest for each.

1. Run `cargo xtask vm-test` to check bind mounts with both transports.
2. For each build, run `bench/npm-install.sh -n 10 --warmup 1 --hafend <hafend> --hafend-arg
   --experimental-fuse-shares --out <side>.json`. Then repeat with
   `--hafend-arg --experimental-fuse-shares=validated+backing`. Alternate the builds, and use
   one VM per run with private `--socket`, `--docker-socket`, `--state` and
   `--containers-dir`.
3. Repeat the coherence checks for #79 and run `hafen bench -s read-cold,read-warm` on
   each FUSE profile.

Default virtiofs is not touched by this change and needs no new run.

## Reopening files larger than the guest's memory (`validated+backing`, 2026-12-21)

The validated cache keeps a file's pages across opens, and the 34 GB/s reopen measured above
needed 4 vCPUs and 2 GiB. The default VM has 2 vCPUs and 1 GiB. There, a 1 GiB file cannot
stay cached: a sequential pass evicts its own beginning before it reaches the end (LRU). Every
reopen then reads the whole file again and also pays for the reclaim. More memory is not a
default (`--memory-mib`), so the change works within the default memory.

### The change

The guest's relay (`crates/hafen-fuse/src/backing.rs`, `Retention`, and `relay.rs`) only acts
on files that the backing serves (`validated+backing`). When the first hint of an open tells it
the file's size, and that size is at least 64 MiB and larger than the memory available right
then, the relay keeps a prefix of half that memory. It drops the pages of a sequential reader
beyond the prefix once they are 64 MiB behind the furthest `READ`. That is twice the 16 MiB
read-ahead window of these shares, since asynchronous read-ahead runs up to two windows ahead.
When the handle is released, it drops what that reader read beyond the prefix. The available
memory is `MemAvailable`, further limited by each cgroup v2 memory limit of the relay: the
room left plus its reclaimable page cache. The prefix is fixed per node while the relay
remembers the node (up to 1024), so reopens keep and drop the same pages.

- Drops use `FUSE_NOTIFY_INVAL_INODE` with a byte range. They run on a thread of their own,
  started with the first drop, because the kernel waits for pages still being read and no
  thread that forwards requests or replies may block there. At most 16 ranges wait. A range
  that does not fit is skipped, which only costs memory.
- A `READ` more than 64 MiB behind the furthest one, or beyond it, marks the handle as not
  sequential, and nothing more is dropped for it. Files that fit the memory, files under
  64 MiB and handles whose size no hint has told are left alone. Without a memory figure,
  nothing is dropped.
- Dropping pages never adds or keeps any. What a reader sees is still decided by the host
  (`cache.rs`: `FOPEN_KEEP_CACHE` only for a confirmed data generation), and no rule depends
  on a drop arriving. The only side effect of the notification is that the node's cached
  attributes are dropped too. Under `validated` they are not cached anyway (timeouts 0).
- The relay logs the drops with its other counts when the share disconnects (`drops`,
  `dropped_bytes` in `backing reads of the FUSE relay`).

When the relay ends (unmount or host gone), it stops the drop thread before it closes its
descriptor of `/dev/fuse`. Queued drops are discarded, a write in progress finishes, and the
thread is joined. A failed write (the connection is gone) ends the thread by itself, and no
later drop starts another.

Open limit, shared with host invalidations on the notification thread: the kernel holds a
drop until pages whose `READ` is still in flight are filled. If the host goes away at that
moment, the write and the relay's join wait with it. Drops only cover ranges at least 64 MiB
behind the reader, whose `READ`s were answered long ago, unless another reader of the same
file is reading them again.

Tests:

- `relay.rs` covers the drop thread: stopping discards queued drops and lets a held write
  finish, a full queue skips drops, a failed write ends the thread, and nothing restarts it.
- `backing.rs` covers the pure rules: prefix, lag, steps, release, a reopen keeping the same
  prefix, files that fit, small files, unknown memory, non-sequential readers, the bound on
  nodes, the notification's layout and the parsing of `/proc/meminfo` and cgroup files.
- `tests/mount.rs` uses the kernel's FUSE client and a relay told to assume 48 MiB of memory:
  - `retained_reads_keep_a_prefix_of_a_file_larger_than_memory`: a 128 MiB file reads part
    again on each reopen, the same amount every time, while one that fits stays cached whole.
  - `retained_reads_see_every_host_change`: each change is seen on the next open, and the
    prefix is kept again afterwards. The changes are a hidden write in the prefix, a hidden
    write beyond it, a hidden write through a hard link, a replacement by rename with the old
    mtime (an open alias keeps the old file), and a truncation and regrowth with the old
    mtime. No notifier is installed, so no host invalidation reaches the guest, as if all
    were lost.
  - `retained_reads_with_hidden_changes_and_concurrent_reopens`: four threads reopen and read
    while the host changes the file in hidden ways. Drops race the other readers' `READ`s
    and replies in flight. No read returned stale bytes.

### Linux proxy measurements

**Linux results only:** Ryzen 7 PRO 8700GE, Linux 6.12.121 (MGLRU on), no VM, no virtiofs,
no vsock. `bench/fuse-reopen.sh` runs the `reopen` example
(`crates/hafen-fuse/examples/reopen.rs`) of two builds: `93e37be` unchanged and this change,
with the identical example. Each run mounts a `validated` server with backing reads through
the relay. The backing is the tmpfs share itself, and a stand-in generation is used (inode,
size, mtime, ctime). Each file runs in its own memory cgroup (`MemoryMax=768M`, no swap) as
the stand-in for a 1 GiB guest, since the page cache is charged to the reader. The relay found
its limit in the same cgroup. Each run read its file 4 times, in 1 MiB `read`s: the first
pass cold, then 3 reopens. Only the `read` calls were timed. Every pass hashed its bytes
against the host file, and all 280 passes matched. 7 rounds, the order alternating. Other
sessions loaded the machine (load average 6.9–7.2). The kernel's 128 KiB read-ahead applied,
because sysfs needs real root.

```sh
bench/fuse-reopen.sh --base <reopen of 93e37be> --candidate target/release/examples/reopen \
    --memory 768M --sizes "64 256 640 768 1024" --passes 4 -n 7
```

| File | Reopen, `93e37be` | Reopen, this change | Change | `READ`s per reopen | Cached at open | cgroup peak |
|---|---:|---:|---:|---:|---:|---:|
| 64 MiB | 9.89 GB/s | 9.59 GB/s | within noise¹ | 0 → 0 | 64 → 64 MiB | 69 → 69 MiB |
| 256 MiB | 9.84 GB/s | 9.54 GB/s | within noise¹ | 0 → 0 | 256 → 256 MiB | 262 → 261 MiB |
| 640 MiB (fits) | 10.43 GB/s | 10.64 GB/s | within noise¹ | 0 → 0 | 640 → 640 MiB | 647 → 646 MiB |
| 768 MiB (just over) | 2.00 GB/s | **4.02 GB/s** | ×2.01 | 6151 → 3088 | 762 → 446 MiB | 768 → 461 MiB |
| 1024 MiB | 1.87 GB/s | **3.47 GB/s** | ×1.85 | 8192 → 5136 | 761 → 445 MiB | 768 → 461 MiB |

Medians of 21 reopens per side. ¹ Files that fit take the identical path on both builds,
with no `READ` at all and no drop. Their interquartile ranges overlap: 64 MiB 8.83–10.11
against 9.40–9.80 GB/s, 256 MiB 9.25–10.02 against 9.27–10.30. For 1 GiB they do not:
1.77–1.90 against 3.30–3.58. `READ`s are 128 KiB. Without the change, every reopen of the
two large files read the whole file again, slower than the first pass (2.29 GB/s for 1 GiB),
although 761 MiB of it was cached: the pages it reached had already been evicted. With the
change, the first 382 MiB hit, and the file never fills the cgroup. The first pass did not
get slower (1 GiB: 2.29 against 2.51 GB/s).

With `MemoryMax=1536M` as a 2 GiB stand-in, a 1 GiB file fits. Both builds kept it whole and
read nothing on reopen: 9.55 against 9.50 GB/s, interquartile ranges 9.47–9.61 and 9.43–9.65,
15 reopens each. So the 4 vCPU / 2 GiB result above stays as it was.

What carries over to the Mac: the share of the file a reopen reads again, and the memory. The
times do not. On the Mac, a hit runs at the guest's page cache speed (≈ 34 GB/s above) and a
miss at the backing's cold speed. In a 1 GiB VM the prefix will be smaller than here, because
`MemAvailable` is lower than 768 MiB.

Not tried, and left as levers: a prefix larger than half the available memory, which means
more hits and less room for everything else, and a lag that follows the mount's actual
read-ahead window.

### Mac acceptance (open)

On a quiet Mac on external power, use signed release builds of both sides. Each build needs
its own guest (`cargo xtask rootfs`), because the relay runs in `hafen-init`. Three private
`hafend`s run with the same CLI and the same resources (`--cpus 2 --memory-mib 1024`) and share
the same directory:

- `virtiofs`: this change, default virtiofs;
- `candidate`: this change, `--experimental-fuse-shares=validated+backing`;
- `base`: `93e37be` with its own guest, `--experimental-fuse-shares=validated+backing`.

```sh
W=$HOME/.hafen/bench/reopen43; mkdir -p "$W"
start() { # NAME HAFEND ROOTFS-DIR [EXTRA...]: private sockets, state, disk; one share
  local r=/tmp/hr43-$1; mkdir -p "$r"
  "$2" --socket "$r/d.sock" --docker-socket "$r/docker.sock" --state "$r/state/hafen.db" \
    --containers-dir "$r/containers" --mac-file "$r/mac" --data-disk "$r/data.img" \
    --data-template "$3/data.ext4" --rootfs "$3/rootfs.erofs" --kernel target/kernel/Image \
    --console-log "$r/console.log" --cpus 2 --memory-mib 1024 --share "$W" "${@:4}" \
    >"$r/hafend.log" 2>&1 &
}
start virtiofs  target/release/hafend      target/rootfs
start candidate target/release/hafend      target/rootfs      --experimental-fuse-shares=validated+backing
start base      ../hafen-93e37be/target/release/hafend ../hafen-93e37be/target/rootfs \
                --experimental-fuse-shares=validated+backing
# wait until each /tmp/hr43-*/docker.sock answers /_ping, then per size:
for mib in 64 256 1024; do
  target/release/hafen bench --work-dir "$W" -s read-cold,read-warm --read-mib "$mib" \
    -n 30 --warmup 3 --baseline candidate -o "bench/results/reopen43-$mib.json" \
    --engine virtiofs=unix:///tmp/hr43-virtiofs/docker.sock \
    --engine candidate=unix:///tmp/hr43-candidate/docker.sock \
    --engine base=unix:///tmp/hr43-base/docker.sock
  target/release/hafen bench versus --baseline candidate "bench/results/reopen43-$mib.json"
done
# stop the three hafends, then:
grep "backing reads of the FUSE relay" /tmp/hr43-candidate/console.log /tmp/hr43-base/console.log
```

`hafen bench` checks the file's SHA-256 as each container sees it, and interleaves the
engines. `read-warm` is the reopen. `versus` compares `candidate` with each other engine
(Mann-Whitney U, α = 0.01, 30 samples). It is accepted when all of the following hold:

1. For 1 GiB, `candidate` beats `base` on `read-warm`.
2. For 64 and 256 MiB, `versus` gives no verdict that `candidate` is slower than `base`.
3. The candidate's relay log shows `drops` > 0, `digest` = 0 and `identity` = 0.
4. `cargo xtask vm-test` passes, including the cache checks of both FUSE profiles.

The gap to `virtiofs` is reported as measured. If two or three VMs cannot run at once, run
the sides one after another in at least three alternating repeats.

## Fewer lookups: cached names and names answered in the guest (2026-12-26)

Experimental, off by default, issue #43. Linux measurements only (Ryzen 7 PRO 8700GE, Linux
6.12.121, Debian 13, a Unix socket in place of vsock). **No Mac run exists for this change;
the 1.5× target is not claimed.**

### Where the requests of an install came from

Per install of the `docs` lockfile (11 659 files, 1 177 directories), through the relay, at
`bdfaef1`:

| Profile | `LOOKUP` | `GETATTR` | `CREATE` | `WRITE` | `MKDIR` | Synchronous per file |
|---|---:|---:|---:|---:|---:|---:|
| `lean` | 33 685 | 3 691 | 11 659 | 21 252 | 1 178 | 6.21 |
| `validated` | 355 846 | 401 447 | 11 659 | 21 252 | 1 178 | 67.95 |

A trace of the `lean` lookups by kind:

- ≈ 20 200 asked again for a directory the guest already knew, inside its 1 s timeout. npm
  makes every directory with `mkdir -p`. `mkdir` of a name that exists looks it up with
  `LOOKUP_EXCL`, and the kernel does not trust a cached entry for that.
- ≈ 13 100 were the first lookup of a name that did not exist: one before each `CREATE`
  (11 659) and one before each `MKDIR` (1 178). The kernel asks before it creates.
- The rest found something new.

`validated` has zero timeouts, so every path component of every call costs a `LOOKUP` and a
`GETATTR`.

### The two changes

**`validated+names`** (`Profile::validated_names`): names, misses and the attributes of
directories are trusted for 1 s, as in `lean`. The attributes of files are not trusted at
all, so every `stat` and every open of a file still asks the host, which is what the validated
page cache needs. A file replaced on the host is still seen at once: `OPEN` and `GETATTR`
check the inode behind the name and answer `ESTALE`, and the guest looks the path up again.
Two rules keep that true with hard links, where the node of a file follows the name looked
up last. A file with more than one link gets no entry timeout (as in `validated`). A name
that got a sibling after the guest cached it is checked too; if another file is behind it,
the node answers `ESTALE` until that entry has expired, which fails an open through the other
name for at most 1 s rather than hand out the old file. What is bounded by 1 s or by the
FSEvents invalidation instead of seen at once, as in `lean` and on virtiofs: a new name where
the guest cached a miss, and a renamed or replaced parent directory.

**`+relay`** (`lean+relay`, `validated+names+relay`; `crates/hafen-fuse/src/names.rs`): the
relay in the guest answers a `LOOKUP` itself when it can prove the answer, and passes
everything else on:

- A directory the host answered for less than the entry timeout ago, under the same parent
  and name, gets the same entry again, with the time that is left. Its attributes are
  included only if the host sent them after every change the relay has seen pass for that
  directory. For that, the host puts the directory's fresh attributes (`HAFEN_ATTR`) in
  front of the reply of every request that changes a directory, under the same lock as the
  reply.
- A name inside a directory that the guest itself made through this mount less than the
  negative timeout ago is a miss, unless the relay saw it made, listed or looked up since.
  The host learns of no such miss. For each one, the relay puts an `INVAL_ENTRY` in front of
  the next host invalidation of that directory, so the guest's negative entry is dropped
  with it.
- Host invalidations (`INVAL_ENTRY`, `INVAL_INODE`) drop what the relay knows before they
  reach the kernel. A reply that is older than an invalidation is not learned from.
- The relay subtracts the references it handed out itself from the `FORGET`s it passes on,
  so the host's node count stays exact.
- Its tables are bounded. Beyond the bound it stops answering and only keeps the `FORGET`
  bookkeeping.

The relay offers this after `INIT` (`HAFEN_NAMES_READY`), and the host grants it only for a
`+relay` profile. An old host ignores the offer, an old relay never offers. Nothing changes
for the other profiles: `lean` and `validated` send the same requests as before (table
below).

### Results

`bench/fuse-linux.sh --node <node-v26.15.0>/bin --rev 38cc110 --relay --direct-off -n 10
--warmup 1 --read-mib 0`, once with `--profiles "lean validated" --baseline <mount example of
bdfaef1>` and once with `--profiles "lean lean+relay validated+names validated+names+relay"`.
Lockfile `9cddd31f…a8eb2`, Node 26.15.0, npm 11.21.3. Load average 2.3–4.6 from other
sessions on the machine. **All 100 samples produced the same tree** (11 659 files, 1 177
directories, 13 links, with modes, link targets and SHA-256 of every file).

Unchanged profiles against `bdfaef1`, medians of 10 (min–max):

| Side | `bdfaef1` | This change | Synchronous per file |
|---|---:|---:|---:|
| native | 1310 ms | | |
| `relay:lean` | 1811 ms (1723–1839) | 1806 ms (1746–1874) | 6.21 → 6.21 |
| `relay:validated` | 6555 ms (6484–6597) | 6543 ms (6522–6588) | 67.96 → 67.96 |

New profiles, medians of 10 (min–max), native 1317 ms in this run:

| Side | Time | × native | Requests at the host per file | Answered by the relay per file |
|---|---:|---:|---:|---:|
| `relay:lean` | 1804 ms (1773–1886) | 1.37 | 6.21 | |
| `relay:lean+relay` | **1648 ms** (1588–1697) | 1.25 | **3.62** | 2.61 |
| `relay:validated+names` | 1854 ms (1815–1908) | 1.41 | 7.20 | |
| `relay:validated+names+relay` | **1705 ms** (1684–1754) | 1.29 | **4.62** | 2.61 |

Per opcode and install (requests that reached the host):

| Opcode | `lean` | `lean+relay` | `validated` | `validated+names` | `validated+names+relay` |
|---|---:|---:|---:|---:|---:|
| `LOOKUP` | 33 685 | 3 311 | 355 851 | 33 686 | 3 288 |
| `GETATTR` | 3 672 | 3 941 | 401 452 | 15 289 | 15 586 |
| `WRITE` | 21 252 | 21 252 | 21 252 | 21 252 | 21 252 |
| `CREATE` | 11 659 | 11 659 | 11 659 | 11 659 | 11 659 |
| `MKDIR` | 1 178 | 1 178 | 1 178 | 1 178 | 1 178 |
| answered by the relay: directories | | 17 565 | | | 17 593 |
| answered by the relay: misses | | 12 810 | | | 12 804 |

`validated+names` pays one `GETATTR` more per new file than `lean` (the permission check at
the open finds the file's attributes untrusted). That is the price of the validated cache
with file attributes that are never stale.

These are Linux times with a Unix socket. A request costs more on the Mac (vsock and the VM
exit), so the requests per file are what should carry over, not the ratios to native.

### What is left per file

With `lean+relay`, a new file still costs the host `CREATE` (1.0), `WRITE` (1.82, the kernel
splits npm's writes), `RELEASE` (asynchronous) and about 0.6 other requests. None of these can
be answered in the guest without the host knowing the file:

- Answering `CREATE` and `WRITE` in the relay and sending them behind (write-behind) would
  remove most of the rest. It changes semantics: an error of the host (`ENOSPC`, `EACCES`, a
  name that exists) would arrive after the guest was told of success, and a host reader
  would see the file late. That needs an RFC, not an experiment flag. Not implemented.
- A guest kernel that skips the lookup before `CREATE` and the forced lookup in `mkdir`
  would make the relay's answers unnecessary, at the price of a patched kernel.
- Notifying the guest when a file changes instead of asking at every open would let
  `validated+names` trust file attributes too. FSEvents is too late for the validated cache
  as it stands (see "The warm path").

### Mac acceptance (open)

On a quiet Mac on external power, with signed release builds. The relay runs in
`hafen-init`, so the guest must be rebuilt for this change (`cargo xtask rootfs`).

```sh
cargo build --release && cargo xtask rootfs && cargo xtask sign --release
cargo xtask vm-test   # includes the bind-mount round trip for lean+relay and validated+names+relay
for p in "" "=lean" "=lean+relay" "=validated+backing" "=validated+names+backing" \
         "=validated+names+relay+backing"; do
  bench/npm-install.sh -n 10 --warmup 1 --hafend target/release/hafend \
    ${p:+--hafend-arg --experimental-fuse-shares$p} --out "bench/results/names43${p:-=virtiofs}.json"
done
```

`bench/npm-install.sh` starts its own `hafend` with private sockets, state and disk. Run the
sides in at least three alternating repeats if the machine is not quiet. For a count per
opcode add `--trace <side>.trace` as in [fuse-create.md](fuse-create.md). The guest console
log of a `+relay` side must show the line `names answered by the FUSE relay` with nonzero
counts. It is accepted if the tree of every side matches, `lean+relay` beats `lean` and
`validated+names+relay+backing` beats `validated+backing`, and `cargo xtask vm-test` passes.
Whether either reaches 1.5× native is to be reported as measured.

## Leads to reach the `npm install` target

1. **A file server of our own:** [RFC 0001](../rfcs/0001-own-file-server.md) proposes a FUSE
   server in `hafend` over vsock. The spike above implements it behind
   `--experimental-fuse-shares`, off by default. On Linux it cuts the synchronous requests by
   27 % (10.96 → 7.95 per file). Write-back caching is rejected because it is not coherent. Its
   full Mac acceptance run is open. The smoke test above exceeded 1.5×. Stays within
   Virtualization.framework (ADR-004). The `+relay` profiles above cut the requests that
   reach the host further (6.21 → 3.62 per file on Linux); what is left per file needs
   write-behind (an RFC) or a patched guest kernel.
2. **Guest kernel tuning against Apple's server:** measured above, no gain. Not pursued.
3. **Sync mode** (a guest-local copy kept in sync with the host): the "later" tier in PLAN.md
   chapter 5, out of scope for v1.0.
4. **Until then:** keep `node_modules` in a named volume where it matters (above, 1.41× here);
   the user docs say so.

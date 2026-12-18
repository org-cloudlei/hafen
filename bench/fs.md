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
- **Reading faster than OrbStack:** not reached, and not reachable with this transport (above).
  Reads stay on virtiofs. Guest-side readahead (`read_ahead_kb` of the virtiofs mount) is the
  read lead prepared for the Mac run.
- **Default unchanged:** virtiofs stays the default. The transport exists only behind
  `hafend --experimental-fuse-shares` (profile `lean` only; see RFC 0001).

## Leads to reach the `npm install` target

1. **A file server of our own:** [RFC 0001](../rfcs/0001-own-file-server.md) proposes a FUSE
   server in `hafend` over vsock. The spike above implements it behind
   `--experimental-fuse-shares`, off by default. On Linux it cuts the synchronous requests by
   27 % (10.96 → 7.95 per file). Write-back caching is rejected because it is not coherent. Its
   full Mac acceptance run is open. The smoke test above exceeded 1.5×. Stays within
   Virtualization.framework (ADR-004).
2. **Guest kernel tuning against Apple's server:** measured above, no gain. Not pursued.
3. **Sync mode** (a guest-local copy kept in sync with the host): the "later" tier in PLAN.md
   chapter 5, out of scope for v1.0.
4. **Until then:** keep `node_modules` in a named volume where it matters (above, 1.41× here);
   the user docs say so.

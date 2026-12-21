# Creating files on a FUSE bind mount: synchronous requests per new file (#43)

**Linux proxy measurements only.** Everything below was measured on a Linux machine with the
experimental server (`crates/hafen-fuse`) mounted through the Linux kernel's own FUSE client,
directly or through the stream relay over a Unix socket pair (`bench/fuse-linux.sh`). There is
no VM, no vsock and no Apple file system in these numbers. What carries over to the Mac is the
number of synchronous requests per file; the times do not. The Mac acceptance run is described
at the end and **has not been run**.

## Where a new file's requests came from

Offline `npm ci` of the `docs` lockfile (11 659 files, 1 177 directories, 13 links), `lean`
profile, requests per install from the server's counters, before this change:

| Request | Per install | Per file | Whose choice |
|---|---:|---:|---|
| `LOOKUP` | 33 676 | 2.89 | the kernel: one miss before each new file (`lstat`), ≈ 1.8 forced revalidations per file because tar calls `mkdir` on existing parents (`LOOKUP_EXCL`) |
| `WRITE` | 29 803 | 2.56 | the kernel's page cache path: **two** requests for a write that starts inside a page an earlier write filled only partly |
| `CREATE` | 11 659 | 1.00 | one per file |
| `GETXATTR` | 11 656 | 1.00 | the kernel's page cache path: `security.capability` before the first write to each new inode |
| `GETATTR`, `MKDIR`, directory reads, … | ≈ 5 600 | 0.48 | |
| **Synchronous** | 92 412 | **7.93** | |

Two of these carry nothing. This server never stores `security.*` attributes (they always
answer `ENODATA`), and with `HANDLE_KILLPRIV_V2` it clears setuid/setgid itself when a write
asks for it. The extra `WRITE` only exists because the page cache path stops a request at a
partly written page that is not up to date. Both come from the guest kernel's page cache write
path (`fuse_cache_write_iter` → `kiocb_modified` → `file_remove_privs`, and
`fuse_fill_write_pages`), not from the protocol.

The other requests are not the server's to drop: the misses and the `mkdir` revalidations are
forced by the kernel whatever the timeouts, and each `write` call of npm's tar needs its
`WRITE` without a write-back cache, which stays off because it is not coherent (`fs.md`). In
the `validated` profile 65 of the 69.7 requests per file are `LOOKUP` and `GETATTR`: with zero
timeouts every path component of every path call costs both. Only timeouts or invalidation
reduce those, and longer timeouts are not part of this change.

## The change

A handle that `CREATE` opens **write-only** on a file it **just created** is answered with
`FOPEN_DIRECT_IO` (`Server::create`, `crates/hafen-fuse/src/server.rs`, module docs "Writing
new files"). The guest then sends each `write` call straight to the server as one `WRITE`,
without copying it through its page cache, without the `security.capability` query and without
the split at partly written pages. Conditions, all evaluated per `CREATE`:

- write-only (`O_WRONLY`): the handle cannot be read or mapped (`mmap` needs read access);
- the file did not exist before (an existing file reached through `CREATE`, and every `OPEN`,
  keeps the page cache path);
- `HANDLE_KILLPRIV_V2` negotiated: the guest sets `WRITE_KILL_SUIDGID` on direct writes under
  the same condition as on the page cache path (`!capable(CAP_FSETID)`), and the server clears
  setuid/setgid, as before;
- no write-back cache and no `keep_cache` (`notified`): there, written pages would outlive the
  open, so those profiles are unchanged. `apple` is unchanged too (no `HANDLE_KILLPRIV_V2`).

Unchanged: timeouts, negative entries, invalidation, the validated cache and backing reads
(no read goes through a write-only handle), `READ` sizes, and every reply other than the open
flags of such a `CREATE`. Every write is on the host when the call returns, as before.

Coherence with the guest's other opens of the same file rests on the guest kernel: before a
direct write it writes back dirty pages of the range, and it drops cached pages of the range
before and after (`fuse_direct_io`, checked in Linux v6.18 `fs/fuse/file.c`, the guest's
kernel series, 6.18.68; run on the host's 6.12.121).

## Results

Host: AMD Ryzen 7 7700 (8 cores, 16 threads), Linux 6.12.121 (Debian 13), scratch trees and the
host side of every share on tmpfs. Other sessions shared the machine (load average below).
Base: `93e37be` (includes #209 and #210). Every round ran the base build (`base-`) right before
this change.

### Offline `npm ci`

`bench/fuse-linux.sh --node <node-v26.15.0>/bin --rev 38cc110 --profiles "lean validated"
--relay --baseline <mount example of 93e37be> -n 10 --warmup 1 --read-mib 0`. Node 26.15.0,
npm 11.21.3, lockfile `9cddd31f…a8eb2` (as in `fs.md`). 2026-12-21, 17:49–17:55 UTC, load
average 4.1–4.6. **All 90 samples produced the same tree**: 11 659 files, 1 177 directories,
13 links, 161 450 904 bytes, with the mode, size, link target and SHA-256 of every file
(manifest `89724ea8…87e3ca`).

| Side | Base | This change | New / base per round | Faster in |
|---|---:|---:|---:|---:|
| native | 1276 ms | | | |
| `fuse:lean` | 1603 ms (1.26×) | 1553 ms (1.22×) | 0.982 (0.950–1.017) | 8 of 10 |
| `relay:lean` | 1855 ms (1.45×) | **1733 ms (1.36×)** | **0.931** (0.865–1.104) | 9 of 10 |
| `fuse:validated` | 3527 ms (2.76×) | 3501 ms (2.74×) | 0.992 (0.960–1.003) | 7 of 10 |
| `relay:validated` | 6049 ms (4.74×) | **5914 ms (4.63×)** | **0.977** (0.948–1.016) | 9 of 10 |

Medians of 10. Quartiles: `relay:lean` 1807–1907 against 1714–1772 ms, `relay:validated`
6005–6096 against 5868–5938 ms (no overlap); the `fuse:` sides overlap.

| Requests per install | Base | This change |
|---|---:|---:|
| `GETXATTR` | 11 656 | **0** |
| `WRITE` | 29 803 | **21 252** |
| `LOOKUP`, `CREATE`, `GETATTR`, … | unchanged | unchanged |
| Synchronous per file, `lean` | 7.93 | **6.21** (relay), 6.18 (direct) |
| Synchronous per file, `validated` | 69.69 | **67.95** |

The saving grows with the cost of a round trip. The mount example can hold every reply for a
fixed time (`--reply-delay-us`), a crude stand-in for a slower transport. With 20 µs (a sleep,
so somewhat more in practice), `relay:lean`, 6 rounds after 1 warm-up, 18:00–18:02 UTC, load
average 1.6–2.7, same tree in every sample: **3612 → 3165 ms** (2.98× → 2.61× of native
1212 ms), 0.877 per round (0.859–0.885), faster in 6 of 6, quartiles 3603–3614 against
3143–3179 ms. Run with a copy of `fuse-linux.sh` that passes `--reply-delay-us 20` to both
builds. This is not a Mac measurement.

### Single files

`lean`, each case in a fresh mount, 5 rounds, base and this change alternating, 17:59–18:00
UTC, load average 1.5–3.0. Python writes from a heap buffer.

| Case | Path | Base | This change | Faster in | Requests, base → new |
|---|---|---:|---:|---:|---|
| 2000 new files, 3 × 5000-byte writes each | relay | 191 µs per file | **135 µs** | 5 of 5 | `WRITE` 10 000 → 6 000, `GETXATTR` 2 000 → 0 |
| | direct | 99 µs | 72 µs | 5 of 5 | same |
| one new 64 MiB file in 1000-byte writes | relay | 1585 ms | 1296 ms | 5 of 5 | `WRITE` 81 408 → 65 536 |
| | direct | 732 ms | 619 ms | 5 of 5 | same |
| one new 1 GiB file in 1 MiB writes | relay | 802 ms | 629 ms | 5 of 5 | `WRITE` 1 024 → **2 048** |
| | direct | 700 ms | 510 ms | 5 of 5 | same |
| reading that file back (new open, 1 MiB reads) | relay | 394 ms | 308 ms | 5 of 5 | `READ` 8 192 both |
| | direct | 315 ms | 235 ms | 5 of 5 | same |

The read back is faster because the base build left 1 GiB of written pages in the guest's page
cache, which the next open (no `FOPEN_KEEP_CACHE`) had to drop first; now there are none.

### Checks

- `cargo test -p hafen-fuse`: `new_files_are_written_without_detours` (no capability check
  and exactly one `WRITE` per write call for new write-only files, directly and through the
  relay, in `lean` and `validated`; page cache path kept for read-write handles, existing
  files, `apple` and `notified`; fails on the base with 20 checks and 100 writes instead of 0
  and 60), `direct_writes_to_new_files_stay_coherent` (a reader with a cached partial page, a
  direct and a page cache writer interleaving 3000-byte blocks on the same new files in
  parallel, setuid/setgid cleared by either kind of handle), and the unit test
  `create_answers_direct_io_only_for_new_write_only_files` (the open flags per profile, kernel
  flags and handle).
- A shared writable mapping is not covered by `cargo test` (no `unsafe` in this crate). Checked
  by hand on Linux 6.12 with both builds: a process maps a new file's first page shared and
  dirties bytes 0–9, the direct writer writes bytes 100–199 of the same page, the mapping sees
  the write at once, and after `msync` the host has both (no lost update):

  ```python
  w = os.open(p, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o644); os.write(w, b"a" * 8192)
  m = mmap.mmap(os.open(p, os.O_RDWR), 8192, mmap.MAP_SHARED)
  m[0:10] = b"M" * 10; os.pwrite(w, b"B" * 100, 100)   # m[100:200] == b"B" * 100
  m.flush()                                           # host: M at 0–9, B at 100–199
  ```

## Drawbacks and effects on single files

- **Large writes from a buffer that is not page aligned** take two `WRITE`s per MiB instead of
  one: the pinned user pages of an unaligned 1 MiB span 257 pages, one more than the
  negotiated 256. Still faster here (no copy into the page cache), but on a transport with a
  costly round trip it adds one per MiB. Page-aligned buffers are not affected: 64 MiB in
  1 MiB writes took 64 `WRITE`s from a page-aligned buffer and 128 from one offset by 100
  bytes. Raising `max_pages` would change `READ` sizes too and is left out.
- **Writers without `CAP_FSETID`** (a non-root user in the container) get
  `WRITE_KILL_SUIDGID` on every direct write, so the server does one `fstat` per `WRITE` on
  the host (a system call, not a round trip). Before, that happened only for files with
  setuid/setgid bits. Root in the container is not affected.
- **Readers that hold the new file open while it is written** lose their cached pages of each
  written range and read them from the host again, where before the writer updated them in
  place. Readers that open the file afterwards read from the host either way in `lean` and
  `validated` (no pages are kept across opens after a write).
- **Written data no longer stays in the guest's page cache.** In the profiles affected nothing
  used it after the open (see above); it no longer competes for guest memory.
- **Depends on the guest kernel** writing back and dropping cached pages around direct writes
  (`fuse_direct_io`, present in 6.18). A guest kernel older than that would need a new check.
- Files opened read-write, files that already existed, and `apple`, `notified` and
  `+writeback` mounts behave exactly as before.

## Other findings (not changed here)

- **A Linux-only cost in these measurements:** the server keeps one open descriptor per
  directory the guest knows. When a multithreaded Linux process outgrows its descriptor
  table, the kernel waits for an RCU grace period (≈ 30 ms here) and blocks other threads'
  opens meanwhile. An install doubles the table about five times, so `MKDIR` shows 190–320 ms
  of server time for 1 178 directories, and `CREATE` waits too. With the table grown in
  advance, `Server::mkdir` took 5.3–5.9 µs per call instead of 6–126 µs (batches of 1000). macOS
  grows descriptor tables without a grace period, so this inflates the Linux sides only and is
  not worked around in the server.
- **Teardown race in the tests:** at unmount, Linux 6.12 can hand a reader of `/dev/fuse`
  `ECONNABORTED` instead of `ENODEV` when it picked up a request (here a background `RELEASE`)
  just as the connection shut down (`fuse_dev_do_read`). `serve` treats only `ENODEV` as the
  end, so a test that closes many files right before unmounting failed in 2 of about 30 full
  runs. The new tests wait for every `RELEASE` first (`settle`). The session's handling is
  outside this change.

## Mac acceptance (open)

On a quiet Mac on external power, with signed release builds of `93e37be` and of this change,
each with its own guest:

1. `cargo xtask vm-test`: bind mounts with both transports.
2. For each build, alternating, one VM per run with private `--socket`, `--docker-socket`,
   `--state` and `--containers-dir`:
   `bench/npm-install.sh -n 10 --warmup 1 --hafend <hafend> --hafend-arg
   --experimental-fuse-shares --trace <side>.trace --out <side>.json`.
   Expect the same tree as native, and in the trace summary `GETXATTR` near 0 and about 21 000
   `WRITE`s per install instead of about 11 700 and 29 800. Repeat with
   `--hafend-arg --experimental-fuse-shares=validated+backing`.
3. Single files in a container on a FUSE share, both builds: create 2000 files with three
   5000-byte writes each, and `dd if=/dev/zero of=/share/big bs=1M count=1024`, then read it
   back.

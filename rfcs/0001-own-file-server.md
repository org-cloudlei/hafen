# RFC 0001: A file server of our own for bind mounts

- Status: Draft
- Tier: v1.0
- Date: 2026-12-15 (spike on Linux: 2026-12-16, section "Spike status")

## Summary

Bind mounts use Virtualization.framework's built-in virtiofs server today. With it, a real
`npm ci` into a bind-mounted project takes 3.3–5.7× as long as on the Mac (target ≤ 1.5×,
PLAN.md chapter 4), and no change on the guest side moves that (`bench/fs.md`, "Real `npm ci`").
The cost is the number of synchronous requests per file, which Apple's server decides and which
it does not let us configure. This RFC proposes a spike for a FUSE file server of our own in
`hafend`, reached over vsock. The server negotiates the FUSE features that cut those requests
(server-side privilege dropping, cached negative lookups, no `FLUSH`) and invalidates the
guest's caches from `FSEvents`. The spike rejected the write-back cache, see "Spike status".
virtiofs stays the default until the spike shows the gain with green conformance tests.

## Motivation

Measured with `bench/npm-install.sh` (Mac17,9, M5 Pro, macOS 27.2, under load from other
builds; `bench/fs.md` has the runs):

- Real `npm ci` of `docs/` (394 packages, 11 669 files, 155 MB): native 1.2–2.3 s, container
  4.7–10.3 s (median per run), **3.3–5.7×**; the ratio is lowest when the Mac is quiet.
- A traced container install sends **≈ 171 000 FUSE requests**, ≈ 14.7 per file, each one
  synchronous for the calling thread: 4.2 `LOOKUP` (2.2 of them misses), 2.5 `WRITE`,
  1.8 `GETXATTR` (`security.capability`, always absent), 1.6 `GETATTR`, 1.2 `SETATTR`, 1 each of
  `CREATE`, `FLUSH` and `RELEASE`. At least one request is in flight for ≈ 80 % of the run;
  each costs ≈ 50–180 µs in the traces, depending on the opcode and the Mac's load.
- Apple's server answers lookups with **1 s** entry and attribute timeouts (kprobe) and never
  caches misses; from the traces it does not enable `WRITEBACK_CACHE` or `HANDLE_KILLPRIV_V2`,
  and it implements `FLUSH`.
  Virtualization.framework has no settings for any of this, and the Linux `virtiofs` file system
  takes no cache options.
- Guest-side changes were measured in one VM, interleaved (an experimental kernel with runtime
  switches): asynchronous `RELEASE`, caching the absence of `security.capability` between
  attribute refreshes, a 1 s negative-entry cache, 10 s minimum timeouts. They cut up to 14 % of
  the requests and **changed the time by less than the noise** (3.22–3.44× against 3.29×
  stock). Six instead of two vCPUs: no change; with two, the guest's CPUs are ≈ 45 % busy.

The remaining requests are the ones that create and change files. Only the server decides how
many of those are synchronous.

## Proposal

A spike (one issue, time-boxed) with a go/no-go gate, then the implementation if it passes.

**Transport.** Virtualization.framework does not let us implement a virtio device, but it gives
us vsock. The guest's kernel FUSE client (`/dev/fuse`, `CONFIG_FUSE_FS` is already set) mounts
the share; `hafen-init` relays FUSE frames between `/dev/fuse` and a vsock connection
(one per share, several reader threads, as `relay.rs` does for containerd); `hafend` runs the
server on the Mac. The control protocol and the mount stay ours (`MountShares` gains a
transport field; gRPC API v1 additions only).

**What the server negotiates** (all standard FUSE, kernel 6.18):

| Feature | Effect on the requests above |
|---|---|
| ~~`FUSE_WRITEBACK_CACHE`~~ **rejected by the spike: not coherent** (see "Spike status") | writes go to the guest's page cache and are written back in large `WRITE`s, at the latest on `close` (`fuse_flush` → `write_inode_now`), so the host has the data when `close` returns; size and mtime stay valid in the guest, so `GETATTR` after a write disappears |
| `FUSE_HANDLE_KILLPRIV_V2` | the server clears setuid/setgid/capabilities itself; the kernel sets `SB_NOSEC` and stops asking for `security.capability` before writes |
| `FLUSH` answered with `ENOSYS` once | the kernel stops sending it (`no_flush`); locks are released by `RELEASE`, which is asynchronous outside virtiofs |
| entry, attribute and negative timeouts | lookups and misses are served from the guest's dentry cache |
| `FUSE_NOTIFY_INVAL_ENTRY` / `INVAL_INODE` | `hafend` drops exactly the entries and pages `FSEvents` reports, so long timeouts do not make host changes invisible; the `chmod` that raises inotify events stays (FUSE has no notification for that) |

Per file that was expected to leave ≈ 3–4 synchronous requests (`LOOKUP` miss, `CREATE`, `SETATTR`, a `WRITE`
on close) instead of ≈ 14.7. At the measured latencies that is the order of magnitude the
1.5× target needs; the spike has to show it. The spike measured 7.95 on Linux, see below.

**Gate (go/no-go).** `bench/npm-install.sh` ≤ 1.5× native (median of 10, quiet machine,
same tree on both sides); `cargo xtask bench-fs` read ≥ 2 GB/s; host changes visible in the
container within the bridge's latency (new, changed, deleted, renamed files and directories,
including a path the guest missed before); `docker run -v` behavior unchanged in the Moby suite
(`cargo xtask moby`, bind mount tests); `hafend` idle RAM still ≤ 15 MB.

## Spike status (2026-12-16)

The spike is implemented, **off by default**, and measured on Linux only. The Mac run is
prepared but has not happened.

**What exists:**

- **`crates/hafen-fuse`** is the server. It has a bounds-checked parser for FUSE 7.33–7.36
  (`abi`), an inode table, the operations npm and Docker bind mounts use, invalidation
  (`Server::invalidate`) and the session loop (`serve`). It also contains the guest relay
  (`relay`), which needs no unsafe code: rustix wraps `/dev/fuse`.
  - **Paths:** every directory is held open by descriptor. Every other file is reached by
    parent descriptor + name with `O_NOFOLLOW`. A name with `/`, or a name that is `.` or `..`,
    is refused when the request is parsed. Symlinks are resolved by the guest, never on the
    host.
  - **Special files:** device nodes and sockets are never created. Existing FIFOs and devices
    are never opened (`O_NONBLOCK` + type check).
  - **xattrs:** only `user.*`.
  - **Translation:** Linux open flags and error numbers are translated explicitly between
    Linux and macOS.
  - **Ownership:** the guest sees 0:0 (`Config::uid`/`gid`). `chown` to 0:0 does nothing, any
    other owner gets `EPERM`.
- **Ordering of invalidations and inotify events:** the host sends a barrier (a Hafen
  extension, `HAFEN_BARRIER`) after its invalidations, and the relay acknowledges it once the
  guest kernel has applied them. Only then does the bridge raise inotify events. A container
  that reacts to an event never reads stale data.
- **Guest side:** `MountShares` carries `Share.transport` (field 4, additive). `hafen-init`
  mounts `fuse.hafen` with `default_permissions,allow_other` and accepts the host's
  connection on vsock port 1033 (`FUSE_PORT`, host CID only). A share the host never
  connects fails its requests with `ENOTCONN` after 10 s instead of hanging.
- **Host side:** `hafend --experimental-fuse-shares[=lean]` serves every share with it
  instead of adding virtiofs devices, and connects after the mount. The file change bridge
  calls `Server::invalidate` before it raises inotify events. The default experimental
  profile `lean` uses 1 s timeouts where invalidations cannot arrive. `validated` disables
  entry and attribute caching and checks the host data generation before retaining pages.
  `validated+backing` adds a read-only virtiofs device for verified reads. `validated+names`
  trusts names and directory attributes for 1 s like `lean` and still fetches a file's
  attributes on every use. A `+relay` suffix (`lean+relay`, `validated+names+relay`) lets the
  relay in the guest answer the lookups it can prove, see "Fewer lookups" in
  [bench/fs.md](../bench/fs.md). `notified` (10 s) and write-back exist only in the crate for
  benchmarks.
- **Tests:**
  - 11 mount tests (`crates/hafen-fuse/tests/mount.rs`; Linux, unprivileged user namespaces)
    cover files, directories, links and modes; Linux error numbers; symlinks that point out of
    the share; host changes reaching the guest by invalidation and, without it, within the
    timeouts; guest writes persisting on the host; large reads; the write-back incoherence;
    request counts per profile; the relay; and a lost host.
  - The unit tests cover the parser, the flag and error translation, the session, the
    `hafen-init` handshake and the `hafend` flag.
  - The fuzz target `fuse_requests` covers the parser and the relay's framing.
- **Benchmark:** `bench/fuse-linux.sh`, with results in `bench/fs.md` under "Spike: Hafen's own
  FUSE server".

**Findings (Linux):**

- **Write-back:** with `FUSE_WRITEBACK_CACHE` the kernel keeps its own size and mtime of a
  cached file, even after `INVAL_INODE`. A host change can stay invisible indefinitely, so it
  is rejected.
- **`lean`:** 7.95 synchronous requests per file instead of 10.96 for an Apple-like profile,
  27 % fewer.
- **Time on Linux:** 1.26× instead of 1.34× served directly, 1.49× instead of 1.66× through
  the relay.
- **The floor:** what remains is fixed by the kernel and npm. There are new-name misses, and
  `mkdir` on existing directories forces a `LOOKUP_EXCL` revalidation. Then come `CREATE`, the
  `WRITE`s and one `GETXATTR` per new inode.
- **Reads:** reads through the relay reach 2.9 GB/s, and vsock (0.75–1.75 GB/s,
  `bench/network.md`) is below what virtiofs reads today. So this transport cannot be the
  read path.

The [Mac smoke test](../bench/fs.md#mac-bind-mount-smoke-test-2026-12-18) verified identical
installed trees with both transports. The FUSE sample took 3.22× the native time.
The full acceptance run still requires a quiet Mac on external power. Use a release build
and the same machine and session for both sides.

1. Run `cargo xtask rootfs`, then `cargo xtask sign --release` to build and sign the
   release daemon. The guest needs the new `hafen-init`. Before measuring, run
   `cargo xtask vm-test` to verify bind mounts through both virtiofs and FUSE.
2. Baseline: `bench/npm-install.sh -n 10 --hafend target/release/hafend --out base.json`.
3. Transport: the same command with `--hafend-arg --experimental-fuse-shares --out fuse.json`.
   Add `--trace base.trace` and `--trace fuse.trace` respectively for counts per opcode. This
   also answers the ownership question below, by the `SETATTR` count and by `stat` in the
   container.
4. Reads: in a container on each daemon, `dd if=/app/1g of=/dev/null bs=1M` on a fresh 1 GiB
   file, and `cargo xtask bench-fs -s virtiofs-read-cold,virtiofs-read-warm -n 10`. The
   virtiofs read-ahead lead is done (#79): `hafend` now raises the window of virtiofs shares
   to 512 KiB (`bench/fs.md`, "Read-ahead for virtiofs shares"). Compare against
   `--share-read-ahead-kb 0` for the old behavior. For warm reads across opens, the
   experimental profile `--experimental-fuse-shares=validated` keeps pages only when the
   APFS data generation proves a file unchanged (`bench/fs.md`, "Experimental: a validated
   cache in our own server"). `--experimental-fuse-shares=validated+backing` adds verified
   backing reads for cold data through a private read-only virtiofs mount (`bench/fs.md`,
   "Experimental: verified backing reads for cold data"). `--memory-mib` sets the VM's
   memory for such comparisons.
5. Semantics: `cargo xtask moby run`, bind mount tests, against a `hafend` started with the
   flag and private `--socket`, `--docker-socket`, `--state` and `--containers-dir`. Check
   host edits in both directions while a container watches with inotify, and idle RAM
   (`bench/idle-memory.sh`).

**Gate:** the same as above. If the transport misses ≤ 1.5× on the Mac, the spike ends as
"no-go" and the code is removed or stays experimental, by decision of the maintainers.


- **Performance:** measured by `bench/npm-install.sh` (real install) and `cargo xtask bench-fs`
  (synthetic workload, reads, `stat`); both already exist.
- **Docker compatibility:** bind mounts behave as on Docker Desktop: live, writable, changes in
  both directions. Write-back caching is the risky part: a file changed on the Mac while the
  container also writes it could lose an update. The server must invalidate on `FSEvents`
  before it accepts further writes to such a file, and `mmap` writes need checking. Permission
  and ownership mapping (the guest sees the files as root today) must stay as it is.
- **Security:** the server handles guest-controlled paths on the Mac: it must never leave the
  share (resolve beneath the share root without following symbolic links out of it; macOS has no
  `openat2`, but `O_NOFOLLOW_ANY` and per-component `openat`), never follow device files, and it
  becomes a parser of untrusted input (a fuzz target in `fuzz/`).
- **Maintenance:** a FUSE server is a large component (≈ 40 operations). A crate for the
  protocol and server (`hafen-fs` or a new one) and possibly a dependency for the FUSE structs,
  to be checked against `deny.toml`. Apple's server stays as a fallback (and for read-only
  shares).
- **ADRs:** Virtualization.framework stays the VMM (ADR-004); vsock is one of its devices. PLAN.md
  chapters 5.3 and 9 say "virtiofs"; if the spike passes, they would say "virtiofs or Hafen's
  FUSE transport".

## Alternatives

- **Tune the guest kernel against Apple's server** (negative-entry cache, longer timeouts,
  asynchronous `RELEASE`, `SB_NOSEC`): measured, no measurable gain (above). Not proposed.
- **More vCPUs:** measured, no gain; the vCPUs wait for the host.
- **Our own VMM with a virtio-fs device and DAX** (rust-vmm, Hypervisor.framework): the research
  track of ADR-004, after v1.0.
- **NFS over vsock/virtio-net** with a user-space NFS server in `hafend`: the guest kernel has
  NFS clients with close-to-open semantics and attribute caching; fewer features to negotiate
  than FUSE, but no write-back cache and coarser invalidation. A fallback if FUSE over vsock
  fails the gate.
- **Sync mode** (a guest-local copy kept in sync, à la Mutagen): PLAN.md chapter 5.3 "later",
  only if tuning is not enough; changes semantics (two copies, sync delay).
- **Recommend named volumes for `node_modules`:** what the docs already suggest
  (`docs/…/file-sharing.md`); measured at 1.41× native (`bench/fs.md`), but `node_modules` is
  then not on the Mac, so it is not the SLO.
- **Change the SLO:** a decision for the maintainers if the spike fails; this RFC does not
  propose it.

## Open questions

- Latency per request over vsock with the user-space relay in the guest, compared with
  Apple's server. The Linux relay over a Unix socket adds ≈ 300 ms per install, about 17 %.
  The Mac number decides the spike. The host no longer passes each request from a reader
  thread to a worker (`bench/fs.md`, "Fewer hand-offs per request"). On Linux that took
  3.5 µs off each request through the relay and 5–13 % off `npm ci`. On a Mac on battery,
  `lean` used 12.9% less host daemon CPU time by median. Its 2.5% lower median elapsed
  time over ten installs was inconclusive (p = 0.162). See the
  [Mac measurements](../bench/fs.md#mac-measurements-on-battery-2026-12-21).
- Bulk reads over vsock lag virtiofs. The experimental `validated+backing` profile uses
  verified virtiofs reads and a validated page cache. It still needs an AC acceptance run.
- One vsock connection per share or several? The spike uses one, with 8 server workers on the
  host.
- ~~`FSEvents` and write-back caching~~: moot, write-back is rejected.
- **Ownership:** Apple's server may report the Mac user's uid (501) rather than 0. The traced
  Mac install sends 1.2 `SETATTR` per file, and the Linux run, where the guest sees 0:0, sends
  almost none. That suggests npm, running as root, `chown`s every file to the owner it sees.
  The spike reports 0:0, configurable through `Config::uid`/`gid`. Before any default, the
  guest must see the same owners as with virtiofs. Measure it in step 3.
- **FIFOs on macOS:** rustix has no `mkfifoat` there and the crate has no unsafe code, so the
  spike answers `mknod` of a FIFO with `EPERM` on macOS. It works on Linux.

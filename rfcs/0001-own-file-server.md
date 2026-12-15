# RFC 0001: A file server of our own for bind mounts

- Status: Draft
- Tier: v1.0
- Date: 2026-12-15

## Summary

Bind mounts use Virtualization.framework's built-in virtiofs server today. With it, a real
`npm ci` into a bind-mounted project takes 3.3–5.7× as long as on the Mac (target ≤ 1.5×,
PLAN.md chapter 4), and no change on the guest side moves that (`bench/fs.md`, "Real `npm ci`").
The cost is the number of synchronous requests per file, which Apple's server decides and which
it does not let us configure. This RFC proposes a spike for a FUSE file server of our own in
`hafend`, reached over vsock, which negotiates the FUSE features that cut those requests
(write-back cache, server-side privilege dropping, cached negative lookups, no `FLUSH`) and
invalidates the guest's caches precisely from `FSEvents`. virtiofs stays the default until the
spike shows the gain with green conformance tests.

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
| `FUSE_WRITEBACK_CACHE` | writes go to the guest's page cache and are written back in large `WRITE`s, at the latest on `close` (`fuse_flush` → `write_inode_now`), so the host has the data when `close` returns; size and mtime stay valid in the guest, so `GETATTR` after a write disappears |
| `FUSE_HANDLE_KILLPRIV_V2` | the server clears setuid/setgid/capabilities itself; the kernel sets `SB_NOSEC` and stops asking for `security.capability` before writes |
| `FLUSH` answered with `ENOSYS` once | the kernel stops sending it (`no_flush`); locks are released by `RELEASE`, which is asynchronous outside virtiofs |
| entry, attribute and negative timeouts | lookups and misses are served from the guest's dentry cache |
| `FUSE_NOTIFY_INVAL_ENTRY` / `INVAL_INODE` | `hafend` drops exactly the entries and pages `FSEvents` reports, so long timeouts do not make host changes invisible; the `chmod` that raises inotify events stays (FUSE has no notification for that) |

Per file that leaves ≈ 3–4 synchronous requests (`LOOKUP` miss, `CREATE`, `SETATTR`, a `WRITE`
on close) instead of ≈ 14.7. At the measured latencies that is the order of magnitude the
1.5× target needs; the spike has to show it.

**Gate (go/no-go).** `bench/npm-install.sh` ≤ 1.5× native (median of 10, quiet machine,
same tree on both sides); `cargo xtask bench-fs` read ≥ 2 GB/s; host changes visible in the
container within the bridge's latency (new, changed, deleted, renamed files and directories,
including a path the guest missed before); `docker run -v` behavior unchanged in the Moby suite
(`cargo xtask moby`, bind mount tests); `hafend` idle RAM still ≤ 15 MB.

## Impact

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

- Latency per request over vsock with a user-space relay in the guest (two extra context
  switches) compared with Apple's server: the first thing the spike measures (a control
  request over vsock takes ≈ 0.05 ms today, `bench/vm.md`).
- Does the guest's FUSE client need `max_pages`/`max_write` tuning over vsock for the 2 GB/s
  read SLO, or splice?
- One vsock connection per share or several (one per queue/thread)?
- How do `FSEvents` and write-back caching interact when the guest itself writes (the echo of
  its own writes must not invalidate its dirty pages)?
- Is ownership as seen in the guest unchanged (Apple's server maps everything to the user)?

//! The relay's verified backing reads (experimental, #79): large `READ`s served from a private
//! read-only mount of the same share instead of over the stream.
//!
//! VZ's vsock moves ≈ 0.75 GB/s from the host to the guest (`bench/network.md`), which caps
//! every byte the FUSE transport sends. Virtualization.framework's virtiofs device reads the
//! same files several times faster. So the host answers a large `READ` with a
//! [`ReadHint`](crate::abi::ReadHint) instead of the data: the file's path in the share, the
//! number of bytes it read through the guest's own handle, and their digest. The relay reads
//! that many bytes at the same offset from its backing mount, and delivers them only if their
//! digest equals the host's. The guest kernel thus gets exactly the bytes the host read
//! through the authoritative descriptor (the one the validated cache judges); the backing only
//! carries them. Whatever differs (a change in between, a replaced file, a stale lookup in the
//! backing mount, a symbolic link, a file that is not regular, an unreadable range, an
//! unsupported read) makes the relay ask for the data with
//! [`HAFEN_READ_DIRECT`](crate::abi::HAFEN_READ_DIRECT), answered over the stream as before.
//!
//! The backing is a directory descriptor the relay alone holds: `hafen-init` mounts the share's
//! virtiofs device read-only with the new mount API and never attaches the mount anywhere, so
//! no path (and no bind mount of a container) reaches it. Files are opened with
//! `openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS | RESOLVE_NO_XDEV)`
//! and `O_NOFOLLOW` relative to it, and must be regular files. `O_DIRECT` keeps the backing's
//! data out of the guest's page cache; where the backing cannot do it, the relay drops the
//! pages it read (`POSIX_FADV_DONTNEED`).
//!
//! **Retention of files larger than memory (#43).** The validated cache keeps a file's pages
//! across opens, but a file larger than the guest's free memory cannot stay: a sequential pass
//! evicts its own beginning before it ends (LRU), so every reopen reads the whole file again
//! and pays for the reclaim too. For a file the backing serves ([`Retention`]), whose size
//! (from the hint) exceeds the memory available when its first hint arrives, the relay keeps a
//! prefix of half that memory and drops the pages of a sequential reader beyond it once they
//! are [`LAG`] behind the furthest `READ` (`FUSE_NOTIFY_INVAL_INODE` with a range). The file
//! then never evicts its own prefix (nor much else), and a reopen kept by the validated cache
//! hits the prefix. Dropping pages never adds or keeps any: what a reader sees, and every
//! coherence rule, stays the server's (`cache.rs`). A lost or failed drop only costs memory.

use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::fs::FileExt as _;
use std::sync::{Arc, Mutex, PoisonError};

use rustix::fs::{Advice, FileType, Mode, OFlags, ResolveFlags};

use std::sync::atomic::{AtomicU64, Ordering};

use crate::abi::{Identity, OUT_HEADER_LEN, ReadHint, digest};

/// Alignment of the data in the read buffer, for `O_DIRECT`.
const ALIGN: usize = 4096;

/// Threads reading from the backing per share, started with the first hint: the reads of the
/// guest's read-ahead are in flight together, and each blocks in the backing's file server,
/// whose throughput grows with concurrent reads up to about this many.
pub const WORKERS: usize = 16;

/// Smallest `READ` the relay reads early (the host hints nothing shorter).
pub const MIN_EARLY_LEN: u32 = 64 * 1024;

/// Most read buffers kept for reuse: the workers' and the early reads waiting for their hint.
const POOL: usize = 2 * WORKERS;

/// The relay's backing: the root of a private read-only mount of the share.
#[derive(Debug)]
pub struct Backing {
    root: OwnedFd,
    /// Open backing files by the guest's handle.
    files: Mutex<HashMap<u64, Arc<Opened>>>,
    /// Read buffers for reuse (no allocation, zeroing or page faults per read); dropped when no
    /// backing file is open any more.
    pool: Mutex<Vec<Vec<u8>>>,
    counts: [AtomicU64; 8],
    retention: Mutex<Retention>,
}

/// A read from the backing started when the guest's `READ` went to the host, before the hint
/// (the relay already knows the handle's file from an earlier hint): the two reads overlap.
/// Its bytes are delivered only after the same checks as any other
/// ([`Backing::finish_early`]).
#[derive(Debug)]
pub struct Early {
    opened: Arc<Opened>,
    fh: u64,
    offset: u64,
    /// The file's identity before the read.
    before: Option<Identity>,
    buf: Vec<u8>,
    /// Where the data starts in `buf` (aligned, with room for the reply header before it).
    data: usize,
    /// Bytes read.
    done: usize,
}

/// What became of the hints a backing saw (for the logs and the tests).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Counts {
    /// Served from the backing.
    pub served: u64,
    /// Refused: no such regular file below the root (or it cannot be opened).
    pub open: u64,
    /// Refused: the file's size or times differ from the host's.
    pub identity: u64,
    /// Refused: the backing could not read the range.
    pub read: u64,
    /// Refused: the bytes differ from the host's.
    pub digest: u64,
    /// Of `served`: read before the hint arrived ([`Early`]).
    pub early: u64,
    /// Ranges dropped behind sequential readers of files larger than memory ([`Retention`]).
    pub drops: u64,
    /// Their bytes.
    pub dropped: u64,
}

/// Why a read from the backing was refused.
#[derive(Debug, Clone, Copy)]
enum Refused {
    Identity = 2,
    Read = 3,
    Digest = 4,
}

#[derive(Debug)]
struct Opened {
    path: Vec<u8>,
    file: File,
    /// Opened with `O_DIRECT`.
    direct: bool,
}

impl Early {
    /// The read buffer, for [`Backing::recycle`].
    #[must_use]
    pub fn into_buffer(self) -> Vec<u8> {
        self.buf
    }
}

impl Backing {
    /// A backing rooted at the directory `root`.
    #[must_use]
    pub fn new(root: OwnedFd) -> Self {
        Self {
            root,
            files: Mutex::new(HashMap::new()),
            pool: Mutex::new(Vec::new()),
            counts: Default::default(),
            retention: Mutex::new(Retention::default()),
        }
    }

    /// Judges files by `available` bytes of memory instead of the guest's
    /// ([`available_memory`]): for tests and benchmarks.
    #[must_use]
    pub fn with_memory(self, available: u64) -> Self {
        self.retention().memory = Some(available);
        self
    }

    fn retention(&self) -> std::sync::MutexGuard<'_, Retention> {
        self.retention
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// A `READ` of `len` bytes at `offset` on handle `fh` of `node` goes to the host: the range
    /// to drop now, if any ([`Retention::read`]).
    pub fn requested(&self, fh: u64, node: u64, offset: u64, len: u32) -> Option<DropRange> {
        let range = self.retention().read(fh, node, offset, u64::from(len));
        self.dropping(range)
    }

    fn dropping(&self, range: Option<DropRange>) -> Option<DropRange> {
        if let Some(range) = &range {
            self.count(6);
            self.counts[7].fetch_add(range.len, Ordering::Relaxed);
        }
        range
    }

    /// A hint told the size of handle `fh`'s file ([`Retention::sized`]).
    pub fn sized(&self, fh: u64, size: u64) {
        let mut retention = self.retention();
        let fixed = retention.memory;
        retention.sized(fh, size, || fixed.or_else(available_memory));
    }

    /// Mounts the virtiofs device `tag` read-only (and `nosuid`, `nodev`, `noexec`) with the new
    /// mount API and returns the root of the mount, which is never attached to any path: only
    /// the holder of the returned descriptor reaches the files.
    ///
    /// # Errors
    ///
    /// Any error of `fsopen`, `fsconfig` or `fsmount`, for example on a kernel without the new
    /// mount API or with no device of that tag.
    pub fn private_virtiofs(tag: &str) -> io::Result<OwnedFd> {
        use rustix::mount::{
            FsMountFlags, FsOpenFlags, MountAttrFlags, fsconfig_create, fsconfig_set_flag,
            fsconfig_set_string, fsmount, fsopen,
        };
        let context = fsopen("virtiofs", FsOpenFlags::FSOPEN_CLOEXEC)?;
        fsconfig_set_string(&context, "source", tag)?;
        fsconfig_set_flag(&context, "ro")?;
        fsconfig_create(&context)?;
        Ok(fsmount(
            &context,
            FsMountFlags::FSMOUNT_CLOEXEC,
            MountAttrFlags::MOUNT_ATTR_RDONLY
                | MountAttrFlags::MOUNT_ATTR_NOSUID
                | MountAttrFlags::MOUNT_ATTR_NODEV
                | MountAttrFlags::MOUNT_ATTR_NOEXEC,
        )?)
    }

    fn files(&self) -> std::sync::MutexGuard<'_, HashMap<u64, Arc<Opened>>> {
        self.files.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What became of the hints so far.
    #[must_use]
    pub fn counts(&self) -> Counts {
        let [served, open, identity, read, digest, early, drops, dropped] =
            self.counts.each_ref().map(|c| c.load(Ordering::Relaxed));
        Counts {
            served,
            open,
            identity,
            read,
            digest,
            early,
            drops,
            dropped,
        }
    }

    fn count(&self, index: usize) {
        self.counts[index].fetch_add(1, Ordering::Relaxed);
    }

    /// The guest released handle `fh`: close its backing file. The last one also frees the
    /// pooled read buffers. Returns the range of the handle's file to drop now, if any
    /// ([`Retention::release`]).
    pub fn released(&self, fh: u64) -> Option<DropRange> {
        let range = self.retention().release(fh);
        let mut files = self.files();
        files.remove(&fh);
        if files.is_empty() {
            drop(files);
            self.pool
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clear();
        }
        self.dropping(range)
    }

    /// A read buffer from the pool (empty if there is none).
    #[must_use]
    pub fn buffer(&self) -> Vec<u8> {
        self.pool
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop()
            .unwrap_or_default()
    }

    /// Returns a read buffer to the pool, while a backing file is open and the pool has room.
    pub fn recycle(&self, buf: Vec<u8>) {
        if buf.capacity() == 0 || self.files().is_empty() {
            return;
        }
        let mut pool = self.pool.lock().unwrap_or_else(PoisonError::into_inner);
        if pool.len() < POOL {
            pool.push(buf);
        }
    }

    /// Whether a `READ` of `size` bytes on handle `fh` is worth reading early: the handle's
    /// file is known from an earlier hint.
    #[must_use]
    pub fn knows(&self, fh: u64, size: u32) -> bool {
        size >= MIN_EARLY_LEN && self.files().contains_key(&fh)
    }

    /// Reads `size` bytes at `offset` from handle `fh`'s backing file into `buf` (from
    /// [`Self::buffer`]), before the host's hint. `Err(buf)` if the handle has no file or the
    /// read fails.
    ///
    /// # Errors
    ///
    /// The buffer, unused, if nothing was read.
    pub fn read_early(
        &self,
        fh: u64,
        offset: u64,
        size: u32,
        mut buf: Vec<u8>,
    ) -> Result<Early, Vec<u8>> {
        let Some(opened) = self.files().get(&fh).map(Arc::clone) else {
            return Err(buf);
        };
        let before = identity_of(&opened.file);
        if before.is_none() {
            return Err(buf);
        }
        let Ok((data, done)) = read_into(&opened, offset, size as usize, &mut buf) else {
            return Err(buf);
        };
        Ok(Early {
            opened,
            fh,
            offset,
            before,
            buf,
            data,
            done,
        })
    }

    /// The reply to `hint`'s `READ` from an early read, after the same checks as
    /// [`Self::serve`]: the same handle, offset and path; the host's identity before and after
    /// the read; at least the host's length; the host's digest. If anything differs, the hint
    /// is served as if there had been no early read. Returns the buffer and the reply's range
    /// in it, if any.
    pub fn finish_early(
        &self,
        hint: &ReadHint<'_>,
        early: Early,
    ) -> (Vec<u8>, Option<std::ops::Range<usize>>) {
        let Early {
            opened,
            fh,
            offset,
            before,
            mut buf,
            data,
            done,
        } = early;
        let len = hint.len as usize;
        let matches = fh == hint.fh
            && offset == hint.offset
            && opened.path == hint.path
            && before == Some(hint.identity)
            && done >= len
            && identity_of(&opened.file) == Some(hint.identity)
            && digest(hint.seed, &buf[data..data + len]) == hint.digest;
        if matches && let Some(range) = reply_header(&mut buf, data, len, hint.unique) {
            self.count(0);
            self.count(5);
            return (buf, Some(range));
        }
        let range = self.serve_range(hint, &mut buf);
        self.count(match range {
            Ok(_) => 0,
            Err(None) => 1,
            Err(Some(refused)) => refused as usize,
        });
        (buf, range.ok())
    }

    /// Opens `path` below the root: a regular file, reached without symbolic links, `..`, or
    /// another mount.
    fn open(&self, path: &[u8]) -> io::Result<Opened> {
        let resolve = ResolveFlags::BENEATH
            | ResolveFlags::NO_SYMLINKS
            | ResolveFlags::NO_MAGICLINKS
            | ResolveFlags::NO_XDEV;
        // `O_NONBLOCK`: a FIFO (or device) put at the path in the meantime must not block the
        // open; it is refused below. Reads of regular files ignore the flag.
        let flags =
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NOCTTY | OFlags::NONBLOCK;
        let name = std::ffi::OsStr::from_bytes(path);
        let (fd, direct) = match rustix::fs::openat2(
            &self.root,
            name,
            flags | OFlags::DIRECT,
            Mode::empty(),
            resolve,
        ) {
            Ok(fd) => (fd, true),
            Err(rustix::io::Errno::INVAL) => (
                rustix::fs::openat2(&self.root, name, flags, Mode::empty(), resolve)?,
                false,
            ),
            Err(error) => return Err(error.into()),
        };
        let st = rustix::fs::fstat(&fd)?;
        if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
            return Err(io::Error::from_raw_os_error(
                rustix::io::Errno::NXIO.raw_os_error(),
            ));
        }
        Ok(Opened {
            path: path.to_vec(),
            file: File::from(fd),
            direct,
        })
    }

    /// The backing file of `hint`'s handle and path, and whether it was opened just now.
    fn opened(&self, hint: &ReadHint<'_>) -> io::Result<(Arc<Opened>, bool)> {
        if let Some(opened) = self.files().get(&hint.fh)
            && opened.path == hint.path
        {
            return Ok((Arc::clone(opened), false));
        }
        let opened = Arc::new(self.open(hint.path)?);
        self.files().insert(hint.fh, Arc::clone(&opened));
        Ok((opened, true))
    }

    /// The reply to `hint`'s `READ` from the backing, if its bytes match: written into
    /// `buf`, returned as the message's range of it. `None` if anything does not fit; the
    /// relay then asks the host for the data.
    pub fn serve<'b>(&self, hint: &ReadHint<'_>, buf: &'b mut Vec<u8>) -> Option<&'b [u8]> {
        let range = self.serve_range(hint, buf);
        self.count(match range {
            Ok(_) => 0,
            Err(None) => 1,
            Err(Some(refused)) => refused as usize,
        });
        Some(&buf[range.ok()?])
    }

    /// `Err(None)`: the file cannot be opened.
    fn serve_range(
        &self,
        hint: &ReadHint<'_>,
        buf: &mut Vec<u8>,
    ) -> Result<std::ops::Range<usize>, Option<Refused>> {
        let (opened, fresh) = self.opened(hint).map_err(|_| None)?;
        match read_matching(&opened, hint, buf) {
            Ok(range) => return Ok(range),
            Err(refused) if fresh => return Err(Some(refused)),
            Err(_) => {}
        }
        // The descriptor may name an older file at this path: once more with a fresh one.
        self.files().remove(&hint.fh);
        let (opened, _) = self.opened(hint).map_err(|_| None)?;
        read_matching(&opened, hint, buf).map_err(Some)
    }
}

/// The identity `fstat` gives the backing file, if it is still a regular file.
fn identity_of(file: &File) -> Option<Identity> {
    let st = rustix::fs::fstat(file).ok()?;
    (FileType::from_raw_mode(st.st_mode) == FileType::RegularFile).then(|| Identity {
        size: u64::try_from(st.st_size).unwrap_or(u64::MAX),
        mtime: (
            st.st_mtime,
            u32::try_from(st.st_mtime_nsec).unwrap_or(u32::MAX),
        ),
        ctime: (
            st.st_ctime,
            u32::try_from(st.st_ctime_nsec).unwrap_or(u32::MAX),
        ),
    })
}

/// Reads `hint.len` bytes at `hint.offset` from `opened` into `buf` behind room for a reply
/// header, and fills the header if the file has the host's identity before and after the read
/// and the bytes match the digest. Returns the message's range.
fn read_matching(
    opened: &Opened,
    hint: &ReadHint<'_>,
    buf: &mut Vec<u8>,
) -> Result<std::ops::Range<usize>, Refused> {
    if identity_of(&opened.file) != Some(hint.identity) {
        return Err(Refused::Identity);
    }
    let len = hint.len as usize;
    let (data, done) = read_into(opened, hint.offset, len, buf).map_err(|()| Refused::Read)?;
    if done < len {
        return Err(Refused::Read);
    }
    if identity_of(&opened.file) != Some(hint.identity) {
        return Err(Refused::Identity);
    }
    if digest(hint.seed, &buf[data..data + len]) != hint.digest {
        return Err(Refused::Digest);
    }
    reply_header(buf, data, len, hint.unique).ok_or(Refused::Read)
}

/// Reads up to `len` bytes at `offset` from `opened` into `buf` behind room for a reply
/// header, on an aligned address (for `O_DIRECT`). Returns where the data starts and how many
/// bytes were read: fewer than `len` only at the end of the file.
fn read_into(
    opened: &Opened,
    offset: u64,
    len: usize,
    buf: &mut Vec<u8>,
) -> Result<(usize, usize), ()> {
    // Whole blocks for `O_DIRECT`; the bytes past `len` are not used.
    let want = len.div_ceil(ALIGN) * ALIGN;
    let size = ALIGN + OUT_HEADER_LEN + want;
    if buf.len() < size {
        buf.resize(size, 0);
    }
    // The data starts on an aligned address, the header right before it.
    let addr = buf.as_ptr() as usize + OUT_HEADER_LEN;
    let start = (ALIGN - addr % ALIGN) % ALIGN;
    let data = start + OUT_HEADER_LEN;
    let mut done = 0;
    while done < len {
        match opened
            .file
            .read_at(&mut buf[data + done..data + want], offset + done as u64)
        {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return Err(()),
        }
        if opened.direct && done < len && done % ALIGN != 0 {
            // A short `O_DIRECT` read not at a block boundary: the end of the file.
            break;
        }
    }
    if !opened.direct {
        let _ = rustix::fs::fadvise(
            &opened.file,
            offset,
            std::num::NonZeroU64::new(len as u64),
            Advice::DontNeed,
        );
    }
    Ok((data, done.min(len)))
}

/// Writes the header of a reply with the `len` bytes at `data` in `buf` right before them and
/// returns the message's range.
fn reply_header(
    buf: &mut [u8],
    data: usize,
    len: usize,
    unique: u64,
) -> Option<std::ops::Range<usize>> {
    let start = data.checked_sub(OUT_HEADER_LEN)?;
    let total = u32::try_from(OUT_HEADER_LEN + len).ok()?;
    buf[start..start + 4].copy_from_slice(&total.to_ne_bytes());
    buf[start + 4..start + 8].copy_from_slice(&0_u32.to_ne_bytes());
    buf[start + 8..data].copy_from_slice(&unique.to_ne_bytes());
    Some(start..data + len)
}

/// How far behind the furthest `READ` of a sequential reader its pages are dropped: more than
/// the read-ahead the guest may have fetched but the reader not yet consumed. `hafend` gives
/// `validated+backing` shares a 16 MiB window (the most `hafen-init` allows), and an
/// asynchronous read-ahead runs up to two windows ahead of the reader: twice that.
pub const LAG: u64 = 64 << 20;

/// Smallest range dropped at once: one notification per 8 MiB read.
const STEP: u64 = 8 << 20;

/// Smallest file [`Retention`] considers.
pub const MIN_RETAINED_SIZE: u64 = 64 << 20;

/// Nodes whose kept prefix is remembered; the oldest entries go first beyond this.
const NODES: usize = 1024;

const MIB: u64 = 1 << 20;

/// A range of a node's pages to drop (`FUSE_NOTIFY_INVAL_INODE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DropRange {
    /// The node id.
    pub node: u64,
    /// First byte.
    pub offset: u64,
    /// Bytes.
    pub len: u64,
}

impl DropRange {
    /// The notification that drops the range (and, as every `INVAL_INODE`, the node's cached
    /// attributes).
    #[must_use]
    pub fn notification(&self) -> Vec<u8> {
        let mut out = crate::abi::Out::with_capacity(24);
        out.u64(self.node)
            .i64(i64::try_from(self.offset).unwrap_or(i64::MAX))
            .i64(i64::try_from(self.len).unwrap_or(i64::MAX));
        crate::abi::notification(crate::abi::notify::INVAL_INODE, &out.bytes)
    }
}

/// What to do with a handle's pages beyond the prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Keeping {
    /// The file's size is not known yet (no hint).
    Undecided,
    /// Keep the first this many bytes, drop behind the reader beyond.
    Keep(u64),
    /// Leave every page to the kernel: the file fits, is small, or is not read sequentially.
    Off,
}

#[derive(Debug, Clone, Copy)]
struct Stream {
    node: u64,
    mode: Keeping,
    /// End of the furthest `READ`.
    furthest: u64,
    /// Everything from the prefix up to here was dropped.
    dropped: u64,
}

/// A node's kept prefix, decided once while the node is remembered, so that reopens keep and
/// drop the same pages.
#[derive(Debug, Clone, Copy)]
struct Kept {
    prefix: u64,
    /// Files no larger than this fit: they are not dropped from.
    available: u64,
}

/// Which pages of the backing's large files the guest keeps (see the module documentation).
/// Pure bookkeeping: the relay feeds it the `READ`s it forwards and the sizes its hints tell,
/// and sends the ranges it returns. Every rule only ever drops pages.
#[derive(Debug, Default)]
pub struct Retention {
    /// Memory to judge by instead of the guest's ([`Backing::with_memory`]).
    memory: Option<u64>,
    streams: HashMap<u64, Stream>,
    nodes: HashMap<u64, Kept>,
    /// Insertion order of `nodes`, for the bound.
    order: std::collections::VecDeque<u64>,
}

impl Retention {
    /// A `READ` of `len` bytes at `offset` on handle `fh` of `node`. Returns the range to drop
    /// now: whole MiB from the prefix (or the last drop) up to [`LAG`] behind the furthest
    /// `READ`, at least `STEP` (8 MiB) at once. A `READ` more than [`LAG`] before the furthest one or
    /// beyond it ends dropping for the handle: it is not a sequential reader.
    pub fn read(&mut self, fh: u64, node: u64, offset: u64, len: u64) -> Option<DropRange> {
        let end = offset.saturating_add(len);
        let stream = self.streams.entry(fh).or_insert(Stream {
            node,
            mode: Keeping::Undecided,
            furthest: end,
            dropped: 0,
        });
        if stream.node != node {
            stream.mode = Keeping::Off;
            return None;
        }
        if end.saturating_add(LAG) < stream.furthest || offset > stream.furthest + LAG {
            stream.mode = Keeping::Off;
            return None;
        }
        stream.furthest = stream.furthest.max(end);
        let Keeping::Keep(prefix) = stream.mode else {
            return None;
        };
        let start = stream.dropped.max(prefix);
        let until = stream.furthest.saturating_sub(LAG) / MIB * MIB;
        if until < start.saturating_add(STEP) {
            return None;
        }
        stream.dropped = until;
        Some(DropRange {
            node,
            offset: start,
            len: until - start,
        })
    }

    /// A hint told that handle `fh`'s file has `size` bytes. Decides the handle's mode once:
    /// a file of at least [`MIN_RETAINED_SIZE`] larger than the memory `available()` reports
    /// keeps a prefix of half that memory (in whole MiB); its node keeps that prefix on later
    /// opens of files of its size. Without a figure from `available()`, nothing is dropped.
    pub fn sized(&mut self, fh: u64, size: u64, available: impl FnOnce() -> Option<u64>) {
        let Some(stream) = self.streams.get_mut(&fh) else {
            return;
        };
        if stream.mode != Keeping::Undecided {
            return;
        }
        if size < MIN_RETAINED_SIZE {
            stream.mode = Keeping::Off;
            return;
        }
        let node = stream.node;
        let kept = if let Some(kept) = self.nodes.get(&node) {
            *kept
        } else {
            let Some(available) = available() else {
                stream.mode = Keeping::Off;
                return;
            };
            Kept {
                prefix: available / 2 / MIB * MIB,
                available,
            }
        };
        if size <= kept.available {
            stream.mode = Keeping::Off;
            return;
        }
        stream.mode = Keeping::Keep(kept.prefix);
        if !self.nodes.contains_key(&node) {
            if self.order.len() >= NODES
                && let Some(oldest) = self.order.pop_front()
            {
                self.nodes.remove(&oldest);
            }
            self.order.push_back(node);
            self.nodes.insert(node, kept);
        }
    }

    /// The guest released handle `fh`: the range its reader read beyond the prefix and the
    /// last drop, to drop now. Otherwise each pass would leave its last [`LAG`] behind, and
    /// the kept pages would grow with every reopen until the file thrashes again.
    pub fn release(&mut self, fh: u64) -> Option<DropRange> {
        let stream = self.streams.remove(&fh)?;
        let Keeping::Keep(prefix) = stream.mode else {
            return None;
        };
        let start = stream.dropped.max(prefix);
        (stream.furthest > start).then(|| DropRange {
            node: stream.node,
            offset: start,
            len: stream.furthest - start,
        })
    }
}

/// The memory the guest can give a file's pages: `MemAvailable`, and within each memory
/// cgroup limit of this process (cgroup v2) the room left plus its reclaimable page cache.
/// `None` if `/proc/meminfo` cannot be read.
#[must_use]
pub fn available_memory() -> Option<u64> {
    let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
    let mut available = meminfo_available(&meminfo)?;
    let cgroup = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    if let Some(path) = cgroup_path(&cgroup) {
        let root = std::path::Path::new("/sys/fs/cgroup");
        let mut dir = root.join(path);
        while dir.starts_with(root) && dir != root {
            let read = |name: &str| std::fs::read_to_string(dir.join(name)).ok();
            if let (Some(max), Some(current), Some(stat)) = (
                read("memory.max"),
                read("memory.current"),
                read("memory.stat"),
            ) && let Some(room) = cgroup_room(&max, &current, &stat)
            {
                available = available.min(room);
            }
            dir.pop();
        }
    }
    Some(available)
}

/// `MemAvailable` of `/proc/meminfo`, in bytes.
fn meminfo_available(meminfo: &str) -> Option<u64> {
    meminfo.lines().find_map(|line| {
        let kib = line
            .strip_prefix("MemAvailable:")?
            .trim()
            .strip_suffix("kB")?;
        kib.trim().parse::<u64>().ok()?.checked_mul(1024)
    })
}

/// The cgroup v2 path of `/proc/self/cgroup` (`0::/a/b` gives `a/b`).
fn cgroup_path(cgroup: &str) -> Option<&str> {
    cgroup
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .map(|path| path.trim().trim_start_matches('/'))
        .filter(|path| !path.is_empty() && !path.split('/').any(|c| c == ".."))
}

/// Room for page cache within a cgroup: its limit (`memory.max`) minus what it uses, plus
/// its reclaimable page cache (`active_file`, `inactive_file`). `None` without a limit.
fn cgroup_room(max: &str, current: &str, stat: &str) -> Option<u64> {
    let max: u64 = max.trim().parse().ok()?;
    let current: u64 = current.trim().parse().ok()?;
    let field = |name: &str| {
        stat.lines()
            .find_map(|line| {
                line.strip_prefix(name)?
                    .strip_prefix(' ')?
                    .parse::<u64>()
                    .ok()
            })
            .unwrap_or(0)
    };
    let file = field("active_file").saturating_add(field("inactive_file"));
    Some(max.saturating_sub(current).saturating_add(file))
}

use std::os::unix::ffi::OsStrExt as _;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::{OUT_HEADER_LEN, out_len};

    fn dir() -> std::path::PathBuf {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "hafen-backing-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir).expect("dir");
        dir
    }

    fn backing(dir: &std::path::Path) -> Backing {
        Backing::new(OwnedFd::from(File::open(dir).expect("root")))
    }

    /// The identity of `root/path` (following symbolic links: the hint names the target's),
    /// or the default for a missing file.
    fn identity(root: &std::path::Path, path: &[u8]) -> Identity {
        use std::os::unix::fs::MetadataExt as _;
        std::fs::metadata(root.join(std::ffi::OsStr::from_bytes(path))).map_or_else(
            |_| Identity::default(),
            |m| Identity {
                size: m.size(),
                mtime: (m.mtime(), u32::try_from(m.mtime_nsec()).expect("ns")),
                ctime: (m.ctime(), u32::try_from(m.ctime_nsec()).expect("ns")),
            },
        )
    }

    fn hint<'a>(
        root: &std::path::Path,
        fh: u64,
        path: &'a [u8],
        offset: u64,
        data: &[u8],
    ) -> ReadHint<'a> {
        ReadHint {
            unique: 9,
            fh,
            offset,
            requested: u32::try_from(data.len()).expect("small"),
            len: u32::try_from(data.len()).expect("small"),
            seed: 77,
            digest: digest(77, data),
            identity: identity(root, path),
            path,
        }
    }

    #[test]
    fn serves_matching_bytes_as_a_reply() {
        let dir = dir();
        let data: Vec<u8> = (0..300_000_u32).map(|i| (i % 251) as u8).collect();
        std::fs::create_dir_all(dir.join("a")).expect("a");
        std::fs::write(dir.join("a/f"), &data).expect("write");
        let backing = backing(&dir);
        let mut buf = Vec::new();
        let range = &data[4096..4096 + 200_000];
        let message = backing
            .serve(&hint(&dir, 1, b"a/f", 4096, range), &mut buf)
            .expect("served")
            .to_vec();
        assert_eq!(out_len(&message), Some(message.len()));
        assert_eq!(&message[8..16], &9_u64.to_ne_bytes());
        assert_eq!(&message[OUT_HEADER_LEN..], range);
        // The tail of the file, shorter than a block.
        let tail = &data[294_912..];
        let message = backing
            .serve(&hint(&dir, 1, b"a/f", 294_912, tail), &mut buf)
            .expect("tail");
        assert_eq!(&message[OUT_HEADER_LEN..], tail);
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn anything_that_differs_is_refused() {
        let dir = dir();
        let data = vec![5_u8; 100_000];
        std::fs::write(dir.join("f"), &data).expect("write");
        std::fs::create_dir_all(dir.join("d")).expect("d");
        std::os::unix::fs::symlink("f", dir.join("link")).expect("link");
        std::os::unix::fs::symlink(".", dir.join("here")).expect("dir link");
        let backing = backing(&dir);
        let mut buf = Vec::new();
        let other = vec![6_u8; 100_000];
        assert!(
            backing
                .serve(&hint(&dir, 1, b"f", 0, &other), &mut buf)
                .is_none(),
            "digest"
        );
        assert!(
            backing
                .serve(&hint(&dir, 2, b"link", 0, &data), &mut buf)
                .is_none(),
            "symlink"
        );
        assert!(
            backing
                .serve(&hint(&dir, 3, b"here/f", 0, &data), &mut buf)
                .is_none(),
            "dir link"
        );
        assert!(
            backing
                .serve(&hint(&dir, 4, b"d", 0, &data), &mut buf)
                .is_none(),
            "directory"
        );
        assert!(
            backing
                .serve(&hint(&dir, 5, b"gone", 0, &data), &mut buf)
                .is_none(),
            "missing"
        );
        let longer = vec![5_u8; 100_001];
        assert!(
            backing
                .serve(&hint(&dir, 6, b"f", 0, &longer), &mut buf)
                .is_none(),
            "past the end"
        );
        assert!(
            backing
                .serve(&hint(&dir, 7, b"f", 0, &data), &mut buf)
                .is_some(),
            "the real one"
        );
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn identical_bytes_of_another_file_are_refused() {
        let dir = dir();
        let data = vec![8_u8; 80_000];
        std::fs::write(dir.join("f"), &data).expect("write");
        std::fs::write(dir.join("g"), &data).expect("write");
        let g = File::options()
            .write(true)
            .open(dir.join("g"))
            .expect("open");
        g.set_modified(std::time::SystemTime::UNIX_EPOCH)
            .expect("mtime");
        let backing = backing(&dir);
        let mut buf = Vec::new();
        // The host read `f`; the backing's `g` has the same bytes but is another file.
        let wrong = ReadHint {
            path: b"g",
            ..hint(&dir, 1, b"f", 0, &data)
        };
        assert!(backing.serve(&wrong, &mut buf).is_none());
        assert_eq!(
            backing.counts(),
            Counts {
                identity: 1,
                ..Counts::default()
            },
            "refused before the bytes were compared"
        );
        assert!(
            backing
                .serve(&hint(&dir, 2, b"f", 0, &data), &mut buf)
                .is_some()
        );
        assert_eq!(backing.counts().served, 1);
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    /// A FIFO at the hint's path (a replacement after the host's checks) neither blocks the
    /// open nor is read: the test ends, and the hint is refused.
    #[test]
    fn a_fifo_is_refused_without_blocking() {
        let dir = dir();
        let data = vec![4_u8; 70_000];
        std::fs::write(dir.join("f"), &data).expect("write");
        let hint_identity = identity(&dir, b"f");
        std::fs::remove_file(dir.join("f")).expect("remove");
        rustix::fs::mknodat(
            rustix::fs::CWD,
            dir.join("f"),
            FileType::Fifo,
            Mode::from_raw_mode(0o644),
            0,
        )
        .expect("fifo");
        let backing = backing(&dir);
        let (done, result) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let hint = ReadHint {
                identity: hint_identity,
                ..hint(&dir, 1, b"f", 0, &data)
            };
            let served = backing.serve(&hint, &mut buf).is_some();
            done.send((served, backing.counts())).expect("send");
            std::fs::remove_dir_all(&dir).expect("cleanup");
        });
        let (served, counts) = result
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the open did not block");
        assert!(!served);
        assert_eq!(counts.open, 1, "refused as not a regular file");
        thread.join().expect("thread");
    }

    /// An early read is delivered only with the same checks as a hint's own read; whatever
    /// differs falls back to a fresh read, which delivers the host's bytes or nothing. Each
    /// case below differs in one respect only (the bytes match where they can), so every check
    /// is needed on its own.
    #[test]
    fn early_reads_are_checked_like_any_other() {
        let dir = dir();
        // Repeats every 64 KiB: the bytes at 0 and at 64 KiB are the same.
        let old: Vec<u8> = (0..262_144_u32).map(|i| (i % 65_536 % 251) as u8).collect();
        std::fs::write(dir.join("f"), &old).expect("write");
        std::fs::hard_link(dir.join("f"), dir.join("alias")).expect("link");
        let backing = backing(&dir);
        let mut buf = Vec::new();
        // The handle's file is unknown before its first hint: no early read.
        assert!(!backing.knows(1, 131_072));
        assert!(
            backing
                .serve(&hint(&dir, 1, b"f", 0, &old[..65_536]), &mut buf)
                .is_some()
        );
        assert!(backing.knows(1, 131_072));
        assert!(!backing.knows(1, 4096), "too small to bother");
        assert!(!backing.knows(2, 131_072), "another handle");
        let early = |offset| {
            backing
                .read_early(1, offset, 131_072, backing.buffer())
                .expect("read")
        };
        let data = &old[..131_072];

        let (buf, served) = backing.finish_early(&hint(&dir, 1, b"f", 65_536, data), early(65_536));
        assert_eq!(&buf[served.expect("served")][OUT_HEADER_LEN..], data);
        assert_eq!(backing.counts().early, 1);

        // Same bytes, but another offset, handle or path (a hard link: same file): refused
        // early, served by a fresh read.
        for (fh, offset, path) in [(1, 0, &b"f"[..]), (3, 65_536, b"f"), (1, 65_536, b"alias")] {
            let (buf, served) =
                backing.finish_early(&hint(&dir, fh, path, offset, data), early(65_536));
            assert_eq!(&buf[served.expect("fresh")][OUT_HEADER_LEN..], data);
            assert_eq!(backing.counts().early, 1, "{fh} {offset} {path:?}");
        }
        // Handle 1 names `f` again (the alias case reopened it as `alias`).
        assert!(
            backing
                .serve(&hint(&dir, 1, b"f", 0, &old[..65_536]), &mut Vec::new())
                .is_some()
        );
        let touch = |seconds| {
            File::options()
                .write(true)
                .open(dir.join("f"))
                .expect("open")
                .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds))
                .expect("mtime");
        };
        // Changed between the early read and the host's read (same bytes, new times): the
        // identity before the early read is not the host's.
        let before = early(0);
        touch(1_000);
        let (buf, served) = backing.finish_early(&hint(&dir, 1, b"f", 0, data), before);
        assert_eq!(&buf[served.expect("fresh")][OUT_HEADER_LEN..], data);
        assert_eq!(backing.counts().early, 1, "identity before");
        // Changed after the host's read: the identity now is not the host's; nothing at all.
        let after = early(0);
        let stale = hint(&dir, 1, b"f", 0, data);
        touch(2_000);
        assert!(
            backing.finish_early(&stale, after).1.is_none(),
            "identity after"
        );
        // Other bytes than the host's: nothing at all.
        let wrong = ReadHint {
            digest: digest(77, &old[1..=131_072]),
            ..hint(&dir, 1, b"f", 0, data)
        };
        assert!(backing.finish_early(&wrong, early(0)).1.is_none(), "digest");
        assert_eq!(backing.counts().early, 1);

        // The last release frees the pooled buffers.
        backing.recycle(buf);
        assert!(!backing.pool.lock().expect("pool").is_empty());
        backing.released(1);
        backing.released(3);
        assert!(backing.pool.lock().expect("pool").is_empty());
        assert!(!backing.knows(1, 131_072));
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn a_replaced_file_is_reopened_once() {
        let dir = dir();
        std::fs::write(dir.join("f"), vec![1_u8; 70_000]).expect("write");
        let backing = backing(&dir);
        let mut buf = Vec::new();
        let old = vec![1_u8; 70_000];
        assert!(
            backing
                .serve(&hint(&dir, 1, b"f", 0, &old), &mut buf)
                .is_some()
        );
        let new = vec![2_u8; 70_000];
        std::fs::write(dir.join(".tmp"), &new).expect("write");
        std::fs::rename(dir.join(".tmp"), dir.join("f")).expect("rename");
        assert!(
            backing
                .serve(&hint(&dir, 1, b"f", 0, &new), &mut buf)
                .is_some(),
            "the cached descriptor names the old file; a fresh one matches"
        );
        backing.released(1);
        assert!(backing.files().is_empty());
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    const M: u64 = 1 << 20;
    const NO_DROPS: [DropRange; 0] = [];

    /// Reads `[from, to)` on `fh` of `node` in `step`-byte `READ`s; returns the drops.
    fn sweep(
        r: &mut Retention,
        fh: u64,
        node: u64,
        from: u64,
        to: u64,
        step: u64,
    ) -> Vec<DropRange> {
        (from..to)
            .step_by(usize::try_from(step).expect("step"))
            .filter_map(|offset| r.read(fh, node, offset, step))
            .collect()
    }

    /// Checks that `drops` cover `[from, to)` exactly, in order, without gaps or overlap.
    fn covers(drops: &[DropRange], from: u64, to: u64) {
        let mut at = from;
        for d in drops {
            assert_eq!(d.offset, at, "{drops:?}");
            assert!(
                d.len >= STEP && d.offset % M == 0 && d.len % M == 0,
                "{d:?}"
            );
            at += d.len;
        }
        assert_eq!(at, to, "{drops:?}");
    }

    #[test]
    fn a_file_larger_than_memory_keeps_its_prefix_and_drops_behind_the_reader() {
        let mut r = Retention::default();
        let size = 1024 * M;
        // The first `READ` comes before the first hint tells the size.
        assert_eq!(r.read(1, 7, 0, 128 << 10), None);
        r.sized(1, size, || Some(700 * M));
        let drops = sweep(&mut r, 1, 7, 128 << 10, size, 128 << 10);
        // Prefix: half the memory. Nothing within `LAG` of the reader is dropped.
        let last = drops.last().expect("drops").offset + drops.last().expect("drops").len;
        covers(&drops, 350 * M, last);
        assert!(last <= size - LAG && last + LAG + STEP > size, "{last}");
        // The release drops the rest beyond the last drop.
        assert_eq!(
            r.release(1),
            Some(DropRange {
                node: 7,
                offset: last,
                len: size - last
            })
        );
        // A reopen keeps the same prefix whatever the memory now (decided once per node);
        // its first `READ` is where the kept prefix ends.
        assert_eq!(r.read(2, 7, 350 * M, M), None);
        r.sized(2, size, || panic!("not asked again"));
        let drops = sweep(&mut r, 2, 7, 351 * M, size, M);
        covers(
            &drops,
            350 * M,
            drops.last().expect("drops").offset + drops.last().expect("drops").len,
        );
        assert!(r.release(2).is_some());
        assert!(r.streams.is_empty());
    }

    #[test]
    fn files_that_fit_small_files_and_unknown_memory_keep_everything() {
        let mut r = Retention::default();
        // Fits: the file is no larger than the memory.
        assert_eq!(r.read(1, 7, 0, M), None);
        r.sized(1, 512 * M, || Some(512 * M));
        assert_eq!(sweep(&mut r, 1, 7, M, 512 * M, M), NO_DROPS);
        assert_eq!(r.release(1), None);
        // Small: memory is not even asked.
        assert_eq!(r.read(2, 8, 0, M), None);
        r.sized(2, MIN_RETAINED_SIZE - 1, || panic!("not asked"));
        assert_eq!(sweep(&mut r, 2, 8, M, MIN_RETAINED_SIZE, M), NO_DROPS);
        // Unknown memory: nothing dropped.
        assert_eq!(r.read(3, 9, 0, M), None);
        r.sized(3, 1024 * M, || None);
        assert_eq!(sweep(&mut r, 3, 9, M, 1024 * M, M), NO_DROPS);
        assert_eq!(r.release(3), None);
        // A hint for a handle without a `READ` seen, or a second hint, changes nothing.
        r.sized(4, 1024 * M, || panic!("no stream"));
        assert!(r.nodes.is_empty());
    }

    #[test]
    fn a_reader_that_is_not_sequential_is_left_alone() {
        for jump in [
            |at: u64| at + LAG + M,                   // forward, past the read-ahead
            |at: u64| at.saturating_sub(LAG + 2 * M), // back, behind the drops
        ] {
            let mut r = Retention::default();
            assert_eq!(r.read(1, 7, 0, M), None);
            r.sized(1, 1024 * M, || Some(100 * M));
            let drops = sweep(&mut r, 1, 7, M, 200 * M, M);
            assert_ne!(drops, NO_DROPS);
            assert_eq!(r.read(1, 7, jump(200 * M), M), None);
            assert_eq!(sweep(&mut r, 1, 7, 200 * M, 1024 * M, M), NO_DROPS, "off");
            assert_eq!(r.release(1), None);
        }
        // Another node on the same handle (never sent by the kernel): off.
        let mut r = Retention::default();
        assert_eq!(r.read(1, 7, 0, M), None);
        r.sized(1, 1024 * M, || Some(100 * M));
        assert_eq!(r.read(1, 8, M, M), None);
        assert_eq!(sweep(&mut r, 1, 7, 2 * M, 1024 * M, M), NO_DROPS);
    }

    #[test]
    fn a_node_keeps_its_prefix_only_for_files_too_large_for_its_memory() {
        let mut r = Retention::default();
        assert_eq!(r.read(1, 7, 0, M), None);
        r.sized(1, 1024 * M, || Some(600 * M));
        assert_ne!(sweep(&mut r, 1, 7, M, 1024 * M, M), NO_DROPS);
        let _ = r.release(1);
        // Replaced on the host by a file that fits the memory judged then: left alone.
        assert_eq!(r.read(2, 7, 0, M), None);
        r.sized(2, 500 * M, || panic!("decided"));
        assert_eq!(sweep(&mut r, 2, 7, M, 500 * M, M), NO_DROPS);
    }

    #[test]
    fn remembered_nodes_are_bounded() {
        let mut r = Retention::default();
        for node in 0..(NODES as u64 + 10) {
            assert_eq!(r.read(node, node, 0, M), None);
            r.sized(node, 1024 * M, || Some(100 * M));
            let _ = r.release(node);
        }
        assert_eq!(r.nodes.len(), NODES);
        assert_eq!(r.order.len(), NODES);
        assert!(!r.nodes.contains_key(&0) && r.nodes.contains_key(&(NODES as u64 + 9)));
    }

    #[test]
    fn a_drop_is_an_inval_inode_notification_for_the_range() {
        let message = DropRange {
            node: 42,
            offset: 350 * M,
            len: 8 * M,
        }
        .notification();
        assert_eq!(out_len(&message), Some(message.len()));
        assert_eq!(message.len(), OUT_HEADER_LEN + 24);
        assert_eq!(
            &message[4..8],
            &crate::abi::notify::INVAL_INODE.to_ne_bytes()
        );
        assert_eq!(&message[8..16], &0_u64.to_ne_bytes(), "a notification");
        assert_eq!(&message[16..24], &42_u64.to_ne_bytes());
        assert_eq!(&message[24..32], &(350 * M).to_ne_bytes());
        assert_eq!(&message[32..40], &(8 * M).to_ne_bytes());
    }

    #[test]
    fn the_backing_counts_its_drops() {
        let dir = dir();
        let backing = backing(&dir).with_memory(100 * M);
        assert_eq!(backing.requested(1, 7, 0, 1 << 20), None);
        backing.sized(1, 1024 * M);
        let mut dropped = 0;
        for offset in (M..400 * M).step_by(1 << 20) {
            if let Some(range) = backing.requested(1, 7, offset, 1 << 20) {
                dropped += range.len;
            }
        }
        dropped += backing.released(1).expect("rest").len;
        assert_eq!(dropped, 350 * M, "everything read beyond the prefix");
        let counts = backing.counts();
        assert_eq!(counts.dropped, dropped);
        assert!(counts.drops > 1);
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn memory_figures_are_parsed() {
        let meminfo = "MemTotal:        1000000 kB\nMemFree:          20000 kB\n\
                       MemAvailable:     700000 kB\nBuffers: 1 kB\n";
        assert_eq!(meminfo_available(meminfo), Some(700_000 * 1024));
        assert_eq!(meminfo_available("MemTotal: 1 kB\n"), None);
        assert_eq!(
            cgroup_path("0::/user.slice/a.scope\n"),
            Some("user.slice/a.scope")
        );
        assert_eq!(cgroup_path("0::/\n"), None, "the root has no limit file");
        assert_eq!(cgroup_path("0::/../x\n"), None);
        assert_eq!(cgroup_path("1:memory:/x\n"), None, "cgroup v1");
        let stat = "anon 10\nfile 900\nactive_file 300\ninactive_file 500\nshmem 100\n";
        assert_eq!(cgroup_room("1000\n", "800\n", stat), Some(200 + 800));
        assert_eq!(cgroup_room("max\n", "800\n", stat), None, "no limit");
        assert_eq!(
            cgroup_room("100\n", "800\n", stat),
            Some(800),
            "over the limit"
        );
    }

    #[test]
    fn nothing_escapes_the_root() {
        let dir = dir();
        std::fs::create_dir_all(dir.join("root")).expect("root");
        std::fs::write(dir.join("secret"), vec![3_u8; 70_000]).expect("write");
        std::os::unix::fs::symlink("../secret", dir.join("root/out")).expect("link");
        std::os::unix::fs::symlink(dir.join("secret"), dir.join("root/abs")).expect("link");
        let root = dir.join("root");
        let backing = backing(&root);
        let data = vec![3_u8; 70_000];
        let mut buf = Vec::new();
        for path in [&b"out"[..], b"abs"] {
            // The identity and digest are the target's: only the resolution refuses.
            assert!(
                backing
                    .serve(&hint(&root, 1, path, 0, &data), &mut buf)
                    .is_none(),
                "{path:?}"
            );
        }
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }
}

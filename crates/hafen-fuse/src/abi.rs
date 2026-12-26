//! The FUSE wire format (Linux `include/uapi/linux/fuse.h`), as far as the server uses it.
//!
//! Every message from the kernel is untrusted input: [`Request::parse`] checks every length
//! and returns [`Malformed`] instead of panicking, whatever the bytes are (a fuzz target in
//! `fuzz/` feeds it random input). Integers are in the machine's byte order; host and guest are
//! both little-endian (aarch64, and x86-64 for the Linux tests).

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;

/// The protocol major version this server speaks.
pub const KERNEL_VERSION: u32 = 7;
/// Oldest minor version accepted from the kernel: 7.33 (Linux 5.11) has
/// `FUSE_HANDLE_KILLPRIV_V2`.
pub const MIN_MINOR: u32 = 33;
/// Newest minor version the server answers with. Structure sizes the kernel uses follow the
/// minor version of the reply, so this pins every layout below.
pub const MAX_MINOR: u32 = 36;

/// Size of [`InHeader`] on the wire.
pub const IN_HEADER_LEN: usize = 40;
/// Size of the reply header on the wire.
pub const OUT_HEADER_LEN: usize = 16;

/// Operation codes (`enum fuse_opcode`).
#[allow(missing_docs, reason = "names as in fuse.h")]
pub mod opcode {
    pub const LOOKUP: u32 = 1;
    pub const FORGET: u32 = 2;
    pub const GETATTR: u32 = 3;
    pub const SETATTR: u32 = 4;
    pub const READLINK: u32 = 5;
    pub const SYMLINK: u32 = 6;
    pub const MKNOD: u32 = 8;
    pub const MKDIR: u32 = 9;
    pub const UNLINK: u32 = 10;
    pub const RMDIR: u32 = 11;
    pub const RENAME: u32 = 12;
    pub const LINK: u32 = 13;
    pub const OPEN: u32 = 14;
    pub const READ: u32 = 15;
    pub const WRITE: u32 = 16;
    pub const STATFS: u32 = 17;
    pub const RELEASE: u32 = 18;
    pub const FSYNC: u32 = 20;
    pub const SETXATTR: u32 = 21;
    pub const GETXATTR: u32 = 22;
    pub const LISTXATTR: u32 = 23;
    pub const REMOVEXATTR: u32 = 24;
    pub const FLUSH: u32 = 25;
    pub const INIT: u32 = 26;
    pub const OPENDIR: u32 = 27;
    pub const READDIR: u32 = 28;
    pub const RELEASEDIR: u32 = 29;
    pub const FSYNCDIR: u32 = 30;
    pub const GETLK: u32 = 31;
    pub const SETLK: u32 = 32;
    pub const SETLKW: u32 = 33;
    pub const ACCESS: u32 = 34;
    pub const CREATE: u32 = 35;
    pub const INTERRUPT: u32 = 36;
    pub const BMAP: u32 = 37;
    pub const DESTROY: u32 = 38;
    pub const IOCTL: u32 = 39;
    pub const POLL: u32 = 40;
    pub const BATCH_FORGET: u32 = 42;
    pub const FALLOCATE: u32 = 43;
    pub const READDIRPLUS: u32 = 44;
    pub const RENAME2: u32 = 45;
    pub const LSEEK: u32 = 46;
    pub const COPY_FILE_RANGE: u32 = 47;
    pub const SYNCFS: u32 = 50;
    pub const TMPFILE: u32 = 51;
    pub const STATX: u32 = 52;
}

/// Name of an opcode for statistics and logs.
#[must_use]
pub fn opcode_name(opcode: u32) -> &'static str {
    match opcode {
        opcode::LOOKUP => "LOOKUP",
        opcode::FORGET => "FORGET",
        opcode::GETATTR => "GETATTR",
        opcode::SETATTR => "SETATTR",
        opcode::READLINK => "READLINK",
        opcode::SYMLINK => "SYMLINK",
        opcode::MKNOD => "MKNOD",
        opcode::MKDIR => "MKDIR",
        opcode::UNLINK => "UNLINK",
        opcode::RMDIR => "RMDIR",
        opcode::RENAME => "RENAME",
        opcode::LINK => "LINK",
        opcode::OPEN => "OPEN",
        opcode::READ => "READ",
        opcode::WRITE => "WRITE",
        opcode::STATFS => "STATFS",
        opcode::RELEASE => "RELEASE",
        opcode::FSYNC => "FSYNC",
        opcode::SETXATTR => "SETXATTR",
        opcode::GETXATTR => "GETXATTR",
        opcode::LISTXATTR => "LISTXATTR",
        opcode::REMOVEXATTR => "REMOVEXATTR",
        opcode::FLUSH => "FLUSH",
        opcode::INIT => "INIT",
        opcode::OPENDIR => "OPENDIR",
        opcode::READDIR => "READDIR",
        opcode::RELEASEDIR => "RELEASEDIR",
        opcode::FSYNCDIR => "FSYNCDIR",
        opcode::GETLK => "GETLK",
        opcode::SETLK => "SETLK",
        opcode::SETLKW => "SETLKW",
        opcode::ACCESS => "ACCESS",
        opcode::CREATE => "CREATE",
        opcode::INTERRUPT => "INTERRUPT",
        opcode::BMAP => "BMAP",
        opcode::DESTROY => "DESTROY",
        opcode::IOCTL => "IOCTL",
        opcode::POLL => "POLL",
        opcode::BATCH_FORGET => "BATCH_FORGET",
        opcode::FALLOCATE => "FALLOCATE",
        opcode::READDIRPLUS => "READDIRPLUS",
        opcode::RENAME2 => "RENAME2",
        opcode::LSEEK => "LSEEK",
        opcode::COPY_FILE_RANGE => "COPY_FILE_RANGE",
        opcode::SYNCFS => "SYNCFS",
        opcode::TMPFILE => "TMPFILE",
        opcode::STATX => "STATX",
        _ => "OTHER",
    }
}

/// `INIT` flags (`FUSE_*` in fuse.h), the ones the server negotiates.
#[allow(missing_docs, reason = "names as in fuse.h")]
pub mod init {
    pub const ASYNC_READ: u32 = 1 << 0;
    pub const ATOMIC_O_TRUNC: u32 = 1 << 3;
    pub const BIG_WRITES: u32 = 1 << 5;
    pub const AUTO_INVAL_DATA: u32 = 1 << 12;
    pub const DO_READDIRPLUS: u32 = 1 << 13;
    pub const READDIRPLUS_AUTO: u32 = 1 << 14;
    pub const WRITEBACK_CACHE: u32 = 1 << 16;
    pub const PARALLEL_DIROPS: u32 = 1 << 18;
    pub const MAX_PAGES: u32 = 1 << 22;
    pub const CACHE_SYMLINKS: u32 = 1 << 23;
    pub const HANDLE_KILLPRIV_V2: u32 = 1 << 28;
}

/// `FOPEN_*` flags of an open reply.
#[allow(missing_docs, reason = "names as in fuse.h")]
pub mod fopen {
    pub const DIRECT_IO: u32 = 1 << 0;
    pub const KEEP_CACHE: u32 = 1 << 1;
    pub const CACHE_DIR: u32 = 1 << 3;
}

/// `FATTR_*`: which fields of a `SETATTR` are set.
#[allow(missing_docs, reason = "names as in fuse.h")]
pub mod fattr {
    pub const MODE: u32 = 1 << 0;
    pub const UID: u32 = 1 << 1;
    pub const GID: u32 = 1 << 2;
    pub const SIZE: u32 = 1 << 3;
    pub const ATIME: u32 = 1 << 4;
    pub const MTIME: u32 = 1 << 5;
    pub const FH: u32 = 1 << 6;
    pub const ATIME_NOW: u32 = 1 << 7;
    pub const MTIME_NOW: u32 = 1 << 8;
    pub const LOCKOWNER: u32 = 1 << 9;
    pub const CTIME: u32 = 1 << 10;
    pub const KILL_SUIDGID: u32 = 1 << 11;
}

/// `FUSE_GETATTR_FH`: `GETATTR` names an open file handle.
pub const GETATTR_FH: u32 = 1;
/// `FUSE_WRITE_KILL_SUIDGID`: the write must clear setuid/setgid (`HANDLE_KILLPRIV_V2`).
pub const WRITE_KILL_SUIDGID: u32 = 1 << 2;
/// `FUSE_OPEN_KILL_SUIDGID`: an `O_TRUNC` open must clear setuid/setgid.
pub const OPEN_KILL_SUIDGID: u32 = 1;
/// `RENAME_NOREPLACE`.
pub const RENAME_NOREPLACE: u32 = 1;
/// `RENAME_EXCHANGE`.
pub const RENAME_EXCHANGE: u32 = 2;

/// Notification codes (`enum fuse_notify_code`), sent with `unique == 0`.
pub mod notify {
    /// Drop cached attributes and pages of an inode.
    pub const INVAL_INODE: i32 = 2;
    /// Drop a cached directory entry (positive or negative).
    pub const INVAL_ENTRY: i32 = 3;
}

/// Hafen's own extension of the stream transport (never seen by the kernel): a barrier the
/// host sends after invalidations, as a notification with this code and the barrier's id in
/// the `unique`-sized body. The guest's relay writes the notifications before it in order and
/// answers with a request-shaped message with opcode [`HAFEN_BARRIER_ACK`] and the id as
/// `unique`. So the host knows the guest kernel has dropped the stale entries before it raises
/// inotify events over the control channel.
pub const HAFEN_BARRIER: i32 = 0x4846_0001;
/// The relay's answer to [`HAFEN_BARRIER`] (an opcode no kernel uses).
pub const HAFEN_BARRIER_ACK: u32 = 0x4846_0001;

/// A barrier notification with id `id`.
#[must_use]
pub fn barrier(id: u64) -> Vec<u8> {
    notification(HAFEN_BARRIER, &id.to_ne_bytes())
}

/// The relay's acknowledgement of barrier `id`: a bare request header.
#[must_use]
pub fn barrier_ack(id: u64) -> Vec<u8> {
    let mut out = Out::with_capacity(IN_HEADER_LEN);
    out.u32(IN_HEADER_LEN.try_into().unwrap_or(u32::MAX))
        .u32(HAFEN_BARRIER_ACK)
        .u64(id)
        .u64(0)
        .u32(0)
        .u32(0)
        .u32(0)
        .u16(0)
        .u16(0);
    out.bytes
}

/// The id of a barrier notification, if `message` is one.
#[must_use]
pub fn barrier_id(message: &[u8]) -> Option<u64> {
    if message.len() != OUT_HEADER_LEN + 8 {
        return None;
    }
    let mut c = Cursor { bytes: message };
    let _len = c.u32().ok()?;
    let code = c.u32().ok()?;
    let unique = c.u64().ok()?;
    (unique == 0 && i32::from_ne_bytes(code.to_ne_bytes()) == HAFEN_BARRIER)
        .then(|| c.u64().ok())?
}

/// Version of the verified backing reads ([`ReadHint`]) this code speaks. Host and relay only
/// use them if both name exactly this version.
pub const BACKING_VERSION: u32 = 2;

/// The relay's offer of verified backing reads (an opcode no kernel uses), sent once right
/// after the connection, and only if the host configured a backing for the share: a request
/// header with `unique == 0` and [`BACKING_VERSION`] as the body. Without it the host never
/// sends a [`ReadHint`], so a relay that does not know hints never sees one.
pub const HAFEN_BACKING_READY: u32 = 0x4846_0002;

/// The host's answer to a `READ` instead of the data (code in the reply's error field, which
/// is negative or 0 in every reply the kernel accepts): the relay reads the bytes from its
/// private read-only mount of the same share and delivers them only if their digest equals
/// the one in the hint. See [`ReadHint`].
pub const HAFEN_READ_HINT: i32 = 0x4846_0003;

/// The relay's request for the data of a `READ` it could not serve from its backing (an opcode
/// no kernel uses): a `READ` request with this opcode, answered with an ordinary reply.
pub const HAFEN_READ_DIRECT: u32 = 0x4846_0004;

/// Version of the names the relay answers itself ([`crate::names`]). Host and relay only use
/// them if both name exactly this version.
pub const NAMES_VERSION: u32 = 1;

/// The relay's offer to answer names itself (an opcode no kernel uses), sent once right after
/// the connection: a request header with `unique == 0` and [`NAMES_VERSION`] as the body.
pub const HAFEN_NAMES_READY: u32 = 0x4846_0005;

/// The host's grant after [`HAFEN_NAMES_READY`], only with
/// [`Profile::relay_names`](crate::Profile::relay_names): a notification with this code,
/// [`NAMES_VERSION`] and the negative timeout in nanoseconds. Without it the relay forwards
/// every request, so a relay that does not know the grant, or a host that never sends it,
/// changes nothing.
pub const HAFEN_NAMES: i32 = 0x4846_0006;

/// The relay's [`HAFEN_NAMES_READY`] message.
#[must_use]
pub fn names_ready(version: u32) -> Vec<u8> {
    request(HAFEN_NAMES_READY, 0, 0, &u64::from(version).to_ne_bytes())
}

/// The version offered by a [`HAFEN_NAMES_READY`] message, if `message` is exactly one.
#[must_use]
pub fn names_ready_version(message: &[u8]) -> Option<u32> {
    offered_version(message, HAFEN_NAMES_READY)
}

/// The host's [`HAFEN_NAMES`] grant: misses in a directory the guest just created may be
/// answered for `negative` (zero: never).
#[must_use]
pub fn names_grant(negative: std::time::Duration) -> Vec<u8> {
    let mut body = Out::with_capacity(16);
    body.u64(u64::from(NAMES_VERSION))
        .u64(u64::try_from(negative.as_nanos()).unwrap_or(u64::MAX));
    notification(HAFEN_NAMES, &body.bytes)
}

/// The negative timeout of a [`HAFEN_NAMES`] grant for [`NAMES_VERSION`], if `message` is
/// exactly one.
#[must_use]
pub fn names_granted(message: &[u8]) -> Option<std::time::Duration> {
    if message.len() != OUT_HEADER_LEN + 16 {
        return None;
    }
    let mut c = Cursor { bytes: message };
    let len = c.u32().ok()?;
    let code = c.u32().ok()?;
    let unique = c.u64().ok()?;
    let version = c.u64().ok()?;
    let negative = c.u64().ok()?;
    (len as usize == message.len()
        && unique == 0
        && i32::from_ne_bytes(code.to_ne_bytes()) == HAFEN_NAMES
        && version == u64::from(NAMES_VERSION))
    .then(|| std::time::Duration::from_nanos(negative))
}

/// The host's current attributes of a directory (never seen by the kernel), sent only after
/// a [`HAFEN_NAMES`] grant, in front of the reply to a request that changed the directory: a
/// notification with this code, the node, the attribute timeout in nanoseconds and the
/// 88-byte `fuse_attr`. The host reads the attributes while it holds the stream for writing,
/// so they are newer than every reply written before ([`crate::names`]).
pub const HAFEN_ATTR: i32 = 0x4846_0007;

/// A [`HAFEN_ATTR`] message for directory `node`.
#[must_use]
pub fn attr_note(node: u64, valid: std::time::Duration, attr: &Attr) -> Vec<u8> {
    let mut body = Out::with_capacity(16 + 88);
    body.u64(node)
        .u64(u64::try_from(valid.as_nanos()).unwrap_or(u64::MAX));
    attr.write(&mut body);
    notification(HAFEN_ATTR, &body.bytes)
}

/// Node, attribute timeout and `fuse_attr` of a [`HAFEN_ATTR`] message, if `message` is
/// exactly one.
#[must_use]
pub fn attr_noted(message: &[u8]) -> Option<(u64, std::time::Duration, &[u8])> {
    if message.len() != OUT_HEADER_LEN + 16 + 88 {
        return None;
    }
    let mut c = Cursor { bytes: message };
    let len = c.u32().ok()?;
    let code = c.u32().ok()?;
    let unique = c.u64().ok()?;
    let node = c.u64().ok()?;
    let valid = c.u64().ok()?;
    (len as usize == message.len()
        && unique == 0
        && i32::from_ne_bytes(code.to_ne_bytes()) == HAFEN_ATTR)
        .then(|| (node, std::time::Duration::from_nanos(valid), c.bytes))
}

/// Longest path in a [`ReadHint`].
pub const MAX_HINT_PATH: usize = 4096;

/// A bare request header with `opcode`, `unique` and `nodeid`, plus `body`.
fn request(opcode: u32, unique: u64, nodeid: u64, body: &[u8]) -> Vec<u8> {
    let len = IN_HEADER_LEN + body.len();
    let mut out = Out::with_capacity(len);
    out.u32(u32::try_from(len).unwrap_or(u32::MAX))
        .u32(opcode)
        .u64(unique)
        .u64(nodeid)
        .u32(0)
        .u32(0)
        .u32(0)
        .u16(0)
        .u16(0)
        .raw(body);
    out.bytes
}

/// The relay's [`HAFEN_BACKING_READY`] message.
#[must_use]
pub fn backing_ready(version: u32) -> Vec<u8> {
    request(HAFEN_BACKING_READY, 0, 0, &u64::from(version).to_ne_bytes())
}

/// The version offered by a [`HAFEN_BACKING_READY`] message, if `message` is exactly one.
#[must_use]
pub fn backing_ready_version(message: &[u8]) -> Option<u32> {
    offered_version(message, HAFEN_BACKING_READY)
}

/// The version in an offer of the relay with `opcode`, if `message` is exactly one.
fn offered_version(message: &[u8], opcode: u32) -> Option<u32> {
    let header = InHeader::parse(message).ok()?;
    if header.opcode != opcode
        || header.unique != 0
        || message.len() != IN_HEADER_LEN + 8
        || header.len as usize != message.len()
    {
        return None;
    }
    let mut c = Cursor {
        bytes: &message[IN_HEADER_LEN..],
    };
    u32::try_from(c.u64().ok()?).ok()
}

/// A [`HAFEN_READ_DIRECT`] request: `READ` of `size` bytes at `offset` of handle `fh`.
#[must_use]
pub fn read_direct(unique: u64, fh: u64, offset: u64, size: u32) -> Vec<u8> {
    let mut body = Out::with_capacity(40);
    // `struct fuse_read_in`: fh, offset, size, read_flags, lock_owner, flags, padding.
    body.u64(fh)
        .u64(offset)
        .u32(size)
        .u32(0)
        .u64(0)
        .u32(0)
        .u32(0);
    request(HAFEN_READ_DIRECT, unique, 0, &body.bytes)
}

/// What a hint's file must look like in the backing, besides its bytes: the attributes of the
/// host's descriptor after the read. The relay compares them exactly with `fstat` of its
/// backing file, so a different file (a replacement, a stale lookup) is refused even before
/// its bytes are compared; the digest is the second, independent check, not the only one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Identity {
    /// Size in bytes.
    pub size: u64,
    /// Modification time: seconds and nanoseconds.
    pub mtime: (i64, u32),
    /// Status change time: seconds and nanoseconds (no process sets it at will).
    pub ctime: (i64, u32),
}

/// [`HAFEN_READ_HINT`]: where the relay finds the bytes of a `READ`, and their digest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadHint<'a> {
    /// The `READ`'s request id.
    pub unique: u64,
    /// The `READ`'s handle (the relay keeps one backing descriptor per handle).
    pub fh: u64,
    /// The `READ`'s offset.
    pub offset: u64,
    /// The size the `READ` asked for (for [`read_direct`]).
    pub requested: u32,
    /// The bytes the host read: the reply carries exactly this many.
    pub len: u32,
    /// Seed of the digest, fresh for every hint.
    pub seed: u64,
    /// [`digest`] of the host's bytes.
    pub digest: u128,
    /// The attributes the backing file must have.
    pub identity: Identity,
    /// The file relative to the share's root, `/`-separated, without `.`, `..` or empty
    /// components.
    pub path: &'a [u8],
}

/// Fixed part of a hint's body.
const HINT_FIXED: usize = 8 + 8 + 4 + 4 + 8 + 16 + 8 + 8 + 4 + 8 + 4;

impl<'a> ReadHint<'a> {
    /// The whole message.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut body = Out::with_capacity(HINT_FIXED + self.path.len());
        body.u64(self.fh)
            .u64(self.offset)
            .u32(self.requested)
            .u32(self.len)
            .u64(self.seed)
            .raw(&self.digest.to_ne_bytes())
            .u64(self.identity.size)
            .u64(self.identity.mtime.0.cast_unsigned())
            .u32(self.identity.mtime.1)
            .u64(self.identity.ctime.0.cast_unsigned())
            .u32(self.identity.ctime.1)
            .raw(self.path);
        reply(self.unique, HAFEN_READ_HINT, &body.bytes)
    }

    /// The hint in `message`, if it is exactly one with a valid path.
    #[must_use]
    pub fn parse(message: &'a [u8]) -> Option<Self> {
        let mut c = Cursor { bytes: message };
        let len = c.u32().ok()? as usize;
        let code = i32::from_ne_bytes(c.u32().ok()?.to_ne_bytes());
        let unique = c.u64().ok()?;
        if len != message.len() || code != HAFEN_READ_HINT || unique == 0 {
            return None;
        }
        let fh = c.u64().ok()?;
        let offset = c.u64().ok()?;
        let requested = c.u32().ok()?;
        let len = c.u32().ok()?;
        let seed = c.u64().ok()?;
        let digest = u128::from_ne_bytes(c.take(16).ok()?.try_into().ok()?);
        let identity = Identity {
            size: c.u64().ok()?,
            mtime: (c.u64().ok()?.cast_signed(), c.u32().ok()?),
            ctime: (c.u64().ok()?.cast_signed(), c.u32().ok()?),
        };
        let path = c.rest();
        (len <= requested && valid_hint_path(path)).then_some(Self {
            unique,
            fh,
            offset,
            requested,
            len,
            seed,
            digest,
            identity,
            path,
        })
    }
}

/// Whether `path` is a relative path of normal components: not empty, at most
/// [`MAX_HINT_PATH`] bytes, no NUL, no leading or doubled `/`, no `.` or `..`.
#[must_use]
pub fn valid_hint_path(path: &[u8]) -> bool {
    !path.is_empty()
        && path.len() <= MAX_HINT_PATH
        && !path.contains(&0)
        && path
            .split(|&b| b == b'/')
            .all(|c| !c.is_empty() && c != b"." && c != b"..")
}

/// The digest of a hint: XXH3-128 of `data` with `seed`. It detects a difference between the
/// host's bytes and the relay's (a change in between, a torn read) that the [`Identity`] and
/// the path did not; it is not a cryptographic binding and never the only check. The seed
/// changes with every hint and only the host and the relay see it.
#[must_use]
pub fn digest(seed: u64, data: &[u8]) -> u128 {
    twox_hash::XxHash3_128::oneshot_with_seed(seed, data)
}

/// The input does not have the layout its opcode requires.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("malformed FUSE message")]
pub struct Malformed;

/// Bounds-checked reader over a message body.
#[derive(Debug, Clone, Copy)]
struct Cursor<'a> {
    bytes: &'a [u8],
}

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], Malformed> {
        if self.bytes.len() < n {
            return Err(Malformed);
        }
        let (head, rest) = self.bytes.split_at(n);
        self.bytes = rest;
        Ok(head)
    }

    fn u16(&mut self) -> Result<u16, Malformed> {
        let b = self.take(2)?;
        Ok(u16::from_ne_bytes([b[0], b[1]]))
    }

    fn u32(&mut self) -> Result<u32, Malformed> {
        let b = self.take(4)?;
        Ok(u32::from_ne_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn u64(&mut self) -> Result<u64, Malformed> {
        let b = self.take(8)?;
        let mut a = [0; 8];
        a.copy_from_slice(b);
        Ok(u64::from_ne_bytes(a))
    }

    fn i64(&mut self) -> Result<i64, Malformed> {
        self.u64().map(|v| i64::from_ne_bytes(v.to_ne_bytes()))
    }

    /// A NUL-terminated name: not empty, no `/`, not `.` or `..`.
    fn name(&mut self) -> Result<&'a OsStr, Malformed> {
        let end = self.bytes.iter().position(|&b| b == 0).ok_or(Malformed)?;
        let name = self.take(end)?;
        self.take(1)?;
        if name.is_empty() || name.contains(&b'/') || name == b"." || name == b".." {
            return Err(Malformed);
        }
        Ok(OsStr::from_bytes(name))
    }

    /// A NUL-terminated string without further checks (symlink targets, xattr names).
    fn cstr(&mut self) -> Result<&'a [u8], Malformed> {
        let end = self.bytes.iter().position(|&b| b == 0).ok_or(Malformed)?;
        let s = self.take(end)?;
        self.take(1)?;
        Ok(s)
    }

    fn rest(self) -> &'a [u8] {
        self.bytes
    }
}

/// `struct fuse_in_header`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InHeader {
    /// Length of the whole message, header included.
    pub len: u32,
    /// The operation.
    pub opcode: u32,
    /// Request id; the reply carries it back.
    pub unique: u64,
    /// The inode the request is about.
    pub nodeid: u64,
    /// Caller's user id in the guest.
    pub uid: u32,
    /// Caller's group id in the guest.
    pub gid: u32,
    /// Caller's process id in the guest.
    pub pid: u32,
}

impl InHeader {
    /// Parses the header at the start of `bytes`.
    ///
    /// # Errors
    ///
    /// [`Malformed`] if `bytes` is shorter than a header or `len` is smaller than one.
    pub fn parse(bytes: &[u8]) -> Result<Self, Malformed> {
        let mut c = Cursor { bytes };
        let header = Self {
            len: c.u32()?,
            opcode: c.u32()?,
            unique: c.u64()?,
            nodeid: c.u64()?,
            uid: c.u32()?,
            gid: c.u32()?,
            pid: c.u32()?,
        };
        let _total_extlen = c.u16()?;
        let _padding = c.u16()?;
        if (header.len as usize) < IN_HEADER_LEN {
            return Err(Malformed);
        }
        Ok(header)
    }
}

/// Fields of `fuse_setattr_in` the server uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SetAttr {
    /// `FATTR_*` bits.
    pub valid: u32,
    /// Open file handle, if `FATTR_FH`.
    pub fh: u64,
    /// New size.
    pub size: u64,
    /// New access time (seconds, nanoseconds).
    pub atime: (i64, u32),
    /// New modification time.
    pub mtime: (i64, u32),
    /// New mode (permission bits; the type bits are ignored).
    pub mode: u32,
    /// New owner.
    pub uid: u32,
    /// New group.
    pub gid: u32,
}

/// A parsed request body. Names are checked: never empty, never `.` or `..`, never with `/`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(missing_docs, reason = "fields as in fuse.h")]
pub enum Op<'a> {
    Init {
        major: u32,
        minor: u32,
        max_readahead: u32,
        flags: u32,
    },
    Lookup {
        name: &'a OsStr,
    },
    Forget {
        nlookup: u64,
    },
    BatchForget {
        items: Vec<(u64, u64)>,
    },
    GetAttr {
        fh: Option<u64>,
    },
    SetAttr(SetAttr),
    ReadLink,
    Symlink {
        name: &'a OsStr,
        target: &'a [u8],
    },
    Mknod {
        name: &'a OsStr,
        mode: u32,
        rdev: u32,
        umask: u32,
    },
    Mkdir {
        name: &'a OsStr,
        mode: u32,
        umask: u32,
    },
    Unlink {
        name: &'a OsStr,
    },
    Rmdir {
        name: &'a OsStr,
    },
    Rename {
        newdir: u64,
        flags: u32,
        old: &'a OsStr,
        new: &'a OsStr,
    },
    Link {
        oldnodeid: u64,
        name: &'a OsStr,
    },
    Open {
        flags: u32,
        open_flags: u32,
    },
    Create {
        name: &'a OsStr,
        flags: u32,
        mode: u32,
        umask: u32,
        open_flags: u32,
    },
    Read {
        fh: u64,
        offset: u64,
        size: u32,
    },
    Write {
        fh: u64,
        offset: u64,
        write_flags: u32,
        data: &'a [u8],
    },
    StatFs,
    Release {
        fh: u64,
    },
    Fsync {
        fh: u64,
        datasync: bool,
    },
    Flush {
        fh: u64,
    },
    OpenDir,
    ReadDir {
        fh: u64,
        offset: u64,
        size: u32,
        plus: bool,
    },
    ReleaseDir {
        fh: u64,
    },
    FsyncDir {
        fh: u64,
    },
    GetXattr {
        name: &'a [u8],
        size: u32,
    },
    ListXattr {
        size: u32,
    },
    SetXattr {
        name: &'a [u8],
        value: &'a [u8],
        flags: u32,
    },
    RemoveXattr {
        name: &'a [u8],
    },
    Access {
        mask: u32,
    },
    Fallocate {
        fh: u64,
        offset: u64,
        length: u64,
        mode: u32,
    },
    Lseek {
        fh: u64,
        offset: i64,
        whence: u32,
    },
    Interrupt,
    Destroy,
    /// Anything else: answered with `ENOSYS`.
    Unsupported,
}

/// One request from the kernel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request<'a> {
    /// The header.
    pub header: InHeader,
    /// The body.
    pub op: Op<'a>,
}

impl<'a> Request<'a> {
    /// Parses one whole message (`bytes.len()` must equal the header's `len`).
    ///
    /// # Errors
    ///
    /// [`Malformed`] for any message that does not have its opcode's layout.
    #[allow(clippy::too_many_lines, reason = "one arm per opcode")]
    pub fn parse(bytes: &'a [u8]) -> Result<Self, Malformed> {
        let header = InHeader::parse(bytes)?;
        if header.len as usize != bytes.len() {
            return Err(Malformed);
        }
        let mut c = Cursor {
            bytes: &bytes[IN_HEADER_LEN..],
        };
        let op = match header.opcode {
            opcode::INIT => Op::Init {
                major: c.u32()?,
                minor: c.u32()?,
                max_readahead: c.u32()?,
                flags: c.u32()?,
            },
            opcode::LOOKUP => Op::Lookup { name: c.name()? },
            opcode::FORGET => Op::Forget { nlookup: c.u64()? },
            opcode::BATCH_FORGET => {
                let count = c.u32()?;
                let _dummy = c.u32()?;
                // Each item is 16 bytes: the count cannot exceed what the message holds.
                if count as usize > c.bytes.len() / 16 {
                    return Err(Malformed);
                }
                let mut items = Vec::with_capacity(count as usize);
                for _ in 0..count {
                    items.push((c.u64()?, c.u64()?));
                }
                Op::BatchForget { items }
            }
            opcode::GETATTR => {
                let flags = c.u32()?;
                let _dummy = c.u32()?;
                let fh = c.u64()?;
                Op::GetAttr {
                    fh: (flags & GETATTR_FH != 0).then_some(fh),
                }
            }
            opcode::SETATTR => {
                let valid = c.u32()?;
                let _padding = c.u32()?;
                let fh = c.u64()?;
                let size = c.u64()?;
                let _lock_owner = c.u64()?;
                let atime = c.i64()?;
                let mtime = c.i64()?;
                let _ctime = c.u64()?;
                let atimensec = c.u32()?;
                let mtimensec = c.u32()?;
                let _ctimensec = c.u32()?;
                let mode = c.u32()?;
                let _unused4 = c.u32()?;
                let uid = c.u32()?;
                let gid = c.u32()?;
                Op::SetAttr(SetAttr {
                    valid,
                    fh,
                    size,
                    atime: (atime, atimensec),
                    mtime: (mtime, mtimensec),
                    mode,
                    uid,
                    gid,
                })
            }
            opcode::READLINK => Op::ReadLink,
            opcode::SYMLINK => {
                let name = c.name()?;
                let target = c.cstr()?;
                if target.is_empty() {
                    return Err(Malformed);
                }
                Op::Symlink { name, target }
            }
            opcode::MKNOD => {
                let mode = c.u32()?;
                let rdev = c.u32()?;
                let umask = c.u32()?;
                let _padding = c.u32()?;
                Op::Mknod {
                    name: c.name()?,
                    mode,
                    rdev,
                    umask,
                }
            }
            opcode::MKDIR => {
                let mode = c.u32()?;
                let umask = c.u32()?;
                Op::Mkdir {
                    name: c.name()?,
                    mode,
                    umask,
                }
            }
            opcode::UNLINK => Op::Unlink { name: c.name()? },
            opcode::RMDIR => Op::Rmdir { name: c.name()? },
            opcode::RENAME => {
                let newdir = c.u64()?;
                Op::Rename {
                    newdir,
                    flags: 0,
                    old: c.name()?,
                    new: c.name()?,
                }
            }
            opcode::RENAME2 => {
                let newdir = c.u64()?;
                let flags = c.u32()?;
                let _padding = c.u32()?;
                Op::Rename {
                    newdir,
                    flags,
                    old: c.name()?,
                    new: c.name()?,
                }
            }
            opcode::LINK => Op::Link {
                oldnodeid: c.u64()?,
                name: c.name()?,
            },
            opcode::OPEN => Op::Open {
                flags: c.u32()?,
                open_flags: c.u32()?,
            },
            opcode::CREATE => {
                let flags = c.u32()?;
                let mode = c.u32()?;
                let umask = c.u32()?;
                let open_flags = c.u32()?;
                Op::Create {
                    name: c.name()?,
                    flags,
                    mode,
                    umask,
                    open_flags,
                }
            }
            opcode::READ => {
                let fh = c.u64()?;
                let offset = c.u64()?;
                let size = c.u32()?;
                Op::Read { fh, offset, size }
            }
            opcode::WRITE => {
                let fh = c.u64()?;
                let offset = c.u64()?;
                let size = c.u32()?;
                let write_flags = c.u32()?;
                let _lock_owner = c.u64()?;
                let _flags = c.u32()?;
                let _padding = c.u32()?;
                let data = c.take(size as usize)?;
                Op::Write {
                    fh,
                    offset,
                    write_flags,
                    data,
                }
            }
            opcode::STATFS => Op::StatFs,
            opcode::RELEASE => Op::Release { fh: c.u64()? },
            opcode::RELEASEDIR => Op::ReleaseDir { fh: c.u64()? },
            opcode::FSYNC => {
                let fh = c.u64()?;
                let flags = c.u32()?;
                Op::Fsync {
                    fh,
                    datasync: flags & 1 != 0,
                }
            }
            opcode::FSYNCDIR => Op::FsyncDir { fh: c.u64()? },
            opcode::FLUSH => Op::Flush { fh: c.u64()? },
            opcode::OPENDIR => Op::OpenDir,
            opcode::READDIR | opcode::READDIRPLUS => {
                let fh = c.u64()?;
                let offset = c.u64()?;
                let size = c.u32()?;
                Op::ReadDir {
                    fh,
                    offset,
                    size,
                    plus: header.opcode == opcode::READDIRPLUS,
                }
            }
            opcode::GETXATTR => {
                let size = c.u32()?;
                let _padding = c.u32()?;
                Op::GetXattr {
                    name: c.cstr()?,
                    size,
                }
            }
            opcode::LISTXATTR => {
                let size = c.u32()?;
                Op::ListXattr { size }
            }
            opcode::SETXATTR => {
                // Without `FUSE_SETXATTR_EXT` (not negotiated) the header has two fields.
                let size = c.u32()?;
                let flags = c.u32()?;
                let name = c.cstr()?;
                let value = c.take(size as usize)?;
                Op::SetXattr { name, value, flags }
            }
            opcode::REMOVEXATTR => Op::RemoveXattr { name: c.cstr()? },
            opcode::ACCESS => Op::Access { mask: c.u32()? },
            opcode::FALLOCATE => {
                let fh = c.u64()?;
                let offset = c.u64()?;
                let length = c.u64()?;
                let mode = c.u32()?;
                Op::Fallocate {
                    fh,
                    offset,
                    length,
                    mode,
                }
            }
            opcode::LSEEK => {
                let fh = c.u64()?;
                let offset = c.i64()?;
                let whence = c.u32()?;
                Op::Lseek { fh, offset, whence }
            }
            opcode::INTERRUPT => Op::Interrupt,
            opcode::DESTROY => Op::Destroy,
            _ => Op::Unsupported,
        };
        let _ = c.rest();
        Ok(Self { header, op })
    }
}

/// Little helper to build reply bodies in the kernel's layouts.
#[derive(Debug, Default, Clone)]
pub struct Out {
    /// The bytes so far.
    pub bytes: Vec<u8>,
}

impl Out {
    /// An empty body with room for `capacity` bytes.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(capacity),
        }
    }

    /// Appends a `u16`.
    pub fn u16(&mut self, v: u16) -> &mut Self {
        self.bytes.extend_from_slice(&v.to_ne_bytes());
        self
    }

    /// Appends a `u32`.
    pub fn u32(&mut self, v: u32) -> &mut Self {
        self.bytes.extend_from_slice(&v.to_ne_bytes());
        self
    }

    /// Appends a `u64`.
    pub fn u64(&mut self, v: u64) -> &mut Self {
        self.bytes.extend_from_slice(&v.to_ne_bytes());
        self
    }

    /// Appends an `i64`.
    pub fn i64(&mut self, v: i64) -> &mut Self {
        self.bytes.extend_from_slice(&v.to_ne_bytes());
        self
    }

    /// Appends raw bytes.
    pub fn raw(&mut self, v: &[u8]) -> &mut Self {
        self.bytes.extend_from_slice(v);
        self
    }

    /// Pads to a multiple of 8 bytes (directory entries).
    pub fn pad8(&mut self) -> &mut Self {
        while !self.bytes.len().is_multiple_of(8) {
            self.bytes.push(0);
        }
        self
    }
}

/// `struct fuse_attr`, as the server fills it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[allow(missing_docs, reason = "fields as in fuse.h")]
pub struct Attr {
    pub ino: u64,
    pub size: u64,
    pub blocks: u64,
    pub atime: (i64, u32),
    pub mtime: (i64, u32),
    pub ctime: (i64, u32),
    pub mode: u32,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub rdev: u32,
    pub blksize: u32,
}

impl Attr {
    /// Appends the 88-byte `fuse_attr`.
    pub fn write(&self, out: &mut Out) {
        out.u64(self.ino)
            .u64(self.size)
            .u64(self.blocks)
            .i64(self.atime.0)
            .i64(self.mtime.0)
            .i64(self.ctime.0)
            .u32(self.atime.1)
            .u32(self.mtime.1)
            .u32(self.ctime.1)
            .u32(self.mode)
            .u32(self.nlink)
            .u32(self.uid)
            .u32(self.gid)
            .u32(self.rdev)
            .u32(self.blksize)
            .u32(0);
    }

    /// The file type bits (`S_IFMT`) as the `d_type` of a directory entry.
    #[must_use]
    pub fn dirent_type(&self) -> u32 {
        (self.mode >> 12) & 0o17
    }
}

/// Splits a duration into the seconds and nanoseconds fields of a reply.
#[must_use]
pub fn split_duration(d: std::time::Duration) -> (u64, u32) {
    (d.as_secs(), d.subsec_nanos())
}

/// Appends a `fuse_entry_out` (128 bytes).
pub fn entry_out(
    out: &mut Out,
    nodeid: u64,
    generation: u64,
    entry_valid: std::time::Duration,
    attr_valid: std::time::Duration,
    attr: &Attr,
) {
    let (es, en) = split_duration(entry_valid);
    let (as_, an) = split_duration(attr_valid);
    out.u64(nodeid)
        .u64(generation)
        .u64(es)
        .u64(as_)
        .u32(en)
        .u32(an);
    attr.write(out);
}

/// Appends a `fuse_attr_out` (104 bytes).
pub fn attr_out(out: &mut Out, attr_valid: std::time::Duration, attr: &Attr) {
    let (s, n) = split_duration(attr_valid);
    out.u64(s).u32(n).u32(0);
    attr.write(out);
}

/// A whole reply message: header plus body.
#[must_use]
pub fn reply(unique: u64, error: i32, body: &[u8]) -> Vec<u8> {
    let len = OUT_HEADER_LEN + body.len();
    let mut out = Out::with_capacity(len);
    out.u32(u32::try_from(len).unwrap_or(u32::MAX))
        .u32(u32::from_ne_bytes(error.to_ne_bytes()))
        .u64(unique)
        .raw(body);
    out.bytes
}

/// A notification message (`unique == 0`, the code in the error field).
#[must_use]
pub fn notification(code: i32, body: &[u8]) -> Vec<u8> {
    reply(0, code, body)
}

/// The length field of a reply or notification header, if `bytes` holds at least a header.
#[must_use]
pub fn out_len(bytes: &[u8]) -> Option<usize> {
    let b = bytes.get(..4)?;
    Some(u32::from_ne_bytes([b[0], b[1], b[2], b[3]]) as usize)
}

/// The length field of a request header, if `bytes` holds at least four bytes.
#[must_use]
pub fn in_len(bytes: &[u8]) -> Option<usize> {
    out_len(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hints_and_the_backing_offer_parse_strictly() {
        let hint = ReadHint {
            unique: 7,
            fh: 3,
            offset: 1 << 20,
            requested: 1 << 20,
            len: 1000,
            seed: 11,
            digest: digest(11, b"data"),
            identity: Identity {
                size: 5000,
                mtime: (-2, 999_999_999),
                ctime: (1_700_000_000, 1),
            },
            path: b"dir/file",
        };
        let message = hint.encode();
        assert_eq!(ReadHint::parse(&message), Some(hint));
        // A wrong length, a short message, a bad path, more than was asked for, request id 0.
        let mut longer = message.clone();
        longer.push(b'x');
        assert_eq!(ReadHint::parse(&longer), None);
        assert_eq!(ReadHint::parse(&message[..message.len() - 1]), None);
        for path in [&b""[..], b"/abs", b"a/../b", b"a//b", b".", b"a\0b"] {
            assert_eq!(
                ReadHint::parse(&ReadHint { path, ..hint }.encode()),
                None,
                "{path:?}"
            );
        }
        let more = ReadHint {
            len: hint.requested + 1,
            ..hint
        };
        assert_eq!(ReadHint::parse(&more.encode()), None);
        assert_eq!(
            ReadHint::parse(&ReadHint { unique: 0, ..hint }.encode()),
            None
        );
        // An ordinary reply is never a hint.
        assert_eq!(ReadHint::parse(&reply(7, 0, &message[16..])), None);

        let offer = backing_ready(BACKING_VERSION);
        assert_eq!(backing_ready_version(&offer), Some(BACKING_VERSION));
        assert_eq!(backing_ready_version(&offer[..offer.len() - 1]), None);
        let mut other = offer.clone();
        other[8] = 1;
        assert_eq!(backing_ready_version(&other), None, "unique 0 only");
        assert_eq!(
            backing_ready_version(&read_direct(1, 2, 3, 4)),
            None,
            "another opcode"
        );
    }

    fn message(opcode: u32, body: &[u8]) -> Vec<u8> {
        let len = u32::try_from(IN_HEADER_LEN + body.len()).expect("small");
        let mut out = Out::default();
        out.u32(len)
            .u32(opcode)
            .u64(7)
            .u64(1)
            .u32(0)
            .u32(0)
            .u32(42)
            .u16(0)
            .u16(0)
            .raw(body);
        out.bytes
    }

    #[test]
    fn parses_lookup_and_rejects_bad_names() {
        let bytes = message(opcode::LOOKUP, b"name\0");
        let request = Request::parse(&bytes).expect("parse");
        assert_eq!(request.header.unique, 7);
        assert_eq!(
            request.op,
            Op::Lookup {
                name: OsStr::new("name")
            }
        );
        for bad in [&b"..\0"[..], b".\0", b"a/b\0", b"\0", b"noterm"] {
            assert_eq!(
                Request::parse(&message(opcode::LOOKUP, bad)),
                Err(Malformed),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn rejects_inconsistent_lengths() {
        let mut bytes = message(opcode::LOOKUP, b"x\0");
        bytes.push(0);
        assert_eq!(Request::parse(&bytes), Err(Malformed), "len != buffer");
        assert_eq!(Request::parse(&bytes[..10]), Err(Malformed), "short header");
        // A WRITE whose size exceeds the message.
        let mut body = Out::default();
        body.u64(1).u64(0).u32(100).u32(0).u64(0).u32(0).u32(0);
        body.raw(b"short");
        assert_eq!(
            Request::parse(&message(opcode::WRITE, &body.bytes)),
            Err(Malformed)
        );
        // A batch forget that claims more items than it carries.
        let mut body = Out::default();
        body.u32(1000).u32(0).u64(1).u64(1);
        assert_eq!(
            Request::parse(&message(opcode::BATCH_FORGET, &body.bytes)),
            Err(Malformed)
        );
    }

    #[test]
    fn parses_rename2_and_write() {
        let mut body = Out::default();
        body.u64(9).u32(RENAME_NOREPLACE).u32(0).raw(b"a\0b\0");
        let bytes = message(opcode::RENAME2, &body.bytes);
        assert_eq!(
            Request::parse(&bytes).expect("parse").op,
            Op::Rename {
                newdir: 9,
                flags: RENAME_NOREPLACE,
                old: OsStr::new("a"),
                new: OsStr::new("b")
            }
        );
        let mut body = Out::default();
        body.u64(3).u64(4096).u32(3).u32(WRITE_KILL_SUIDGID);
        body.u64(0).u32(0).u32(0).raw(b"abc");
        let bytes = message(opcode::WRITE, &body.bytes);
        assert_eq!(
            Request::parse(&bytes).expect("parse").op,
            Op::Write {
                fh: 3,
                offset: 4096,
                write_flags: WRITE_KILL_SUIDGID,
                data: b"abc"
            }
        );
    }

    #[test]
    fn reply_layout() {
        let r = reply(5, -2, b"xy");
        assert_eq!(r.len(), 18);
        assert_eq!(out_len(&r), Some(18));
        assert_eq!(&r[4..8], &(-2i32).to_ne_bytes());
        assert_eq!(&r[8..16], &5u64.to_ne_bytes());
        let mut out = Out::default();
        entry_out(
            &mut out,
            1,
            0,
            std::time::Duration::from_millis(1500),
            std::time::Duration::ZERO,
            &Attr::default(),
        );
        assert_eq!(out.bytes.len(), 128);
        let mut out = Out::default();
        attr_out(&mut out, std::time::Duration::ZERO, &Attr::default());
        assert_eq!(out.bytes.len(), 104);
    }
}

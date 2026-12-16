//! Container export (`EXPORT_PORT`): a container's root file system as a tar archive, streamed to
//! the host (`docker export`).
//!
//! Moby mounts the container's snapshot read-only and tars it with `archive.Tar`; the snapshot
//! exists only in the guest, so the guest does both. [`rootfs::view`] turns the mounts into the
//! same read-only view `ReadRootfsFiles` uses, which holds only the snapshot's layers: volumes,
//! bind mounts, shares and the files `hafen-init` bind-mounts into the container (`hosts`,
//! `resolv.conf`) are mounts of the container's own mount namespace and never part of it.
//!
//! The archive matches Moby's (`pkg/archive`'s `TarWithOptions` with Go's `archive/tar`): the root
//! is not an entry, entries come depth first in byte order of their names, directories end in `/`,
//! a regular file seen before under another name becomes a hard link to its first path, sockets
//! are skipped, owners are numeric (no names), modification times whole seconds, and
//! `security.capability` travels as a PAX `SCHILY.xattr.` record. Headers are USTAR, preceded by
//! a PAX header for what USTAR cannot hold (long or non-ASCII names and link targets, sizes from
//! 8 GiB, large IDs, times before 1970, extended attributes). [`Header`] and [`encode`] are that
//! format (pure, tested on the host); the walk and the connection are Linux only.
//!
//! Confinement: the walk never follows a symbolic link and never leaves the mount. Every entry is
//! looked at with `fstatat(AT_SYMLINK_NOFOLLOW)` by its own name in an open directory, every
//! directory and file is opened by name with `openat2` (`RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS |
//! RESOLVE_NO_XDEV`, `O_NOFOLLOW`), and the metadata written is that of the opened descriptor. A
//! running container may change files meanwhile: an entry that vanished is skipped, a file that
//! shrank is padded with zeros and one that grew is cut at the size in its header, so the archive
//! stays well-formed. Only one directory is open at a time; its parents are opened again from the
//! root when the walk returns to them.
//!
//! Streaming: the archive goes out in `ExportChunk` frames of [`EXPORT_CHUNK_LEN`] bytes with
//! blocking writes, so the guest reads the file system only as fast as the host (and its client)
//! takes the archive. When the host closes the connection, the next write fails, the walk stops
//! and the root file system is unmounted.

use hafen_guest_api::v1::ExportOpen;

#[cfg(target_os = "linux")]
pub use self::linux::Sessions;
use crate::rootfs::{self, View};

/// Size of a tar block.
pub const BLOCK: usize = 512;

/// The kind of a tar entry, with its type flag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    /// A regular file of `size` bytes, which follow the header.
    File {
        size: u64,
    },
    /// A hard link to the entry named `target` (a path in the archive).
    HardLink {
        target: Vec<u8>,
    },
    Symlink {
        target: Vec<u8>,
    },
    CharDevice {
        major: u64,
        minor: u64,
    },
    BlockDevice {
        major: u64,
        minor: u64,
    },
    Directory,
    Fifo,
}

impl Kind {
    fn flag(&self) -> u8 {
        match self {
            Self::File { .. } => b'0',
            Self::HardLink { .. } => b'1',
            Self::Symlink { .. } => b'2',
            Self::CharDevice { .. } => b'3',
            Self::BlockDevice { .. } => b'4',
            Self::Directory => b'5',
            Self::Fifo => b'6',
        }
    }
}

/// One archive entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    /// The path in the archive: relative, `/`-separated, a directory's ending in `/`.
    pub path: Vec<u8>,
    pub kind: Kind,
    /// Permission bits plus setuid, setgid and sticky (`st_mode & 0o7777`).
    pub mode: u32,
    pub uid: u64,
    pub gid: u64,
    /// Modification time in whole seconds since the epoch.
    pub mtime: i64,
    /// Extended attributes, sorted by name: `SCHILY.xattr.<name>` PAX records.
    pub xattrs: Vec<(String, Vec<u8>)>,
}

/// Largest value an octal field of `len` bytes holds (`len - 1` digits and a NUL).
fn octal_limit(len: usize) -> u64 {
    1 << (3 * (len - 1))
}

/// Writes `value` as `len - 1` octal digits and a NUL, as Go's `archive/tar` does; 0 if it does
/// not fit (a PAX record holds it then).
fn octal(field: &mut [u8], value: u64) {
    let value = if value < octal_limit(field.len()) {
        value
    } else {
        0
    };
    let digits = field.len() - 1;
    let text = format!("{value:0digits$o}");
    field[..digits].copy_from_slice(text.as_bytes());
    field[digits] = 0;
}

/// Splits `path` into USTAR's prefix (up to 155 bytes) and name (up to 100 bytes) at a `/`, as
/// Go's `splitUSTARPath`.
fn split_ustar(path: &[u8]) -> Option<(&[u8], &[u8])> {
    if path.len() <= 100 {
        return Some((&[], path));
    }
    let mut limit = path.len().min(156);
    // A directory's trailing `/` is not a place to split.
    if limit == path.len() && path.ends_with(b"/") {
        limit -= 1;
    }
    // The last `/` that leaves a non-empty prefix of at most 155 and a non-empty name of at most
    // 100 bytes.
    let split = path[..limit].iter().rposition(|&b| b == b'/')?;
    let (prefix, name) = (&path[..split], &path[split + 1..]);
    (!prefix.is_empty() && !name.is_empty() && name.len() <= 100).then_some((prefix, name))
}

/// One PAX record, `"<len> <key>=<value>\n"`, its length counting itself.
fn pax_record(key: &str, value: &[u8]) -> Vec<u8> {
    let body = key.len() + value.len() + 3; // space, `=`, newline
    let mut len = body + 1;
    while body + len.to_string().len() > len {
        len += 1;
    }
    let len = body + len.to_string().len();
    let mut record = format!("{len} {key}=").into_bytes();
    record.extend_from_slice(value);
    record.push(b'\n');
    record
}

/// A USTAR header block. Strings that do not fit are cut (a PAX record holds them then).
fn ustar_block(header: &Header, name: &[u8], prefix: &[u8], size: u64, flag: u8) -> [u8; BLOCK] {
    let mut block = [0u8; BLOCK];
    let copy = |field: &mut [u8], value: &[u8]| {
        let len = value.len().min(field.len());
        field[..len].copy_from_slice(&value[..len]);
    };
    copy(&mut block[0..100], name);
    octal(&mut block[100..108], u64::from(header.mode & 0o7777));
    octal(&mut block[108..116], header.uid);
    octal(&mut block[116..124], header.gid);
    octal(&mut block[124..136], size);
    octal(
        &mut block[136..148],
        u64::try_from(header.mtime).unwrap_or(0),
    );
    block[156] = flag;
    let link = match &header.kind {
        Kind::HardLink { target } | Kind::Symlink { target } => target.as_slice(),
        _ => &[],
    };
    copy(&mut block[157..257], link);
    block[257..263].copy_from_slice(b"ustar\0");
    block[263..265].copy_from_slice(b"00");
    let (major, minor) = match header.kind {
        Kind::CharDevice { major, minor } | Kind::BlockDevice { major, minor } => (major, minor),
        _ => (0, 0),
    };
    octal(&mut block[329..337], major);
    octal(&mut block[337..345], minor);
    copy(&mut block[345..500], prefix);
    checksum(&mut block);
    block
}

/// Fills in the checksum: the sum of all bytes with the field as spaces, six octal digits, a NUL
/// and a space.
fn checksum(block: &mut [u8; BLOCK]) {
    block[148..156].fill(b' ');
    let sum: u64 = block.iter().map(|&b| u64::from(b)).sum();
    octal(&mut block[148..155], sum);
    block[155] = b' ';
}

/// The bytes in front of an entry's content: a PAX header (if needed) and the USTAR header.
#[must_use]
pub fn encode(header: &Header) -> Vec<u8> {
    let size = match header.kind {
        Kind::File { size } => size,
        _ => 0,
    };
    let mut records: Vec<(String, Vec<u8>)> = Vec::new();
    let fits = |value: &[u8], len: usize| value.len() <= len && value.is_ascii();
    if let Kind::HardLink { target } | Kind::Symlink { target } = &header.kind
        && !fits(target, 100)
    {
        records.push(("linkpath".to_owned(), target.clone()));
    }
    if size >= octal_limit(12) {
        records.push(("size".to_owned(), size.to_string().into_bytes()));
    }
    for (key, value) in [("uid", header.uid), ("gid", header.gid)] {
        if value >= octal_limit(8) {
            records.push((key.to_owned(), value.to_string().into_bytes()));
        }
    }
    if header.mtime < 0 || u64::try_from(header.mtime).is_ok_and(|t| t >= octal_limit(12)) {
        records.push(("mtime".to_owned(), header.mtime.to_string().into_bytes()));
    }
    for (name, value) in &header.xattrs {
        records.push((format!("SCHILY.xattr.{name}"), value.clone()));
    }
    // Go's writer uses USTAR's prefix field only when no PAX header is needed otherwise; with
    // one, a path that does not fit the name field goes into a `path` record.
    let split = if fits(&header.path, 100) {
        Some((&[][..], header.path.as_slice()))
    } else if records.is_empty() && header.path.is_ascii() {
        split_ustar(&header.path)
    } else {
        None
    };
    if split.is_none() {
        records.push(("path".to_owned(), header.path.clone()));
    }
    let mut out = Vec::with_capacity(BLOCK * 2);
    if !records.is_empty() {
        records.sort();
        let data: Vec<u8> = records
            .iter()
            .flat_map(|(key, value)| pax_record(key, value))
            .collect();
        let pax_name = pax_name(&header.path);
        let pax = Header {
            path: pax_name.clone(),
            kind: Kind::File {
                size: data.len() as u64,
            },
            mode: 0,
            uid: 0,
            gid: 0,
            mtime: 0,
            xattrs: Vec::new(),
        };
        out.extend_from_slice(&ustar_block(&pax, &pax_name, &[], data.len() as u64, b'x'));
        out.extend_from_slice(&data);
        out.resize(out.len() + padding(data.len() as u64), 0);
    }
    let (prefix, name) = split.unwrap_or((&[], &header.path));
    out.extend_from_slice(&ustar_block(header, name, prefix, size, header.kind.flag()));
    out
}

/// The name of a PAX header, as Go's: `PaxHeaders.0/` in front of the entry's base name, ASCII,
/// at most 100 bytes.
fn pax_name(path: &[u8]) -> Vec<u8> {
    let trimmed = path.strip_suffix(b"/").unwrap_or(path);
    let (dir, base) = match trimmed.iter().rposition(|&b| b == b'/') {
        Some(slash) => (&trimmed[..slash], &trimmed[slash + 1..]),
        None => (&[][..], trimmed),
    };
    let mut name = Vec::new();
    if !dir.is_empty() {
        name.extend_from_slice(dir);
        name.push(b'/');
    }
    name.extend_from_slice(b"PaxHeaders.0/");
    name.extend_from_slice(base);
    name.retain(u8::is_ascii);
    name.truncate(100);
    name
}

/// Zero bytes after `size` bytes of content up to the next block.
#[must_use]
pub fn padding(size: u64) -> usize {
    // At most 511.
    usize::try_from((BLOCK as u64 - size % BLOCK as u64) % BLOCK as u64).unwrap_or(0)
}

/// The end of an archive: two zero blocks.
pub const END: [u8; 2 * BLOCK] = [0; 2 * BLOCK];

/// Checks an `ExportOpen`: exactly one root file system mount, as a read-only view. The error
/// text is for the host.
pub fn plan(open: &ExportOpen) -> Result<View, String> {
    let [mount] = open.mounts.as_slice() else {
        return Err(format!(
            "expected exactly one root file system mount, got {}",
            open.mounts.len()
        ));
    };
    rootfs::view(mount)
}

#[cfg(target_os = "linux")]
mod linux {
    #![allow(unsafe_code)]

    use std::collections::HashMap;
    use std::ffi::{CString, OsString};
    use std::fs::File;
    use std::io::{self, ErrorKind, Read, Write};
    use std::os::fd::{AsFd, AsRawFd, OwnedFd};
    use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    use hafen_guest_api::v1::{ExportChunk, ExportEnd, ExportOpen, ExportReady, export_chunk};
    use hafen_guest_api::{EXPORT_CHUNK_LEN, FrameDecoder, encode_frame};
    use nix::dir::Dir;
    use nix::errno::Errno;
    use nix::fcntl::{AtFlags, OFlag, OpenHow, ResolveFlag, openat2, readlinkat};
    use nix::sys::stat::{FileStat, Mode, SFlag, fstat, fstatat, major, minor};
    use tracing::{debug, info, warn};

    use super::{BLOCK, END, Header, Kind, encode, padding, plan};
    use crate::rootfs::{ReadError, with_view};

    /// Stack of an export thread; buffers live on the heap.
    const STACK_SIZE: usize = 256 * 1024;

    /// How long the host may take to send `ExportOpen`.
    const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

    /// The only extended attribute Moby's archives carry.
    const CAPABILITY_XATTR: &str = "security.capability";

    /// The running exports, at most `max` at a time.
    #[derive(Debug, Clone)]
    pub struct Sessions {
        active: Arc<AtomicUsize>,
        max: usize,
    }

    struct Slot(Arc<AtomicUsize>);

    impl Drop for Slot {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    impl Sessions {
        #[must_use]
        pub fn new(max: usize) -> Self {
            Self {
                active: Arc::new(AtomicUsize::new(0)),
                max,
            }
        }

        /// Serves `socket` (an accepted `EXPORT_PORT` connection) on a new thread; returns at
        /// once. With `max` exports running, the host is told so and the socket closed.
        pub fn spawn(&self, socket: OwnedFd) -> io::Result<()> {
            let mut socket = UnixStream::from(socket);
            let taken = self
                .active
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                    (n < self.max).then_some(n + 1)
                });
            if taken.is_err() {
                // Best effort: the host reports it to the client.
                let _ = socket.set_write_timeout(Some(HANDSHAKE_TIMEOUT));
                let _ = ready(&mut socket, format!("{} exports already running", self.max));
                return Err(io::Error::other(format!(
                    "{} exports already running",
                    self.max
                )));
            }
            let slot = Slot(Arc::clone(&self.active));
            thread::Builder::new()
                .name("export".to_owned())
                .stack_size(STACK_SIZE)
                .spawn(move || {
                    if let Err(error) = session(socket) {
                        debug!(%error, "export ended with an error");
                    }
                    drop(slot);
                })
                .map(drop)
        }
    }

    /// Reads the `ExportOpen` frame within [`HANDSHAKE_TIMEOUT`].
    fn handshake(socket: &mut UnixStream) -> io::Result<ExportOpen> {
        socket.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
        let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
        let mut decoder = FrameDecoder::new();
        let mut buf = [0; 4096];
        loop {
            if let Some(open) = decoder
                .next_frame::<ExportOpen>()
                .map_err(io::Error::other)?
            {
                socket.set_read_timeout(None)?;
                return Ok(open);
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(ErrorKind::TimedOut, "no ExportOpen"));
            }
            match socket.read(&mut buf) {
                Ok(0) => return Err(io::Error::from(ErrorKind::UnexpectedEof)),
                Ok(n) => decoder.push(&buf[..n]),
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }

    fn ready(socket: &mut UnixStream, error: String) -> io::Result<()> {
        let frame = encode_frame(&ExportReady { error }).map_err(io::Error::other)?;
        socket.write_all(&frame)
    }

    fn session(mut socket: UnixStream) -> io::Result<()> {
        let open = handshake(&mut socket)?;
        let view = match plan(&open) {
            Ok(view) => view,
            Err(error) => return ready(&mut socket, error),
        };
        let mut answered = false;
        let started = Instant::now();
        let result = with_view(&view, |root| {
            let root = open_root(root).map_err(|error| ReadError::System(error.to_string()))?;
            answered = true;
            ready(&mut socket, String::new()).map_err(|e| ReadError::System(e.to_string()))?;
            let mut out = Chunks::new(&mut socket);
            let outcome = walk_root(&root, &mut out);
            let end = match &outcome {
                Ok(_) => String::new(),
                Err(WalkError::Source(error)) => error.clone(),
                // The host is gone: nobody to tell.
                Err(WalkError::Output(error)) => {
                    return Err(ReadError::System(format!("the host left: {error}")));
                }
            };
            out.end(end)
                .map_err(|error| ReadError::System(format!("the host left: {error}")))?;
            outcome.map_err(|error| ReadError::System(error.to_string()))
        });
        match result {
            Ok(stats) => {
                info!(
                    entries = stats.entries,
                    bytes = stats.bytes,
                    elapsed = ?started.elapsed(),
                    "exported a root file system"
                );
                Ok(())
            }
            Err(error) if !answered => ready(&mut socket, error.to_string()),
            Err(error) => Err(io::Error::other(error.to_string())),
        }
    }

    /// The archive as `ExportChunk` frames of at most [`EXPORT_CHUNK_LEN`] bytes.
    struct Chunks<'a> {
        socket: &'a mut UnixStream,
        buf: Vec<u8>,
    }

    impl<'a> Chunks<'a> {
        fn new(socket: &'a mut UnixStream) -> Self {
            Self {
                socket,
                buf: Vec::with_capacity(EXPORT_CHUNK_LEN),
            }
        }

        fn send(&mut self, kind: export_chunk::Kind) -> io::Result<()> {
            let frame =
                encode_frame(&ExportChunk { kind: Some(kind) }).map_err(io::Error::other)?;
            self.socket.write_all(&frame)
        }

        fn flush_chunk(&mut self) -> io::Result<()> {
            if self.buf.is_empty() {
                return Ok(());
            }
            let data = std::mem::replace(&mut self.buf, Vec::with_capacity(EXPORT_CHUNK_LEN));
            self.send(export_chunk::Kind::Data(data))
        }

        /// Sends what is buffered and the end frame.
        fn end(&mut self, error: String) -> io::Result<()> {
            self.flush_chunk()?;
            self.send(export_chunk::Kind::End(ExportEnd { error }))
        }
    }

    impl Write for Chunks<'_> {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            let room = EXPORT_CHUNK_LEN - self.buf.len();
            let n = data.len().min(room);
            self.buf.extend_from_slice(&data[..n]);
            if self.buf.len() == EXPORT_CHUNK_LEN {
                self.flush_chunk()?;
            }
            Ok(n)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flush_chunk()
        }
    }

    /// Why a walk stopped.
    #[derive(Debug, thiserror::Error)]
    pub(super) enum WalkError {
        /// The root file system cannot be read (not a single entry: those are skipped).
        #[error("{0}")]
        Source(String),
        /// Writing the archive failed.
        #[error("{0}")]
        Output(io::Error),
    }

    /// What a walk wrote.
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub(super) struct Stats {
        pub(super) entries: u64,
        pub(super) bytes: u64,
    }

    /// A directory whose entries are being written.
    struct Level {
        /// Relative path, empty for the root, without a trailing `/`.
        path: Vec<u8>,
        /// Its entries, sorted.
        names: Vec<OsString>,
        next: usize,
    }

    fn resolve() -> ResolveFlag {
        ResolveFlag::RESOLVE_BENEATH
            | ResolveFlag::RESOLVE_NO_SYMLINKS
            | ResolveFlag::RESOLVE_NO_MAGICLINKS
            | ResolveFlag::RESOLVE_NO_XDEV
    }

    fn open_dir(dir: impl AsFd, path: &[u8]) -> nix::Result<OwnedFd> {
        let path: &[u8] = if path.is_empty() { b"." } else { path };
        openat2(
            dir,
            std::ffi::OsStr::from_bytes(path),
            OpenHow::new()
                .flags(OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC)
                .resolve(resolve()),
        )
    }

    /// The names in `dir` (without `.` and `..`), sorted bytewise as Go's `WalkDir` visits them.
    fn list(dir: &OwnedFd) -> nix::Result<Vec<OsString>> {
        let mut stream = Dir::from_fd(dir.try_clone().map_err(|_| Errno::EMFILE)?)?;
        let mut names = Vec::new();
        for entry in stream.iter() {
            let entry = entry?;
            let name = entry.file_name().to_bytes();
            if name != b"." && name != b".." {
                names.push(OsString::from_vec(name.to_vec()));
            }
        }
        names.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
        Ok(names)
    }

    /// Opens the root directory of an export.
    fn open_root(root: &Path) -> Result<OwnedFd, WalkError> {
        nix::fcntl::open(
            root,
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(|errno| WalkError::Source(format!("cannot open the root file system: {errno}")))
    }

    /// Writes the tar archive of everything below `root` (not `root` itself) to `out`.
    #[cfg(test)]
    pub(super) fn walk(root: &Path, out: &mut impl Write) -> Result<Stats, WalkError> {
        walk_root(&open_root(root)?, out)
    }

    /// [`walk`] below an open root directory.
    fn walk_root(root: &OwnedFd, out: &mut impl Write) -> Result<Stats, WalkError> {
        let names = list(root).map_err(|errno| {
            WalkError::Source(format!("cannot list the root file system: {errno}"))
        })?;
        let mut walker = Walker {
            out,
            links: HashMap::new(),
            stats: Stats::default(),
        };
        let mut stack = vec![Level {
            path: Vec::new(),
            names,
            next: 0,
        }];
        // The directory of the top level, while it is open.
        let mut current: Option<OwnedFd> = None;
        while let Some(level) = stack.last_mut() {
            let Some(name) = level.names.get(level.next).cloned() else {
                stack.pop();
                current = None;
                continue;
            };
            level.next += 1;
            let dir = match &current {
                Some(dir) => dir,
                None => match open_dir(root, &level.path) {
                    Ok(dir) => current.insert(dir),
                    Err(errno) => {
                        // Removed or replaced while the walk was below it.
                        debug!(path = %String::from_utf8_lossy(&level.path), %errno, "skipping a directory");
                        stack.pop();
                        continue;
                    }
                },
            };
            let mut path = level.path.clone();
            if !path.is_empty() {
                path.push(b'/');
            }
            path.extend_from_slice(name.as_bytes());
            if let Some(child) = walker.entry(dir, &name, path)? {
                let names = list(&child.fd).unwrap_or_else(|errno| {
                    debug!(path = %String::from_utf8_lossy(&child.path), %errno, "cannot list a directory");
                    Vec::new()
                });
                stack.push(Level {
                    path: child.path,
                    names,
                    next: 0,
                });
                current = Some(child.fd);
            }
        }
        walker.write(&END)?;
        walker.out.flush().map_err(WalkError::Output)?;
        Ok(walker.stats)
    }

    /// A directory to descend into.
    struct Child {
        fd: OwnedFd,
        path: Vec<u8>,
    }

    struct Walker<'a, W> {
        out: &'a mut W,
        /// The first path of every regular file with more than one link, by device and inode.
        links: HashMap<(u64, u64), Vec<u8>>,
        stats: Stats,
    }

    impl<W: Write> Walker<'_, W> {
        fn write(&mut self, bytes: &[u8]) -> Result<(), WalkError> {
            self.stats.bytes += bytes.len() as u64;
            self.out.write_all(bytes).map_err(WalkError::Output)
        }

        fn header(&mut self, header: &Header) -> Result<(), WalkError> {
            self.stats.entries += 1;
            self.write(&encode(header))
        }

        /// Writes the entry `name` of `dir` (archive path `path`). Returns the opened directory
        /// if it is one to descend into. An entry that cannot be read is skipped (logged), as
        /// Moby's archive skips files it cannot add.
        fn entry(
            &mut self,
            dir: &OwnedFd,
            name: &OsString,
            path: Vec<u8>,
        ) -> Result<Option<Child>, WalkError> {
            let skip = |what: &str, errno: Errno| {
                debug!(path = %String::from_utf8_lossy(&path), %errno, "{what}; skipped");
                Ok(None)
            };
            let stat = match fstatat(dir, name.as_os_str(), AtFlags::AT_SYMLINK_NOFOLLOW) {
                Ok(stat) => stat,
                Err(errno) => return skip("cannot stat", errno),
            };
            let format = SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT;
            match format {
                SFlag::S_IFDIR => {
                    let fd = match Self::open(dir, name, OFlag::O_DIRECTORY) {
                        Ok(fd) => fd,
                        // A mount point or a directory replaced meanwhile.
                        Err(errno) => return skip("cannot open the directory", errno),
                    };
                    let stat = match fstat(&fd) {
                        Ok(stat) => stat,
                        Err(errno) => return skip("cannot stat", errno),
                    };
                    let mut dir_path = path.clone();
                    dir_path.push(b'/');
                    let header = header(dir_path, Kind::Directory, &stat, xattrs(&fd));
                    self.header(&header)?;
                    Ok(Some(Child { fd, path }))
                }
                SFlag::S_IFREG => {
                    let fd = match Self::open(dir, name, OFlag::O_NONBLOCK | OFlag::O_NOCTTY) {
                        Ok(fd) => fd,
                        Err(errno) => return skip("cannot open the file", errno),
                    };
                    let stat = match fstat(&fd) {
                        Ok(stat) => stat,
                        Err(errno) => return skip("cannot stat", errno),
                    };
                    if SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT != SFlag::S_IFREG {
                        return skip("not a regular file any more", Errno::EINVAL);
                    }
                    let inode = (stat.st_dev, stat.st_ino);
                    if stat.st_nlink > 1 {
                        if let Some(target) = self.links.get(&inode) {
                            let kind = Kind::HardLink {
                                target: target.clone(),
                            };
                            let header = header(path, kind, &stat, xattrs(&fd));
                            self.header(&header)?;
                            return Ok(None);
                        }
                        self.links.insert(inode, path.clone());
                    }
                    let size = u64::try_from(stat.st_size).unwrap_or(0);
                    let header = header(path, Kind::File { size }, &stat, xattrs(&fd));
                    self.header(&header)?;
                    self.content(File::from(fd), size, &header.path)?;
                    Ok(None)
                }
                SFlag::S_IFLNK => {
                    let target = match readlinkat(dir, name.as_os_str()) {
                        Ok(target) => target.into_vec(),
                        Err(errno) => return skip("cannot read the link", errno),
                    };
                    self.header(&header(path, Kind::Symlink { target }, &stat, Vec::new()))?;
                    Ok(None)
                }
                SFlag::S_IFCHR | SFlag::S_IFBLK => {
                    let (major, minor) = (major(stat.st_rdev), minor(stat.st_rdev));
                    let kind = if format == SFlag::S_IFCHR {
                        Kind::CharDevice { major, minor }
                    } else {
                        Kind::BlockDevice { major, minor }
                    };
                    self.header(&header(path, kind, &stat, Vec::new()))?;
                    Ok(None)
                }
                SFlag::S_IFIFO => {
                    self.header(&header(path, Kind::Fifo, &stat, Vec::new()))?;
                    Ok(None)
                }
                // Sockets: Go's archive/tar cannot hold them, Moby skips them.
                _ => Ok(None),
            }
        }

        /// Opens `name` in `dir` for reading: no symbolic link, no other mount.
        fn open(dir: &OwnedFd, name: &OsString, flags: OFlag) -> nix::Result<OwnedFd> {
            openat2(
                dir,
                name.as_os_str(),
                OpenHow::new()
                    .flags(OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | flags)
                    .resolve(resolve()),
            )
        }

        /// Copies exactly `size` bytes of `file`: zeros for what it lost meanwhile, nothing of
        /// what it gained, so the archive stays well-formed.
        fn content(&mut self, file: File, size: u64, path: &[u8]) -> Result<(), WalkError> {
            let mut file = file.take(size);
            let mut buf = vec![0; EXPORT_CHUNK_LEN];
            let mut copied = 0u64;
            loop {
                match file.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        copied += n as u64;
                        self.write(&buf[..n])?;
                    }
                    Err(error) if error.kind() == ErrorKind::Interrupted => {}
                    Err(error) => {
                        warn!(path = %String::from_utf8_lossy(path), %error, "cannot read a file; its rest is zeros");
                        break;
                    }
                }
            }
            let mut missing = size - copied;
            if missing > 0 {
                debug!(path = %String::from_utf8_lossy(path), missing, "a file shrank while it was exported");
                buf.fill(0);
                while missing > 0 {
                    let n = usize::try_from(missing.min(buf.len() as u64)).unwrap_or(buf.len());
                    self.write(&buf[..n])?;
                    missing -= n as u64;
                }
            }
            let pad = padding(size);
            self.write(&[0; BLOCK][..pad])
        }
    }

    fn header(
        path: Vec<u8>,
        kind: Kind,
        stat: &FileStat,
        xattrs: Vec<(String, Vec<u8>)>,
    ) -> Header {
        Header {
            path,
            kind,
            mode: stat.st_mode & 0o7777,
            uid: u64::from(stat.st_uid),
            gid: u64::from(stat.st_gid),
            mtime: stat.st_mtime,
            xattrs,
        }
    }

    /// `security.capability` of an open file, if it has one (Moby's `ReadSecurityXattrToTarHeader`).
    fn xattrs(fd: &OwnedFd) -> Vec<(String, Vec<u8>)> {
        let Ok(name) = CString::new(CAPABILITY_XATTR) else {
            return Vec::new();
        };
        // A capability set is at most 24 bytes (VFS_CAP_REVISION_3); room for more anyway.
        let mut value = [0u8; 256];
        // SAFETY: `fd` is an open descriptor, `name` a NUL-terminated string and `value` a
        // writable buffer of the length passed.
        let len = unsafe {
            nix::libc::fgetxattr(
                fd.as_raw_fd(),
                name.as_ptr(),
                value.as_mut_ptr().cast(),
                value.len(),
            )
        };
        match usize::try_from(len) {
            Ok(len) if len <= value.len() => {
                vec![(CAPABILITY_XATTR.to_owned(), value[..len].to_vec())]
            }
            // ENODATA (none), ENOTSUP (file system without xattrs), ERANGE (too large to be a
            // capability set).
            _ => Vec::new(),
        }
    }

    #[cfg(test)]
    mod tests {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        use std::process::Command;

        use super::*;

        /// A tar entry as read back.
        #[derive(Debug, Clone, PartialEq, Eq)]
        struct ReadEntry {
            path: String,
            flag: u8,
            mode: u32,
            size: u64,
            link: String,
            content: Vec<u8>,
            pax: Vec<(String, Vec<u8>)>,
        }

        fn field(block: &[u8], range: std::ops::Range<usize>) -> String {
            let raw = &block[range];
            let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
            String::from_utf8(raw[..end].to_vec()).expect("ASCII field")
        }

        fn number(block: &[u8], range: std::ops::Range<usize>) -> u64 {
            let text = field(block, range);
            u64::from_str_radix(text.trim(), 8).expect("octal")
        }

        fn parse_pax(data: &[u8]) -> Vec<(String, Vec<u8>)> {
            let mut records = Vec::new();
            let mut rest = data;
            while !rest.is_empty() {
                let space = rest.iter().position(|&b| b == b' ').expect("length");
                let len: usize = std::str::from_utf8(&rest[..space])
                    .expect("digits")
                    .parse()
                    .expect("length");
                let record = &rest[space + 1..len - 1];
                let eq = record.iter().position(|&b| b == b'=').expect("=");
                records.push((
                    String::from_utf8(record[..eq].to_vec()).expect("key"),
                    record[eq + 1..].to_vec(),
                ));
                rest = &rest[len..];
            }
            records
        }

        /// Reads an archive back, checking checksums, padding and the end marker.
        fn read_archive(archive: &[u8]) -> Vec<ReadEntry> {
            assert_eq!(archive.len() % BLOCK, 0, "whole blocks");
            let mut entries = Vec::new();
            let mut offset = 0;
            let mut pax = Vec::new();
            loop {
                let block = &archive[offset..offset + BLOCK];
                if block.iter().all(|&b| b == 0) {
                    assert_eq!(
                        &archive[offset..],
                        &END[..],
                        "end marker closes the archive"
                    );
                    return entries;
                }
                let mut copy = [0u8; BLOCK];
                copy.copy_from_slice(block);
                copy[148..156].fill(b' ');
                let sum: u64 = copy.iter().map(|&b| u64::from(b)).sum();
                assert_eq!(number(block, 148..155), sum, "checksum");
                assert_eq!(&block[257..265], b"ustar\x0000");
                let size = number(block, 124..136);
                let flag = block[156];
                let start = offset + BLOCK;
                let end = start + usize::try_from(size).expect("size");
                let content = archive[start..end].to_vec();
                offset = end + padding(size);
                if flag == b'x' {
                    pax = parse_pax(&content);
                    continue;
                }
                let prefix = field(block, 345..500);
                let mut path = field(block, 0..100);
                if !prefix.is_empty() {
                    path = format!("{prefix}/{path}");
                }
                let mut link = field(block, 157..257);
                for (key, value) in &pax {
                    match key.as_str() {
                        "path" => path = String::from_utf8(value.clone()).expect("path"),
                        "linkpath" => link = String::from_utf8(value.clone()).expect("link"),
                        _ => {}
                    }
                }
                entries.push(ReadEntry {
                    path,
                    flag,
                    mode: u32::try_from(number(block, 100..108)).expect("mode"),
                    size,
                    link,
                    content,
                    pax: std::mem::take(&mut pax),
                });
            }
        }

        fn export(root: &Path) -> (Vec<ReadEntry>, Stats) {
            let mut archive = Vec::new();
            let stats = walk(root, &mut archive).expect("walk");
            assert_eq!(stats.bytes, archive.len() as u64);
            (read_archive(&archive), stats)
        }

        fn scratch(name: &str) -> std::path::PathBuf {
            let dir =
                std::env::temp_dir().join(format!("hafen-export-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("scratch dir");
            dir
        }

        #[test]
        fn archives_files_links_and_modes_in_walk_order() {
            let root = scratch("tree");
            std::fs::create_dir_all(root.join("bin")).expect("bin");
            std::fs::write(root.join("bin/busybox"), b"#!binary").expect("busybox");
            std::fs::set_permissions(
                root.join("bin/busybox"),
                std::fs::Permissions::from_mode(0o4755),
            )
            .expect("chmod");
            std::fs::hard_link(root.join("bin/busybox"), root.join("bin/sh")).expect("link");
            symlink("busybox", root.join("bin/ash")).expect("symlink");
            symlink("/etc/shadow", root.join("escape")).expect("symlink");
            std::fs::create_dir(root.join("tmp")).expect("tmp");
            std::fs::set_permissions(root.join("tmp"), std::fs::Permissions::from_mode(0o1777))
                .expect("chmod");
            std::fs::write(root.join("test"), b"").expect("test");
            let made = Command::new("mkfifo")
                .arg(root.join("pipe"))
                .status()
                .expect("mkfifo");
            assert!(made.success());
            let _socket =
                std::os::unix::net::UnixListener::bind(root.join("socket")).expect("socket");

            let (entries, stats) = export(&root);
            let summary: Vec<(&str, u8, u32, &str)> = entries
                .iter()
                .map(|e| (e.path.as_str(), e.flag, e.mode, e.link.as_str()))
                .collect();
            let plain = 0o666 & !umask();
            assert_eq!(
                summary,
                [
                    ("bin/", b'5', 0o777 & !umask(), ""),
                    ("bin/ash", b'2', 0o777, "busybox"),
                    ("bin/busybox", b'0', 0o4755, ""),
                    ("bin/sh", b'1', 0o4755, "bin/busybox"),
                    ("escape", b'2', 0o777, "/etc/shadow"),
                    ("pipe", b'6', plain, ""),
                    ("test", b'0', plain, ""),
                    ("tmp/", b'5', 0o1777, ""),
                ]
            );
            assert_eq!(entries[2].content, b"#!binary");
            assert_eq!(entries[2].size, 8);
            assert_eq!(entries[3].size, 0, "a hard link carries no content");
            assert_eq!(stats.entries, 8);
            std::fs::remove_dir_all(&root).expect("cleanup");
        }

        fn umask() -> u32 {
            let old = nix::sys::stat::umask(Mode::empty());
            nix::sys::stat::umask(old);
            old.bits()
        }

        #[test]
        fn long_and_deep_paths_survive() {
            let root = scratch("deep");
            let long_name = "n".repeat(150);
            let mut deep = root.clone();
            for _ in 0..40 {
                deep.push("level-of-a-deep-tree");
            }
            std::fs::create_dir_all(&deep).expect("deep");
            std::fs::write(deep.join(&long_name), b"x").expect("file");
            symlink("t".repeat(120), root.join("long-link")).expect("symlink");

            let (entries, _) = export(&root);
            let expected = format!("{}{long_name}", "level-of-a-deep-tree/".repeat(40));
            let file = entries.iter().find(|e| e.flag == b'0').expect("file");
            assert_eq!(file.path, expected);
            assert_eq!(file.content, b"x");
            let link = entries
                .iter()
                .find(|e| e.path == "long-link")
                .expect("link");
            assert_eq!(link.link, "t".repeat(120));
            assert_eq!(entries.len(), 40 + 2);
            std::fs::remove_dir_all(&root).expect("cleanup");
        }

        /// What a tree looks like, path by path: type, mode, size, mtime, content or link target,
        /// and which paths share an inode.
        fn describe(root: &Path) -> Vec<String> {
            use std::os::unix::fs::MetadataExt as _;
            let mut out = Vec::new();
            let mut inodes: HashMap<u64, String> = HashMap::new();
            let mut stack = vec![root.to_path_buf()];
            while let Some(dir) = stack.pop() {
                let mut entries: Vec<_> = std::fs::read_dir(&dir)
                    .expect("read_dir")
                    .map(|e| e.expect("entry").path())
                    .collect();
                entries.sort();
                for path in entries {
                    let meta = std::fs::symlink_metadata(&path).expect("lstat");
                    let rel = path
                        .strip_prefix(root)
                        .expect("below")
                        .display()
                        .to_string();
                    let what = if meta.file_type().is_symlink() {
                        format!(
                            "link {}",
                            std::fs::read_link(&path).expect("readlink").display()
                        )
                    } else if meta.is_dir() {
                        stack.push(path.clone());
                        "dir".to_owned()
                    } else if meta.is_file() {
                        let first = inodes.entry(meta.ino()).or_insert_with(|| rel.clone());
                        format!(
                            "file {:?} first {first}",
                            std::fs::read(&path).expect("read")
                        )
                    } else {
                        format!("special {:o}", meta.mode() & 0o170_000)
                    };
                    let mode = if meta.file_type().is_symlink() {
                        0
                    } else {
                        meta.mode() & 0o7777
                    };
                    out.push(format!("{rel} {mode:o} {} {what}", meta.mtime()));
                }
            }
            out.sort();
            out
        }

        #[test]
        fn system_tar_extracts_the_same_tree() {
            if Command::new("tar").arg("--version").output().is_err() {
                eprintln!("no tar on this system; skipped");
                return;
            }
            let source = scratch("roundtrip-src");
            std::fs::create_dir_all(source.join("usr/lib/deep/er")).expect("dirs");
            std::fs::write(source.join("usr/lib/deep/er/data"), vec![9u8; 70_000]).expect("data");
            std::fs::write(source.join("empty"), b"").expect("empty");
            std::fs::write(source.join("odd"), b"513 bytes?").expect("odd");
            std::fs::hard_link(source.join("odd"), source.join("usr/odd-again")).expect("link");
            symlink("../odd", source.join("usr/up")).expect("symlink");
            symlink("nowhere", source.join("dangling")).expect("symlink");
            std::fs::write(source.join("setgid"), b"g").expect("file");
            std::fs::set_permissions(
                source.join("setgid"),
                std::fs::Permissions::from_mode(0o2711),
            )
            .expect("chmod");
            std::fs::write(source.join("n".repeat(200)), b"long").expect("long name");
            assert!(
                Command::new("mkfifo")
                    .arg(source.join("fifo"))
                    .status()
                    .expect("mkfifo")
                    .success()
            );

            let mut archive = Vec::new();
            walk(&source, &mut archive).expect("walk");
            let target = scratch("roundtrip-dst");
            let mut tar = Command::new("tar")
                .args(["-x", "-p", "-f", "-", "-C"])
                .arg(&target)
                .stdin(std::process::Stdio::piped())
                .spawn()
                .expect("tar");
            tar.stdin
                .take()
                .expect("stdin")
                .write_all(&archive)
                .expect("feed tar");
            assert!(
                tar.wait().expect("tar").success(),
                "tar accepts the archive"
            );
            // Directory times change as their entries are extracted; compare the rest.
            let without_dir_times = |lines: Vec<String>| -> Vec<String> {
                lines
                    .into_iter()
                    .map(|line| {
                        let parts: Vec<&str> = line.splitn(4, ' ').collect();
                        if parts[3] == "dir" {
                            format!("{} {} dir", parts[0], parts[1])
                        } else {
                            line
                        }
                    })
                    .collect()
            };
            assert_eq!(
                without_dir_times(describe(&target)),
                without_dir_times(describe(&source))
            );
            std::fs::remove_dir_all(&source).expect("cleanup");
            std::fs::remove_dir_all(&target).expect("cleanup");
        }

        #[test]
        fn stops_when_the_output_fails() {
            struct Broken(usize);
            impl Write for Broken {
                fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                    if self.0 == 0 {
                        return Err(io::Error::from(ErrorKind::BrokenPipe));
                    }
                    let n = data.len().min(self.0);
                    self.0 -= n;
                    Ok(n)
                }
                fn flush(&mut self) -> io::Result<()> {
                    Ok(())
                }
            }
            let root = scratch("broken");
            for i in 0..50 {
                std::fs::write(root.join(format!("f{i}")), vec![7; 4096]).expect("file");
            }
            let error = walk(&root, &mut Broken(10_000)).expect_err("broken pipe");
            assert!(matches!(error, WalkError::Output(_)), "{error:?}");
            std::fs::remove_dir_all(&root).expect("cleanup");
        }

        #[test]
        fn a_missing_root_is_a_source_error() {
            let error = walk(Path::new("/nonexistent/hafen-export"), &mut Vec::new())
                .expect_err("missing root");
            assert!(matches!(error, WalkError::Source(_)), "{error:?}");
        }

        fn bind(dir: &Path) -> ExportOpen {
            ExportOpen {
                mounts: vec![hafen_guest_api::v1::RootfsMount {
                    r#type: "bind".to_owned(),
                    source: dir.display().to_string(),
                    options: vec!["rbind".to_owned(), "rw".to_owned()],
                }],
            }
        }

        /// The frames the guest sent: `ExportReady`, then the chunks.
        fn frames(stream: &[u8]) -> (ExportReady, Vec<u8>, Option<String>) {
            let mut decoder = FrameDecoder::new();
            decoder.push(stream);
            let ready = decoder
                .next_frame::<ExportReady>()
                .expect("frame")
                .expect("ready");
            let mut archive = Vec::new();
            let mut end = None;
            while let Some(chunk) = decoder.next_frame::<ExportChunk>().expect("frame") {
                match chunk.kind.expect("kind") {
                    export_chunk::Kind::Data(data) => archive.extend(data),
                    export_chunk::Kind::End(e) => end = Some(e.error),
                }
            }
            (ready, archive, end)
        }

        #[test]
        fn a_session_streams_the_snapshot_and_ends_it() {
            let root = scratch("session");
            std::fs::write(root.join("hello"), b"world").expect("file");
            let (mut host, guest) = UnixStream::pair().expect("pair");
            host.write_all(&encode_frame(&bind(&root)).expect("frame"))
                .expect("open");
            let server = thread::spawn(move || session(guest));
            let mut stream = Vec::new();
            host.read_to_end(&mut stream).expect("read");
            server.join().expect("session").expect("ok");
            let (ready, archive, end) = frames(&stream);
            assert_eq!(ready.error, "");
            assert_eq!(end.as_deref(), Some(""));
            let entries = read_archive(&archive);
            assert_eq!(entries.len(), 1);
            assert_eq!(
                (entries[0].path.as_str(), &entries[0].content[..]),
                ("hello", &b"world"[..])
            );
            std::fs::remove_dir_all(&root).expect("cleanup");
        }

        #[test]
        fn a_session_refuses_what_it_cannot_export() {
            for open in [
                ExportOpen::default(),
                bind(Path::new("/nonexistent/hafen-export-root")),
            ] {
                let (mut host, guest) = UnixStream::pair().expect("pair");
                host.write_all(&encode_frame(&open).expect("frame"))
                    .expect("open");
                let server = thread::spawn(move || session(guest));
                let mut stream = Vec::new();
                host.read_to_end(&mut stream).expect("read");
                let _ = server.join().expect("session");
                let mut decoder = FrameDecoder::new();
                decoder.push(&stream);
                let ready = decoder
                    .next_frame::<ExportReady>()
                    .expect("frame")
                    .expect("ready");
                let expected = if open.mounts.is_empty() {
                    "exactly one"
                } else {
                    "cannot open the root file system"
                };
                assert!(ready.error.contains(expected), "{}", ready.error);
                assert_eq!(decoder.buffered(), 0, "nothing after the refusal");
            }
        }

        #[test]
        fn a_session_stops_when_the_host_leaves() {
            let root = scratch("leave");
            for i in 0..64 {
                std::fs::write(root.join(format!("f{i:02}")), vec![3u8; 64 << 10]).expect("file");
            }
            let (mut host, guest) = UnixStream::pair().expect("pair");
            host.write_all(&encode_frame(&bind(&root)).expect("frame"))
                .expect("open");
            let server = thread::spawn(move || session(guest));
            let mut first = [0u8; 4096];
            host.read_exact(&mut first).expect("the stream started");
            drop(host);
            let result = server.join().expect("session");
            assert!(result.is_err(), "the session notices the host left");
            std::fs::remove_dir_all(&root).expect("cleanup");
        }

        #[test]
        fn chunks_frame_the_archive_and_end_it() {
            let (mut host, mut guest) = UnixStream::pair().expect("pair");
            let writer = thread::spawn(move || {
                let mut chunks = Chunks::new(&mut guest);
                chunks
                    .write_all(&vec![1; EXPORT_CHUNK_LEN * 2 + 10])
                    .expect("write");
                chunks.end(String::new()).expect("end");
            });
            let mut stream = Vec::new();
            host.read_to_end(&mut stream).expect("read");
            writer.join().expect("writer");
            let mut decoder = FrameDecoder::new();
            decoder.push(&stream);
            let mut sizes = Vec::new();
            let mut ended = false;
            while let Some(chunk) = decoder.next_frame::<ExportChunk>().expect("frame") {
                match chunk.kind.expect("kind") {
                    export_chunk::Kind::Data(data) => sizes.push(data.len()),
                    export_chunk::Kind::End(end) => {
                        assert_eq!(end.error, "");
                        ended = true;
                    }
                }
            }
            assert!(ended);
            assert_eq!(sizes, [EXPORT_CHUNK_LEN, EXPORT_CHUNK_LEN, 10]);
        }
    }
}

#[cfg(test)]
mod tests {
    use hafen_guest_api::v1::RootfsMount;

    use super::*;

    fn file(path: &str, size: u64) -> Header {
        Header {
            path: path.as_bytes().to_vec(),
            kind: Kind::File { size },
            mode: 0o644,
            uid: 0,
            gid: 0,
            mtime: 1_700_000_000,
            xattrs: Vec::new(),
        }
    }

    fn text(field: &[u8]) -> &str {
        let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
        std::str::from_utf8(&field[..end]).expect("ASCII")
    }

    #[test]
    fn plain_entry_is_one_ustar_block_as_go_writes_it() {
        let block = encode(&file("etc/passwd", 1234));
        assert_eq!(block.len(), BLOCK);
        assert_eq!(text(&block[0..100]), "etc/passwd");
        assert_eq!(&block[100..108], b"0000644\0");
        assert_eq!(&block[108..116], b"0000000\0");
        assert_eq!(&block[124..136], b"00000002322\0");
        assert_eq!(&block[136..148], b"14524770400\0");
        assert_eq!(block[156], b'0');
        assert_eq!(&block[257..265], b"ustar\x0000");
        assert_eq!(&block[329..345], b"0000000\x000000000\0");
        assert!(block[265..329].iter().all(|&b| b == 0), "no owner names");
        // Checksum: six digits, NUL, space.
        let mut copy = block.clone();
        copy[148..156].fill(b' ');
        let sum: u32 = copy.iter().map(|&b| u32::from(b)).sum();
        assert_eq!(text(&block[148..155]), format!("{sum:06o}"));
        assert_eq!(block[155], b' ');
    }

    #[test]
    fn kinds_have_their_flags_and_fields() {
        let mut device = file("dev/null", 0);
        device.kind = Kind::CharDevice { major: 1, minor: 3 };
        let block = encode(&device);
        assert_eq!(block[156], b'3');
        assert_eq!(text(&block[329..337]), "0000001");
        assert_eq!(text(&block[337..345]), "0000003");
        let mut link = file("bin/sh", 0);
        link.kind = Kind::HardLink {
            target: b"bin/busybox".to_vec(),
        };
        let block = encode(&link);
        assert_eq!((block[156], text(&block[157..257])), (b'1', "bin/busybox"));
        let mut dir = file("tmp/", 0);
        dir.kind = Kind::Directory;
        dir.mode = 0o1777;
        let block = encode(&dir);
        assert_eq!((block[156], text(&block[100..108])), (b'5', "0001777"));
        let mut fifo = file("run/pipe", 0);
        fifo.kind = Kind::Fifo;
        assert_eq!(encode(&fifo)[156], b'6');
    }

    #[test]
    fn long_paths_use_the_ustar_prefix_when_they_can() {
        let path = format!("{}/{}", "d".repeat(120), "f".repeat(90));
        let block = encode(&file(&path, 0));
        assert_eq!(block.len(), BLOCK, "no PAX header needed");
        assert_eq!(text(&block[345..500]), "d".repeat(120));
        assert_eq!(text(&block[0..100]), "f".repeat(90));
    }

    fn pax_of(out: &[u8]) -> String {
        assert_eq!(out[156], b'x');
        let size = usize::from_str_radix(text(&out[124..136]), 8).expect("size");
        String::from_utf8(out[BLOCK..BLOCK + size].to_vec()).expect("records")
    }

    #[test]
    fn what_ustar_cannot_hold_goes_into_a_pax_header() {
        let path = "x".repeat(101);
        let out = encode(&file(&path, 0));
        assert_eq!(out.len(), 3 * BLOCK);
        assert_eq!(
            text(&out[0..100]),
            format!("PaxHeaders.0/{}", "x".repeat(87))
        );
        assert_eq!(pax_of(&out), format!("111 path={path}\n"));
        assert_eq!(out[2 * BLOCK + 156], b'0');

        let mut big = file("big", 9 << 30);
        big.uid = 3_000_000;
        big.mtime = -1;
        big.xattrs = vec![("security.capability".to_owned(), vec![1, 0, 0, 2])];
        let out = encode(&big);
        assert_eq!(
            pax_of(&out),
            "41 SCHILY.xattr.security.capability=\x01\0\0\x02\n12 mtime=-1\n19 size=9663676416\n\
             15 uid=3000000\n"
        );
        let header = &out[2 * BLOCK..];
        assert_eq!(
            text(&header[124..136]),
            "00000000000",
            "size too large for USTAR"
        );

        let out = encode(&file("caf\u{e9}", 0));
        assert_eq!(pax_of(&out), "14 path=caf\u{e9}\n");
        assert_eq!(text(&out[0..100]), "PaxHeaders.0/caf");
    }

    #[test]
    fn pax_record_lengths_count_themselves() {
        for len in [1, 5, 90, 94, 95, 96, 990, 995, 996, 1000] {
            let record = pax_record("k", &vec![b'v'; len]);
            let digits = record.iter().position(|&b| b == b' ').expect("space");
            let stated: usize = std::str::from_utf8(&record[..digits])
                .expect("digits")
                .parse()
                .expect("number");
            assert_eq!(stated, record.len(), "value of {len} bytes");
        }
    }

    #[test]
    fn padding_fills_the_last_block() {
        assert_eq!(padding(0), 0);
        assert_eq!(padding(1), 511);
        assert_eq!(padding(512), 0);
        assert_eq!(padding(513), 511);
    }

    #[test]
    fn plan_takes_one_snapshot_mount_read_only() {
        let overlay = RootfsMount {
            r#type: "overlay".to_owned(),
            source: "overlay".to_owned(),
            options: vec![
                "workdir=/s/9/work".to_owned(),
                "upperdir=/s/9/fs".to_owned(),
                "lowerdir=/s/1/fs".to_owned(),
            ],
        };
        assert_eq!(
            plan(&ExportOpen {
                mounts: vec![overlay.clone()]
            }),
            Ok(View::Overlay {
                options: "lowerdir=/s/9/fs:/s/1/fs".to_owned()
            })
        );
        let error = plan(&ExportOpen {
            mounts: vec![overlay.clone(), overlay],
        })
        .expect_err("two mounts");
        assert!(error.contains("exactly one"), "{error}");
        let error = plan(&ExportOpen::default()).expect_err("no mount");
        assert!(error.contains("exactly one"), "{error}");
        let error = plan(&ExportOpen {
            mounts: vec![RootfsMount {
                r#type: "tmpfs".to_owned(),
                ..RootfsMount::default()
            }],
        })
        .expect_err("tmpfs");
        assert!(error.contains("unsupported"), "{error}");
    }
}

//! Host system calls the server needs, with the differences between macOS (production) and
//! Linux (tests) in one place.
//!
//! The guest speaks Linux: open flags and error numbers on the wire are Linux values, which
//! differ from macOS's (`O_CREAT` is `0o100` on Linux and `0x200` on macOS, `ENOTEMPTY` is 39
//! and 66). [`open_flags`] and [`linux_errno`] translate them explicitly instead of passing raw
//! numbers through.

use std::ffi::OsStr;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use rustix::fs::{AtFlags, Mode, OFlags};
use rustix::io::Errno;

/// Linux open flags the server understands (generic values, the same on aarch64 and x86-64).
mod linux_o {
    pub(super) const ACCMODE: u32 = 0o3;
    pub(super) const WRONLY: u32 = 0o1;
    pub(super) const RDWR: u32 = 0o2;
    pub(super) const CREAT: u32 = 0o100;
    pub(super) const EXCL: u32 = 0o200;
    pub(super) const TRUNC: u32 = 0o1000;
    pub(super) const APPEND: u32 = 0o2000;
    pub(super) const DSYNC: u32 = 0o10000;
    /// `O_SYNC` is `__O_SYNC | O_DSYNC`.
    pub(super) const SYNC: u32 = 0o4_010_000;
}

/// Whether Linux `flags` contain `O_TRUNC`.
#[must_use]
pub(crate) fn has_trunc(flags: u32) -> bool {
    flags & linux_o::TRUNC != 0
}

/// Whether Linux `flags` contain `O_EXCL`.
#[must_use]
pub(crate) fn has_excl(flags: u32) -> bool {
    flags & linux_o::EXCL != 0
}

/// Translates Linux open flags from the guest into host flags. Only the access mode,
/// `O_TRUNC`, `O_APPEND`, `O_SYNC`/`O_DSYNC` and `O_EXCL`/`O_CREAT` carry over; everything else
/// (`O_DIRECT`, `O_NOATIME`, the guest's `O_NOFOLLOW`, ...) concerns the guest kernel only.
/// With `writeback` the kernel may read through a write-only handle and implements `O_APPEND`
/// itself, so the host file is opened read-write and without `O_APPEND` (as `virtiofsd` does).
#[must_use]
pub(crate) fn open_flags(linux: u32, writeback: bool) -> OFlags {
    let mut flags = match linux & linux_o::ACCMODE {
        linux_o::WRONLY if writeback => OFlags::RDWR,
        linux_o::WRONLY => OFlags::WRONLY,
        linux_o::RDWR => OFlags::RDWR,
        _ => OFlags::RDONLY,
    };
    if linux & linux_o::TRUNC != 0 {
        flags |= OFlags::TRUNC;
    }
    if linux & linux_o::APPEND != 0 && !writeback {
        flags |= OFlags::APPEND;
    }
    if linux & linux_o::SYNC == linux_o::SYNC {
        flags |= OFlags::SYNC;
    } else if linux & linux_o::DSYNC != 0 {
        flags |= OFlags::DSYNC;
    }
    if linux & linux_o::CREAT != 0 {
        flags |= OFlags::CREATE;
    }
    if linux & linux_o::EXCL != 0 {
        flags |= OFlags::EXCL;
    }
    flags
}

/// Opens the directory `name` below `parent` without following a symbolic link.
///
/// # Errors
///
/// The host's error, e.g. `ELOOP`/`ENOTDIR` for a symlink or `EACCES`.
pub(crate) fn open_dir(parent: BorrowedFd<'_>, name: &OsStr) -> rustix::io::Result<OwnedFd> {
    rustix::fs::openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
}

/// A fresh open of the directory itself, with its own position, for reading entries.
pub(crate) fn reopen_dir(dir: BorrowedFd<'_>) -> rustix::io::Result<OwnedFd> {
    rustix::fs::openat(
        dir,
        ".",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
}

/// Opens a non-directory `name` below `parent` without following a symbolic link and without
/// blocking on FIFOs or devices (`O_NONBLOCK` is cleared again for regular files by the
/// caller's use of positional I/O, which ignores it).
pub(crate) fn open_file(
    parent: BorrowedFd<'_>,
    name: &OsStr,
    flags: OFlags,
    mode: u32,
) -> rustix::io::Result<OwnedFd> {
    rustix::fs::openat(
        parent,
        name,
        flags | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::from_bits_truncate(mode_bits(mode)),
    )
}

/// `mode` as the host's mode type (`u16` on macOS).
#[allow(
    clippy::cast_possible_truncation,
    clippy::unnecessary_cast,
    reason = "permission bits fit every platform's mode type"
)]
fn mode_bits(mode: u32) -> rustix::fs::RawMode {
    (mode & 0o7777) as rustix::fs::RawMode
}

/// Sets the permission bits of `name` below `parent` without following a symbolic link.
pub(crate) fn chmod_nofollow(
    parent: BorrowedFd<'_>,
    name: &OsStr,
    mode: u32,
) -> rustix::io::Result<()> {
    let mode = Mode::from_bits_truncate(mode_bits(mode));
    #[cfg(target_os = "linux")]
    {
        // Linux's fchmodat has no AT_SYMLINK_NOFOLLOW (rustix refuses it): pin the inode with
        // an O_PATH descriptor, refuse symlinks, and change it through /proc (as virtiofsd
        // does). The magic link names exactly the pinned inode.
        let fd = rustix::fs::openat(
            parent,
            name,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        if rustix::fs::FileType::from_raw_mode(rustix::fs::fstat(&fd)?.st_mode)
            == rustix::fs::FileType::Symlink
        {
            return Err(Errno::OPNOTSUPP);
        }
        rustix::fs::chmodat(
            rustix::fs::CWD,
            format!("/proc/self/fd/{}", std::os::fd::AsRawFd::as_raw_fd(&fd)),
            mode,
            AtFlags::empty(),
        )
    }
    #[cfg(not(target_os = "linux"))]
    {
        rustix::fs::chmodat(parent, name, mode, AtFlags::SYMLINK_NOFOLLOW)
    }
}

/// Creates the FIFO `name` below `parent` with permission bits `mode`.
///
/// On macOS rustix offers no `mkfifoat` and this crate has no unsafe code, so FIFOs are not
/// created there: `EPERM`, as for device nodes. Packages do not ship FIFOs; the spike accepts
/// the gap (RFC 0001, open points).
pub(crate) fn mkfifo(parent: BorrowedFd<'_>, name: &OsStr, mode: u32) -> rustix::io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        rustix::fs::mkfifoat(parent, name, Mode::from_bits_truncate(mode_bits(mode)))?;
        chmod_nofollow(parent, name, mode)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (parent, name, mode);
        Err(Errno::PERM)
    }
}

/// Changes the permission bits through an open descriptor.
pub(crate) fn fchmod(fd: impl AsFd, mode: u32) -> rustix::io::Result<()> {
    rustix::fs::fchmod(fd, Mode::from_bits_truncate(mode_bits(mode)))
}

/// A path the xattr calls accept for `name` below the directory `dir`, without following a
/// symlink in its last component (the `l*xattr` calls).
#[cfg_attr(
    target_os = "linux",
    allow(clippy::unnecessary_wraps, reason = "fallible on macOS (getpath)")
)]
pub(crate) fn xattr_path(dir: BorrowedFd<'_>, name: Option<&OsStr>) -> rustix::io::Result<Vec<u8>> {
    use std::os::unix::ffi::OsStrExt as _;
    #[cfg(target_os = "linux")]
    let mut path = format!("/proc/self/fd/{}", std::os::fd::AsRawFd::as_raw_fd(&dir)).into_bytes();
    #[cfg(not(target_os = "linux"))]
    let mut path = rustix::fs::getpath(dir)?.into_bytes();
    if let Some(name) = name {
        path.push(b'/');
        path.extend_from_slice(name.as_bytes());
    }
    Ok(path)
}

/// Linux error numbers (`asm-generic/errno*.h`), the ones host calls can produce.
#[allow(missing_docs, reason = "names as in errno.h")]
pub(crate) mod linux {
    pub(crate) const EPERM: i32 = 1;
    pub(crate) const ENOENT: i32 = 2;
    pub(crate) const EINTR: i32 = 4;
    pub(crate) const EIO: i32 = 5;
    pub(crate) const ENXIO: i32 = 6;
    pub(crate) const E2BIG: i32 = 7;
    pub(crate) const EBADF: i32 = 9;
    pub(crate) const EAGAIN: i32 = 11;
    pub(crate) const ENOMEM: i32 = 12;
    pub(crate) const EACCES: i32 = 13;
    pub(crate) const EBUSY: i32 = 16;
    pub(crate) const EEXIST: i32 = 17;
    pub(crate) const EXDEV: i32 = 18;
    pub(crate) const ENODEV: i32 = 19;
    pub(crate) const ENOTDIR: i32 = 20;
    pub(crate) const EISDIR: i32 = 21;
    pub(crate) const EINVAL: i32 = 22;
    pub(crate) const ENFILE: i32 = 23;
    pub(crate) const EMFILE: i32 = 24;
    pub(crate) const ETXTBSY: i32 = 26;
    pub(crate) const EFBIG: i32 = 27;
    pub(crate) const ENOSPC: i32 = 28;
    pub(crate) const ESPIPE: i32 = 29;
    pub(crate) const EROFS: i32 = 30;
    pub(crate) const EMLINK: i32 = 31;
    pub(crate) const ERANGE: i32 = 34;
    pub(crate) const ENAMETOOLONG: i32 = 36;
    pub(crate) const ENOSYS: i32 = 38;
    pub(crate) const ENOTEMPTY: i32 = 39;
    pub(crate) const ELOOP: i32 = 40;
    pub(crate) const ENODATA: i32 = 61;
    pub(crate) const EPROTO: i32 = 71;
    pub(crate) const EOVERFLOW: i32 = 75;
    pub(crate) const EOPNOTSUPP: i32 = 95;
    pub(crate) const ESTALE: i32 = 116;
    pub(crate) const EDQUOT: i32 = 122;
}

/// The Linux error number for a host error; `EIO` for anything without a Linux equivalent.
#[must_use]
pub(crate) fn linux_errno(error: Errno) -> i32 {
    let table: &[(Errno, i32)] = &[
        (Errno::PERM, linux::EPERM),
        (Errno::NOENT, linux::ENOENT),
        (Errno::INTR, linux::EINTR),
        (Errno::IO, linux::EIO),
        (Errno::NXIO, linux::ENXIO),
        (Errno::TOOBIG, linux::E2BIG),
        (Errno::BADF, linux::EBADF),
        (Errno::AGAIN, linux::EAGAIN),
        (Errno::NOMEM, linux::ENOMEM),
        (Errno::ACCESS, linux::EACCES),
        (Errno::BUSY, linux::EBUSY),
        (Errno::EXIST, linux::EEXIST),
        (Errno::XDEV, linux::EXDEV),
        (Errno::NODEV, linux::ENODEV),
        (Errno::NOTDIR, linux::ENOTDIR),
        (Errno::ISDIR, linux::EISDIR),
        (Errno::INVAL, linux::EINVAL),
        (Errno::NFILE, linux::ENFILE),
        (Errno::MFILE, linux::EMFILE),
        (Errno::TXTBSY, linux::ETXTBSY),
        (Errno::FBIG, linux::EFBIG),
        (Errno::NOSPC, linux::ENOSPC),
        (Errno::SPIPE, linux::ESPIPE),
        (Errno::ROFS, linux::EROFS),
        (Errno::MLINK, linux::EMLINK),
        (Errno::RANGE, linux::ERANGE),
        (Errno::NAMETOOLONG, linux::ENAMETOOLONG),
        (Errno::NOSYS, linux::ENOSYS),
        (Errno::NOTEMPTY, linux::ENOTEMPTY),
        (Errno::LOOP, linux::ELOOP),
        (Errno::OVERFLOW, linux::EOVERFLOW),
        (Errno::OPNOTSUPP, linux::EOPNOTSUPP),
        (Errno::NOTSUP, linux::EOPNOTSUPP),
        (Errno::STALE, linux::ESTALE),
        (Errno::DQUOT, linux::EDQUOT),
        #[cfg(not(target_os = "linux"))]
        (Errno::NOATTR, linux::ENODATA),
        #[cfg(target_os = "linux")]
        (Errno::NODATA, linux::ENODATA),
    ];
    table
        .iter()
        .find(|(host, _)| *host == error)
        .map_or(linux::EIO, |&(_, code)| code)
}

/// A `std::io::Error` as a host errno.
#[must_use]
pub(crate) fn errno_of(error: &std::io::Error) -> Errno {
    error
        .raw_os_error()
        .map_or(Errno::IO, Errno::from_raw_os_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_open_flags() {
        assert_eq!(open_flags(0, false), OFlags::RDONLY);
        assert_eq!(
            open_flags(linux_o::WRONLY | linux_o::TRUNC | linux_o::APPEND, false),
            OFlags::WRONLY | OFlags::TRUNC | OFlags::APPEND
        );
        // Write-back: write-only becomes read-write, the kernel handles O_APPEND.
        assert_eq!(
            open_flags(linux_o::WRONLY | linux_o::APPEND, true),
            OFlags::RDWR
        );
        assert_eq!(
            open_flags(linux_o::RDWR | linux_o::CREAT | linux_o::EXCL, false),
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL
        );
        // Linux O_DIRECTORY on aarch64 (0o40000) and O_NOATIME are not carried over.
        assert_eq!(open_flags(0o40000 | 0o1_000_000, false), OFlags::RDONLY);
        assert_eq!(
            open_flags(linux_o::SYNC, false),
            OFlags::RDONLY | OFlags::SYNC
        );
    }

    #[test]
    fn maps_errors_to_linux_numbers() {
        assert_eq!(linux_errno(Errno::NOTEMPTY), 39);
        assert_eq!(linux_errno(Errno::LOOP), 40);
        assert_eq!(linux_errno(Errno::NAMETOOLONG), 36);
        assert_eq!(linux_errno(Errno::NOENT), 2);
        assert_eq!(linux_errno(Errno::OPNOTSUPP), 95);
    }
}

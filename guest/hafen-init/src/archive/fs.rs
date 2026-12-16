//! File operations confined to the container's root.
//!
//! [`Root`] holds the view's root directory. Paths are resolved with `openat2(RESOLVE_IN_ROOT)`:
//! `..` stops at the root and symbolic links, absolute ones included, resolve inside it, as in
//! Moby's chroot. Changes are made relative to an open parent directory with `O_NOFOLLOW` (or
//! `AT_SYMLINK_NOFOLLOW`), so a container that swaps a directory for a link meanwhile cannot
//! redirect them outside its root. Operations that need a path to an open file use
//! `/proc/self/fd`, never a path through the container.

use std::ffi::OsString;
use std::fs::File;
use std::io::Read as _;
use std::os::fd::{AsFd, AsRawFd as _, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStringExt as _;

use nix::errno::Errno;
use nix::fcntl::{AT_FDCWD, AtFlags, OFlag, OpenHow, ResolveFlag, openat, openat2, readlinkat};
use nix::sys::stat::{FileStat, Mode, SFlag, fstat, fstatat, mkdirat};
use nix::unistd::{Gid, Uid, UnlinkatFlags, fchownat, unlinkat};

use super::paths;

/// How often to retry `openat2` when the kernel reports a concurrent rename (`EAGAIN`).
const RETRIES: usize = 64;

/// Longest symbolic link chain followed (Go's `EvalSymlinks`).
const MAX_LINKS: usize = 255;

/// Largest `/etc/passwd` or `/etc/group` read for `copyUIDGID`.
const MAX_ACCOUNT_FILE: u64 = 4 << 20;

/// An errno as Go prints it (`no such file or directory`).
#[must_use]
pub(super) fn go_error(errno: Errno) -> String {
    let text = errno.desc();
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_lowercase().chain(chars).collect()
    })
}

/// The type bits of `stat`.
#[must_use]
pub(super) fn kind(stat: &FileStat) -> SFlag {
    SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT
}

/// `/proc/self/fd/<fd>`: a path to what `fd` refers to, for calls that only take paths.
#[must_use]
pub(super) fn proc_path(fd: BorrowedFd<'_>) -> String {
    format!("/proc/self/fd/{}", fd.as_raw_fd())
}

/// Why resolving a path failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum WalkError {
    /// `lstat` of `path` failed.
    Lstat {
        path: Vec<u8>,
        errno: Errno,
    },
    /// A component that is not a directory is followed by more (Go's bare `ENOTDIR`).
    NotADirectory,
    TooManyLinks,
}

impl std::fmt::Display for WalkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Lstat { path, errno } => {
                write!(f, "lstat {}: {}", paths::display(path), go_error(*errno))
            }
            Self::NotADirectory => f.write_str(&go_error(Errno::ENOTDIR)),
            Self::TooManyLinks => f.write_str("EvalSymlinks: too many links"),
        }
    }
}

/// The root of a container's view.
#[derive(Debug)]
pub(super) struct Root {
    fd: OwnedFd,
}

impl Root {
    /// The root directory `fd` (opened with `O_PATH` or for reading).
    #[must_use]
    pub(super) fn new(fd: OwnedFd) -> Self {
        Self { fd }
    }

    #[must_use]
    pub(super) fn fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }

    /// Opens `path` (absolute or relative, both from the root) inside the root. The last
    /// component is followed unless `flags` has `O_NOFOLLOW` (a trailing `/` always follows).
    pub(super) fn open(&self, path: &[u8], flags: OFlag) -> Result<OwnedFd, Errno> {
        open_beneath(
            self.fd(),
            path,
            flags,
            ResolveFlag::RESOLVE_IN_ROOT | ResolveFlag::RESOLVE_NO_MAGICLINKS,
        )
    }

    /// `lstat` inside the root.
    pub(super) fn lstat(&self, path: &[u8]) -> Result<FileStat, Errno> {
        fstat(self.open(path, OFlag::O_PATH | OFlag::O_NOFOLLOW)?)
    }

    /// `readlink` inside the root.
    pub(super) fn read_link(&self, path: &[u8]) -> Result<Vec<u8>, Errno> {
        let fd = self.open(path, OFlag::O_PATH | OFlag::O_NOFOLLOW)?;
        read_link_at(fd.as_fd(), b"")
    }

    /// Go's `filepath.EvalSymlinks` of absolute `path` inside the root: every symbolic link
    /// resolved, `..` applied to the resolved path. With `missing_ok`, missing components are
    /// kept as they are (Moby's `FollowSymlinkInScope`); otherwise they fail.
    pub(super) fn walk_symlinks(
        &self,
        path: &[u8],
        missing_ok: bool,
    ) -> Result<Vec<u8>, WalkError> {
        let mut path = path.to_vec();
        let mut dest = b"/".to_vec();
        let mut links = 0;
        let mut end = 0;
        loop {
            let mut start = end;
            while start < path.len() && path[start] == b'/' {
                start += 1;
            }
            end = start;
            while end < path.len() && path[end] != b'/' {
                end += 1;
            }
            if end == start {
                break;
            }
            let part = path[start..end].to_vec();
            if part == b"." {
                continue;
            }
            if part == b".." {
                // Every component in `dest` is a directory (or missing), so this is lexical.
                dest = paths::dir(&dest);
                continue;
            }
            if dest != b"/" {
                dest.push(b'/');
            }
            dest.extend_from_slice(&part);
            let info = match self.lstat(&dest) {
                Ok(info) => info,
                Err(Errno::ENOENT) if missing_ok => continue,
                Err(errno) => {
                    return Err(WalkError::Lstat {
                        path: dest.clone(),
                        errno,
                    });
                }
            };
            if kind(&info) != SFlag::S_IFLNK {
                if kind(&info) != SFlag::S_IFDIR && end < path.len() {
                    return Err(WalkError::NotADirectory);
                }
                continue;
            }
            links += 1;
            if links > MAX_LINKS {
                return Err(WalkError::TooManyLinks);
            }
            let link = self.read_link(&dest).map_err(|errno| WalkError::Lstat {
                path: dest.clone(),
                errno,
            })?;
            let mut next = link.clone();
            next.extend_from_slice(&path[end..]);
            path = next;
            if link.first() == Some(&b'/') {
                dest = b"/".to_vec();
                end = 1;
            } else {
                dest = paths::dir(&dest);
                end = 0;
            }
        }
        Ok(paths::clean(&dest))
    }

    /// The contents of regular file `path` (following links inside the root), at most
    /// [`MAX_ACCOUNT_FILE`] bytes. The error reads like Go's `os.Open`.
    pub(super) fn read_small_file(&self, path: &[u8]) -> Result<Vec<u8>, String> {
        let failed = |errno: Errno| format!("open {}: {}", paths::display(path), go_error(errno));
        let fd = self
            .open(path, OFlag::O_RDONLY | OFlag::O_NONBLOCK | OFlag::O_NOCTTY)
            .map_err(failed)?;
        if kind(&fstat(&fd).map_err(failed)?) != SFlag::S_IFREG {
            return Err(failed(Errno::EINVAL));
        }
        let mut content = Vec::new();
        File::from(fd)
            .take(MAX_ACCOUNT_FILE)
            .read_to_end(&mut content)
            .map_err(|error| format!("read {}: {error}", paths::display(path)))?;
        Ok(content)
    }

    /// Go's `MkdirAll` inside the root: every missing directory of absolute `path` is created
    /// with `mode` and, only if new, owned by `owner`. Existing components are followed like
    /// `os.Stat` does. Fails with `ENOTDIR` if a component exists but is no directory.
    pub(super) fn mkdir_all(
        &self,
        path: &[u8],
        mode: Mode,
        owner: (u32, u32),
    ) -> Result<(), Errno> {
        let components: Vec<&[u8]> = path
            .split(|&b| b == b'/')
            .filter(|part| !part.is_empty() && *part != b".")
            .collect();
        let mut parent: Option<OwnedFd> = None;
        let mut prefix = Vec::new();
        for (depth, name) in components.iter().enumerate() {
            prefix.push(b'/');
            prefix.extend_from_slice(name);
            match self.open(&prefix, OFlag::O_PATH | OFlag::O_DIRECTORY) {
                Ok(fd) => parent = Some(fd),
                Err(Errno::ENOENT) => {
                    let parent_fd = match &parent {
                        Some(fd) => fd.as_fd(),
                        None => self.fd(),
                    };
                    return create_dirs(parent_fd, &components[depth..], mode, owner);
                }
                Err(errno) => return Err(errno),
            }
        }
        Ok(())
    }
}

/// `openat2(dirfd, path)` with `resolve`, retried while the kernel reports a concurrent rename.
pub(super) fn open_beneath(
    dirfd: BorrowedFd<'_>,
    path: &[u8],
    flags: OFlag,
    resolve: ResolveFlag,
) -> Result<OwnedFd, Errno> {
    let path = if path.is_empty() { &b"."[..] } else { path };
    let how = OpenHow::new()
        .flags(flags | OFlag::O_CLOEXEC)
        .resolve(resolve);
    let mut tries = 0;
    loop {
        match openat2(dirfd, path, how) {
            Err(Errno::EAGAIN | Errno::EINTR) if tries < RETRIES => tries += 1,
            result => return result,
        }
    }
}

/// `readlinkat`.
pub(super) fn read_link_at(dirfd: BorrowedFd<'_>, name: &[u8]) -> Result<Vec<u8>, Errno> {
    readlinkat(dirfd, name).map(OsString::into_vec)
}

/// `lstat` of `name` in directory `dirfd`.
pub(super) fn lstat_at(dirfd: BorrowedFd<'_>, name: &[u8]) -> Result<FileStat, Errno> {
    fstatat(dirfd, name, AtFlags::AT_SYMLINK_NOFOLLOW)
}

/// Opens `name` in `dirfd` without following a link.
pub(super) fn open_at(
    dirfd: BorrowedFd<'_>,
    name: &[u8],
    flags: OFlag,
    mode: Mode,
) -> Result<OwnedFd, Errno> {
    openat(
        dirfd,
        name,
        flags | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        mode,
    )
}

/// Creates `names` as a chain of new directories below `parent`, each with `mode` (and the
/// umask) and owned by `owner`.
fn create_dirs(
    parent: BorrowedFd<'_>,
    names: &[&[u8]],
    mode: Mode,
    owner: (u32, u32),
) -> Result<(), Errno> {
    let mut current: Option<OwnedFd> = None;
    for name in names {
        let dir = current.as_ref().map_or(parent, AsFd::as_fd);
        match mkdirat(dir, *name, mode) {
            // Created meanwhile by someone else (Go's `MkdirAll` accepts that too).
            Ok(()) | Err(Errno::EEXIST) => {}
            Err(errno) => return Err(errno),
        }
        let fd = open_at(
            dir,
            name,
            OFlag::O_RDONLY | OFlag::O_DIRECTORY,
            Mode::empty(),
        )?;
        fchownat(
            &fd,
            "",
            Some(Uid::from_raw(owner.0)),
            Some(Gid::from_raw(owner.1)),
            AtFlags::AT_EMPTY_PATH,
        )?;
        current = Some(fd);
    }
    Ok(())
}

/// Go's `os.RemoveAll` of `name` in directory `parent`: a directory's contents first, never
/// following links. Directories are reopened by path from `parent` (no links allowed on it), so
/// a deep tree holds no more than two descriptors.
pub(super) fn remove_all(parent: BorrowedFd<'_>, name: &[u8]) -> Result<(), Errno> {
    let stat = match lstat_at(parent, name) {
        Ok(stat) => stat,
        Err(Errno::ENOENT) => return Ok(()),
        Err(errno) => return Err(errno),
    };
    if kind(&stat) != SFlag::S_IFDIR {
        return match unlinkat(parent, name, UnlinkatFlags::NoRemoveDir) {
            Ok(()) | Err(Errno::ENOENT) => Ok(()),
            Err(errno) => Err(errno),
        };
    }
    // `pending` is the directory being emptied, relative to `parent`.
    let mut pending = name.to_vec();
    loop {
        let dir = open_beneath(
            parent,
            &pending,
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW,
            ResolveFlag::RESOLVE_BENEATH
                | ResolveFlag::RESOLVE_NO_SYMLINKS
                | ResolveFlag::RESOLVE_NO_MAGICLINKS,
        )?;
        let mut subdirectory = None;
        for entry in read_names(dir.as_fd())? {
            let stat = match lstat_at(dir.as_fd(), &entry) {
                Ok(stat) => stat,
                Err(Errno::ENOENT) => continue,
                Err(errno) => return Err(errno),
            };
            if kind(&stat) == SFlag::S_IFDIR {
                subdirectory = Some(entry);
                break;
            }
            match unlinkat(dir.as_fd(), entry.as_slice(), UnlinkatFlags::NoRemoveDir) {
                Ok(()) | Err(Errno::ENOENT) => {}
                Err(errno) => return Err(errno),
            }
        }
        if let Some(entry) = subdirectory {
            pending.push(b'/');
            pending.extend_from_slice(&entry);
            continue;
        }
        drop(dir);
        let (dir_part, base) = paths::split(&pending);
        let dir_part = dir_part.strip_suffix(b"/").unwrap_or(dir_part);
        let holder = if dir_part.is_empty() {
            None
        } else {
            Some(open_beneath(
                parent,
                dir_part,
                OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW,
                ResolveFlag::RESOLVE_BENEATH | ResolveFlag::RESOLVE_NO_SYMLINKS,
            )?)
        };
        let holder_fd = holder.as_ref().map_or(parent, AsFd::as_fd);
        match unlinkat(holder_fd, base, UnlinkatFlags::RemoveDir) {
            Ok(()) | Err(Errno::ENOENT) => {}
            Err(errno) => return Err(errno),
        }
        if dir_part.is_empty() {
            return Ok(());
        }
        pending = dir_part.to_vec();
    }
}

/// The names in directory `dir` (without `.` and `..`), sorted like Go's `os.ReadDir`.
pub(super) fn read_names(dir: BorrowedFd<'_>) -> Result<Vec<Vec<u8>>, Errno> {
    // `Dir` takes ownership and seeks; a fresh open of the same directory keeps `dir` intact.
    let fd = open_beneath(
        dir,
        b".",
        OFlag::O_RDONLY | OFlag::O_DIRECTORY,
        ResolveFlag::RESOLVE_BENEATH,
    )?;
    let mut names = Vec::new();
    for entry in nix::dir::Dir::from_fd(fd)? {
        let entry = entry?;
        let name = entry.file_name().to_bytes();
        if name != b"." && name != b".." {
            names.push(name.to_vec());
        }
    }
    names.sort_unstable();
    Ok(names)
}

/// `chmod` of what `fd` refers to (no link is followed: `fd` was opened with `O_NOFOLLOW`).
pub(super) fn chmod_fd(fd: BorrowedFd<'_>, mode: u32) -> Result<(), Errno> {
    nix::sys::stat::fchmodat(
        AT_FDCWD,
        proc_path(fd).as_str(),
        Mode::from_bits_truncate(mode & 0o7777),
        nix::sys::stat::FchmodatFlags::FollowSymlink,
    )
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::Path;

    use nix::fcntl::open;

    use super::*;

    struct Scratch(std::path::PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("hafen-archive-fs-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("scratch");
            Self(dir)
        }

        fn root(&self) -> Root {
            Root::new(
                open(
                    &self.0,
                    OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
                    Mode::empty(),
                )
                .expect("open root"),
            )
        }

        fn path(&self, relative: &str) -> std::path::PathBuf {
            self.0.join(relative)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn links_resolve_inside_the_root() {
        let scratch = Scratch::new("links");
        fs::create_dir_all(scratch.path("a/b")).expect("dirs");
        fs::write(scratch.path("a/b/file"), "x").expect("file");
        symlink("/a/b", scratch.path("abs")).expect("abs");
        symlink("../../../../a", scratch.path("a/up")).expect("up");
        symlink("/", scratch.path("a/root")).expect("root link");
        symlink("missing/deeper", scratch.path("dangling")).expect("dangling");
        let root = scratch.root();
        assert_eq!(
            root.walk_symlinks(b"/abs/file", false),
            Ok(b"/a/b/file".to_vec())
        );
        assert_eq!(root.walk_symlinks(b"/a/up/b", false), Ok(b"/a/b".to_vec()));
        assert_eq!(
            root.walk_symlinks(b"/a/root/a/b/..", false),
            Ok(b"/a".to_vec())
        );
        assert_eq!(
            root.walk_symlinks(b"/dangling", true),
            Ok(b"/missing/deeper".to_vec())
        );
        assert_eq!(
            root.walk_symlinks(b"/dangling", false),
            Err(WalkError::Lstat {
                path: b"/missing".to_vec(),
                errno: Errno::ENOENT
            })
        );
        assert_eq!(
            root.walk_symlinks(b"/a/b/file/", false),
            Err(WalkError::NotADirectory)
        );
        // Opening through an absolute link stays in the root, too.
        let stat = root.lstat(b"/abs/file").expect("lstat");
        assert_eq!(kind(&stat), SFlag::S_IFREG);
        assert_eq!(
            root.lstat(b"/../../../etc/hostname").expect_err("outside"),
            Errno::ENOENT
        );
    }

    #[test]
    fn link_loops_end() {
        let scratch = Scratch::new("loops");
        symlink("b", scratch.path("a")).expect("a");
        symlink("a", scratch.path("b")).expect("b");
        let root = scratch.root();
        assert_eq!(
            root.walk_symlinks(b"/a", false),
            Err(WalkError::TooManyLinks)
        );
    }

    #[test]
    fn mkdir_all_creates_only_what_is_missing() {
        let scratch = Scratch::new("mkdir");
        fs::create_dir(scratch.path("exists")).expect("dir");
        symlink("/exists", scratch.path("link")).expect("link");
        fs::write(scratch.path("file"), "").expect("file");
        let root = scratch.root();
        root.mkdir_all(
            b"/link/new/deeper",
            Mode::from_bits_truncate(0o755),
            (
                nix::unistd::getuid().as_raw(),
                nix::unistd::getgid().as_raw(),
            ),
        )
        .expect("mkdir");
        assert!(scratch.path("exists/new/deeper").is_dir());
        assert_eq!(
            root.mkdir_all(b"/file/x", Mode::from_bits_truncate(0o755), (0, 0)),
            Err(Errno::ENOTDIR)
        );
    }

    #[test]
    fn remove_all_never_follows_links() {
        let scratch = Scratch::new("remove");
        fs::create_dir_all(scratch.path("victim/inner/deep")).expect("dirs");
        fs::write(scratch.path("victim/inner/deep/f"), "").expect("file");
        fs::create_dir(scratch.path("keep")).expect("keep");
        fs::write(scratch.path("keep/precious"), "").expect("precious");
        symlink(scratch.path("keep"), scratch.path("victim/inner/link")).expect("link");
        let root = scratch.root();
        remove_all(root.fd(), b"victim").expect("remove");
        assert!(!scratch.path("victim").exists());
        assert!(scratch.path("keep/precious").exists());
        // Files and missing names.
        let keep = root
            .open(b"/keep", OFlag::O_PATH | OFlag::O_DIRECTORY)
            .expect("keep");
        remove_all(keep.as_fd(), b"precious").expect("file");
        remove_all(root.fd(), b"missing").expect("missing");
        assert!(!Path::new(&scratch.path("keep/precious")).exists());
    }

    #[test]
    fn names_are_sorted() {
        let scratch = Scratch::new("names");
        for name in ["b", "a", "C", ".hidden"] {
            fs::write(scratch.path(name), "").expect("file");
        }
        let root = scratch.root();
        let dir = root
            .open(b"/", OFlag::O_RDONLY | OFlag::O_DIRECTORY)
            .expect("open");
        assert_eq!(
            read_names(dir.as_fd()).expect("names"),
            vec![
                b".hidden".to_vec(),
                b"C".to_vec(),
                b"a".to_vec(),
                b"b".to_vec()
            ]
        );
    }

    #[test]
    fn go_errors_are_lower_case() {
        assert_eq!(go_error(Errno::ENOENT), "no such file or directory");
        assert_eq!(go_error(Errno::ENOTDIR), "not a directory");
    }
}

//! `PUT`: extracts a tar into a directory of the container, with the rules of Moby's
//! `containerExtractToDir` and `archive.Untar` (`moby/go-archive`).
//!
//! The extraction point is resolved with every link followed inside the root and must be a
//! writable directory. Each entry's name is cleaned and must stay below it; links in the
//! archive are checked as Moby checks them; implied parent directories are created (`0755`,
//! root); whatever is in the way is removed unless both sides are directories (or, with
//! `noOverwriteDirNonDir`, refused). Owners come from the archive or from `copyUIDGID`.
//! Directory times are set last.
//!
//! Every change is made relative to the entry's parent directory, opened inside the root, with
//! links in the last component never followed: an entry can create a link, but no later entry
//! and no concurrent change in the container can make a write leave the root.

#![allow(unsafe_code)]

use std::ffi::CString;
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsFd as _, BorrowedFd, OwnedFd};

use nix::errno::Errno;
use nix::fcntl::{AtFlags, OFlag};
use nix::sys::stat::{Mode, SFlag, UtimensatFlags, fstat, makedev, mkdirat, mknodat, utimensat};
use nix::sys::time::TimeSpec;
use nix::unistd::{Gid, LinkatFlags, Uid, fchownat, linkat, symlinkat};
use tracing::{debug, warn};

use super::fs::{self, Root, WalkError, go_error, kind};
use super::owner::{self, Files};
use super::tar::{Header, Kind, Reader, TarError};
use super::{Failure, MountPlan, PutOptions, check_writable, paths};

/// Mode of directories an entry implies (Moby's `ImpliedDirectoryMode`).
const IMPLIED_DIRECTORY_MODE: u32 = 0o755;

/// Owner of directories an entry implies: root (the tests, which do not run as root, use
/// their own user).
fn implied_owner() -> (u32, u32) {
    if cfg!(test) {
        (
            nix::unistd::getuid().as_raw(),
            nix::unistd::getgid().as_raw(),
        )
    } else {
        (0, 0)
    }
}

/// Largest time `os.Chtimes` accepts with a 64-bit `timespec`, in seconds.
const MAX_TIME: i64 = i64::MAX / 1_000_000_000;

/// Extracts the tar in `input` at `path` (as the client sent it).
#[cfg(test)]
pub(super) fn extract(
    root: &Root,
    mounts: &[MountPlan],
    path: &[u8],
    options: &PutOptions,
    input: impl Read,
) -> Result<(), Failure> {
    prepare(root, mounts, path, options)?.run(input)
}

/// Checks what a `PUT` at `path` (as the client sent it) needs before any data is read: the
/// extraction point and, with `copyUIDGID`, the owner.
pub(super) fn prepare<'a>(
    root: &'a Root,
    mounts: &[MountPlan],
    path: &[u8],
    options: &PutOptions,
) -> Result<Unpacker<'a>, Failure> {
    let dest = destination(root, mounts, path, options.readonly_rootfs)?;
    let owner = match &options.owner {
        Some(user) => Some(owner::resolve(user, &mut RootFiles(root)).map_err(Failure::invalid)?),
        None => None,
    };
    Ok(Unpacker {
        root,
        dest: paths::clean(&dest),
        no_overwrite_dir_non_dir: options.no_overwrite_dir_non_dir,
        owner,
        directories: Vec::new(),
    })
}

/// Moby's extraction point: `path` with every link followed, its trailing `/` or `/.` kept; a
/// directory where `PUT` may write.
fn destination(
    root: &Root,
    mounts: &[MountPlan],
    path: &[u8],
    readonly_rootfs: bool,
) -> Result<Vec<u8>, Failure> {
    let resolved = root
        .walk_symlinks(&paths::join(b"/", path), false)
        .map_err(|error| match error {
            WalkError::Lstat {
                errno: Errno::ENOENT,
                ..
            } => Failure::not_found(error.to_string()),
            error => Failure::system(error.to_string()),
        })?;
    let dest = paths::preserve_trailing_dot_or_separator(&resolved, path);
    let stat = root.lstat(&dest).map_err(|errno| {
        let message = format!("lstat {}: {}", paths::display(&dest), go_error(errno));
        if errno == Errno::ENOENT {
            Failure::not_found(message)
        } else {
            Failure::system(message)
        }
    })?;
    if kind(&stat) != SFlag::S_IFDIR {
        return Err(Failure::invalid("extraction point is not a directory"));
    }
    check_writable(mounts, readonly_rootfs, &dest)?;
    Ok(dest)
}

/// `/etc/passwd` and `/etc/group` of the container.
struct RootFiles<'a>(&'a Root);

impl Files for RootFiles<'_> {
    fn passwd(&mut self) -> Result<Vec<u8>, String> {
        self.0.read_small_file(b"/etc/passwd")
    }

    fn group(&mut self) -> Result<Vec<u8>, String> {
        self.0.read_small_file(b"/etc/group")
    }
}

/// A directory whose times are set at the end.
struct Directory {
    path: Vec<u8>,
    atime: (i64, u32),
    mtime: (i64, u32),
}

/// A prepared extraction.
pub(super) struct Unpacker<'a> {
    root: &'a Root,
    /// The cleaned extraction point.
    dest: Vec<u8>,
    no_overwrite_dir_non_dir: bool,
    /// `copyUIDGID`'s owner for every entry.
    owner: Option<(u32, u32)>,
    directories: Vec<Directory>,
}

/// An error of a call on `path`, as Go's `*PathError` prints it; a missing file is reported
/// as not found, as Moby's `os.IsNotExist` check does.
fn path_error(op: &str, path: &[u8], errno: Errno) -> Failure {
    let message = format!("{op} {}: {}", paths::display(path), go_error(errno));
    if errno == Errno::ENOENT {
        Failure::not_found(message)
    } else {
        Failure::system(message)
    }
}

fn tar_error(error: &TarError) -> Failure {
    Failure::system(error.to_string())
}

impl Unpacker<'_> {
    /// Extracts the tar in `input`; returns at its end-of-archive marker.
    pub(super) fn run(mut self, input: impl Read) -> Result<(), Failure> {
        let mut reader = Reader::new(input);
        while let Some(mut header) = reader.next_header().map_err(|error| tar_error(&error))? {
            if header.kind == Kind::GlobalHeader {
                debug!("ignored a PAX global header");
                continue;
            }
            header.name = paths::clean(&header.name);
            self.entry(&header, &mut reader)?;
        }
        for directory in std::mem::take(&mut self.directories) {
            let parent = self.parent(&directory.path)?;
            set_times(
                parent.as_fd(),
                &paths::base(&directory.path),
                directory.atime,
                directory.mtime,
                &directory.path,
            )?;
        }
        Ok(())
    }

    fn entry<R: Read>(&mut self, header: &Header, reader: &mut Reader<R>) -> Result<(), Failure> {
        self.implied_directories(&header.name)?;
        let path = paths::join(&self.dest, &header.name);
        if !paths::within(&self.dest, &path) {
            return Err(Failure::system(format!(
                "{} is outside of {}",
                paths::quoted(&header.name),
                paths::quoted(&self.dest)
            )));
        }
        let is_dir = header.kind == Kind::Directory;
        if path != self.dest {
            let parent = self.parent(&path)?;
            let name = paths::base(&path);
            match fs::lstat_at(parent.as_fd(), &name) {
                Ok(existing) => {
                    let existing_dir = kind(&existing) == SFlag::S_IFDIR;
                    if self.no_overwrite_dir_non_dir && existing_dir && !is_dir {
                        return Err(Failure::system(format!(
                            "cannot overwrite directory {} with non-directory {}",
                            paths::quoted(&path),
                            paths::quoted(&self.dest)
                        )));
                    }
                    if self.no_overwrite_dir_non_dir && !existing_dir && is_dir {
                        return Err(Failure::system(format!(
                            "cannot overwrite non-directory {} with directory {}",
                            paths::quoted(&path),
                            paths::quoted(&self.dest)
                        )));
                    }
                    if !existing_dir || !is_dir {
                        fs::remove_all(parent.as_fd(), &name)
                            .map_err(|errno| path_error("unlinkat", &path, errno))?;
                    }
                }
                Err(Errno::ENOENT) => {}
                Err(errno) => return Err(path_error("lstat", &path, errno)),
            }
            self.create(&parent, &name, &path, header, reader)?;
        } else if !is_dir {
            // The extraction point itself (`.`), which is a directory, cannot be replaced.
            return Err(Failure::system(format!(
                "cannot overwrite directory {} with non-directory {}",
                paths::quoted(&path),
                paths::quoted(&self.dest)
            )));
        }
        // Moby skips `.` when it is a directory on both sides; any other existing directory
        // takes the entry's metadata, which happens in `create`.
        if is_dir && path != self.dest {
            self.directories.push(Directory {
                path,
                atime: access_time(header),
                mtime: bound(header.mtime),
            });
        }
        Ok(())
    }

    /// Moby's `createImpliedDirectories`: the entry's parent, if missing, with every missing
    /// directory above it (`0755`, owned by root).
    fn implied_directories(&self, name: &[u8]) -> Result<(), Failure> {
        let parent = paths::join(&self.dest, &paths::dir(name));
        match self.root.lstat(&parent) {
            Err(Errno::ENOENT) => self
                .root
                .mkdir_all(
                    &parent,
                    Mode::from_bits_truncate(IMPLIED_DIRECTORY_MODE),
                    implied_owner(),
                )
                .map_err(|errno| path_error("mkdir", &parent, errno)),
            _ => Ok(()),
        }
    }

    /// The directory that contains `path`, opened inside the root (links followed, as in
    /// Moby's chroot).
    fn parent(&self, path: &[u8]) -> Result<OwnedFd, Failure> {
        let dir = paths::dir(path);
        self.root
            .open(&dir, OFlag::O_PATH | OFlag::O_DIRECTORY)
            .map_err(|errno| path_error("open", &dir, errno))
    }

    /// A hard link entry, checked as Moby checks it; returns whether mode and times apply.
    fn hard_link(
        &self,
        dir: BorrowedFd<'_>,
        name: &[u8],
        path: &[u8],
        header: &Header,
    ) -> Result<bool, Failure> {
        let target = paths::join(&self.dest, &header.link_name);
        if !target.starts_with(&self.dest) {
            return Err(Failure::system(format!(
                "invalid hardlink {} -> {}",
                paths::quoted(&target),
                paths::quoted(&header.link_name)
            )));
        }
        let link_error = |errno| {
            let message = format!(
                "link {} {}: {}",
                paths::display(&target),
                paths::display(path),
                go_error(errno)
            );
            if errno == Errno::ENOENT {
                Failure::not_found(message)
            } else {
                Failure::system(message)
            }
        };
        let target_parent = self
            .root
            .open(&paths::dir(&target), OFlag::O_PATH | OFlag::O_DIRECTORY)
            .map_err(link_error)?;
        linkat(
            target_parent.as_fd(),
            paths::base(&target).as_slice(),
            dir,
            name,
            LinkatFlags::empty(),
        )
        .map_err(link_error)?;
        // Moby looks the link name up relative to its working directory, the root (not
        // the extraction point), and sets mode and times only if that is no symbolic
        // link; whatever it finds, the change applies to the new link.
        Ok(self
            .root
            .lstat(&paths::join(b"/", &header.link_name))
            .is_ok_and(|stat| kind(&stat) != SFlag::S_IFLNK))
    }

    /// A symbolic link entry, checked as Moby checks it.
    fn symbolic_link(
        &self,
        dir: BorrowedFd<'_>,
        name: &[u8],
        path: &[u8],
        header: &Header,
    ) -> Result<(), Failure> {
        let target = paths::join(&paths::dir(path), &header.link_name);
        if !target.starts_with(&self.dest) {
            return Err(Failure::system(format!(
                "invalid symlink {} -> {}",
                paths::quoted(path),
                paths::quoted(&header.link_name)
            )));
        }
        symlinkat(header.link_name.as_slice(), dir, name).map_err(|errno| {
            Failure::system(format!(
                "symlink {} {}: {}",
                paths::display(&header.link_name),
                paths::display(path),
                go_error(errno)
            ))
        })?;
        Ok(())
    }

    /// Moby's `createTarFile`.
    fn create<R: Read>(
        &self,
        parent: &OwnedFd,
        name: &[u8],
        path: &[u8],
        header: &Header,
        reader: &mut Reader<R>,
    ) -> Result<(), Failure> {
        let dir = parent.as_fd();
        let mode = header.mode & 0o7777;
        // Whether mode and times are applied (not to links that name a symbolic link).
        let mut metadata = true;
        match header.kind {
            Kind::Directory => match fs::lstat_at(dir, name) {
                Ok(stat) if kind(&stat) == SFlag::S_IFDIR => {}
                _ => mkdirat(dir, name, Mode::from_bits_truncate(mode))
                    .map_err(|errno| path_error("mkdir", path, errno))?,
            },
            Kind::Regular => write_file(dir, name, path, mode, reader)?,
            Kind::Char | Kind::Block | Kind::Fifo => {
                let file_type = match header.kind {
                    Kind::Char => SFlag::S_IFCHR,
                    Kind::Block => SFlag::S_IFBLK,
                    _ => SFlag::S_IFIFO,
                };
                mknodat(
                    dir,
                    name,
                    file_type,
                    Mode::from_bits_truncate(mode),
                    makedev(u64::from(header.dev_major), u64::from(header.dev_minor)),
                )
                .map_err(|errno| Failure::system(go_error(errno)))?;
            }
            Kind::HardLink => metadata = self.hard_link(dir, name, path, header)?,
            Kind::Symlink => self.symbolic_link(dir, name, path, header)?,
            Kind::GlobalHeader => return Ok(()),
            Kind::Other(flag) => {
                return Err(Failure::system(format!("unhandled tar header type {flag}")));
            }
        }

        let (uid, gid) = self.owner.unwrap_or_else(|| {
            (
                u32::try_from(header.uid).unwrap_or(u32::MAX),
                u32::try_from(header.gid).unwrap_or(u32::MAX),
            )
        });
        fchownat(
            dir,
            name,
            Some(Uid::from_raw(uid)),
            Some(Gid::from_raw(gid)),
            AtFlags::AT_SYMLINK_NOFOLLOW,
        )
        .map_err(|errno| {
            Failure::system(format!(
                "failed to Lchown {} for UID {}, GID {}: lchown {}: {}",
                paths::quoted(path),
                header.uid,
                header.gid,
                paths::display(path),
                go_error(errno)
            ))
        })?;

        let file = fs::open_at(dir, name, OFlag::O_PATH, Mode::empty())
            .map_err(|errno| path_error("open", path, errno))?;
        set_xattrs(file.as_fd(), header, path)?;
        if metadata && header.kind != Kind::Symlink {
            // After the owner, which may clear set-user-ID and set-group-ID.
            fs::chmod_fd(file.as_fd(), mode).map_err(|errno| path_error("chmod", path, errno))?;
        }
        if metadata {
            set_times(dir, name, access_time(header), bound(header.mtime), path)?;
        }
        Ok(())
    }
}

/// A regular file entry: created (never through a link) and filled from the archive.
fn write_file<R: Read>(
    dir: BorrowedFd<'_>,
    name: &[u8],
    path: &[u8],
    mode: u32,
    reader: &mut Reader<R>,
) -> Result<(), Failure> {
    let fd = fs::open_at(
        dir,
        name,
        OFlag::O_CREAT | OFlag::O_WRONLY | OFlag::O_NONBLOCK | OFlag::O_NOCTTY,
        Mode::from_bits_truncate(mode),
    )
    .map_err(|errno| path_error("open", path, errno))?;
    let stat = fstat(&fd).map_err(|errno| path_error("open", path, errno))?;
    if kind(&stat) != SFlag::S_IFREG {
        return Err(path_error("open", path, Errno::EEXIST));
    }
    let mut file = File::from(fd);
    io::copy(&mut reader.data(), &mut file).map_err(|error| {
        Failure::system(match error.kind() {
            io::ErrorKind::UnexpectedEof => "unexpected EOF".to_owned(),
            _ => format!("write {}: {error}", paths::display(path)),
        })
    })?;
    Ok(())
}

/// The entry's `SCHILY.xattr.*` records; refused ones (`EPERM`) are logged and skipped.
fn set_xattrs(file: BorrowedFd<'_>, header: &Header, path: &[u8]) -> Result<(), Failure> {
    if header.xattrs.is_empty() {
        return Ok(());
    }
    let proc = CString::new(fs::proc_path(file)).map_err(|_| Failure::system("invalid path"))?;
    let mut ignored = Vec::new();
    for (key, value) in &header.xattrs {
        let Ok(key_c) = CString::new(key.as_slice()) else {
            return Err(Failure::system(format!(
                "setxattr {}: {}",
                paths::display(path),
                go_error(Errno::EINVAL)
            )));
        };
        // SAFETY: both strings are NUL-terminated and `value` is valid for its length. The
        // `/proc/self/fd` link names `file` itself, which was opened without following links.
        let result = unsafe {
            nix::libc::setxattr(
                proc.as_ptr(),
                key_c.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
            )
        };
        if result != 0 {
            match Errno::last() {
                Errno::EPERM => ignored.push(paths::display(key)),
                errno => {
                    return Err(Failure::system(format!(
                        "lsetxattr {} {}: {}",
                        paths::display(path),
                        paths::display(key),
                        go_error(errno)
                    )));
                }
            }
        }
    }
    if !ignored.is_empty() {
        warn!(
            path = %paths::display(path),
            xattrs = ?ignored,
            "ignored xattrs in archive: underlying filesystem doesn't support them"
        );
    }
    Ok(())
}

/// Moby's `boundTime`: times before the epoch or past `os.Chtimes`'s range become the epoch.
fn bound(time: (i64, u32)) -> (i64, u32) {
    if time.0 < 0 || time.0 > MAX_TIME {
        (0, 0)
    } else {
        time
    }
}

/// Moby's access time: the later of the entry's access and modification times.
fn access_time(header: &Header) -> (i64, u32) {
    bound(
        header
            .atime
            .map_or(header.mtime, |atime| atime.max(header.mtime)),
    )
}

fn set_times(
    dir: BorrowedFd<'_>,
    name: &[u8],
    atime: (i64, u32),
    mtime: (i64, u32),
    path: &[u8],
) -> Result<(), Failure> {
    let spec = |(seconds, nanos): (i64, u32)| TimeSpec::new(seconds, i64::from(nanos));
    utimensat(
        dir,
        name,
        &spec(atime),
        &spec(mtime),
        UtimensatFlags::NoFollowSymlink,
    )
    .map_err(|errno| path_error("chtimes", path, errno))
}

#[cfg(test)]
mod tests {
    use std::fs as stdfs;
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};
    use std::path::PathBuf;

    use hafen_guest_api::v1::ArchiveErrorKind;
    use nix::fcntl::open;

    use super::super::tar::Writer;
    use super::*;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "hafen-archive-unpack-{name}-{}",
                std::process::id()
            ));
            let _ = stdfs::remove_dir_all(&dir);
            stdfs::create_dir_all(&dir).expect("scratch");
            Self(dir)
        }

        fn path(&self, relative: &str) -> PathBuf {
            self.0.join(relative)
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
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = stdfs::remove_dir_all(&self.0);
        }
    }

    fn me() -> (u64, u64) {
        (
            u64::from(nix::unistd::getuid().as_raw()),
            u64::from(nix::unistd::getgid().as_raw()),
        )
    }

    fn entry(name: &str, kind: Kind) -> Header {
        let mut header = Header::new(name.as_bytes().to_vec(), kind);
        header.mode = if kind == Kind::Directory {
            0o755
        } else {
            0o644
        };
        (header.uid, header.gid) = me();
        header.mtime = (1_000_000_000, 0);
        header
    }

    fn link(name: &str, kind: Kind, target: &str) -> Header {
        let mut header = entry(name, kind);
        header.link_name = target.as_bytes().to_vec();
        header
    }

    fn archive(entries: &[(Header, &[u8])]) -> Vec<u8> {
        let mut writer = Writer::new(Vec::new());
        for (header, data) in entries {
            let mut header = header.clone();
            header.size = data.len() as u64;
            writer.append(&header, &mut &data[..]).expect("append");
        }
        writer.finish().expect("finish")
    }

    fn put(scratch: &Scratch, path: &str, options: &PutOptions, tar: &[u8]) -> Result<(), Failure> {
        extract(&scratch.root(), &[], path.as_bytes(), options, tar)
    }

    #[test]
    fn extracts_files_directories_and_links() {
        let scratch = Scratch::new("basic");
        stdfs::create_dir(scratch.path("dst")).expect("dst");
        let mut exec = entry("dir/run.sh", Kind::Regular);
        exec.mode = 0o750;
        let tar = archive(&[
            (entry("dir/", Kind::Directory), b""),
            (exec, b"#!/bin/sh\n"),
            (link("dir/again", Kind::HardLink, "dir/run.sh"), b""),
            (link("dir/self", Kind::Symlink, "run.sh"), b""),
            (entry("implied/deep/file", Kind::Regular), b"x"),
        ]);
        put(&scratch, "/dst", &PutOptions::default(), &tar).expect("put");
        let run = scratch.path("dst/dir/run.sh");
        assert_eq!(stdfs::read(&run).expect("run"), b"#!/bin/sh\n");
        let meta = stdfs::metadata(&run).expect("meta");
        assert_eq!(meta.permissions().mode() & 0o7777, 0o750);
        assert_eq!(meta.mtime(), 1_000_000_000);
        assert_eq!(meta.nlink(), 2);
        assert_eq!(
            stdfs::read_link(scratch.path("dst/dir/self")).expect("link"),
            PathBuf::from("run.sh")
        );
        let implied = stdfs::metadata(scratch.path("dst/implied/deep")).expect("implied");
        assert!(implied.is_dir());
        assert_eq!(
            stdfs::metadata(scratch.path("dst/dir"))
                .expect("dir")
                .mtime(),
            1_000_000_000,
            "directory times are set last"
        );
    }

    #[test]
    fn extraction_point_follows_links_inside_the_root() {
        let scratch = Scratch::new("follow");
        stdfs::create_dir(scratch.path("real")).expect("real");
        symlink("/real", scratch.path("alias")).expect("alias");
        let tar = archive(&[(entry("f", Kind::Regular), b"1")]);
        put(&scratch, "alias", &PutOptions::default(), &tar).expect("put");
        assert_eq!(stdfs::read(scratch.path("real/f")).expect("f"), b"1");

        // An absolute link to the guest's directory resolves inside the root.
        let outside = Scratch::new("follow-outside");
        symlink(&outside.0, scratch.path("escape")).expect("escape");
        let error = put(&scratch, "escape", &PutOptions::default(), &tar).expect_err("missing");
        assert_eq!(error.kind, ArchiveErrorKind::NotFound);
        assert!(!outside.path("f").exists());
    }

    #[test]
    fn extraction_point_errors_match_moby() {
        let scratch = Scratch::new("errors");
        stdfs::write(scratch.path("file"), "").expect("file");
        let tar = archive(&[]);
        let not_dir = put(&scratch, "/file", &PutOptions::default(), &tar).expect_err("file");
        assert_eq!(
            not_dir,
            Failure::invalid("extraction point is not a directory")
        );
        let missing =
            put(&scratch, "/missing/x", &PutOptions::default(), &tar).expect_err("missing");
        assert_eq!(missing.kind, ArchiveErrorKind::NotFound);
        let through_file =
            put(&scratch, "/file/x", &PutOptions::default(), &tar).expect_err("enotdir");
        assert_eq!(through_file, Failure::system("not a directory"));
        let read_only = PutOptions {
            readonly_rootfs: true,
            ..PutOptions::default()
        };
        assert_eq!(
            put(&scratch, "/", &read_only, &tar).expect_err("read-only"),
            Failure::invalid("container rootfs is marked read-only")
        );
        // An empty body is an empty archive.
        put(&scratch, "/", &PutOptions::default(), b"").expect("empty");
    }

    #[test]
    fn names_and_links_cannot_break_out() {
        let scratch = Scratch::new("breakout");
        stdfs::create_dir_all(scratch.path("dst/sub")).expect("dst");
        let options = PutOptions::default();
        for (header, message) in [
            (
                entry("../evil", Kind::Regular),
                "\"../evil\" is outside of \"/dst\"",
            ),
            (
                entry("..", Kind::Directory),
                "\"..\" is outside of \"/dst\"",
            ),
            (
                link("sub/up", Kind::Symlink, "../../etc"),
                "invalid symlink \"/dst/sub/up\" -> \"../../etc\"",
            ),
            (
                link("hard", Kind::HardLink, "../outside"),
                "invalid hardlink \"/outside\" -> \"../outside\"",
            ),
        ] {
            let error =
                put(&scratch, "/dst", &options, &archive(&[(header, b"")])).expect_err(message);
            assert_eq!(error.message, message);
        }
        // Absolute names stay below the extraction point.
        put(
            &scratch,
            "/dst",
            &options,
            &archive(&[(entry("/abs", Kind::Regular), b"a")]),
        )
        .expect("abs");
        assert!(scratch.path("dst/abs").exists());
        // Absolute symbolic links pass Moby's check (they resolve inside the container), and
        // writing through one later stays inside the root.
        let outside = Scratch::new("breakout-outside");
        let tar = archive(&[(
            link("out", Kind::Symlink, &outside.0.display().to_string()),
            b"",
        )]);
        put(&scratch, "/dst", &options, &tar).expect("absolute link");
        let tar = archive(&[(entry("out/file", Kind::Regular), b"z")]);
        let error = put(&scratch, "/dst", &options, &tar).expect_err("missing inside the root");
        assert_eq!(error.kind, ArchiveErrorKind::NotFound);
        assert!(!outside.path("file").exists());
        let tar = archive(&[(link("in", Kind::Symlink, "/dst/sub"), b"")]);
        put(&scratch, "/dst", &options, &tar).expect("link inside");
        let tar = archive(&[(entry("in/file", Kind::Regular), b"z")]);
        put(&scratch, "/dst", &options, &tar).expect("through the link");
        assert_eq!(
            stdfs::read(scratch.path("dst/sub/file")).expect("file"),
            b"z"
        );
    }

    #[test]
    fn overwrites_follow_moby() {
        let scratch = Scratch::new("overwrite");
        stdfs::create_dir_all(scratch.path("dst/dir")).expect("dir");
        stdfs::write(scratch.path("dst/dir/keep"), "k").expect("keep");
        stdfs::write(scratch.path("dst/file"), "old").expect("file");
        let strict = PutOptions {
            no_overwrite_dir_non_dir: true,
            ..PutOptions::default()
        };
        let error = put(
            &scratch,
            "/dst",
            &strict,
            &archive(&[(entry("dir", Kind::Regular), b"")]),
        )
        .expect_err("dir with file");
        assert_eq!(
            error.message,
            "cannot overwrite directory \"/dst/dir\" with non-directory \"/dst\""
        );
        let error = put(
            &scratch,
            "/dst",
            &strict,
            &archive(&[(entry("file", Kind::Directory), b"")]),
        )
        .expect_err("file with dir");
        assert_eq!(
            error.message,
            "cannot overwrite non-directory \"/dst/file\" with directory \"/dst\""
        );
        // Directories merge; anything else is replaced.
        let lenient = PutOptions::default();
        let tar = archive(&[
            (entry("dir", Kind::Directory), b""),
            (entry("dir/new", Kind::Regular), b"n"),
            (entry("file", Kind::Directory), b""),
        ]);
        put(&scratch, "/dst", &lenient, &tar).expect("merge");
        assert!(scratch.path("dst/dir/keep").exists());
        assert!(scratch.path("dst/dir/new").exists());
        assert!(scratch.path("dst/file").is_dir());
        let tar = archive(&[(entry("dir", Kind::Regular), b"now a file")]);
        put(&scratch, "/dst", &lenient, &tar).expect("replace");
        assert_eq!(
            stdfs::read(scratch.path("dst/dir")).expect("dir"),
            b"now a file"
        );
    }

    #[test]
    fn rejects_unknown_types_and_truncated_archives() {
        let scratch = Scratch::new("bad");
        let mut header = entry("sparse", Kind::Other(b'S'));
        header.size = 0;
        let error = put(
            &scratch,
            "/",
            &PutOptions::default(),
            &archive(&[(header, b"")]),
        )
        .expect_err("type");
        assert_eq!(error.message, "unhandled tar header type 83");
        let mut tar = archive(&[(entry("f", Kind::Regular), b"0123456789")]);
        tar.truncate(512 + 4);
        let error = put(&scratch, "/", &PutOptions::default(), &tar).expect_err("truncated");
        assert_eq!(error.message, "unexpected EOF");
    }

    #[test]
    fn copy_uid_gid_resolves_the_container_s_user() {
        let scratch = Scratch::new("owner");
        stdfs::create_dir(scratch.path("etc")).expect("etc");
        let (uid, gid) = me();
        stdfs::write(
            scratch.path("etc/passwd"),
            format!("me:x:{uid}:{gid}::/:/bin/sh\n"),
        )
        .expect("passwd");
        stdfs::write(scratch.path("etc/group"), format!("mine:x:{gid}:\n")).expect("group");
        let mut header = entry("owned", Kind::Regular);
        (header.uid, header.gid) = (uid, gid);
        let options = PutOptions {
            owner: Some("me:mine".to_owned()),
            ..PutOptions::default()
        };
        put(&scratch, "/", &options, &archive(&[(header.clone(), b"")])).expect("owned");
        let meta = stdfs::metadata(scratch.path("owned")).expect("meta");
        assert_eq!((u64::from(meta.uid()), u64::from(meta.gid())), (uid, gid));
        let unknown = PutOptions {
            owner: Some("nobody-here".to_owned()),
            ..PutOptions::default()
        };
        let error = put(&scratch, "/", &unknown, &archive(&[(header, b"")])).expect_err("unknown");
        assert_eq!(
            error,
            Failure::invalid(
                "failed to look up user \"nobody-here\" in container: no matching entries in passwd file"
            )
        );
    }

    #[test]
    fn times_are_bounded() {
        assert_eq!(bound((-5, 1)), (0, 0));
        assert_eq!(bound((MAX_TIME + 1, 0)), (0, 0));
        assert_eq!(bound((7, 9)), (7, 9));
        let mut header = entry("t", Kind::Regular);
        header.atime = Some((5, 0));
        header.mtime = (10, 3);
        assert_eq!(access_time(&header), (10, 3));
        header.atime = Some((20, 0));
        assert_eq!(access_time(&header), (20, 0));
    }
}

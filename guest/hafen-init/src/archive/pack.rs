//! `HEAD` and `GET`: a path's metadata and the path as a tar stream, as Moby's
//! `containerFSView.Stat` and `containerArchivePath` produce them.
//!
//! Names follow Moby's `TarResourceRebaseOpts(sourceBase, Base(absPath))`: a directory is
//! archived with its contents under the last element of the requested path (`/` for the root,
//! `.` for a path ending in `/.`), anything else as a single entry. Entries come in Go's
//! `WalkDir` order (pre-order, names sorted), links are archived as links and never followed,
//! files with several links become hard link entries after the first, sockets are left out and
//! `security.capability` goes along as a PAX record. A file that cannot be read is logged and
//! left out, as Moby does; only a failed write (the host went away) stops the archive.
//!
//! Directories are opened one component at a time with `O_NOFOLLOW` below the opened top
//! directory, so a container changing its files meanwhile cannot make the walk leave it, and a
//! deep tree holds only a few descriptors.

#![allow(unsafe_code)]

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsFd as _, AsRawFd as _, BorrowedFd, OwnedFd};

use hafen_guest_api::v1::ArchivePathStat;
use nix::errno::Errno;
use nix::fcntl::{OFlag, ResolveFlag};
use nix::sys::stat::{FileStat, Mode, SFlag, fstat};
use tracing::debug;

use super::Failure;
use super::fs::{self, Root, go_error, kind};
use super::paths;
use super::tar::{Header, Kind, Writer};

/// `security.capability`, the only extended attribute Moby archives.
const CAPABILITY: &[u8] = b"security.capability";

/// Moby's `containerFSView.Stat`: `lstat` of `path` (relative paths start at the root), named
/// after its last element; a symbolic link also reports its target resolved inside the root.
pub(super) fn stat(root: &Root, path: &[u8]) -> Result<ArchivePathStat, Failure> {
    let stat = root.lstat(path).map_err(|errno| match errno {
        Errno::ENOENT => Failure::not_found(go_error(errno)),
        errno => Failure::system(format!(
            "lstat {}: {}",
            paths::display(path),
            go_error(errno)
        )),
    })?;
    let link_target = if kind(&stat) == SFlag::S_IFLNK {
        let absolute = paths::join(b"/", path);
        let target = root
            .walk_symlinks(&absolute, true)
            .map_err(|error| Failure::system(error.to_string()))?;
        paths::display(&target)
    } else {
        String::new()
    };
    Ok(ArchivePathStat {
        name: paths::display(&paths::base(path)),
        size: stat.st_size,
        mode: stat.st_mode,
        mtime_seconds: stat.st_mtime,
        mtime_nanos: u32::try_from(stat.st_mtime_nsec).unwrap_or(0),
        link_target,
    })
}

/// Writes the tar of absolute `path` (whose [`stat`] is `stat`) to `out`. Fails only if the
/// start cannot be opened or `out` fails.
pub(super) fn archive(
    root: &Root,
    path: &[u8],
    stat: &ArchivePathStat,
    out: impl Write,
) -> Result<(), Failure> {
    let mut packer = Packer {
        writer: Writer::new(out),
        links: HashMap::new(),
    };
    let rebase = paths::base(path);
    let is_dir = SFlag::from_bits_truncate(stat.mode) & SFlag::S_IFMT == SFlag::S_IFDIR;
    if is_dir {
        let prefix = if rebase == b"/" { Vec::new() } else { rebase };
        // Only a trailing `/` or `/.` follows a final link; a plain path to a directory must
        // still be one.
        let follow = paths::has_trailing_separator(path) || paths::specifies_current_dir(path);
        let mut flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY;
        if !follow {
            flags |= OFlag::O_NOFOLLOW;
        }
        let top = root.open(path, flags).map_err(|errno| {
            Failure::system(format!(
                "open {}: {}",
                paths::display(path),
                go_error(errno)
            ))
        })?;
        packer.directory(&top, &prefix)?;
    } else {
        let (dir, name) = paths::split(path);
        let dir = if dir.is_empty() { &b"/"[..] } else { dir };
        let parent = root
            .open(dir, OFlag::O_PATH | OFlag::O_DIRECTORY)
            .map_err(|errno| {
                Failure::system(format!("open {}: {}", paths::display(dir), go_error(errno)))
            })?;
        packer.entry(parent.as_fd(), name, name.to_vec())?;
    }
    packer
        .writer
        .finish()
        .map(drop)
        .map_err(|error| Failure::system(format!("cannot send the archive: {error}")))
}

/// A directory on the walk.
struct Frame {
    /// Path from the top directory; empty for the top itself.
    relative: Vec<u8>,
    /// Device and inode, to recognize it when it is opened again.
    id: (u64, u64),
    names: Vec<Vec<u8>>,
    next: usize,
    /// Open while the walk is in this directory itself.
    fd: Option<OwnedFd>,
}

struct Packer<W> {
    writer: Writer<W>,
    /// First name of each file with several links, by device and inode.
    links: HashMap<(u64, u64), Vec<u8>>,
}

impl<W: Write> Packer<W> {
    /// The directory `top` and everything below it, named `prefix/…`.
    fn directory(&mut self, top: &OwnedFd, prefix: &[u8]) -> Result<(), Failure> {
        let stat = fstat(top).map_err(|errno| Failure::system(go_error(errno)))?;
        self.write(
            &header(prefix_name(prefix, b""), &stat, None),
            &mut io::empty(),
        )?;
        let names = fs::read_names(top.as_fd()).unwrap_or_else(|errno| {
            debug!(error = %errno, "cannot read the archived directory");
            Vec::new()
        });
        let mut frames = vec![Frame {
            relative: Vec::new(),
            id: id(&stat),
            names,
            next: 0,
            fd: None,
        }];
        while let Some(frame) = frames.last_mut() {
            let Some(name) = frame.names.get(frame.next).cloned() else {
                frames.pop();
                continue;
            };
            frame.next += 1;
            if frame.fd.is_none() {
                match reopen(top.as_fd(), &frame.relative, frame.id) {
                    Ok(fd) => frame.fd = Some(fd),
                    Err(errno) => {
                        debug!(error = %errno, "a directory changed while it was archived");
                        frame.next = frame.names.len();
                        continue;
                    }
                }
            }
            let dir = frame.fd.as_ref().map_or(top.as_fd(), |fd| fd.as_fd());
            let mut relative = frame.relative.clone();
            if !relative.is_empty() {
                relative.push(b'/');
            }
            relative.extend_from_slice(&name);
            let archive_name = prefix_name(prefix, &relative);
            let Some(child) = self.entry_in(dir, &name, archive_name)? else {
                continue;
            };
            // Descend: the parent is opened again when the walk comes back to it.
            frame.fd = None;
            let (child_fd, child_stat) = child;
            let names = fs::read_names(child_fd.as_fd()).unwrap_or_else(|errno| {
                debug!(error = %errno, "cannot read an archived directory");
                Vec::new()
            });
            frames.push(Frame {
                relative,
                id: id(&child_stat),
                names,
                next: 0,
                fd: Some(child_fd),
            });
        }
        Ok(())
    }

    /// A single entry (the requested path is no directory).
    fn entry(
        &mut self,
        parent: BorrowedFd<'_>,
        name: &[u8],
        archive_name: Vec<u8>,
    ) -> Result<(), Failure> {
        // A directory here appeared after the `stat`; it is archived as an entry only.
        self.entry_in(parent, name, archive_name).map(drop)
    }

    /// Archives `name` in `dir`; for a directory, returns it opened so the walk can descend.
    fn entry_in(
        &mut self,
        dir: BorrowedFd<'_>,
        name: &[u8],
        archive_name: Vec<u8>,
    ) -> Result<Option<(OwnedFd, FileStat)>, Failure> {
        let stat = match fs::lstat_at(dir, name) {
            Ok(stat) => stat,
            Err(errno) => {
                debug!(error = %errno, name = %paths::display(&archive_name), "cannot stat a file to archive");
                return Ok(None);
            }
        };
        let file_kind = kind(&stat);
        if file_kind == SFlag::S_IFSOCK {
            debug!(name = %paths::display(&archive_name), "sockets are not archived");
            return Ok(None);
        }
        if file_kind != SFlag::S_IFDIR && stat.st_nlink > 1 {
            if let Some(first) = self.links.get(&id(&stat)) {
                let mut header = header(archive_name, &stat, None);
                header.kind = Kind::HardLink;
                header.link_name = first.clone();
                header.size = 0;
                return self.write(&header, &mut io::empty()).map(|()| None);
            }
            self.links.insert(id(&stat), archive_name.clone());
        }
        match file_kind {
            SFlag::S_IFDIR => {
                let fd = match fs::open_at(
                    dir,
                    name,
                    OFlag::O_RDONLY | OFlag::O_DIRECTORY,
                    Mode::empty(),
                ) {
                    Ok(fd) => fd,
                    Err(errno) => {
                        debug!(error = %errno, name = %paths::display(&archive_name), "cannot open a directory to archive");
                        return Ok(None);
                    }
                };
                let opened = fstat(&fd).map_err(|errno| Failure::system(go_error(errno)))?;
                if id(&opened) != id(&stat) {
                    return Ok(None);
                }
                self.write(&header(archive_name, &stat, None), &mut io::empty())?;
                Ok(Some((fd, opened)))
            }
            SFlag::S_IFREG => {
                let fd = match fs::open_at(
                    dir,
                    name,
                    OFlag::O_RDONLY | OFlag::O_NONBLOCK | OFlag::O_NOCTTY,
                    Mode::empty(),
                ) {
                    Ok(fd) => fd,
                    Err(errno) => {
                        debug!(error = %errno, name = %paths::display(&archive_name), "cannot open a file to archive");
                        return Ok(None);
                    }
                };
                let opened = fstat(&fd).map_err(|errno| Failure::system(go_error(errno)))?;
                if id(&opened) != id(&stat) || kind(&opened) != SFlag::S_IFREG {
                    return Ok(None);
                }
                let capability = capability(fd.as_fd());
                let mut header = header(archive_name, &opened, capability);
                header.size = u64::try_from(opened.st_size).unwrap_or(0);
                self.write(&header, &mut File::from(fd))?;
                Ok(None)
            }
            SFlag::S_IFLNK => {
                let target = match fs::read_link_at(dir, name) {
                    Ok(target) => target,
                    Err(errno) => {
                        debug!(error = %errno, name = %paths::display(&archive_name), "cannot read a link to archive");
                        return Ok(None);
                    }
                };
                let mut header = header(archive_name, &stat, None);
                header.link_name = target;
                self.write(&header, &mut io::empty()).map(|()| None)
            }
            _ => self
                .write(&header(archive_name, &stat, None), &mut io::empty())
                .map(|()| None),
        }
    }

    fn write(&mut self, header: &Header, data: &mut dyn io::Read) -> Result<(), Failure> {
        let copied = self
            .writer
            .append(header, data)
            .map_err(|error| Failure::system(format!("cannot send the archive: {error}")))?;
        if copied < header.size {
            debug!(
                name = %paths::display(&header.name),
                "a file shrank while it was archived; padded with zeros"
            );
        }
        Ok(())
    }
}

/// Opens directory `relative` below `top` again, if it is still the same one.
fn reopen(top: BorrowedFd<'_>, relative: &[u8], expected: (u64, u64)) -> Result<OwnedFd, Errno> {
    let fd = fs::open_beneath(
        top,
        relative,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW,
        ResolveFlag::RESOLVE_BENEATH
            | ResolveFlag::RESOLVE_NO_SYMLINKS
            | ResolveFlag::RESOLVE_NO_MAGICLINKS,
    )?;
    if id(&fstat(&fd)?) == expected {
        Ok(fd)
    } else {
        Err(Errno::ESTALE)
    }
}

#[allow(
    clippy::useless_conversion,
    reason = "dev_t and ino_t differ between targets"
)]
fn id(stat: &FileStat) -> (u64, u64) {
    (u64::from(stat.st_dev), u64::from(stat.st_ino))
}

/// `prefix/relative` (Moby's rebase of `./relative`); a directory's name gets its trailing `/`
/// when the header is made.
fn prefix_name(prefix: &[u8], relative: &[u8]) -> Vec<u8> {
    let mut name = prefix.to_vec();
    if !relative.is_empty() {
        name.push(b'/');
        name.extend_from_slice(relative);
    }
    name
}

/// Go's `FileInfoHeader` for `stat` (no user or group names, the time in whole seconds).
fn header(mut name: Vec<u8>, stat: &FileStat, capability: Option<Vec<u8>>) -> Header {
    let kind = match kind(stat) {
        SFlag::S_IFDIR => Kind::Directory,
        SFlag::S_IFLNK => Kind::Symlink,
        SFlag::S_IFCHR => Kind::Char,
        SFlag::S_IFBLK => Kind::Block,
        SFlag::S_IFIFO => Kind::Fifo,
        _ => Kind::Regular,
    };
    if kind == Kind::Directory && !name.ends_with(b"/") {
        name.push(b'/');
    }
    let mut header = Header::new(name, kind);
    header.mode = stat.st_mode & 0o7777;
    header.uid = u64::from(stat.st_uid);
    header.gid = u64::from(stat.st_gid);
    header.mtime = (stat.st_mtime, 0);
    if matches!(kind, Kind::Char | Kind::Block) {
        #[allow(clippy::useless_conversion, reason = "dev_t differs between targets")]
        let rdev = u64::from(stat.st_rdev);
        header.dev_major = u32::try_from(nix::sys::stat::major(rdev)).unwrap_or(0);
        header.dev_minor = u32::try_from(nix::sys::stat::minor(rdev)).unwrap_or(0);
    }
    if let Some(value) = capability {
        header.xattrs.insert(CAPABILITY.to_vec(), value);
    }
    header
}

/// The file's `security.capability`, as Moby archives it: a version 3 capability (with a root
/// user ID) becomes version 2.
fn capability(fd: BorrowedFd<'_>) -> Option<Vec<u8>> {
    let mut value = vec![0u8; 64];
    // SAFETY: `fd` is an open descriptor, the name is NUL-terminated and `value` is a writable
    // buffer of the given length.
    let len = unsafe {
        nix::libc::fgetxattr(
            fd.as_raw_fd(),
            c"security.capability".as_ptr(),
            value.as_mut_ptr().cast(),
            value.len(),
        )
    };
    let len = usize::try_from(len).ok()?;
    value.truncate(len);
    // vfs_cap_data revision 3 (`0x03000000` little-endian in its first word) → revision 2.
    if value.len() > 3 && value[3] == 3 {
        value[3] = 2;
        value.truncate(20);
    }
    Some(value)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Read as _;
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};

    use nix::fcntl::open;

    use super::super::tar::Reader;
    use super::*;

    struct Scratch(std::path::PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("hafen-archive-pack-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("scratch");
            Self(dir)
        }

        fn path(&self, relative: &str) -> std::path::PathBuf {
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
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// The image of Moby's `TestCopyFromContainer`.
    fn image() -> Scratch {
        let scratch =
            Scratch::new(&format!("{:?}", std::thread::current().id()).replace(['(', ')'], ""));
        fs::write(scratch.path("foo"), "hello").expect("foo");
        fs::create_dir_all(scratch.path("bar/quux")).expect("quux");
        fs::write(scratch.path("bar/quux/baz"), "world").expect("baz");
        symlink("notexist", scratch.path("bar/notarget")).expect("notarget");
        symlink("quux/baz", scratch.path("bar/filesymlink")).expect("filesymlink");
        symlink("quux", scratch.path("bar/dirsymlink")).expect("dirsymlink");
        symlink("/", scratch.path("bar/root")).expect("root");
        scratch
    }

    fn get(root: &Root, path: &str) -> Result<Vec<(String, Vec<u8>)>, Failure> {
        let absolute = paths::absolute(path.as_bytes());
        let stat = stat(root, &absolute)?;
        let mut out = Vec::new();
        archive(root, &absolute, &stat, &mut out)?;
        let mut reader = Reader::new(out.as_slice());
        let mut entries = Vec::new();
        while let Some(header) = reader.next_header().expect("valid tar") {
            let mut data = Vec::new();
            reader.data().read_to_end(&mut data).expect("data");
            entries.push((String::from_utf8(header.name).expect("utf-8"), data));
        }
        Ok(entries)
    }

    fn names(entries: &[(String, Vec<u8>)]) -> Vec<&str> {
        entries.iter().map(|(name, _)| name.as_str()).collect()
    }

    fn content<'a>(entries: &'a [(String, Vec<u8>)], name: &str) -> &'a [u8] {
        &entries
            .iter()
            .find(|(n, _)| n == name)
            .unwrap_or_else(|| panic!("{name} missing"))
            .1
    }

    /// The expectations of Moby's `TestCopyFromContainer`.
    #[test]
    fn names_match_moby() {
        let scratch = image();
        let root = scratch.root();
        for (source, expected) in [
            (
                "/",
                vec![
                    ("/", ""),
                    ("/foo", "hello"),
                    ("/bar/quux/baz", "world"),
                    ("/bar/filesymlink", ""),
                    ("/bar/dirsymlink", ""),
                    ("/bar/notarget", ""),
                ],
            ),
            (
                ".",
                vec![("./", ""), ("./foo", "hello"), ("./bar/quux/baz", "world")],
            ),
            ("/.", vec![("./", ""), ("./foo", "hello")]),
            ("./", vec![("./", ""), ("./foo", "hello")]),
            ("/./", vec![("./", ""), ("./bar/notarget", "")]),
            ("/bar/root", vec![("root", "")]),
            (
                "/bar/root/",
                vec![
                    ("root/", ""),
                    ("root/foo", "hello"),
                    ("root/bar/quux/baz", "world"),
                ],
            ),
            ("/bar/root/.", vec![("./", ""), ("./foo", "hello")]),
            ("bar/quux", vec![("quux/", ""), ("quux/baz", "world")]),
            ("bar/quux/", vec![("quux/", ""), ("quux/baz", "world")]),
            ("bar/quux/.", vec![("./", ""), ("./baz", "world")]),
            ("bar/quux/baz", vec![("baz", "world")]),
            ("bar/filesymlink", vec![("filesymlink", "")]),
            ("bar/dirsymlink", vec![("dirsymlink", "")]),
            (
                "bar/dirsymlink/",
                vec![("dirsymlink/", ""), ("dirsymlink/baz", "world")],
            ),
            ("bar/dirsymlink/.", vec![("./", ""), ("./baz", "world")]),
            ("bar/notarget", vec![("notarget", "")]),
        ] {
            let entries = get(&root, source).unwrap_or_else(|error| panic!("{source}: {error}"));
            for (name, data) in expected {
                assert_eq!(content(&entries, name), data.as_bytes(), "{source}: {name}");
            }
        }
    }

    #[test]
    fn walks_in_go_order_and_keeps_links() {
        let scratch = image();
        let root = scratch.root();
        let entries = get(&root, "/bar").expect("get");
        assert_eq!(
            names(&entries),
            [
                "bar/",
                "bar/dirsymlink",
                "bar/filesymlink",
                "bar/notarget",
                "bar/quux/",
                "bar/quux/baz",
                "bar/root",
            ]
        );
    }

    #[test]
    fn headers_carry_metadata_and_hard_links() {
        let scratch = Scratch::new("metadata");
        fs::create_dir(scratch.path("d")).expect("d");
        fs::write(scratch.path("d/a"), "shared").expect("a");
        fs::hard_link(scratch.path("d/a"), scratch.path("d/b")).expect("b");
        fs::set_permissions(scratch.path("d/a"), fs::Permissions::from_mode(0o4750)).expect("mode");
        nix::unistd::mkfifo(&scratch.path("d/pipe"), Mode::from_bits_truncate(0o600))
            .expect("fifo");
        let _socket =
            std::os::unix::net::UnixListener::bind(scratch.path("d/sock")).expect("socket");
        let root = scratch.root();
        let absolute = b"/d".to_vec();
        let stat = stat(&root, &absolute).expect("stat");
        let mut out = Vec::new();
        archive(&root, &absolute, &stat, &mut out).expect("archive");
        let mut reader = Reader::new(out.as_slice());
        let mut headers = Vec::new();
        while let Some(header) = reader.next_header().expect("tar") {
            headers.push(header);
        }
        let by_name = |name: &str| {
            headers
                .iter()
                .find(|h| h.name == name.as_bytes())
                .unwrap_or_else(|| panic!("{name}"))
        };
        let a = by_name("d/a");
        assert_eq!(a.kind, Kind::Regular);
        assert_eq!(a.mode, 0o4750);
        assert_eq!(a.size, 6);
        assert_eq!(
            a.uid,
            u64::from(fs::metadata(scratch.path("d/a")).expect("meta").uid())
        );
        let b = by_name("d/b");
        assert_eq!(b.kind, Kind::HardLink);
        assert_eq!(b.link_name, b"d/a");
        assert_eq!(by_name("d/pipe").kind, Kind::Fifo);
        assert!(headers.iter().all(|h| h.name != b"d/sock"));
    }

    #[test]
    fn stat_reports_moby_s_path_stat() {
        let scratch = image();
        let root = scratch.root();
        let file = stat(&root, b"/foo").expect("file");
        assert_eq!(file.name, "foo");
        assert_eq!(file.size, 5);
        assert_eq!(file.link_target, "");
        let link = stat(&root, b"bar/dirsymlink").expect("link");
        assert_eq!(link.name, "dirsymlink");
        assert_eq!(link.link_target, "/bar/quux");
        let dangling = stat(&root, b"/bar/notarget").expect("dangling");
        assert_eq!(dangling.link_target, "/bar/notexist");
        let escape = stat(&root, b"/bar/root").expect("root link");
        assert_eq!(escape.link_target, "/");
        assert_eq!(
            stat(&root, b"/dne").expect_err("missing").kind,
            hafen_guest_api::v1::ArchiveErrorKind::NotFound
        );
        let not_dir = stat(&root, b"/foo/").expect_err("not a directory");
        assert_eq!(not_dir.kind, hafen_guest_api::v1::ArchiveErrorKind::System);
        assert!(
            not_dir.message.contains("not a directory"),
            "{}",
            not_dir.message
        );
    }

    #[test]
    fn links_never_lead_out_of_the_root() {
        let scratch = image();
        let outside = Scratch::new("outside");
        fs::write(outside.path("secret"), "s3cret").expect("secret");
        symlink(outside.path("secret"), scratch.path("bar/escape")).expect("escape");
        symlink("../../../../..", scratch.path("bar/up")).expect("up");
        let root = scratch.root();
        // The link itself is archived, not what it points to on the guest.
        let entries = get(&root, "/bar/escape").expect("link");
        assert_eq!(names(&entries), ["escape"]);
        // Followed with a trailing slash, `..` stops at the root.
        let up = get(&root, "/bar/up/").expect("up");
        assert!(names(&up).contains(&"up/foo"));
        // Through the absolute link the target is looked up inside the root, where it is missing.
        let absolute = paths::absolute(format!("{}/", outside.path("secret").display()).as_bytes());
        assert!(stat(&root, &absolute).is_err());
    }
}

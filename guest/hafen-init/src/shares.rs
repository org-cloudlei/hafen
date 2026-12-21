//! Shares (virtiofs, or the experimental FUSE transport): which ones are mounted, and the guest half of the `FSEvents` → inotify bridge.
//!
//! The host shares directories with the VM as virtiofs devices (`hafen_vmm::SharedDirectory`)
//! and asks PID 1 to mount them (`MountShares`). Mounting is a system call behind [`Mounter`];
//! everything else here is plain logic over `std::fs`, so it is tested on the host.
//!
//! ## Why the guest touches files (`NotifyFileChanges`)
//!
//! A change made on the Mac does not pass through the guest kernel's VFS, so inotify watchers in
//! the guest (webpack, vite, nodemon, `air`, ...) see nothing. The FUSE protocol has no
//! notification that raises inotify events either, and the file server is Apple's, not ours.
//! So `hafend` watches the shared directories with `FSEvents` and sends the changed paths, and the
//! guest makes a change of its own that the guest kernel does see: it sets the mode of each path
//! to the mode it already has (`chmod`). That
//!
//! - raises `IN_ATTRIB` for watches on the path and on its directory (inotify reports the
//!   child's name), which every common watcher treats as "changed, look again";
//! - changes nothing on the host except the ctime (the mode is the same), unlike touching the
//!   mtime, which would race with the host's own writes and confuse `make`-style tools;
//! - refreshes the guest's cached attributes of the path (FUSE returns fresh attributes on
//!   `SETATTR`), so the watcher's next `stat` sees the new size and mtime.
//!
//! A path that no longer exists (deleted or renamed away) is replaced by its closest existing
//! parent inside the share, so directory watchers rescan. Paths outside a mounted share,
//! symlinks (Linux cannot change a symlink's mode) and read-only shares are skipped. The same
//! approach (with `utime` instead of `chmod`) is used by `notify-forwarder` and
//! `fsevents_to_vm`; `docs/` lists what watchers see.
//!
//! The ctime change makes `FSEvents` report the path again on the host; `hafend` drops that echo
//! because the path's mtime, size and type did not change (`hafen_fs::Debouncer`).

use std::collections::HashSet;
use std::fs::{self, Permissions};
use std::io::{self, ErrorKind};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Component, Path, PathBuf};

use hafen_guest_api::v1;

/// Most paths in one `NotifyFileChanges` request. The host coalesces larger batches into their
/// directories before sending.
pub const MAX_NOTIFY_PATHS: usize = 4096;

/// Longest virtiofs tag in bytes (as in `hafen_vmm::MAX_SHARE_TAG_LEN`).
pub const MAX_TAG_LEN: usize = 35;

/// Largest read-ahead window a share may ask for, in KiB. The Mac measurements of #79 peaked at
/// 512–1024 KiB and fell below the kernel's default from 8192 KiB on (`bench/fs.md`); the bound
/// keeps a mistyped value from pinning megabytes of a small VM's memory per sequential reader.
pub const MAX_READ_AHEAD_KB: u32 = 16_384;

/// Mount points that belong to PID 1 itself. Shares cannot be mounted on or below them.
const RESERVED: &[&str] = &["/proc", "/sys", "/dev", "/run"];

/// How a share reaches the guest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// A virtiofs device (Virtualization.framework's file server).
    Virtiofs,
    /// Experimental: FUSE through `/dev/fuse`, relayed to `hafend` over vsock ([`crate::fuse`]).
    HafenFuse,
}

/// One share, validated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Share {
    /// The device's tag (virtiofs) or the name the host connects with (FUSE).
    pub tag: String,
    /// Absolute, normalized mount point.
    pub mount_point: PathBuf,
    /// Mounted read-only.
    pub read_only: bool,
    /// virtiofs or the experimental FUSE transport.
    pub transport: Transport,
    /// Read-ahead window in KiB, set after the mount (FUSE: after the host connected); `None`
    /// keeps the kernel's default.
    pub read_ahead_kb: Option<u32>,
    /// Experimental: tag of the read-only virtiofs device of the same directory that the
    /// FUSE relay reads verified bulk data from (`hafen_fuse::backing`). FUSE shares only.
    pub backing_tag: Option<String>,
}

/// Whether `tag` is a valid virtiofs tag (1 to [`MAX_TAG_LEN`] bytes, no whitespace or control
/// characters).
fn valid_tag(tag: &str) -> bool {
    !tag.is_empty()
        && tag.len() <= MAX_TAG_LEN
        && !tag.chars().any(|c| c.is_control() || c.is_whitespace())
}

impl Share {
    /// Validates a share from the wire.
    ///
    /// # Errors
    ///
    /// A description of what is wrong with the tag or the mount point.
    pub fn from_wire(share: &v1::Share) -> Result<Self, String> {
        let tag = &share.tag;
        if !valid_tag(tag) {
            return Err(format!(
                "invalid share tag {tag:?}: needs 1 to {MAX_TAG_LEN} bytes without whitespace"
            ));
        }
        let mount_point = normalized_absolute(&share.mount_point).ok_or_else(|| {
            format!(
                "mount point {:?} is not a clean absolute path",
                share.mount_point
            )
        })?;
        if mount_point == Path::new("/") || RESERVED.iter().any(|r| mount_point.starts_with(r)) {
            return Err(format!(
                "mount point {} is reserved for the guest system",
                mount_point.display()
            ));
        }
        let transport = match v1::ShareTransport::try_from(share.transport) {
            Ok(v1::ShareTransport::Virtiofs) => Transport::Virtiofs,
            Ok(v1::ShareTransport::HafenFuse) => Transport::HafenFuse,
            Err(_) => return Err(format!("unknown share transport {}", share.transport)),
        };
        let read_ahead_kb = match share.read_ahead_kb {
            0 => None,
            // The experimental transport's `INIT` completes only after `MountShares` (the host
            // connects later), so the window is set once it did (`crate::fuse`).
            kb if !kb.is_multiple_of(4) || kb > MAX_READ_AHEAD_KB => {
                return Err(format!(
                    "invalid read-ahead window {kb} KiB: needs a multiple of 4 up to \
                     {MAX_READ_AHEAD_KB}"
                ));
            }
            kb => Some(kb),
        };
        let backing_tag = match share.backing_tag.as_str() {
            "" => None,
            _ if transport != Transport::HafenFuse => {
                return Err("a backing device is only supported for FUSE shares".into());
            }
            backing if !valid_tag(backing) || backing == tag => {
                return Err(format!("invalid backing tag {backing:?}"));
            }
            backing => Some(backing.to_owned()),
        };
        Ok(Self {
            tag: tag.clone(),
            mount_point,
            read_only: share.read_only,
            transport,
            read_ahead_kb,
            backing_tag,
        })
    }
}

/// `path` as a `PathBuf` if it is absolute and has no `.`, `..` or empty components; a trailing
/// slash is allowed.
fn normalized_absolute(path: &str) -> Option<PathBuf> {
    let parsed = Path::new(path);
    if !parsed.is_absolute() || path.contains("//") {
        return None;
    }
    let clean = parsed
        .components()
        .all(|c| matches!(c, Component::RootDir | Component::Normal(_)));
    // `components()` silently drops `.` in the middle of a path, so check the text, too.
    let dotted = path.split('/').any(|part| part == "." || part == "..");
    (clean && !dotted).then(|| parsed.components().collect())
}

/// Image directories that only exist as mount points for shares (`guest/rootfs/scripts/build.sh`)
/// and may get a tmpfs. Never a system directory: a tmpfs on `/var` would hide the data disk.
const TMPFS_BASES: &[&str] = &["/Users"];

/// Where a tmpfs makes a missing mount point creatable on the read-only root: `/Users` if the
/// mount point lies below it and `/Users` is the closest existing ancestor (still the bare image
/// directory). `exists` answers whether a path exists in the guest. `None` for anything else, so
/// the mount fails as before.
///
/// Example: sharing `/Users/me/app` without `/Users` mounts a tmpfs on `/Users` first, so the
/// path below it can be created; the default share (`/Users` itself) never needs one.
#[must_use]
pub fn tmpfs_base(mount_point: &Path, exists: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    let ancestor = mount_point.ancestors().skip(1).find(|a| exists(a))?;
    TMPFS_BASES
        .iter()
        .any(|base| ancestor == Path::new(base))
        .then(|| ancestor.to_path_buf())
}

/// The `read_ahead_kb` file of the backing device info of the file system with device number
/// `dev`, the major and minor number of `st_dev` of the mount point: FUSE and virtiofs name their BDI `<major>:<minor>` of
/// their anonymous device, so it is per mount and disappears with it.
#[must_use]
pub fn read_ahead_path(sys: &Path, (major, minor): (u64, u64)) -> PathBuf {
    sys.join(format!("class/bdi/{major}:{minor}/read_ahead_kb"))
}

/// Raises the read-ahead window of the file system with device number `dev` (major, minor) to
/// `kb` KiB and
/// returns the window in effect afterwards. A window that is already at least `kb` (set by an
/// administrator or a newer kernel default) is kept. `sys` is `/sys` in the guest.
///
/// Call it only after the file system answered a request: the kernel lowers the window to the
/// server's `max_readahead` when the FUSE `INIT` reply arrives, which virtiofs processes in the
/// background after `mount(2)` returned (`fs/fuse/inode.c`, `process_init_reply`).
///
/// # Errors
///
/// Reading or writing the sysfs file failed, or the kernel kept a smaller value.
pub fn set_read_ahead(sys: &Path, dev: (u64, u64), kb: u32) -> io::Result<u32> {
    let path = read_ahead_path(sys, dev);
    let read = |path: &Path| -> io::Result<u32> {
        let text = fs::read_to_string(path)?;
        text.trim().parse().map_err(|_| {
            io::Error::new(
                ErrorKind::InvalidData,
                format!("{}: not a number: {text:?}", path.display()),
            )
        })
    };
    let current = read(&path)?;
    if current >= kb {
        return Ok(current);
    }
    fs::write(&path, format!("{kb}\n"))?;
    let now = read(&path)?;
    if now >= kb {
        Ok(now)
    } else {
        Err(io::Error::other(format!(
            "{} is {now} after writing {kb}",
            path.display()
        )))
    }
}

/// Mounts virtiofs devices. The real one is a `mount(2)` call (`pid1`); tests use a fake.
pub trait Mounter {
    /// Mounts `share.tag` on `share.mount_point`, creating the mount point if it is missing.
    ///
    /// # Errors
    ///
    /// Whatever the kernel or the file system reported.
    fn mount(&mut self, share: &Share) -> io::Result<()>;
}

/// Why `MountShares` failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ShareError {
    /// The request is malformed.
    #[error("{0}")]
    Invalid(String),
    /// The mount point is taken by another share.
    #[error("{0}")]
    Conflict(String),
    /// The kernel refused the mount.
    #[error("{0}")]
    Mount(String),
}

/// What `NotifyFileChanges` did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Notified {
    /// Paths (or parents) that raised an event.
    pub notified: u32,
    /// Paths that were skipped.
    pub skipped: u32,
}

/// The mounted shares of this guest.
#[derive(Debug)]
pub struct Shares<M> {
    mounter: M,
    mounted: Vec<Share>,
}

impl<M: Mounter> Shares<M> {
    /// No shares mounted yet.
    pub fn new(mounter: M) -> Self {
        Self {
            mounter,
            mounted: Vec::new(),
        }
    }

    /// The mounted shares, in mount order.
    #[must_use]
    pub fn mounted(&self) -> &[Share] {
        &self.mounted
    }

    /// Mounts `shares`, those closer to `/` first (so `/Users` never hides a share below it). A
    /// share already mounted the same way is skipped; one whose mount point is taken by another
    /// share is a conflict. Shares before a failing one stay mounted.
    ///
    /// # Errors
    ///
    /// [`ShareError`] for the first share that cannot be mounted.
    pub fn mount(&mut self, shares: &[v1::Share]) -> Result<(), ShareError> {
        if shares.is_empty() {
            return Err(ShareError::Invalid("no shares to mount".into()));
        }
        let mut shares = shares
            .iter()
            .map(Share::from_wire)
            .collect::<Result<Vec<_>, _>>()
            .map_err(ShareError::Invalid)?;
        shares.sort_by_key(|s| s.mount_point.components().count());
        for share in shares {
            if let Some(existing) = self
                .mounted
                .iter()
                .find(|m| m.mount_point == share.mount_point)
            {
                if *existing == share {
                    continue;
                }
                return Err(ShareError::Conflict(format!(
                    "{} is already the mount point of share {:?}",
                    share.mount_point.display(),
                    existing.tag
                )));
            }
            self.mounter.mount(&share).map_err(|error| {
                ShareError::Mount(format!(
                    "cannot mount share {:?} on {}: {error}",
                    share.tag,
                    share.mount_point.display()
                ))
            })?;
            self.mounted.push(share);
        }
        Ok(())
    }

    /// The share `path` lies in: the one with the longest mount point that contains it.
    fn share_of(&self, path: &Path) -> Option<&Share> {
        self.mounted
            .iter()
            .filter(|s| path.starts_with(&s.mount_point))
            .max_by_key(|s| s.mount_point.as_os_str().len())
    }

    /// Raises an inotify event for every path (see the module docs).
    ///
    /// # Errors
    ///
    /// [`ShareError::Invalid`] if there are more than [`MAX_NOTIFY_PATHS`] paths.
    pub fn notify(&self, paths: &[String]) -> Result<Notified, ShareError> {
        self.notify_with(paths, touch)
    }

    /// [`notify`](Self::notify) with the touch operation passed in (for tests).
    fn notify_with(
        &self,
        paths: &[String],
        mut touch: impl FnMut(&Path) -> io::Result<Touched>,
    ) -> Result<Notified, ShareError> {
        if paths.len() > MAX_NOTIFY_PATHS {
            return Err(ShareError::Invalid(format!(
                "{} paths in one request, at most {MAX_NOTIFY_PATHS}",
                paths.len()
            )));
        }
        let mut result = Notified::default();
        let mut seen = HashSet::new();
        for path in paths {
            let outcome = normalized_absolute(path).and_then(|path| {
                let share = self.share_of(&path).filter(|s| !s.read_only)?;
                notify_one(&path, &share.mount_point, &mut seen, &mut touch)
            });
            match outcome {
                Some(()) => result.notified += 1,
                None => result.skipped += 1,
            }
        }
        Ok(result)
    }
}

/// Touches `path`, or its closest existing parent below `root` (inclusive) if it is gone.
/// `None` if nothing was touched (already seen in this request, a symlink, or an error).
fn notify_one(
    path: &Path,
    root: &Path,
    seen: &mut HashSet<PathBuf>,
    touch: &mut impl FnMut(&Path) -> io::Result<Touched>,
) -> Option<()> {
    let mut current = path;
    loop {
        if !seen.insert(current.to_owned()) {
            return None;
        }
        match touch(current) {
            Ok(Touched::Done) => return Some(()),
            Err(error)
                if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
                    && current != root =>
            {
                current = current.parent()?;
            }
            // A symlink, or an error such as a permission the host denied.
            Ok(Touched::Symlink) | Err(_) => return None,
        }
    }
}

/// What [`touch`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Touched {
    /// The mode was set; inotify watchers saw `IN_ATTRIB`.
    Done,
    /// `path` is a symlink, whose mode Linux cannot set.
    Symlink,
}

/// Sets the mode of `path` to its current value, which raises `IN_ATTRIB` without changing it.
///
/// # Errors
///
/// `NotFound` if `path` does not exist; whatever `lstat` or `chmod` reported otherwise.
pub fn touch(path: &Path) -> io::Result<Touched> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() {
        return Ok(Touched::Symlink);
    }
    let mode = metadata.permissions().mode() & 0o7777;
    fs::set_permissions(path, Permissions::from_mode(mode))?;
    Ok(Touched::Done)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::os::unix::fs::symlink;

    use super::*;

    #[derive(Debug, Default)]
    struct FakeMounter {
        mounted: Vec<String>,
        fail: Option<&'static str>,
    }

    impl Mounter for FakeMounter {
        fn mount(&mut self, share: &Share) -> io::Result<()> {
            if self.fail == Some(share.tag.as_str()) {
                return Err(io::Error::other("no such device"));
            }
            self.mounted.push(share.tag.clone());
            Ok(())
        }
    }

    fn wire(tag: &str, mount_point: &str) -> v1::Share {
        v1::Share {
            tag: tag.to_owned(),
            mount_point: mount_point.to_owned(),
            read_only: false,
            transport: 0,
            read_ahead_kb: 0,
            backing_tag: String::new(),
        }
    }

    fn mounted(shares: &[v1::Share]) -> Shares<FakeMounter> {
        let mut table = Shares::new(FakeMounter::default());
        table.mount(shares).expect("mount");
        table
    }

    #[test]
    fn mounts_shallow_shares_first() {
        let table = mounted(&[
            wire("deep", "/Users/me/app"),
            wire("users", "/Users"),
            wire("other", "/Users/me/lib/x"),
        ]);
        assert_eq!(table.mounter.mounted, ["users", "deep", "other"]);
    }

    #[test]
    fn read_ahead_is_bounded() {
        let with = |kb, transport: v1::ShareTransport| {
            Share::from_wire(&v1::Share {
                read_ahead_kb: kb,
                transport: transport.into(),
                ..wire("t", "/Users")
            })
            .map(|s| s.read_ahead_kb)
        };
        let virtiofs = v1::ShareTransport::Virtiofs;
        assert_eq!(with(0, virtiofs), Ok(None), "the kernel's default");
        for kb in [4, 512, 1024, MAX_READ_AHEAD_KB] {
            assert_eq!(with(kb, virtiofs), Ok(Some(kb)));
        }
        for kb in [1, 130, MAX_READ_AHEAD_KB + 4, u32::MAX] {
            assert!(with(kb, virtiofs).is_err(), "{kb}");
        }
        let fuse = v1::ShareTransport::HafenFuse;
        assert_eq!(
            with(16_384, fuse),
            Ok(Some(16_384)),
            "set once the host connected"
        );
        assert!(with(130, fuse).is_err());
        assert_eq!(with(0, fuse), Ok(None));
    }

    #[test]
    fn backing_tags_are_only_for_fuse_shares() {
        let with = |backing: &str, transport: v1::ShareTransport| {
            Share::from_wire(&v1::Share {
                backing_tag: backing.to_owned(),
                transport: transport.into(),
                ..wire("t", "/Users")
            })
            .map(|s| s.backing_tag)
        };
        let fuse = v1::ShareTransport::HafenFuse;
        assert_eq!(with("", fuse), Ok(None));
        assert_eq!(with("tb", fuse), Ok(Some("tb".into())));
        assert!(with("tb", v1::ShareTransport::Virtiofs).is_err());
        for bad in ["t", "a b", &"b".repeat(MAX_TAG_LEN + 1)] {
            assert!(with(bad, fuse).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn read_ahead_path_names_the_mounts_own_bdi() {
        let sys = Path::new("/sys");
        // Anonymous devices of FUSE and virtiofs mounts: major 0.
        assert_eq!(
            read_ahead_path(sys, (0, 27)),
            Path::new("/sys/class/bdi/0:27/read_ahead_kb")
        );
        assert_eq!(
            read_ahead_path(sys, (0, 300)),
            Path::new("/sys/class/bdi/0:300/read_ahead_kb")
        );
        assert_eq!(
            read_ahead_path(sys, (8, 1)),
            Path::new("/sys/class/bdi/8:1/read_ahead_kb")
        );
        assert_eq!(
            read_ahead_path(sys, (300, 1 << 20)),
            Path::new("/sys/class/bdi/300:1048576/read_ahead_kb"),
            "large minor numbers"
        );
    }

    #[test]
    fn set_read_ahead_raises_verifies_and_never_lowers() {
        let root = std::env::temp_dir().join(format!("hafen-init-bdi-{}", std::process::id()));
        let sys = Sys(root);
        let file = read_ahead_path(sys.path(), (0, 27));
        fs::create_dir_all(file.parent().expect("parent")).expect("bdi dir");
        fs::write(&file, "128\n").expect("default");
        assert_eq!(set_read_ahead(sys.path(), (0, 27), 512).expect("set"), 512);
        assert_eq!(fs::read_to_string(&file).expect("read"), "512\n");
        // Never lowered: a larger window set by someone else stays.
        fs::write(&file, "2048\n").expect("admin");
        assert_eq!(
            set_read_ahead(sys.path(), (0, 27), 512).expect("kept"),
            2048
        );
        assert_eq!(fs::read_to_string(&file).expect("read"), "2048\n");
        // A kernel that keeps a smaller value is an error, not a silent no-op. (A regular file
        // stands in for sysfs here, so write garbage the parser must reject.)
        fs::write(&file, "x\n").expect("garbage");
        assert!(set_read_ahead(sys.path(), (0, 27), 512).is_err());
        // Another mount's BDI: not there, nothing is created.
        assert!(set_read_ahead(sys.path(), (0, 28), 512).is_err());
        assert!(!read_ahead_path(sys.path(), (0, 28)).exists());
    }

    /// A scratch `/sys`, removed at the end of the test.
    struct Sys(PathBuf);

    impl Sys {
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Sys {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn tmpfs_base_is_only_the_bare_users_directory() {
        let image = |p: &Path| p == Path::new("/") || p == Path::new("/Users");
        assert_eq!(
            tmpfs_base(Path::new("/Users/me/.hafen/bench"), image),
            Some(PathBuf::from("/Users"))
        );
        // Not in the image at all: no tmpfs on `/`.
        assert_eq!(tmpfs_base(Path::new("/Volumes/disk"), image), None);
        // System directories never get one (a tmpfs on /var would hide /var/lib).
        let system = |p: &Path| image(p) || p == Path::new("/var");
        assert_eq!(tmpfs_base(Path::new("/var/folders/x"), system), None);
        // The closest existing ancestor lies deeper: a tmpfs would hide its contents.
        let deeper = |p: &Path| image(p) || p == Path::new("/Users/me");
        assert_eq!(tmpfs_base(Path::new("/Users/me/app"), deeper), None);
    }

    #[test]
    fn validates_tags_and_mount_points() {
        assert_eq!(
            Share::from_wire(&wire("hafen-users", "/Users/")),
            Ok(Share {
                tag: "hafen-users".into(),
                mount_point: "/Users".into(),
                read_only: false,
                transport: Transport::Virtiofs,
                read_ahead_kb: None,
                backing_tag: None,
            })
        );
        let fuse = Share::from_wire(&v1::Share {
            transport: v1::ShareTransport::HafenFuse.into(),
            ..wire("t", "/Users")
        });
        assert_eq!(fuse.map(|s| s.transport), Ok(Transport::HafenFuse));
        assert!(
            Share::from_wire(&v1::Share {
                transport: 7,
                ..wire("t", "/Users")
            })
            .is_err(),
            "unknown transport"
        );
        for tag in ["", "a b", "a\nb", &"t".repeat(MAX_TAG_LEN + 1)] {
            assert!(Share::from_wire(&wire(tag, "/Users")).is_err(), "{tag:?}");
        }
        for mount_point in [
            "",
            "Users",
            "/",
            "/Users/../etc",
            "/Users/./x",
            "//Users",
            "/proc",
            "/sys/fs/x",
            "/dev/shm",
            "/run/x",
        ] {
            assert!(
                Share::from_wire(&wire("t", mount_point)).is_err(),
                "{mount_point:?}"
            );
        }
        // Not reserved: only whole components count.
        assert!(Share::from_wire(&wire("t", "/devices")).is_ok());
    }

    #[test]
    fn mounting_is_idempotent_and_detects_conflicts() {
        let mut shares = Shares::new(FakeMounter::default());
        let users = wire("hafen-users", "/Users");
        shares.mount(std::slice::from_ref(&users)).expect("mount");
        shares
            .mount(std::slice::from_ref(&users))
            .expect("same share again");
        assert_eq!(shares.mounter.mounted, ["hafen-users"], "mounted once");

        let error = shares.mount(&[wire("other", "/Users")]).expect_err("taken");
        assert!(matches!(error, ShareError::Conflict(_)), "{error}");
        let read_only = v1::Share {
            read_only: true,
            ..users
        };
        assert!(matches!(
            shares.mount(&[read_only]),
            Err(ShareError::Conflict(_))
        ));

        assert!(matches!(shares.mount(&[]), Err(ShareError::Invalid(_))));
        assert!(matches!(
            shares.mount(&[wire("ok", "/a"), wire("bad tag", "/b")]),
            Err(ShareError::Invalid(_))
        ));
        assert_eq!(
            shares.mounted().len(),
            1,
            "an invalid request mounts nothing"
        );
    }

    #[test]
    fn a_failing_mount_keeps_the_earlier_ones() {
        let mut shares = Shares::new(FakeMounter {
            fail: Some("b"),
            ..FakeMounter::default()
        });
        let error = shares
            .mount(&[wire("a", "/a"), wire("b", "/b"), wire("c", "/c")])
            .expect_err("b fails");
        assert!(
            matches!(&error, ShareError::Mount(m) if m.contains("\"b\"")),
            "{error}"
        );
        let tags: Vec<_> = shares.mounted().iter().map(|s| s.tag.as_str()).collect();
        assert_eq!(tags, ["a"]);
    }

    /// A fake file system: the set of existing paths; records what was touched.
    fn fake_touch<'a>(
        existing: &'a [&'a str],
        touched: &'a RefCell<Vec<String>>,
    ) -> impl FnMut(&Path) -> io::Result<Touched> + 'a {
        move |path| {
            let text = path.to_str().expect("UTF-8");
            if path.extension().is_some_and(|e| e == "link") {
                return Ok(Touched::Symlink);
            }
            if existing.contains(&text) {
                touched.borrow_mut().push(text.to_owned());
                Ok(Touched::Done)
            } else {
                Err(io::Error::from(ErrorKind::NotFound))
            }
        }
    }

    fn paths(list: &[&str]) -> Vec<String> {
        list.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn notify_touches_existing_paths_and_parents_of_missing_ones() {
        let shares = mounted(&[
            wire("users", "/Users"),
            v1::Share {
                read_only: true,
                ..wire("data", "/Users/me/data")
            },
        ]);
        let existing = ["/Users", "/Users/me", "/Users/me/app", "/Users/me/app/a.js"];
        let touched = RefCell::new(Vec::new());
        let result = shares
            .notify_with(
                &paths(&[
                    "/Users/me/app/a.js",
                    // Deleted: its directory is touched instead.
                    "/Users/me/app/old.js",
                    // Same directory again: already touched in this request.
                    "/Users/me/app/gone/deep.js",
                    "/Users/me/app/a.js",
                    // Outside every share, in a read-only share, not clean, a symlink.
                    "/etc/passwd",
                    "/Users/me/data/x",
                    "relative/path",
                    "/Users/me/app/../x",
                    "/Users/me/app/x.link",
                ]),
                fake_touch(&existing, &touched),
            )
            .expect("notify");
        assert_eq!(
            touched.into_inner(),
            ["/Users/me/app/a.js", "/Users/me/app"]
        );
        assert_eq!(
            result,
            Notified {
                notified: 2,
                skipped: 7
            }
        );
    }

    #[test]
    fn notify_stops_at_the_mount_point() {
        let shares = mounted(&[wire("users", "/Users")]);
        let touched = RefCell::new(Vec::new());
        // Nothing exists, not even the mount point: nothing above it is touched.
        let result = shares
            .notify_with(&paths(&["/Users/a/b"]), fake_touch(&[], &touched))
            .expect("notify");
        assert!(touched.borrow().is_empty());
        assert_eq!(result.skipped, 1);
    }

    #[test]
    fn notify_rejects_oversized_requests() {
        let shares = mounted(&[wire("users", "/Users")]);
        let many = vec!["/Users/a".to_owned(); MAX_NOTIFY_PATHS + 1];
        assert!(matches!(shares.notify(&many), Err(ShareError::Invalid(_))));
    }

    #[test]
    fn longest_mount_point_wins() {
        let shares = mounted(&[wire("a", "/Users"), wire("b", "/Users/me/src")]);
        let share = |p: &str| shares.share_of(Path::new(p)).map(|s| s.tag.as_str());
        assert_eq!(share("/Users/me/src/x"), Some("b"));
        assert_eq!(share("/Users/me/srcx"), Some("a"));
        assert_eq!(share("/Users"), Some("a"));
        assert_eq!(share("/Volumes/x"), None);
    }

    #[test]
    fn touch_keeps_the_mode_and_skips_symlinks() {
        let dir = std::env::temp_dir().join(format!("hafen-init-touch-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("scratch dir");
        let file = dir.join("file");
        fs::write(&file, b"x").expect("write");
        fs::set_permissions(&file, Permissions::from_mode(0o640)).expect("chmod");
        let link = dir.join("link");
        symlink(&file, &link).expect("symlink");

        assert_eq!(touch(&file).expect("touch"), Touched::Done);
        let mode = fs::metadata(&file).expect("stat").permissions().mode() & 0o7777;
        assert_eq!(mode, 0o640);
        assert_eq!(touch(&link).expect("touch"), Touched::Symlink);
        assert_eq!(
            touch(&dir.join("missing")).expect_err("missing").kind(),
            ErrorKind::NotFound
        );
        fs::remove_dir_all(&dir).expect("cleanup");
    }
}

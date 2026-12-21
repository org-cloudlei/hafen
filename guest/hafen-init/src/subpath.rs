//! Volume subpaths (`MountSubpaths`, `UnmountSubpaths`).
//!
//! A volume mount with `VolumeOptions.Subpath` mounts a file or directory inside the volume. The
//! volume's content is written by containers, so the subpath may contain symbolic links that
//! point anywhere. Moby resolves it with `safepath.Join`: links are followed only while they stay
//! inside the volume, a missing path is `cannot access path …`, a path that leaves the volume is
//! `path concatenation escapes the base directory`, and the result is bind-mounted from an open
//! file descriptor so a component swapped for a link after the check cannot redirect the mount.
//!
//! Here [`plan`] checks the request (pure logic, tested on the host). [`mount`] resolves each
//! subpath with `openat2(RESOLVE_BENEATH)` below the volume's directory, bind-mounts the opened
//! file or directory through `/proc/self/fd` onto
//! [`subpath_mount_point`](hafen_guest_api::subpath_mount_point), makes that mount private and
//! checks that it shows the opened inode. [`unmount`] detaches them again (Linux only). Unlike
//! Moby, an absolute symbolic link inside the volume is refused even if it points back into the
//! volume: the guest path of a volume is not something a container can know.

use std::collections::BTreeSet;

use hafen_guest_api::MAX_SUBPATH_MOUNTS;
#[cfg(any(target_os = "linux", test))]
use hafen_guest_api::v1::SubpathFailureKind;
use hafen_guest_api::v1::{MountSubpathsRequest, SubpathFailure};

/// Longest path accepted (Linux's `PATH_MAX`).
const MAX_PATH_LEN: usize = 4096;

/// A checked `MountSubpaths` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub container_id: String,
    pub mounts: Vec<Entry>,
}

/// One subpath to mount.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub index: u32,
    /// The volume's directory: absolute and clean.
    pub base: String,
    /// Relative and clean, never `..`.
    pub subpath: String,
}

/// Why a subpath cannot be mounted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// The client's mistake: the subpath is missing or leaves the volume.
    Subpath(SubpathFailure),
    /// The guest could not carry out a valid request.
    System(String),
}

/// Checks `request`. The error text is for the host.
pub fn plan(request: &MountSubpathsRequest) -> Result<Plan, String> {
    check_container_id(&request.container_id)?;
    if request.mounts.len() > MAX_SUBPATH_MOUNTS as usize {
        return Err(format!(
            "too many subpaths: {} (at most {MAX_SUBPATH_MOUNTS})",
            request.mounts.len()
        ));
    }
    let mut indexes = BTreeSet::new();
    let mounts = request
        .mounts
        .iter()
        .map(|mount| {
            if mount.index >= MAX_SUBPATH_MOUNTS || !indexes.insert(mount.index) {
                return Err(format!("invalid or repeated subpath index {}", mount.index));
            }
            if !is_clean_absolute(&mount.base) {
                return Err(format!("invalid volume directory: {:?}", mount.base));
            }
            if !is_clean_relative(&mount.subpath) {
                return Err(format!("invalid subpath: {:?}", mount.subpath));
            }
            Ok(Entry {
                index: mount.index,
                base: mount.base.clone(),
                subpath: mount.subpath.clone(),
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Plan {
        container_id: request.container_id.clone(),
        mounts,
    })
}

/// A container ID usable as one path component: `[0-9A-Za-z_.-]`, not starting with `.`.
pub fn check_container_id(id: &str) -> Result<(), String> {
    let valid = !id.is_empty()
        && id.len() <= 128
        && !id.starts_with('.')
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
    if valid {
        Ok(())
    } else {
        Err(format!("invalid container ID: {id:?}"))
    }
}

/// A mount point name [`mount`] creates: a decimal index below [`MAX_SUBPATH_MOUNTS`], without
/// leading zeros.
#[cfg(any(target_os = "linux", test))]
fn is_index(name: &str) -> bool {
    name.parse::<u32>()
        .is_ok_and(|index| index < MAX_SUBPATH_MOUNTS && index.to_string() == name)
}

/// `/` followed by components that are neither empty, `.` nor `..` (or `/` alone).
fn is_clean_absolute(path: &str) -> bool {
    path == "/"
        || path
            .strip_prefix('/')
            .is_some_and(|rest| path.len() <= MAX_PATH_LEN && is_clean_relative(rest))
}

/// Components that are neither empty, `.` nor `..`, without NUL bytes.
pub(crate) fn is_clean_relative(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= MAX_PATH_LEN
        && !path.contains('\0')
        && path
            .split('/')
            .all(|c| !c.is_empty() && c != "." && c != "..")
}

/// Moby's `safepath.ErrNotAccessible` for `base/subpath`.
#[cfg(any(target_os = "linux", test))]
fn not_accessible(index: u32, entry: &Entry, cause: &str) -> Failure {
    Failure::Subpath(SubpathFailure {
        kind: SubpathFailureKind::NotAccessible.into(),
        index,
        message: format!(
            "cannot access path {}/{}: {cause}",
            entry.base.trim_end_matches('/'),
            entry.subpath
        ),
    })
}

/// Moby's `safepath.ErrEscapesBase`.
#[cfg(any(target_os = "linux", test))]
fn escapes_base(index: u32, entry: &Entry) -> Failure {
    Failure::Subpath(SubpathFailure {
        kind: SubpathFailureKind::EscapesBase.into(),
        index,
        message: format!(
            "path concatenation escapes the base directory, base: {}, subpath: {}",
            entry.base, entry.subpath
        ),
    })
}

#[cfg(target_os = "linux")]
pub use self::linux::{mount, resolve, unmount, unmount_all};

#[cfg(target_os = "linux")]
mod linux {
    use std::fs::{self, DirBuilder, OpenOptions};
    use std::io::ErrorKind;
    use std::os::fd::{AsRawFd as _, OwnedFd};
    use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
    use std::path::Path;

    use hafen_guest_api::SUBPATH_MOUNT_DIR;
    use nix::errno::Errno;
    use nix::fcntl::{OFlag, OpenHow, ResolveFlag, open, openat2};
    use nix::mount::{MntFlags, MsFlags, mount as mount_fs, umount2};
    use nix::sys::stat::{Mode, SFlag, fstat};

    use super::{Entry, Failure, Plan, escapes_base, not_accessible};

    /// How often `openat2` is retried when a rename raced with it (`EAGAIN`).
    const RESOLVE_ATTEMPTS: usize = 8;

    /// Most mounts [`detach`] takes off one mount point.
    const MAX_STACKED_MOUNTS: usize = 16;

    /// Mounts the planned subpaths below [`SUBPATH_MOUNT_DIR`]. Mount points the container still
    /// has from an earlier call are replaced. Nothing stays mounted if any entry fails.
    pub fn mount(plan: &Plan) -> Result<(), Failure> {
        mount_in(Path::new(SUBPATH_MOUNT_DIR), plan)
    }

    /// Unmounts and removes the container's mount points below [`SUBPATH_MOUNT_DIR`].
    pub fn unmount(container_id: &str) -> Result<(), String> {
        unmount_in(Path::new(SUBPATH_MOUNT_DIR), container_id)
    }

    /// Opens `entry.subpath` below `entry.base` (`O_PATH`), following symbolic links only while
    /// they stay below it.
    pub fn resolve(index: u32, entry: &Entry) -> Result<OwnedFd, Failure> {
        let base = open(
            entry.base.as_str(),
            OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(|errno| match errno {
            Errno::ENOENT | Errno::ENOTDIR => {
                Failure::System(format!("volume directory {} is missing", entry.base))
            }
            errno => Failure::System(format!("cannot open {}: {errno}", entry.base)),
        })?;
        let how = || {
            OpenHow::new()
                .flags(OFlag::O_PATH | OFlag::O_CLOEXEC)
                .resolve(
                    ResolveFlag::RESOLVE_BENEATH
                        | ResolveFlag::RESOLVE_NO_MAGICLINKS
                        | ResolveFlag::RESOLVE_NO_XDEV,
                )
        };
        let mut attempts = 0;
        loop {
            attempts += 1;
            return match openat2(&base, entry.subpath.as_str(), how()) {
                Ok(fd) => Ok(fd),
                Err(Errno::EAGAIN) if attempts < RESOLVE_ATTEMPTS => continue,
                Err(Errno::EXDEV) => Err(escapes_base(index, entry)),
                Err(errno @ (Errno::ENOENT | Errno::ENOTDIR | Errno::ELOOP | Errno::EACCES)) => {
                    Err(not_accessible(index, entry, &go_error(errno)))
                }
                Err(errno) => Err(Failure::System(format!(
                    "cannot resolve {} below {}: {errno}",
                    entry.subpath, entry.base
                ))),
            };
        }
    }

    pub(super) fn mount_in(root: &Path, plan: &Plan) -> Result<(), Failure> {
        unmount_in(root, &plan.container_id).map_err(Failure::System)?;
        let dir = root.join(&plan.container_id);
        let result = plan
            .mounts
            .iter()
            .try_for_each(|entry| mount_one(root, &dir, entry));
        if result.is_err()
            && let Err(error) = unmount_in(root, &plan.container_id)
        {
            tracing::warn!(%error, container = %plan.container_id, "cannot clean up subpaths");
        }
        result
    }

    fn mount_one(root: &Path, dir: &Path, entry: &Entry) -> Result<(), Failure> {
        let source = resolve(entry.index, entry)?;
        let source_stat = fstat(&source).map_err(system("fstat of a subpath"))?;
        let directory =
            SFlag::from_bits_truncate(source_stat.st_mode) & SFlag::S_IFMT == SFlag::S_IFDIR;
        // Only root may look into the mount points; neither directory may be a link.
        for path in [root, dir] {
            match DirBuilder::new().mode(0o700).create(path) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                    let real_dir = fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir());
                    if !real_dir {
                        return Err(Failure::System(format!(
                            "{} is not a directory",
                            path.display()
                        )));
                    }
                }
                Err(error) => {
                    return Err(Failure::System(format!(
                        "cannot create {}: {error}",
                        path.display()
                    )));
                }
            }
        }
        let target = dir.join(entry.index.to_string());
        let created = if directory {
            DirBuilder::new().mode(0o700).create(&target).map(drop)
        } else {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&target)
                .map(drop)
        };
        created.map_err(|error| {
            Failure::System(format!("cannot create {}: {error}", target.display()))
        })?;
        // The magic link names exactly the opened inode, whatever its path is now.
        let fd_path = format!("/proc/self/fd/{}", source.as_raw_fd());
        mount_fs(
            Some(fd_path.as_str()),
            &target,
            None::<&str>,
            MsFlags::MS_BIND,
            None::<&str>,
        )
        .map_err(system("bind-mounting a subpath"))?;
        mount_fs(
            None::<&str>,
            &target,
            None::<&str>,
            MsFlags::MS_PRIVATE,
            None::<&str>,
        )
        .map_err(system("making a subpath mount private"))?;
        let mounted = open(
            &target,
            OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(system("opening a subpath mount"))?;
        let mounted = fstat(&mounted).map_err(system("fstat of a subpath mount"))?;
        if (mounted.st_dev, mounted.st_ino) != (source_stat.st_dev, source_stat.st_ino) {
            return Err(Failure::System(format!(
                "the subpath mount {} does not show the resolved subpath",
                target.display()
            )));
        }
        Ok(())
    }

    /// Unmounts and removes the mount points of `container_id` below `root`: only the entries
    /// [`mount_in`] creates (decimal indexes, never followed if they are links). Anything else
    /// in the directory is left alone, and the directory with it.
    pub(super) fn unmount_in(root: &Path, container_id: &str) -> Result<(), String> {
        super::check_container_id(container_id)?;
        let dir = root.join(container_id);
        match fs::symlink_metadata(&dir) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                return Err(format!(
                    "{} is not a directory; left in place",
                    dir.display()
                ));
            }
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(format!("cannot inspect {}: {error}", dir.display())),
        }
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(format!("cannot list {}: {error}", dir.display())),
        };
        let mut foreign = false;
        for entry in entries {
            let entry = entry.map_err(|error| format!("cannot list {}: {error}", dir.display()))?;
            let path = entry.path();
            let ours = entry.file_name().to_str().is_some_and(super::is_index)
                && entry.file_type().is_ok_and(|kind| !kind.is_symlink());
            if !ours {
                foreign = true;
                continue;
            }
            detach(&path)?;
            // Never recursive: after the unmount the mount point is empty, and if it were not,
            // its content would be the volume's. A mount point still in use is `EBUSY`.
            let removed = match fs::remove_dir(&path) {
                Err(error) if error.kind() == ErrorKind::NotADirectory => fs::remove_file(&path),
                other => other,
            };
            removed.map_err(|error| format!("cannot remove {}: {error}", path.display()))?;
        }
        if foreign {
            return Err(format!(
                "{} holds entries Hafen did not create; left in place",
                dir.display()
            ));
        }
        match fs::remove_dir(&dir) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!("cannot remove {}: {error}", dir.display())),
        }
    }

    /// Unmounts what is mounted on `path`, also mounts stacked on it.
    fn detach(path: &Path) -> Result<(), String> {
        for _ in 0..MAX_STACKED_MOUNTS {
            match umount2(path, MntFlags::MNT_DETACH | MntFlags::UMOUNT_NOFOLLOW) {
                Ok(()) => {}
                // Not (or no longer) a mount point.
                Err(Errno::EINVAL) => return Ok(()),
                Err(errno) => return Err(format!("cannot unmount {}: {errno}", path.display())),
            }
        }
        Err(format!("{} stays mounted", path.display()))
    }

    /// Unmounts the subpaths of every container below `root` (left over after the daemon
    /// stopped while the VM kept running). Entries that are no container directory are left
    /// alone. Every container is tried; the errors are joined.
    pub(super) fn unmount_all_in(root: &Path) -> Result<(), String> {
        let entries = match fs::read_dir(root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(format!("cannot list {}: {error}", root.display())),
        };
        let mut errors = Vec::new();
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    errors.push(format!("cannot list {}: {error}", root.display()));
                    continue;
                }
            };
            let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
            let Some(id) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if !is_dir || super::check_container_id(&id).is_err() {
                tracing::warn!(entry = %entry.path().display(), "not a subpath directory; left in place");
                continue;
            }
            if let Err(error) = unmount_in(root, &id) {
                errors.push(error);
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    /// Unmounts the subpaths of every container below [`SUBPATH_MOUNT_DIR`].
    pub fn unmount_all() -> Result<(), String> {
        unmount_all_in(Path::new(SUBPATH_MOUNT_DIR))
    }

    /// An errno as Go prints it (`no such file or directory`).
    fn go_error(errno: Errno) -> String {
        let text = errno.desc();
        let mut chars = text.chars();
        chars.next().map_or_else(String::new, |first| {
            first.to_lowercase().chain(chars).collect()
        })
    }

    fn system(what: &'static str) -> impl Fn(Errno) -> Failure {
        move |errno| Failure::System(format!("{what} failed: {errno}"))
    }

    #[cfg(test)]
    mod tests {
        use std::fs;
        use std::os::unix::fs::symlink;
        use std::path::PathBuf;
        use std::thread;

        use hafen_guest_api::v1::SubpathFailureKind;

        use super::super::{Entry, Failure, Plan};
        use super::*;

        /// Moby's fixture from `setupTestVolume` (`integration/volume/mount_test.go`) in a
        /// fresh directory: `bar.txt`, `subdir/hello.txt`, `hack/root -> /`,
        /// `hack/good -> ../subdir`, `hack/bad -> root`, plus a link out of the volume by `..`.
        struct Volume {
            base: PathBuf,
        }

        impl Volume {
            fn new(name: &str) -> Self {
                let base = std::env::temp_dir()
                    .join(format!("hafen-subpath-{name}-{}", std::process::id()));
                let _ = fs::remove_dir_all(&base);
                let volume = base.join("volume");
                fs::create_dir_all(volume.join("subdir")).expect("subdir");
                fs::create_dir_all(volume.join("hack")).expect("hack");
                fs::create_dir_all(volume.join("bin")).expect("bin");
                fs::write(volume.join("bar.txt"), "foo\n").expect("bar.txt");
                fs::write(volume.join("subdir/hello.txt"), "world\n").expect("hello.txt");
                fs::write(base.join("outside.txt"), "secret\n").expect("outside.txt");
                symlink("/", volume.join("hack/root")).expect("root");
                symlink("../subdir", volume.join("hack/good")).expect("good");
                symlink("root", volume.join("hack/bad")).expect("bad");
                symlink("../../outside.txt", volume.join("hack/dotdot")).expect("dotdot");
                Self { base }
            }

            fn entry(&self, index: u32, subpath: &str) -> Entry {
                Entry {
                    index,
                    base: self.base.join("volume").display().to_string(),
                    subpath: subpath.to_owned(),
                }
            }
        }

        impl Drop for Volume {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.base);
            }
        }

        fn kind(failure: &Failure) -> SubpathFailureKind {
            match failure {
                Failure::Subpath(failure) => failure.kind(),
                Failure::System(message) => panic!("expected a subpath failure, got {message}"),
            }
        }

        fn message(failure: &Failure) -> &str {
            match failure {
                Failure::Subpath(failure) => &failure.message,
                Failure::System(message) => message,
            }
        }

        #[test]
        fn links_resolve_only_inside_the_volume() {
            let volume = Volume::new("resolve");
            for subpath in ["subdir", "hack/good", "bar.txt", "bin"] {
                resolve(0, &volume.entry(0, subpath)).expect(subpath);
            }
            for subpath in ["hack/root", "hack/bad", "hack/dotdot", "hack/root/etc"] {
                let failure = resolve(3, &volume.entry(3, subpath)).expect_err(subpath);
                assert_eq!(kind(&failure), SubpathFailureKind::EscapesBase, "{subpath}");
                assert!(
                    message(&failure).starts_with("path concatenation escapes the base directory"),
                    "{subpath}: {}",
                    message(&failure)
                );
            }
            let failure = resolve(1, &volume.entry(1, "not-existing-path")).expect_err("missing");
            assert_eq!(kind(&failure), SubpathFailureKind::NotAccessible);
            assert_eq!(
                message(&failure),
                format!(
                    "cannot access path {}/volume/not-existing-path: no such file or directory",
                    volume.base.display()
                )
            );
            let failure = resolve(1, &volume.entry(1, "bar.txt/x")).expect_err("not a dir");
            assert_eq!(kind(&failure), SubpathFailureKind::NotAccessible);
        }

        /// Mounting needs a mount namespace of its own, so this only runs where unprivileged
        /// user namespaces allow one (run the test binary under `unshare -Ur`); elsewhere it
        /// skips itself.
        #[test]
        fn mounts_the_resolved_inode_and_cleans_up() {
            let volume = Volume::new("mount");
            let root = volume.base.join("run");
            let result = thread::spawn(move || {
                use nix::sched::{CloneFlags, unshare};
                if unshare(CloneFlags::CLONE_NEWNS | CloneFlags::CLONE_FS).is_err() {
                    return None;
                }
                mount_fs(
                    None::<&str>,
                    "/",
                    None::<&str>,
                    MsFlags::MS_REC | MsFlags::MS_PRIVATE,
                    None::<&str>,
                )
                .expect("private mounts");
                check_mounts(&volume, &root);
                Some(())
            })
            .join()
            .expect("mount thread");
            if result.is_none() {
                eprintln!("skipped: no mount namespace for this user (run under `unshare -Ur`)");
            }
        }

        fn check_mounts(volume: &Volume, root: &Path) {
            let id = "c0".repeat(32);
            let plan = Plan {
                container_id: id.clone(),
                mounts: vec![volume.entry(0, "hack/good"), volume.entry(4, "bar.txt")],
            };
            mount_in(root, &plan).expect("mounted");
            let dir = root.join(&id);
            assert_eq!(
                fs::read_to_string(dir.join("0/hello.txt")).expect("hello.txt"),
                "world\n"
            );
            assert_eq!(fs::read_to_string(dir.join("4")).expect("bar.txt"), "foo\n");
            // Swapping the directory for a link afterwards does not move the mount.
            let subdir = volume.base.join("volume/subdir");
            fs::rename(&subdir, volume.base.join("volume/moved")).expect("rename");
            symlink("/", &subdir).expect("swap");
            assert_eq!(
                fs::read_to_string(dir.join("0/hello.txt")).expect("still hello.txt"),
                "world\n"
            );
            // Mounting again replaces the earlier mount points.
            let again = Plan {
                container_id: id.clone(),
                mounts: vec![volume.entry(2, "moved")],
            };
            mount_in(root, &again).expect("mounted again");
            assert!(!dir.join("0").exists() && !dir.join("4").exists());
            assert!(dir.join("2/hello.txt").exists());

            // A failing entry leaves nothing mounted, and nothing of the volume is removed.
            let failing = Plan {
                container_id: id.clone(),
                mounts: vec![volume.entry(0, "moved"), volume.entry(1, "hack/root")],
            };
            let failure = mount_in(root, &failing).expect_err("escapes");
            assert_eq!(kind(&failure), SubpathFailureKind::EscapesBase);
            assert!(!dir.exists(), "mount points are gone");
            assert!(volume.base.join("volume/moved/hello.txt").exists());

            mount_in(root, &again).expect("mounted");
            unmount_in(root, &id).expect("unmounted");
            assert!(!dir.exists());
            assert!(volume.base.join("volume/moved/hello.txt").exists());
            unmount_in(root, &id).expect("nothing to unmount");

            // Left behind by a daemon that stopped: every container's mount points go, entries
            // Hafen did not create stay where they are, mounted or not.
            let other = "d1".repeat(32);
            mount_in(root, &again).expect("mounted");
            let other_plan = Plan {
                container_id: other.clone(),
                mounts: vec![volume.entry(7, "bar.txt")],
            };
            mount_in(root, &other_plan).expect("mounted");
            let foreign = root.join(&other).join("keep");
            fs::create_dir(&foreign).expect("foreign entry");
            mount_fs(
                Some(volume.base.join("volume/moved").as_path()),
                &foreign,
                None::<&str>,
                MsFlags::MS_BIND,
                None::<&str>,
            )
            .expect("foreign mount");
            fs::write(root.join("not-a-container"), "x").expect("foreign file");
            let error = unmount_all_in(root).expect_err("foreign entries are reported");
            assert!(error.contains("did not create"), "{error}");
            assert!(!dir.exists(), "the first container's mount points are gone");
            assert!(!root.join(&other).join("7").exists());
            assert!(
                foreign.join("hello.txt").exists(),
                "the foreign mount stays"
            );
            assert!(root.join("not-a-container").exists());
            umount2(&foreign, MntFlags::MNT_DETACH).expect("unmount foreign");
            fs::remove_dir(&foreign).expect("remove foreign");
            unmount_all_in(root).expect("nothing left");
            assert!(!root.join(&other).exists());
            assert!(volume.base.join("volume/moved/hello.txt").exists());
            assert!(volume.base.join("volume/bar.txt").exists());

            // A link in place of the container directory is never followed.
            let elsewhere = volume.base.join("elsewhere");
            fs::create_dir(&elsewhere).expect("elsewhere");
            fs::write(elsewhere.join("0"), "not ours").expect("file behind the link");
            symlink(&elsewhere, root.join(&id)).expect("link");
            let failure = mount_in(root, &again).expect_err("a link");
            assert!(matches!(failure, Failure::System(_)), "{failure:?}");
            assert_eq!(
                fs::read_to_string(elsewhere.join("0")).expect("untouched"),
                "not ours"
            );
            assert!(
                unmount_all_in(root).is_ok(),
                "a link is no container directory"
            );
            assert!(elsewhere.join("0").exists());
        }
    }
}

#[cfg(test)]
mod tests {
    use hafen_guest_api::v1::SubpathMount;

    use super::*;

    fn request(id: &str, mounts: &[(u32, &str, &str)]) -> MountSubpathsRequest {
        MountSubpathsRequest {
            container_id: id.to_owned(),
            mounts: mounts
                .iter()
                .map(|&(index, base, subpath)| SubpathMount {
                    index,
                    base: base.to_owned(),
                    subpath: subpath.to_owned(),
                })
                .collect(),
        }
    }

    #[test]
    fn accepts_clean_relative_subpaths() {
        let id = "ab".repeat(32);
        let checked = plan(&request(
            &id,
            &[
                (0, "/var/lib/v/1/fs", "a/b"),
                (3, "/var/lib/v/2/fs", "x.txt"),
            ],
        ))
        .expect("plan");
        assert_eq!(checked.container_id, id);
        assert_eq!(checked.mounts.len(), 2);
        assert_eq!(checked.mounts[1].index, 3);
        assert_eq!(checked.mounts[1].subpath, "x.txt");
        assert_eq!(plan(&request(&id, &[])).expect("none").mounts, []);
    }

    #[test]
    fn rejects_what_it_cannot_mount_safely() {
        let id = "ab".repeat(32);
        for (container, mounts) in [
            ("", vec![(0, "/v", "a")]),
            ("..", vec![(0, "/v", "a")]),
            ("a/b", vec![(0, "/v", "a")]),
            (id.as_str(), vec![(0, "v", "a")]),
            (id.as_str(), vec![(0, "/v/../w", "a")]),
            (id.as_str(), vec![(0, "/v", "")]),
            (id.as_str(), vec![(0, "/v", "/a")]),
            (id.as_str(), vec![(0, "/v", "..")]),
            (id.as_str(), vec![(0, "/v", "a/../../b")]),
            (id.as_str(), vec![(0, "/v", "a//b")]),
            (id.as_str(), vec![(0, "/v", "a/./b")]),
            (id.as_str(), vec![(0, "/v", "a\0b")]),
            (id.as_str(), vec![(0, "/v", "a"), (0, "/v", "b")]),
            (id.as_str(), vec![(MAX_SUBPATH_MOUNTS, "/v", "a")]),
        ] {
            assert!(
                plan(&request(container, &mounts)).is_err(),
                "{container:?} {mounts:?}"
            );
        }
    }

    #[test]
    fn only_decimal_indexes_are_mount_points() {
        for name in ["0", "7", "1023"] {
            assert!(is_index(name), "{name}");
        }
        for name in ["", "01", "-1", "1024", "a", "1.0", "keep"] {
            assert!(!is_index(name), "{name}");
        }
    }

    #[test]
    fn failures_use_mobys_wording() {
        let entry = Entry {
            index: 2,
            base: "/var/lib/v/1/fs".to_owned(),
            subpath: "hack/root".to_owned(),
        };
        let Failure::Subpath(escapes) = escapes_base(2, &entry) else {
            panic!("subpath failure");
        };
        assert_eq!(escapes.kind(), SubpathFailureKind::EscapesBase);
        assert_eq!(escapes.index, 2);
        assert_eq!(
            escapes.message,
            "path concatenation escapes the base directory, base: /var/lib/v/1/fs, \
             subpath: hack/root"
        );
        let Failure::Subpath(missing) = not_accessible(2, &entry, "no such file or directory")
        else {
            panic!("subpath failure");
        };
        assert_eq!(missing.kind(), SubpathFailureKind::NotAccessible);
        assert_eq!(
            missing.message,
            "cannot access path /var/lib/v/1/fs/hack/root: no such file or directory"
        );
    }
}

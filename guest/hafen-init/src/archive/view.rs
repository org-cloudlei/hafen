//! The container's file system as Moby's `openContainerFS` shows it, in a mount namespace that
//! belongs to the calling thread only.
//!
//! [`View::enter`] unshares the thread's mount namespace (made private, so nothing propagates
//! back to the guest), mounts the root file system on `/tmp` there and the container's volumes,
//! bind mounts and network files on their destinations, resolved inside that root. Mounts are
//! made with `open_tree` and `move_mount`: each is a detached copy with `nosuid`, `nodev` (and
//! `ro`) set before it is attached, onto a target opened inside the root. [`View::close`]
//! detaches everything again before the host gets its answer, so the container's snapshot is
//! free once the operation is over; the namespace itself ends with the thread.

#![allow(unsafe_code)]

use std::ffi::CString;
use std::os::fd::{AsFd as _, AsRawFd as _, BorrowedFd, FromRawFd as _, OwnedFd};

use nix::errno::Errno;
use nix::fcntl::{AT_FDCWD, OFlag, open};
use nix::libc;
use nix::mount::{MntFlags, MsFlags, mount, umount2};
use nix::sched::{CloneFlags, unshare};
use nix::sys::stat::{Mode, SFlag, fstat};
use nix::sys::statfs::{OVERLAYFS_SUPER_MAGIC, fstatfs};
use tracing::{debug, warn};

use super::fs::{self, Root, go_error, kind};
use super::{Failure, MountPlan, Plan, paths};
use crate::rootfs;

/// Where the root file system is mounted inside the thread's namespace (a directory every
/// rootfs image has; the guest's own `/tmp` stays untouched outside the namespace).
const ROOT: &str = "/tmp";

/// The bundle of a container's task, where the shim mounts its root file system.
const TASK_BUNDLES: &str = "/run/containerd/io.containerd.runtime.v2.task/moby";

const OPEN_TREE_CLONE: libc::c_uint = 1;
const OPEN_TREE_CLOEXEC: libc::c_uint = libc::O_CLOEXEC as libc::c_uint;
const MOVE_MOUNT_F_EMPTY_PATH: libc::c_uint = 0x4;
const MOVE_MOUNT_T_EMPTY_PATH: libc::c_uint = 0x40;
const MOUNT_ATTR_RDONLY: u64 = 0x1;
const MOUNT_ATTR_NOSUID: u64 = 0x2;
const MOUNT_ATTR_NODEV: u64 = 0x4;

/// `struct mount_attr` of `mount_setattr(2)`.
#[repr(C)]
struct MountAttr {
    attr_set: u64,
    attr_clr: u64,
    propagation: u64,
    userns_fd: u64,
}

/// The mounted view; the thread that entered it must not run anything else afterwards.
#[derive(Debug)]
pub(super) struct View {
    root: Option<Root>,
}

impl View {
    /// Builds the view of `plan` in a new mount namespace of the calling thread.
    pub(super) fn enter(plan: &Plan) -> Result<Self, Failure> {
        unshare(CloneFlags::CLONE_NEWNS | CloneFlags::CLONE_FS)
            .map_err(|errno| Failure::system(format!("unshare: {}", go_error(errno))))?;
        mount(
            None::<&str>,
            "/",
            None::<&str>,
            MsFlags::MS_REC | MsFlags::MS_PRIVATE,
            None::<&str>,
        )
        .map_err(|errno| Failure::system(format!("making mounts private: {}", go_error(errno))))?;
        // Sources first: the root file system is mounted over a guest directory next.
        let mut mounts = plan
            .mounts
            .iter()
            .map(|planned| open_source(planned).map(|source| (planned, source)))
            .collect::<Result<Vec<_>, _>>()?;
        // Moby's order: parents before what is mounted inside them.
        mounts.sort_by_key(|(planned, _)| depth(&planned.destination));
        mount_root(plan)?;
        let mut view = Self {
            root: Some(Root::new(
                open(
                    ROOT,
                    OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
                    Mode::empty(),
                )
                .map_err(|errno| system("opening the root file system", errno))?,
            )),
        };
        for (planned, source) in mounts {
            let Some(source) = source else {
                continue;
            };
            if let Err(failure) = mount_one(view.root(), planned, &source) {
                view.close();
                return Err(failure);
            }
        }
        Ok(view)
    }

    /// The root of the view.
    #[must_use]
    pub(super) fn root(&self) -> &Root {
        self.root
            .as_ref()
            .expect("the view is open until it is closed")
    }

    /// Detaches every mount of the view.
    pub(super) fn close(&mut self) {
        if self.root.take().is_some()
            && let Err(errno) = umount2(ROOT, MntFlags::MNT_DETACH)
        {
            warn!(error = %errno, "cannot unmount the container's view");
        }
    }
}

impl Drop for View {
    fn drop(&mut self) {
        self.close();
    }
}

fn system(what: &str, errno: Errno) -> Failure {
    Failure::system(format!("{what}: {}", go_error(errno)))
}

fn depth(path: &[u8]) -> usize {
    path.split(|&b| b == b'/')
        .filter(|part| !part.is_empty())
        .count()
}

/// The root file system on [`ROOT`]: the task's mounted overlay while the container has a
/// task, otherwise its snapshot (mounting a running container's layers a second time would
/// share their work directory with the task's mount).
fn mount_root(plan: &Plan) -> Result<(), Failure> {
    let bundle = format!("{TASK_BUNDLES}/{}/rootfs", plan.container_id);
    if let Ok(task_root) = open(
        bundle.as_str(),
        OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    ) && fstatfs(&task_root).is_ok_and(|fs| fs.filesystem_type() == OVERLAYFS_SUPER_MAGIC)
    {
        debug!(container = %plan.container_id, "archive view of the task's root file system");
        let tree = clone_tree(task_root.as_fd(), false)?;
        set_attributes(tree.as_fd(), false, false)?;
        return attach(tree.as_fd(), AT_FDCWD, ROOT);
    }
    match &plan.rootfs {
        rootfs::View::Overlay { options } => mount(
            Some("overlay"),
            ROOT,
            Some("overlay"),
            MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
            Some(options.as_str()),
        )
        .map_err(|errno| system("mounting the root file system", errno)),
        rootfs::View::Directory(dir) => {
            let source = open(
                dir.as_str(),
                OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
                Mode::empty(),
            )
            .map_err(|errno| system("opening the root file system", errno))?;
            let tree = clone_tree(source.as_fd(), false)?;
            set_attributes(tree.as_fd(), false, false)?;
            attach(tree.as_fd(), AT_FDCWD, ROOT)
        }
    }
}

/// The source of `planned` in the guest; `None` if it is optional and missing.
fn open_source(planned: &MountPlan) -> Result<Option<OwnedFd>, Failure> {
    if !planned.subpath.is_empty() {
        // Inside the volume only, as when the container started (`MountSubpaths`).
        let entry = crate::subpath::Entry {
            index: 0,
            base: String::from_utf8_lossy(&planned.source).into_owned(),
            subpath: planned.subpath.clone(),
        };
        return match crate::subpath::resolve(0, &entry) {
            Ok(fd) => Ok(Some(fd)),
            Err(crate::subpath::Failure::Subpath(failure)) => {
                Err(Failure::invalid(failure.message))
            }
            Err(crate::subpath::Failure::System(message)) => Err(Failure::system(message)),
        };
    }
    let path = CString::new(planned.source.clone())
        .map_err(|_| Failure::system("invalid mount source"))?;
    match open(
        path.as_c_str(),
        OFlag::O_PATH | OFlag::O_CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => Ok(Some(fd)),
        Err(Errno::ENOENT) if planned.optional => Ok(None),
        Err(errno) => Err(Failure::system(format!(
            "mount source {}: {}",
            paths::display(&planned.source),
            go_error(errno)
        ))),
    }
}

/// One volume, bind mount or network file on its destination inside the root.
fn mount_one(root: &Root, planned: &MountPlan, source: &OwnedFd) -> Result<(), Failure> {
    let source_dir = fstat(source)
        .map(|stat| kind(&stat) == SFlag::S_IFDIR)
        .map_err(|errno| system("stat of a mount source", errno))?;
    let destination = &planned.destination;
    create_if_missing(root, destination, source_dir)?;
    let target = root
        .open(destination, OFlag::O_PATH)
        .map_err(|errno| mount_error(destination, errno))?;
    let target_dir = fstat(&target)
        .map(|stat| kind(&stat) == SFlag::S_IFDIR)
        .map_err(|errno| mount_error(destination, errno))?;
    if target_dir != source_dir {
        return Err(mount_error(
            destination,
            if source_dir {
                Errno::ENOTDIR
            } else {
                Errno::EISDIR
            },
        ));
    }
    let tree = clone_tree(source.as_fd(), planned.recursive)?;
    set_attributes(tree.as_fd(), planned.read_only, planned.recursive)?;
    attach(tree.as_fd(), target.as_fd(), "")
}

fn mount_error(destination: &[u8], errno: Errno) -> Failure {
    Failure::system(format!(
        "mounting on {}: {}",
        paths::display(destination),
        go_error(errno)
    ))
}

/// Moby's `CreateIfNotExists`: a missing destination becomes a directory, or for a file
/// source an empty file (parents `0755`).
fn create_if_missing(root: &Root, destination: &[u8], dir: bool) -> Result<(), Failure> {
    match root.lstat(destination) {
        Err(Errno::ENOENT) => {}
        Ok(_) => return Ok(()),
        Err(errno) => return Err(mount_error(destination, errno)),
    }
    let mode = Mode::from_bits_truncate(0o755);
    if dir {
        return root
            .mkdir_all(destination, mode, (0, 0))
            .map_err(|errno| mount_error(destination, errno));
    }
    let parent = paths::dir(destination);
    root.mkdir_all(&parent, mode, (0, 0))
        .map_err(|errno| mount_error(destination, errno))?;
    let parent_fd = root
        .open(&parent, OFlag::O_PATH | OFlag::O_DIRECTORY)
        .map_err(|errno| mount_error(destination, errno))?;
    match fs::open_at(
        parent_fd.as_fd(),
        &paths::base(destination),
        OFlag::O_CREAT | OFlag::O_WRONLY | OFlag::O_NONBLOCK | OFlag::O_NOCTTY,
        mode,
    ) {
        Ok(_) | Err(Errno::EEXIST) => Ok(()),
        Err(errno) => Err(mount_error(destination, errno)),
    }
}

/// A detached copy of the mount tree at `source` (`open_tree(OPEN_TREE_CLONE)`).
fn clone_tree(source: BorrowedFd<'_>, recursive: bool) -> Result<OwnedFd, Failure> {
    let mut flags = OPEN_TREE_CLONE | OPEN_TREE_CLOEXEC | libc::AT_EMPTY_PATH as libc::c_uint;
    if recursive {
        flags |= libc::AT_RECURSIVE as libc::c_uint;
    }
    // SAFETY: `source` is an open descriptor and the path is an empty NUL-terminated string.
    let fd = unsafe { libc::syscall(libc::SYS_open_tree, source.as_raw_fd(), c"".as_ptr(), flags) };
    let fd = Errno::result(fd).map_err(|errno| system("open_tree", errno))?;
    let fd = libc::c_int::try_from(fd).map_err(|_| Failure::system("open_tree: bad descriptor"))?;
    // SAFETY: `open_tree` returned a new descriptor that nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// `nosuid`, `nodev` and optionally `ro` on the detached tree `tree`.
fn set_attributes(tree: BorrowedFd<'_>, read_only: bool, recursive: bool) -> Result<(), Failure> {
    let mut attr = MountAttr {
        attr_set: MOUNT_ATTR_NOSUID | MOUNT_ATTR_NODEV,
        attr_clr: 0,
        propagation: 0,
        userns_fd: 0,
    };
    if read_only {
        attr.attr_set |= MOUNT_ATTR_RDONLY;
    }
    let mut flags = libc::AT_EMPTY_PATH as libc::c_uint;
    if recursive {
        flags |= libc::AT_RECURSIVE as libc::c_uint;
    }
    // SAFETY: `tree` is an open descriptor, the path is an empty NUL-terminated string and
    // `attr` is a valid `struct mount_attr` of the given size.
    let result = unsafe {
        libc::syscall(
            libc::SYS_mount_setattr,
            tree.as_raw_fd(),
            c"".as_ptr(),
            flags,
            std::ptr::from_mut(&mut attr),
            size_of::<MountAttr>(),
        )
    };
    Errno::result(result)
        .map(drop)
        .map_err(|errno| system("mount_setattr", errno))
}

/// Attaches the detached tree `tree` on `to_path` relative to `to_fd`, or on `to_fd` itself
/// if `to_path` is empty (a target opened inside the root).
fn attach(tree: BorrowedFd<'_>, to_fd: BorrowedFd<'_>, to_path: &str) -> Result<(), Failure> {
    let target = CString::new(to_path).map_err(|_| Failure::system("invalid mount target"))?;
    let mut flags = MOVE_MOUNT_F_EMPTY_PATH;
    if to_path.is_empty() {
        flags |= MOVE_MOUNT_T_EMPTY_PATH;
    }
    // SAFETY: `tree` and `to_fd` are open descriptors (or `AT_FDCWD`); both paths are
    // NUL-terminated strings.
    let result = unsafe {
        libc::syscall(
            libc::SYS_move_mount,
            tree.as_raw_fd(),
            c"".as_ptr(),
            to_fd.as_raw_fd(),
            target.as_ptr(),
            flags,
        )
    };
    Errno::result(result)
        .map(drop)
        .map_err(|errno| system("move_mount", errno))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mounts_go_parents_first() {
        assert_eq!(depth(b"/"), 0);
        assert_eq!(depth(b"/data"), 1);
        assert_eq!(depth(b"/data/sub/"), 2);
    }
}

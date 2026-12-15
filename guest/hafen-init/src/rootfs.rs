//! Reading files from a container's root file system (`ReadRootfsFiles`).
//!
//! The host resolves a container's user from the container's own `/etc/passwd` and
//! `/etc/group`, as Docker does. The root file system is a containerd snapshot that exists only
//! in the guest; [`plan`] turns its mounts into a read-only view and checks the request (pure
//! logic, tested on the host), and [`read`] mounts that view in a private directory under `/run`,
//! reads the files with every path resolved inside the root (`openat2` with `RESOLVE_IN_ROOT`) and
//! unmounts it again (Linux only).

use hafen_guest_api::v1::{ReadRootfsFilesRequest, RootfsMount};
use hafen_guest_api::{MAX_ROOTFS_FILE_LEN, MAX_ROOTFS_FILES};

/// How to get a read-only view of the root file system.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum View {
    /// Mount an overlay with these options (`lowerdir=…` and the snapshotter's other options).
    Overlay { options: String },
    /// The root file system is this directory (a snapshot without parents); nothing to mount.
    Directory(String),
}

/// A checked `ReadRootfsFiles` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub view: View,
    /// Paths relative to the root, in request order.
    pub paths: Vec<String>,
}

/// Overlay options that only make sense for a writable mount.
const WRITABLE_ONLY: [&str; 3] = ["upperdir", "workdir", "volatile"];

/// Checks `request` and plans the read-only view. The error text is for the host.
pub fn plan(request: &ReadRootfsFilesRequest) -> Result<Plan, String> {
    if request.paths.len() > MAX_ROOTFS_FILES {
        return Err(format!(
            "at most {MAX_ROOTFS_FILES} files per request, got {}",
            request.paths.len()
        ));
    }
    let paths = request
        .paths
        .iter()
        .map(|path| {
            let relative = path
                .strip_prefix('/')
                .filter(|rest| !rest.is_empty() && !path.contains('\0'))
                .ok_or_else(|| format!("not an absolute file path: {path:?}"))?;
            Ok(relative.to_owned())
        })
        .collect::<Result<Vec<_>, String>>()?;
    let [mount] = request.mounts.as_slice() else {
        return Err(format!(
            "expected exactly one root file system mount, got {}",
            request.mounts.len()
        ));
    };
    Ok(Plan {
        view: view(mount)?,
        paths,
    })
}

/// The read-only view of a root file system mount; the error text is for the host.
pub(crate) fn view(mount: &RootfsMount) -> Result<View, String> {
    let absolute = |dir: &str| dir.starts_with('/') && !dir.contains(['\0', ',']);
    match mount.r#type.as_str() {
        "bind" | "rbind" if absolute(&mount.source) => Ok(View::Directory(mount.source.clone())),
        "overlay" => {
            let option = |key: &str| {
                mount
                    .options
                    .iter()
                    .find_map(|option| option.strip_prefix(key)?.strip_prefix('='))
            };
            let lower = option("lowerdir").ok_or("overlay mount without lowerdir")?;
            // The upper directory goes on top of the lower ones: the same files, read-only.
            let lower = match option("upperdir") {
                Some(upper) => format!("{upper}:{lower}"),
                None => lower.to_owned(),
            };
            if !lower.split(':').all(absolute) {
                return Err(format!("invalid overlay layers: {lower:?}"));
            }
            let mut options = vec![format!("lowerdir={lower}")];
            options.extend(
                mount
                    .options
                    .iter()
                    .filter(|option| {
                        let key = option.split('=').next().unwrap_or_default();
                        key != "lowerdir" && key != "ro" && !WRITABLE_ONLY.contains(&key)
                    })
                    .cloned(),
            );
            Ok(View::Overlay {
                options: options.join(","),
            })
        }
        other => Err(format!(
            "unsupported root file system mount {other:?} from {:?}",
            mount.source
        )),
    }
}

/// Why reading failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReadError {
    /// A file is larger than [`MAX_ROOTFS_FILE_LEN`].
    #[error("{path} is larger than {MAX_ROOTFS_FILE_LEN} bytes")]
    TooLarge { path: String },
    /// Mounting or reading failed.
    #[error("{0}")]
    System(String),
}

/// The writable view of a root file system mount, to change the container's own layer: an
/// active overlay snapshot mounted as it is (its upper directory takes the changes), or the
/// directory of an active snapshot without parents. Read-only mounts (views of committed
/// snapshots) are refused. The error text is for the host.
pub(crate) fn writable_view(mount: &RootfsMount) -> Result<View, String> {
    let absolute = |dir: &str| dir.starts_with('/') && !dir.contains(['\0', ',', ':']);
    let read_only = mount.options.iter().any(|option| option == "ro");
    match mount.r#type.as_str() {
        "bind" | "rbind" if !read_only && absolute(&mount.source) => {
            Ok(View::Directory(mount.source.clone()))
        }
        "overlay" if !read_only => {
            let option = |key: &str| {
                mount
                    .options
                    .iter()
                    .find_map(|option| option.strip_prefix(key)?.strip_prefix('='))
            };
            let lower = option("lowerdir").ok_or("overlay mount without lowerdir")?;
            let upper = option("upperdir").ok_or("overlay mount without upperdir")?;
            let work = option("workdir").ok_or("overlay mount without workdir")?;
            if !lower.split(':').all(absolute) || !absolute(upper) || !absolute(work) {
                return Err(format!(
                    "invalid overlay layers: lowerdir={lower:?}, upperdir={upper:?}, workdir={work:?}"
                ));
            }
            Ok(View::Overlay {
                options: mount.options.join(","),
            })
        }
        other => Err(format!(
            "not a writable root file system mount: {other:?} from {:?}",
            mount.source
        )),
    }
}

#[cfg(target_os = "linux")]
pub use self::linux::{read, with_view, with_writable_view};

#[cfg(target_os = "linux")]
mod linux {
    use std::fs::File;
    use std::io::Read as _;
    use std::os::fd::OwnedFd;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use hafen_guest_api::MAX_ROOTFS_FILE_LEN;
    use hafen_guest_api::v1::RootfsFile;
    use nix::errno::Errno;
    use nix::fcntl::{OFlag, OpenHow, ResolveFlag, open, openat2};
    use nix::mount::{MntFlags, MsFlags, mount, umount2};
    use nix::sys::stat::{Mode, SFlag, fstat};

    use super::{Plan, ReadError, View};

    /// Reads the planned files: `None` content for a path that is missing or not a regular
    /// file.
    pub fn read(plan: &Plan) -> Result<Vec<RootfsFile>, ReadError> {
        with_view(&plan.view, |root| read_in(root, &plan.paths))
    }

    /// Runs `f` on the root directory of `view`: mounted read-only in a private directory for
    /// the time of the call, or the snapshot directory itself.
    pub fn with_view<T>(
        view: &View,
        f: impl FnOnce(&Path) -> Result<T, ReadError>,
    ) -> Result<T, ReadError> {
        with_mounted(view, MsFlags::MS_RDONLY, f)
    }

    /// Runs `f` on the root directory of a [`writable_view`](super::writable_view): the overlay
    /// mounted writable (without setuid, devices or execution) in a private directory for the
    /// time of the call, or the snapshot directory itself.
    pub fn with_writable_view<T>(
        view: &View,
        f: impl FnOnce(&Path) -> Result<T, ReadError>,
    ) -> Result<T, ReadError> {
        with_mounted(view, MsFlags::empty(), f)
    }

    fn with_mounted<T>(
        view: &View,
        flags: MsFlags,
        f: impl FnOnce(&Path) -> Result<T, ReadError>,
    ) -> Result<T, ReadError> {
        match view {
            View::Directory(dir) => f(Path::new(dir)),
            View::Overlay { options } => {
                let target = mount_point()?;
                let mounted = mount(
                    Some("overlay"),
                    &target,
                    Some("overlay"),
                    flags | MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC,
                    Some(options.as_str()),
                )
                .map_err(system("mounting the root file system"));
                let result = mounted.and_then(|()| {
                    let result = f(&target);
                    if let Err(error) = umount2(&target, MntFlags::MNT_DETACH) {
                        tracing::warn!(%error, target = %target.display(), "cannot unmount");
                    }
                    result
                });
                if let Err(error) = std::fs::remove_dir(&target) {
                    tracing::warn!(%error, target = %target.display(), "cannot remove");
                }
                result
            }
        }
    }

    /// A new, empty directory to mount the view on.
    fn mount_point() -> Result<PathBuf, ReadError> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let dir = PathBuf::from(format!(
                "/run/hafen-rootfs-{}",
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match std::fs::create_dir(&dir) {
                Ok(()) => return Ok(dir),
                // Left over from an earlier read that could not clean up.
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(ReadError::System(format!(
                        "cannot create {}: {error}",
                        dir.display()
                    )));
                }
            }
        }
    }

    fn read_in(root: &Path, paths: &[String]) -> Result<Vec<RootfsFile>, ReadError> {
        let root = open(
            root,
            OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(system("opening the root file system"))?;
        paths.iter().map(|path| read_file(&root, path)).collect()
    }

    fn read_file(root: &OwnedFd, path: &str) -> Result<RootfsFile, ReadError> {
        let how = OpenHow::new()
            .flags(OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK | OFlag::O_NOCTTY)
            .resolve(
                ResolveFlag::RESOLVE_IN_ROOT
                    | ResolveFlag::RESOLVE_NO_MAGICLINKS
                    | ResolveFlag::RESOLVE_NO_XDEV,
            );
        let missing = RootfsFile {
            found: false,
            content: Vec::new(),
        };
        let fd = match openat2(root, path, how) {
            Ok(fd) => fd,
            Err(Errno::ENOENT | Errno::ENOTDIR | Errno::ELOOP | Errno::EXDEV) => {
                return Ok(missing);
            }
            Err(errno) => return Err(ReadError::System(format!("cannot open {path}: {errno}"))),
        };
        let stat = fstat(&fd).map_err(system("fstat"))?;
        if SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT != SFlag::S_IFREG {
            return Ok(missing);
        }
        let limit = u64::try_from(MAX_ROOTFS_FILE_LEN).unwrap_or(u64::MAX);
        let mut content = Vec::new();
        File::from(fd)
            .take(limit + 1)
            .read_to_end(&mut content)
            .map_err(|error| ReadError::System(format!("cannot read {path}: {error}")))?;
        if content.len() > MAX_ROOTFS_FILE_LEN {
            return Err(ReadError::TooLarge {
                path: format!("/{path}"),
            });
        }
        Ok(RootfsFile {
            found: true,
            content,
        })
    }

    fn system(what: &'static str) -> impl Fn(Errno) -> ReadError {
        move |errno| ReadError::System(format!("{what} failed: {errno}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn overlay(options: &[&str]) -> RootfsMount {
        RootfsMount {
            r#type: "overlay".to_owned(),
            source: "overlay".to_owned(),
            options: options.iter().map(|&o| o.to_owned()).collect(),
        }
    }

    fn request(mounts: Vec<RootfsMount>, paths: &[&str]) -> ReadRootfsFilesRequest {
        ReadRootfsFilesRequest {
            mounts,
            paths: paths.iter().map(|&p| p.to_owned()).collect(),
        }
    }

    #[test]
    fn active_overlay_becomes_a_read_only_stack_with_the_upper_layer_on_top() {
        let mount = overlay(&[
            "index=off",
            "workdir=/s/9/work",
            "upperdir=/s/9/fs",
            "lowerdir=/s/2/fs:/s/1/fs",
            "volatile",
        ]);
        let plan = plan(&request(vec![mount], &["/etc/passwd", "/etc/group"])).expect("plan");
        assert_eq!(
            plan,
            Plan {
                view: View::Overlay {
                    options: "lowerdir=/s/9/fs:/s/2/fs:/s/1/fs,index=off".to_owned()
                },
                paths: vec!["etc/passwd".to_owned(), "etc/group".to_owned()],
            }
        );
    }

    #[test]
    fn read_only_overlay_keeps_its_layers() {
        let plan = plan(&request(
            vec![overlay(&["ro", "lowerdir=/s/2/fs:/s/1/fs"])],
            &["/etc/passwd"],
        ))
        .expect("plan");
        assert_eq!(
            plan.view,
            View::Overlay {
                options: "lowerdir=/s/2/fs:/s/1/fs".to_owned()
            }
        );
    }

    #[test]
    fn bind_mount_is_read_in_place() {
        let bind = RootfsMount {
            r#type: "bind".to_owned(),
            source: "/s/1/fs".to_owned(),
            options: vec!["rbind".to_owned(), "rw".to_owned()],
        };
        let plan = plan(&request(vec![bind], &["/etc/passwd"])).expect("plan");
        assert_eq!(plan.view, View::Directory("/s/1/fs".to_owned()));
    }

    #[test]
    fn writable_view_mounts_the_active_overlay_as_it_is() {
        let options = [
            "index=off",
            "workdir=/s/9/work",
            "upperdir=/s/9/fs",
            "lowerdir=/s/2/fs:/s/1/fs",
        ];
        assert_eq!(
            writable_view(&overlay(&options)),
            Ok(View::Overlay {
                options: options.join(","),
            })
        );
        let bind = RootfsMount {
            r#type: "bind".to_owned(),
            source: "/s/1/fs".to_owned(),
            options: vec!["rbind".to_owned(), "rw".to_owned()],
        };
        assert_eq!(
            writable_view(&bind),
            Ok(View::Directory("/s/1/fs".to_owned()))
        );
    }

    #[test]
    fn writable_view_refuses_read_only_and_incomplete_mounts() {
        for (mount, expected) in [
            (
                overlay(&["ro", "lowerdir=/s/2/fs:/s/1/fs"]),
                "not a writable",
            ),
            (overlay(&["lowerdir=/s/2/fs:/s/1/fs"]), "without upperdir"),
            (
                overlay(&["upperdir=/s/9/fs", "lowerdir=/s/1/fs"]),
                "without workdir",
            ),
            (
                overlay(&["upperdir=/s/9/fs", "workdir=/s/9/work"]),
                "without lowerdir",
            ),
            (
                overlay(&["upperdir=s/9/fs", "workdir=/s/9/work", "lowerdir=/s/1/fs"]),
                "invalid overlay layers",
            ),
            (
                overlay(&["upperdir=/s/9/fs:/x", "workdir=/w", "lowerdir=/s/1/fs"]),
                "invalid overlay layers",
            ),
            (
                RootfsMount {
                    r#type: "bind".to_owned(),
                    source: "/s/1/fs".to_owned(),
                    options: vec!["rbind".to_owned(), "ro".to_owned()],
                },
                "not a writable",
            ),
            (
                RootfsMount {
                    r#type: "tmpfs".to_owned(),
                    ..RootfsMount::default()
                },
                "not a writable",
            ),
        ] {
            let error = writable_view(&mount).expect_err(expected);
            assert!(error.contains(expected), "{error} (expected {expected})");
        }
    }

    #[test]
    fn rejects_what_it_cannot_read_safely() {
        let ok = || overlay(&["lowerdir=/s/1/fs:/s/0/fs"]);
        for (request, expected) in [
            (request(vec![], &["/etc/passwd"]), "exactly one"),
            (request(vec![ok(), ok()], &["/etc/passwd"]), "exactly one"),
            (request(vec![ok()], &["etc/passwd"]), "absolute"),
            (request(vec![ok()], &["/"]), "absolute"),
            (request(vec![ok()], &["/a\0b"]), "absolute"),
            (request(vec![ok()], &["/a"; 9]), "at most"),
            (
                request(vec![overlay(&["upperdir=/u"])], &["/etc/passwd"]),
                "without lowerdir",
            ),
            (
                request(vec![overlay(&["lowerdir=s/1:/s/0"])], &["/etc/passwd"]),
                "invalid overlay layers",
            ),
            (
                request(
                    vec![overlay(&["lowerdir=/s/1,upperdir=/x:/s/0"])],
                    &["/etc/passwd"],
                ),
                "invalid overlay layers",
            ),
            (
                request(
                    vec![RootfsMount {
                        r#type: "tmpfs".to_owned(),
                        ..RootfsMount::default()
                    }],
                    &["/etc/passwd"],
                ),
                "unsupported",
            ),
        ] {
            let error = plan(&request).expect_err(expected);
            assert!(error.contains(expected), "{error} (expected {expected})");
        }
    }
}

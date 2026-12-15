//! Creating a container's missing working directory (`MakeWorkdir`).
//!
//! Docker creates the working directory in the container's root file system before the process
//! starts (`SetupWorkingDirectory` in Moby): the path is cleaned, symbolic links are resolved
//! inside the root file system, and every missing directory is created with mode 0755 and owned by
//! root; existing directories keep their owner and mode. Volumes and bind mounts are not mounted at
//! that point and are never touched. [`plan`] checks the request (pure logic, tested on the host);
//! [`make`] mounts the container's root file system writable ([`rootfs::with_writable_view`],
//! changes land in the container's own layer only), resolves the path inside it with `openat2`
//! (`RESOLVE_IN_ROOT`) and creates what is missing below the deepest existing directory (Linux
//! only).
//!
//! [`rootfs::with_writable_view`]: crate::rootfs

use hafen_guest_api::v1::MakeWorkdirRequest;

use crate::rootfs::{self, View};

/// Longest working directory accepted (Linux's `PATH_MAX`).
const MAX_PATH_LEN: usize = 4096;

/// A checked `MakeWorkdir` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub view: View,
    /// The cleaned path's components, relative to the root; empty for `/`.
    pub components: Vec<String>,
}

/// What [`make`] found or did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The directory existed already.
    Exists,
    /// At least one missing directory was created.
    Created,
    /// The path or one of its parents is not a directory.
    NotADirectory,
}

/// Checks `request`. The error text is for the host.
pub fn plan(request: &MakeWorkdirRequest) -> Result<Plan, String> {
    let path = &request.path;
    if !path.starts_with('/') || path.contains('\0') || path.len() > MAX_PATH_LEN {
        return Err(format!("not an absolute working directory: {path:?}"));
    }
    let [mount] = request.mounts.as_slice() else {
        return Err(format!(
            "expected exactly one root file system mount, got {}",
            request.mounts.len()
        ));
    };
    Ok(Plan {
        view: rootfs::writable_view(mount)?,
        components: clean(path),
    })
}

/// The components of absolute `path` after Go's `filepath.Clean`: empty and `.` components
/// dropped, `..` removes the one before it and stays at the root.
fn clean(path: &str) -> Vec<String> {
    let mut components: Vec<String> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                components.pop();
            }
            name => components.push(name.to_owned()),
        }
    }
    components
}

#[cfg(target_os = "linux")]
pub use self::linux::make;

#[cfg(target_os = "linux")]
mod linux {
    use std::os::fd::OwnedFd;
    use std::path::Path;

    use nix::errno::Errno;
    use nix::fcntl::{OFlag, OpenHow, ResolveFlag, open, openat2};
    use nix::sys::stat::{Mode, SFlag, fstat, mkdirat};

    use super::{Outcome, Plan};
    use crate::rootfs::{self, ReadError};

    /// Creates the planned working directory if it is missing.
    pub fn make(plan: &Plan) -> Result<Outcome, ReadError> {
        if plan.components.is_empty() {
            return Ok(Outcome::Exists);
        }
        rootfs::with_writable_view(&plan.view, |root| make_in(root, &plan.components, ROOT))
    }

    /// Owner (user, group) of every new directory: root, as Moby's `MkdirAllAndChown` with the
    /// daemon's root pair (no user namespaces).
    const ROOT: (u32, u32) = (0, 0);

    /// Symbolic links resolve inside the root, never through `/proc` magic links or onto
    /// another mount.
    fn in_root() -> ResolveFlag {
        ResolveFlag::RESOLVE_IN_ROOT
            | ResolveFlag::RESOLVE_NO_MAGICLINKS
            | ResolveFlag::RESOLVE_NO_XDEV
    }

    fn make_in(
        root: &Path,
        components: &[String],
        owner: (u32, u32),
    ) -> Result<Outcome, ReadError> {
        let root = open(
            root,
            OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(system("opening the root file system"))?;
        let mut parent: Option<OwnedFd> = None;
        for depth in 0..components.len() {
            let prefix = components[..=depth].join("/");
            let how = OpenHow::new()
                .flags(OFlag::O_PATH | OFlag::O_CLOEXEC)
                .resolve(in_root());
            match openat2(&root, prefix.as_str(), how) {
                Ok(fd) => {
                    if !is_dir(&fd)? {
                        return Ok(Outcome::NotADirectory);
                    }
                    parent = Some(fd);
                }
                Err(Errno::ENOENT) => {
                    let parent = parent.as_ref().unwrap_or(&root);
                    return create(parent, &components[depth..], owner);
                }
                Err(Errno::ENOTDIR) => return Ok(Outcome::NotADirectory),
                Err(errno) => {
                    return Err(ReadError::System(format!(
                        "cannot resolve /{prefix}: {errno}"
                    )));
                }
            }
        }
        Ok(Outcome::Exists)
    }

    /// Creates `names` as a chain of new directories below `parent`, each owned by `owner` with
    /// mode 0755 (with the guest's umask of 022, as Moby's `os.MkdirAll`). Each new directory
    /// is opened without following symbolic links before the next one goes into it.
    fn create(parent: &OwnedFd, names: &[String], owner: (u32, u32)) -> Result<Outcome, ReadError> {
        let mut current: Option<OwnedFd> = None;
        for name in names {
            let dir = current.as_ref().unwrap_or(parent);
            match mkdirat(dir, name.as_str(), Mode::from_bits_truncate(0o755)) {
                Ok(()) => {}
                // A name that exists but did not resolve: a symbolic link to a missing target.
                // Moby would follow it textually; refuse instead of creating outside the path.
                Err(Errno::EEXIST) => {
                    return Err(ReadError::System(format!(
                        "cannot create the working directory: {name} is a symbolic link to a \
                         missing directory"
                    )));
                }
                Err(errno) => {
                    return Err(ReadError::System(format!("cannot create {name}: {errno}")));
                }
            }
            let how = OpenHow::new()
                .flags(OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC)
                .resolve(
                    ResolveFlag::RESOLVE_BENEATH
                        | ResolveFlag::RESOLVE_NO_SYMLINKS
                        | ResolveFlag::RESOLVE_NO_XDEV,
                );
            let fd = openat2(dir, name.as_str(), how).map_err(system("opening a new directory"))?;
            // Only new directories change owner (`WithOnlyNew`).
            std::os::unix::fs::fchown(&fd, Some(owner.0), Some(owner.1)).map_err(|error| {
                ReadError::System(format!("cannot change the owner of {name}: {error}"))
            })?;
            current = Some(fd);
        }
        Ok(Outcome::Created)
    }

    fn is_dir(fd: &OwnedFd) -> Result<bool, ReadError> {
        let stat = fstat(fd).map_err(system("fstat"))?;
        Ok(SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT == SFlag::S_IFDIR)
    }

    fn system(what: &'static str) -> impl Fn(Errno) -> ReadError {
        move |errno| ReadError::System(format!("{what} failed: {errno}"))
    }

    #[cfg(test)]
    mod tests {
        use std::fs;
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};
        use std::path::PathBuf;

        use super::*;

        /// A scratch root file system: `srv/` (mode 0700), a file `file`, `link` → `/srv`,
        /// `dotdot` → `../../..`, `dangling` → `/missing/target`. Owned by whoever runs the test.
        struct Root {
            dir: PathBuf,
            owner: (u32, u32),
        }

        impl Root {
            fn new(name: &str) -> Self {
                let dir = std::env::temp_dir()
                    .join(format!("hafen-workdir-{name}-{}", std::process::id()));
                let _ = fs::remove_dir_all(&dir);
                fs::create_dir_all(dir.join("srv")).unwrap();
                fs::set_permissions(dir.join("srv"), fs::Permissions::from_mode(0o700)).unwrap();
                fs::write(dir.join("file"), b"").unwrap();
                symlink("/srv", dir.join("link")).unwrap();
                symlink("../../..", dir.join("dotdot")).unwrap();
                symlink("/missing/target", dir.join("dangling")).unwrap();
                let meta = fs::metadata(&dir).unwrap();
                Self {
                    owner: (meta.uid(), meta.gid()),
                    dir,
                }
            }

            fn make(&self, path: &str) -> Result<Outcome, ReadError> {
                let components = super::super::clean(path);
                make_in(&self.dir, &components, self.owner)
            }
        }

        impl Drop for Root {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.dir);
            }
        }

        #[test]
        fn creates_missing_directories_with_mode_0755() {
            let root = Root::new("create");
            assert_eq!(root.make("/new/subfolder").unwrap(), Outcome::Created);
            for dir in ["new", "new/subfolder"] {
                let meta = fs::metadata(root.dir.join(dir)).unwrap();
                assert!(meta.is_dir(), "{dir}");
                assert_eq!(meta.mode() & 0o7777, 0o755, "{dir}");
                assert_eq!((meta.uid(), meta.gid()), root.owner, "{dir}");
            }
            assert_eq!(root.make("/new/subfolder").unwrap(), Outcome::Exists);
            assert_eq!(
                root.make("/srv/../new/./subfolder/").unwrap(),
                Outcome::Exists
            );
        }

        #[test]
        fn existing_directories_keep_their_mode() {
            let root = Root::new("keep");
            assert_eq!(root.make("/srv").unwrap(), Outcome::Exists);
            assert_eq!(root.make("/srv/app").unwrap(), Outcome::Created);
            let srv = fs::metadata(root.dir.join("srv")).unwrap();
            assert_eq!(srv.mode() & 0o7777, 0o700);
        }

        #[test]
        fn symbolic_links_resolve_inside_the_root() {
            let root = Root::new("links");
            // `/link` → `/srv` is the root's `srv`, not the guest's.
            assert_eq!(root.make("/link/app").unwrap(), Outcome::Created);
            assert!(root.dir.join("srv/app").is_dir());
            // `..` through a link stops at the root.
            assert_eq!(root.make("/dotdot/escaped").unwrap(), Outcome::Created);
            assert!(root.dir.join("escaped").is_dir());
            // A link to a missing target is refused, nothing is created outside.
            let error = root.make("/dangling/x").unwrap_err();
            assert!(error.to_string().contains("symbolic link"), "{error}");
            assert!(!root.dir.join("missing").exists());
            assert!(!Path::new("/missing/target").exists());
        }

        #[test]
        fn files_on_the_path_are_not_directories() {
            let root = Root::new("file");
            assert_eq!(root.make("/file").unwrap(), Outcome::NotADirectory);
            assert_eq!(root.make("/file/sub").unwrap(), Outcome::NotADirectory);
            assert!(fs::metadata(root.dir.join("file")).unwrap().is_file());
        }
    }
}

#[cfg(test)]
mod tests {
    use hafen_guest_api::v1::RootfsMount;

    use super::*;

    fn active() -> RootfsMount {
        RootfsMount {
            r#type: "overlay".to_owned(),
            source: "overlay".to_owned(),
            options: vec![
                "index=off".to_owned(),
                "workdir=/s/9/work".to_owned(),
                "upperdir=/s/9/fs".to_owned(),
                "lowerdir=/s/1/fs".to_owned(),
            ],
        }
    }

    fn request(path: &str) -> MakeWorkdirRequest {
        MakeWorkdirRequest {
            mounts: vec![active()],
            path: path.to_owned(),
        }
    }

    #[test]
    fn cleans_the_path_as_go_does() {
        for (path, expected) in [
            ("/", &[][..]),
            ("/new/subfolder", &["new", "subfolder"][..]),
            ("//a/./b//", &["a", "b"][..]),
            ("/a/../b", &["b"][..]),
            ("/../../etc", &["etc"][..]),
            ("/a/b/../../..", &[][..]),
            ("/a/.../b", &["a", "...", "b"][..]),
        ] {
            let plan = plan(&request(path)).expect(path);
            assert_eq!(plan.components, expected, "{path}");
        }
    }

    #[test]
    fn mounts_the_container_layer_writable() {
        let plan = plan(&request("/srv")).expect("plan");
        assert_eq!(
            plan.view,
            View::Overlay {
                options: "index=off,workdir=/s/9/work,upperdir=/s/9/fs,lowerdir=/s/1/fs".to_owned()
            }
        );
    }

    #[test]
    fn rejects_what_it_cannot_create_safely() {
        let long = format!("/{}", "a".repeat(MAX_PATH_LEN));
        for (request, expected) in [
            (request("relative/dir"), "not an absolute"),
            (request(""), "not an absolute"),
            (request("/a\0b"), "not an absolute"),
            (request(&long), "not an absolute"),
            (
                MakeWorkdirRequest {
                    mounts: vec![],
                    path: "/srv".to_owned(),
                },
                "exactly one",
            ),
            (
                MakeWorkdirRequest {
                    mounts: vec![RootfsMount {
                        r#type: "overlay".to_owned(),
                        source: "overlay".to_owned(),
                        options: vec!["ro".to_owned(), "lowerdir=/s/1/fs".to_owned()],
                    }],
                    path: "/srv".to_owned(),
                },
                "not a writable",
            ),
        ] {
            let error = plan(&request).expect_err(expected);
            assert!(error.contains(expected), "{error} (expected {expected})");
        }
    }
}

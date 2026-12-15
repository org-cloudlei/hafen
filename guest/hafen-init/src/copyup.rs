//! Copying image content into a new volume (`CopyUp`).
//!
//! When a container mounts an empty volume at a path that has content in its image, Docker copies
//! that content into the volume first (`copyExistingContents` in Moby): files, directories,
//! symbolic links, device nodes and FIFOs with their ownership, modes and times, and then the
//! ownership and mode of the directory itself (also when it is empty). [`plan`] checks the request
//! (pure logic, tested on the host); [`copy`] mounts the container's root file system read-only
//! ([`rootfs::with_view`](crate::rootfs)), resolves the path inside it and copies (Linux only).
//!
//! Not copied, as in a plain `cp -a` without them: extended attributes, and hard links (each
//! link becomes its own file).

use hafen_guest_api::v1::CopyUpRequest;

use crate::rootfs::{self, View};

/// A checked `CopyUp` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub view: View,
    /// The directory inside the root file system, relative to it.
    pub path: String,
    /// The guest directory to copy into.
    pub target: String,
}

/// Checks `request`. The error text is for the host.
pub fn plan(request: &CopyUpRequest) -> Result<Plan, String> {
    let path = request
        .path
        .strip_prefix('/')
        .filter(|rest| !rest.is_empty() && !rest.contains('\0'))
        .ok_or_else(|| format!("not an absolute directory below /: {:?}", request.path))?;
    let target = &request.target;
    let clean_target = target.starts_with('/')
        && target != "/"
        && !target.contains('\0')
        && target.split('/').all(|part| part != "." && part != "..");
    if !clean_target {
        return Err(format!("invalid copy-up target: {target:?}"));
    }
    let [mount] = request.mounts.as_slice() else {
        return Err(format!(
            "expected exactly one root file system mount, got {}",
            request.mounts.len()
        ));
    };
    Ok(Plan {
        view: rootfs::view(mount)?,
        path: path.to_owned(),
        target: target.clone(),
    })
}

#[cfg(target_os = "linux")]
pub use self::linux::copy;

#[cfg(target_os = "linux")]
mod linux {
    use std::fs::{self, Metadata};
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _, PermissionsExt as _};
    use std::path::{Path, PathBuf};

    use nix::errno::Errno;
    use nix::fcntl::{AT_FDCWD, OFlag, OpenHow, ResolveFlag, open, openat2};
    use nix::sys::stat::{Mode, SFlag, UtimensatFlags, mknod, utimensat};
    use nix::sys::time::TimeSpec;

    use super::Plan;
    use crate::rootfs::{ReadError, with_view};

    /// Copies as planned. Returns whether anything was copied: `false` if the path is missing in
    /// the root file system or not a directory, or if the target is not empty.
    pub fn copy(plan: &Plan) -> Result<bool, ReadError> {
        with_view(&plan.view, |root| {
            let root = open(
                root,
                OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
                Mode::empty(),
            )
            .map_err(|errno| system("opening the root file system", errno))?;
            let how = OpenHow::new()
                .flags(OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC)
                .resolve(
                    ResolveFlag::RESOLVE_IN_ROOT
                        | ResolveFlag::RESOLVE_NO_MAGICLINKS
                        | ResolveFlag::RESOLVE_NO_XDEV,
                );
            let source = match openat2(&root, plan.path.as_str(), how) {
                Ok(fd) => fd,
                Err(Errno::ENOENT | Errno::ENOTDIR | Errno::ELOOP | Errno::EXDEV) => {
                    return Ok(false);
                }
                Err(errno) => return Err(system(&format!("opening /{}", plan.path), errno)),
            };
            // Below the resolved directory, entries are walked without following links.
            let source_dir = PathBuf::from(format!("/proc/self/fd/{}", source.as_raw_fd()));
            let target = Path::new(&plan.target);
            let mut entries = fs::read_dir(target).map_err(io(target))?;
            if entries.next().is_some() {
                return Ok(false);
            }
            copy_entries(&source_dir, target)?;
            let meta = fs::metadata(&source_dir).map_err(io(&source_dir))?;
            set_attributes(target, &meta)?;
            Ok(true)
        })
    }

    fn copy_entries(source: &Path, target: &Path) -> Result<(), ReadError> {
        for entry in fs::read_dir(source).map_err(io(source))? {
            let entry = entry.map_err(io(source))?;
            let from = entry.path();
            let to = target.join(entry.file_name());
            let meta = fs::symlink_metadata(&from).map_err(io(&from))?;
            let kind = meta.file_type();
            if kind.is_dir() {
                fs::create_dir(&to).map_err(io(&to))?;
                copy_entries(&from, &to)?;
            } else if kind.is_file() {
                fs::copy(&from, &to).map_err(io(&to))?;
            } else if kind.is_symlink() {
                let link = fs::read_link(&from).map_err(io(&from))?;
                std::os::unix::fs::symlink(link, &to).map_err(io(&to))?;
            } else if kind.is_fifo() || kind.is_char_device() || kind.is_block_device() {
                let node = if kind.is_fifo() {
                    SFlag::S_IFIFO
                } else if kind.is_char_device() {
                    SFlag::S_IFCHR
                } else {
                    SFlag::S_IFBLK
                };
                mknod(
                    &to,
                    node,
                    Mode::from_bits_truncate(meta.mode() & 0o7777),
                    meta.rdev(),
                )
                .map_err(|errno| system(&format!("creating {}", to.display()), errno))?;
            } else {
                // Sockets belong to a running process; Docker skips them, too.
                continue;
            }
            set_attributes(&to, &meta)?;
        }
        Ok(())
    }

    /// Ownership, then mode (a `chown` clears set-user-ID bits), then times of `meta` on `path`.
    fn set_attributes(path: &Path, meta: &Metadata) -> Result<(), ReadError> {
        std::os::unix::fs::lchown(path, Some(meta.uid()), Some(meta.gid())).map_err(io(path))?;
        if !meta.file_type().is_symlink() {
            fs::set_permissions(path, fs::Permissions::from_mode(meta.mode() & 0o7777))
                .map_err(io(path))?;
        }
        let atime = TimeSpec::new(meta.atime(), meta.atime_nsec());
        let mtime = TimeSpec::new(meta.mtime(), meta.mtime_nsec());
        utimensat(
            AT_FDCWD,
            path,
            &atime,
            &mtime,
            UtimensatFlags::NoFollowSymlink,
        )
        .map_err(|errno| system(&format!("setting the times of {}", path.display()), errno))
    }

    fn io(path: &Path) -> impl Fn(std::io::Error) -> ReadError + '_ {
        move |error| ReadError::System(format!("{}: {error}", path.display()))
    }

    fn system(what: &str, errno: Errno) -> ReadError {
        ReadError::System(format!("{what} failed: {errno}"))
    }
}

#[cfg(test)]
mod tests {
    use hafen_guest_api::v1::RootfsMount;

    use super::*;

    fn request(path: &str, target: &str) -> CopyUpRequest {
        CopyUpRequest {
            mounts: vec![RootfsMount {
                r#type: "overlay".to_owned(),
                source: "overlay".to_owned(),
                options: vec![
                    "upperdir=/s/9/fs".to_owned(),
                    "workdir=/s/9/work".to_owned(),
                    "lowerdir=/s/1/fs".to_owned(),
                ],
            }],
            path: path.to_owned(),
            target: target.to_owned(),
        }
    }

    #[test]
    fn plans_a_read_only_view_and_a_relative_path() {
        let plan = plan(&request("/var/lib/data", "/var/lib/v/fs")).expect("plan");
        assert_eq!(
            plan,
            Plan {
                view: View::Overlay {
                    options: "lowerdir=/s/9/fs:/s/1/fs".to_owned()
                },
                path: "var/lib/data".to_owned(),
                target: "/var/lib/v/fs".to_owned(),
            }
        );
    }

    #[test]
    fn rejects_bad_paths_and_targets() {
        for (path, target, expected) in [
            ("data", "/v", "absolute"),
            ("/", "/v", "absolute"),
            ("/a\0b", "/v", "absolute"),
            ("/data", "v", "target"),
            ("/data", "/", "target"),
            ("/data", "/v/../etc", "target"),
            ("/data", "/v/./x", "target"),
        ] {
            let error = plan(&request(path, target)).expect_err(expected);
            assert!(error.contains(expected), "{error} (expected {expected})");
        }
        let mut no_mount = request("/data", "/v");
        no_mount.mounts.clear();
        assert!(
            plan(&no_mount)
                .expect_err("no mount")
                .contains("exactly one")
        );
    }
}

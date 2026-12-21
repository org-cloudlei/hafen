//! Container file system archives for the host (`ARCHIVE_PORT`): Docker's `docker cp`
//! (`HEAD`, `GET` and `PUT /containers/{id}/archive`).
//!
//! The container's files exist only in the guest, so the guest does the work Moby does in
//! `daemon/archive_unix.go`. Every connection is one operation on its own thread:
//!
//! 1. [`plan`] checks the host's `ArchiveRequest` (pure logic, tested on the host).
//! 2. `view` gives the thread a mount namespace of its own (gone when the thread ends, so nothing
//!    leaks into the guest) and builds the container's view in it, as Moby's `openContainerFS`
//!    does: the root file system (the task's mounted overlay while it exists, otherwise the
//!    container's snapshot mounted writable) plus its volumes, bind mounts and network files,
//!    each on its destination resolved inside the root. Mounts are `nosuid` and `nodev`.
//! 3. `fs` resolves paths inside that root only: `openat2` with `RESOLVE_IN_ROOT`, or one
//!    component at a time relative to an open directory with `O_NOFOLLOW`. Symbolic links,
//!    absolute ones and `..` never leave the container, whatever the container changes meanwhile.
//! 4. `pack` streams the path as a tar ([`tar`], Moby's names and headers), `unpack` extracts
//!    one with Moby's `archive.Untar` rules (breakout checks for names and links, ownership,
//!    `copyUIDGID`, `noOverwriteDirNonDir`). Neither holds more than one chunk in memory.
//!
//! The pure parts ([`paths`], [`tar`], [`owner`], [`plan`]) are tested on the host; the rest is
//! Linux only.

pub mod owner;
pub mod paths;
pub mod tar;

#[cfg(target_os = "linux")]
mod fs;
#[cfg(target_os = "linux")]
mod pack;
#[cfg(target_os = "linux")]
mod session;
#[cfg(target_os = "linux")]
mod unpack;
#[cfg(target_os = "linux")]
mod view;

#[cfg(target_os = "linux")]
pub use self::session::Sessions;

use hafen_guest_api::archive::{MAX_MOUNTS, MAX_PATH_LEN, is_container_id};
use hafen_guest_api::v1::{ArchiveErrorKind, ArchiveOperation, ArchiveRequest};

use crate::rootfs::{self, View};

/// What the request asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Operation {
    Stat,
    Get,
    Put(PutOptions),
}

/// How a `PUT` extracts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PutOptions {
    /// Never replace a directory with a non-directory or the other way round.
    pub no_overwrite_dir_non_dir: bool,
    /// `copyUIDGID` with a `Config.User`: every entry is owned by that user instead of the
    /// archive's owner.
    pub owner: Option<String>,
    /// The root file system is read-only (`--read-only`).
    pub readonly_rootfs: bool,
}

/// A checked mount of the view.
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent mount options, as in the protocol"
)]
pub struct MountPlan {
    pub source: Vec<u8>,
    pub destination: Vec<u8>,
    pub read_only: bool,
    pub recursive: bool,
    /// A Docker mount point (volume or bind): decides whether `PUT` may write below it.
    pub mount_point: bool,
    /// Skip it if the source is missing.
    pub optional: bool,
    /// A volume's subpath: relative and clean, resolved inside `source` as
    /// [`subpath::resolve`](crate::subpath) does. Empty for `source` itself.
    pub subpath: String,
}

/// A checked request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub operation: Operation,
    pub container_id: String,
    /// The container's snapshot, for a container whose task has no root file system mounted.
    pub rootfs: View,
    pub mounts: Vec<MountPlan>,
    /// The path as the client sent it.
    pub path: Vec<u8>,
}

/// Why an operation failed, with the kind Docker reports it as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub kind: ArchiveErrorKind,
    pub message: String,
}

impl Failure {
    #[must_use]
    pub fn not_found(message: impl Into<String>) -> Self {
        Self {
            kind: ArchiveErrorKind::NotFound,
            message: message.into(),
        }
    }

    #[must_use]
    pub fn invalid(message: impl Into<String>) -> Self {
        Self {
            kind: ArchiveErrorKind::Invalid,
            message: message.into(),
        }
    }

    #[must_use]
    pub fn system(message: impl Into<String>) -> Self {
        Self {
            kind: ArchiveErrorKind::System,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// Checks `request`; the failure goes back to the host.
pub fn plan(request: &ArchiveRequest) -> Result<Plan, Failure> {
    let operation = match request.operation() {
        ArchiveOperation::Stat => Operation::Stat,
        ArchiveOperation::Get => Operation::Get,
        ArchiveOperation::Put => Operation::Put(PutOptions {
            no_overwrite_dir_non_dir: request.no_overwrite_dir_non_dir,
            owner: (request.copy_uid_gid && !request.user.is_empty()).then(|| request.user.clone()),
            readonly_rootfs: request.readonly_rootfs,
        }),
        ArchiveOperation::Unspecified => {
            return Err(Failure::system("archive request without an operation"));
        }
    };
    if !is_container_id(&request.container_id) {
        return Err(Failure::system(format!(
            "invalid container ID {:?}",
            request.container_id
        )));
    }
    let path = &request.path;
    if path.is_empty() || path.contains('\0') || path.len() > MAX_PATH_LEN {
        return Err(Failure::invalid(format!("invalid path {path:?}")));
    }
    let [mount] = request.rootfs.as_slice() else {
        return Err(Failure::system(format!(
            "expected exactly one root file system mount, got {}",
            request.rootfs.len()
        )));
    };
    let rootfs = rootfs::writable_view(mount).map_err(Failure::system)?;
    if request.mounts.len() > MAX_MOUNTS {
        return Err(Failure::system(format!(
            "at most {MAX_MOUNTS} mounts, got {}",
            request.mounts.len()
        )));
    }
    let absolute = |p: &str| p.starts_with('/') && !p.contains('\0') && p.len() <= MAX_PATH_LEN;
    let mounts = request
        .mounts
        .iter()
        .map(|mount| {
            if !absolute(&mount.source) || !absolute(&mount.destination) {
                return Err(Failure::system(format!(
                    "invalid mount {:?} on {:?}",
                    mount.source, mount.destination
                )));
            }
            if !mount.subpath.is_empty()
                && (mount.optional || !crate::subpath::is_clean_relative(&mount.subpath))
            {
                return Err(Failure::system(format!(
                    "invalid subpath {:?} of {:?}",
                    mount.subpath, mount.source
                )));
            }
            Ok(MountPlan {
                source: mount.source.as_bytes().to_vec(),
                destination: paths::clean(mount.destination.as_bytes()),
                read_only: mount.read_only,
                recursive: !mount.non_recursive,
                mount_point: mount.mount_point,
                optional: mount.optional,
                subpath: mount.subpath.clone(),
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Plan {
        operation,
        container_id: request.container_id.clone(),
        rootfs,
        mounts,
        path: path.as_bytes().to_vec(),
    })
}

/// Moby's `checkWritablePath`: may `PUT` write at `path` (absolute, resolved)? The deepest mount
/// point that contains it decides; outside every mount point the root file system does.
pub fn check_writable(
    mounts: &[MountPlan],
    readonly_rootfs: bool,
    path: &[u8],
) -> Result<(), Failure> {
    let path = paths::clean(path);
    let deepest = mounts
        .iter()
        .filter(|mount| mount.mount_point && paths::within(&mount.destination, &path))
        .max_by_key(|mount| mount.destination.len());
    match deepest {
        Some(mount) if mount.read_only => {
            Err(Failure::invalid("mounted volume is marked read-only"))
        }
        None if readonly_rootfs => Err(Failure::invalid("container rootfs is marked read-only")),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use hafen_guest_api::v1::{ArchiveMount, RootfsMount};

    use super::*;

    fn id() -> String {
        "ab".repeat(32)
    }

    fn request(operation: ArchiveOperation) -> ArchiveRequest {
        ArchiveRequest {
            operation: operation.into(),
            container_id: id(),
            rootfs: vec![RootfsMount {
                r#type: "overlay".to_owned(),
                source: "overlay".to_owned(),
                options: vec![
                    "lowerdir=/l".to_owned(),
                    "upperdir=/u".to_owned(),
                    "workdir=/w".to_owned(),
                ],
            }],
            mounts: vec![ArchiveMount {
                source: "/var/lib/v/fs".to_owned(),
                destination: "/data/".to_owned(),
                read_only: true,
                non_recursive: false,
                mount_point: true,
                optional: false,
                subpath: String::new(),
            }],
            path: "/etc/".to_owned(),
            ..ArchiveRequest::default()
        }
    }

    #[test]
    fn plans_each_operation() {
        let plan = plan(&request(ArchiveOperation::Get)).expect("plan");
        assert_eq!(plan.operation, Operation::Get);
        assert_eq!(plan.path, b"/etc/");
        assert_eq!(plan.mounts[0].destination, b"/data");
        assert!(plan.mounts[0].recursive);

        let mut put = request(ArchiveOperation::Put);
        put.copy_uid_gid = true;
        put.user = "app:staff".to_owned();
        put.readonly_rootfs = true;
        let Operation::Put(options) = super::plan(&put).expect("plan").operation else {
            panic!("not a put");
        };
        assert_eq!(options.owner.as_deref(), Some("app:staff"));
        assert!(options.readonly_rootfs);

        // `copyUIDGID` without a user keeps the archive's owners.
        put.user.clear();
        let Operation::Put(options) = super::plan(&put).expect("plan").operation else {
            panic!("not a put");
        };
        assert_eq!(options.owner, None);
    }

    #[test]
    fn refuses_malformed_requests() {
        let mut bad = request(ArchiveOperation::Stat);
        bad.container_id = "../x".to_owned();
        assert_eq!(plan(&bad).expect_err("id").kind, ArchiveErrorKind::System);
        let mut bad = request(ArchiveOperation::Stat);
        bad.path = String::new();
        assert_eq!(
            plan(&bad).expect_err("path").kind,
            ArchiveErrorKind::Invalid
        );
        let mut bad = request(ArchiveOperation::Stat);
        bad.mounts[0].destination = "relative".to_owned();
        assert!(plan(&bad).is_err());
        let mut bad = request(ArchiveOperation::Stat);
        bad.rootfs.clear();
        assert!(plan(&bad).is_err());
        let mut bad = request(ArchiveOperation::Unspecified);
        bad.operation = 0;
        assert!(plan(&bad).is_err());
    }

    fn mount(destination: &str, read_only: bool, mount_point: bool) -> MountPlan {
        MountPlan {
            source: b"/src".to_vec(),
            destination: destination.as_bytes().to_vec(),
            read_only,
            recursive: true,
            mount_point,
            optional: false,
            subpath: String::new(),
        }
    }

    #[test]
    fn writable_paths_follow_moby() {
        let mounts = [
            mount("/vol_ro", true, true),
            mount("/vol_ro/rw", false, true),
            mount("/etc/hosts", true, false),
        ];
        assert_eq!(
            check_writable(&mounts, false, b"/vol_ro/x")
                .expect_err("ro")
                .message,
            "mounted volume is marked read-only"
        );
        assert!(check_writable(&mounts, false, b"/vol_ro/rw/x").is_ok());
        assert!(check_writable(&mounts, true, b"/vol_ro/rw/.").is_ok());
        assert_eq!(
            check_writable(&mounts, true, b"/root")
                .expect_err("rootfs")
                .message,
            "container rootfs is marked read-only"
        );
        // Network files are no mount points; `/vol_rox` is not below `/vol_ro`.
        assert!(check_writable(&mounts, false, b"/etc/hosts").is_ok());
        assert!(check_writable(&mounts, false, b"/vol_rox").is_ok());
    }
}

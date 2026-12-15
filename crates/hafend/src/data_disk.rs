//! The persistent data disk: `~/.hafen/vm/data.img`, the guest's `/var/lib` (containerd's
//! images, snapshots and containers).
//!
//! On the first start, [`prepare`] clones the empty ext4 template (`data.ext4` from
//! `cargo xtask rootfs`, 1 GiB) with an APFS clone (`std::fs::copy` uses `clonefile` on macOS:
//! instant, and the clone stays sparse) and makes it as large as configured with `set_len`,
//! which only changes the apparent size. `hafen-init` grows the file system to the disk at
//! mount. A later, larger `--data-size` grows the image the same way; a smaller one is ignored,
//! since an image is never shrunk.
//!
//! An existing image is never replaced or reformatted. One that is not ext4 is not attached;
//! the VM then runs with container data in memory and `hafen status` reports why. [`prepare`]
//! holds a `flock` on the image while it works on it. While the VM runs, Virtualization.framework
//! holds its own exclusive lock on the attached image (a VM cannot start while anyone else holds
//! one), so a second `hafend` finds the image locked and does not attach it to a second VM.
//!
//! Save/restore: a saved VM state describes the disk as it was; the image must not change
//! between `save_state` and `restore_state`. `hafend` does not save VM states yet; whoever adds
//! that must keep the image (and its size) as it is while a state is saved.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use hafen_api::v1 as api;
use hafen_guest_api::v1 as guest;

/// The smallest size accepted: the template's.
pub(crate) const MIN_SIZE: u64 = GIB;

const GIB: u64 = 1 << 30;

/// Magic of an ext2/3/4 super block (`s_magic` at 1024 + 0x38, little-endian).
const EXT4_MAGIC: (usize, [u8; 2]) = (1024 + 0x38, [0x53, 0xef]);

/// Parses a size such as `64G`, `512M`, `1T` or `1073741824` (bytes); binary units, an optional
/// `B` or `iB` suffix, case-insensitive. At least [`MIN_SIZE`].
pub(crate) fn parse_size(text: &str) -> Result<u64, String> {
    let lower = text.trim().to_ascii_lowercase();
    let number = lower
        .strip_suffix("ib")
        .or_else(|| lower.strip_suffix('b'))
        .unwrap_or(&lower);
    let (digits, shift) = match number.as_bytes().last() {
        Some(b'k') => (&number[..number.len() - 1], 10),
        Some(b'm') => (&number[..number.len() - 1], 20),
        Some(b'g') => (&number[..number.len() - 1], 30),
        Some(b't') => (&number[..number.len() - 1], 40),
        _ => (number, 0),
    };
    let size = digits
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(1 << shift))
        .ok_or_else(|| format!("invalid size {text:?}; expected e.g. 64G, 512M or 1T"))?;
    if size < MIN_SIZE {
        return Err(format!("size {text:?} is too small; at least 1G"));
    }
    Ok(size)
}

/// What [`prepare`] does with the image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Plan {
    /// No image yet: clone the template and make it `size` large.
    Create { size: u64 },
    /// The image is smaller than configured: make it `to` large (the guest grows the file
    /// system).
    Grow { from: u64, to: u64 },
    /// Use it as it is. `configured` is set if it is larger than configured (never shrunk).
    Keep { size: u64, configured: Option<u64> },
}

impl Plan {
    /// The plan for an image of `existing` bytes (`None`: no image) and a configured `size`.
    pub(crate) fn new(existing: Option<u64>, size: u64) -> Self {
        match existing {
            None => Self::Create { size },
            Some(from) if from < size => Self::Grow { from, to: size },
            Some(size_now) => Self::Keep {
                size: size_now,
                configured: (size_now > size).then_some(size),
            },
        }
    }
}

/// Why the data disk cannot be used. The VM then runs without one.
#[derive(Debug, thiserror::Error)]
pub(crate) enum DataDiskError {
    #[error(
        "the data disk template {0} is missing; install it with `cargo xtask install-vm` \
         (container data lives in memory until then)"
    )]
    TemplateMissing(PathBuf),
    #[error(
        "{path} is not an ext4 file system; it is left as it is and not attached (move it away to start with an empty data disk)"
    )]
    NotExt4 { path: PathBuf },
    #[error("{0} is in use by another hafend")]
    InUse(PathBuf),
    #[error("{what} {path}: {source}")]
    Io {
        what: &'static str,
        path: PathBuf,
        source: io::Error,
    },
}

fn io_error(what: &'static str, path: &Path) -> impl FnOnce(io::Error) -> DataDiskError {
    let path = path.to_owned();
    move |source| DataDiskError::Io { what, path, source }
}

/// Creates or grows the image at `path` as configured (see the module docs). The lock it takes
/// is released when it returns, before the VM's own. Blocking, but quick: a clone and a few
/// metadata calls.
pub(crate) fn prepare(path: &Path, template: &Path, size: u64) -> Result<(), DataDiskError> {
    let existing = match fs::metadata(path) {
        Ok(meta) => Some(meta.len()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(io_error("cannot read", path)(error)),
    };
    let existing = match existing {
        Some(len) => Some(len),
        None if create(path, template)? => None,
        // Another process created it meanwhile: use theirs.
        None => Some(
            fs::metadata(path)
                .map_err(io_error("cannot read", path))?
                .len(),
        ),
    };
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(io_error("cannot open", path))?;
    match file.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => return Err(DataDiskError::InUse(path.to_owned())),
        Err(fs::TryLockError::Error(error)) => return Err(io_error("cannot lock", path)(error)),
    }
    if !is_ext4(&file).map_err(io_error("cannot read", path))? {
        return Err(DataDiskError::NotExt4 {
            path: path.to_owned(),
        });
    }
    match Plan::new(existing, size) {
        Plan::Create { size } => {
            file.set_len(size)
                .map_err(io_error("cannot resize", path))?;
            tracing::info!(path = %path.display(), size, "data disk created from the template");
        }
        Plan::Grow { from, to } => {
            file.set_len(to).map_err(io_error("cannot resize", path))?;
            tracing::info!(path = %path.display(), from, to, "data disk enlarged");
        }
        Plan::Keep {
            size,
            configured: Some(configured),
        } => tracing::warn!(
            path = %path.display(),
            size,
            configured,
            "the data disk is larger than configured; it is never shrunk"
        ),
        Plan::Keep { .. } => {}
    }
    file.sync_all().map_err(io_error("cannot sync", path))
}

/// Clones `template` to `path` unless `path` exists. `false` if another process created it
/// first: the clone is linked into place, never renamed over an existing image.
fn create(path: &Path, template: &Path) -> Result<bool, DataDiskError> {
    if !template.is_file() {
        return Err(DataDiskError::TemplateMissing(template.to_owned()));
    }
    let name = path.file_name().map_or_else(
        || "data.img".into(),
        |name| name.to_string_lossy().into_owned(),
    );
    let temporary = path.with_file_name(format!(".{name}.create-{}", std::process::id()));
    let result = (|| {
        fs::copy(template, &temporary)
            .map_err(io_error("cannot clone the template to", &temporary))?;
        File::open(&temporary)
            .and_then(|f| f.sync_all())
            .map_err(io_error("cannot sync", &temporary))?;
        match fs::hard_link(&temporary, path) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(error) => Err(io_error("cannot create", path)(error)),
        }
    })();
    let _ = fs::remove_file(&temporary);
    result
}

fn is_ext4(mut file: &File) -> io::Result<bool> {
    let (offset, magic) = EXT4_MAGIC;
    let mut head = vec![0; offset + magic.len()];
    match file.read_exact(&mut head) {
        Ok(()) => Ok(head.ends_with(&magic)),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        Err(error) => Err(error),
    }
}

/// The data disk as `hafend` set it up at start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Attachment {
    /// No data disk: no VM, or `--no-data-disk`.
    Disabled,
    /// Attached to the VM.
    Attached(PathBuf),
    /// Could not be prepared ([`DataDiskError`]); the VM runs without it.
    Failed { path: PathBuf, error: String },
}

/// The guest device of the disk at `index` in the VM's disk list: virtio-blk disks are named
/// `vda`, `vdb`, … in order.
pub(crate) fn guest_device(index: usize) -> Option<String> {
    let letter = u8::try_from(index).ok().filter(|i| *i < 26)?;
    Some(format!("/dev/vd{}", char::from(b'a' + letter)))
}

/// The API's view of the data disk: what `hafend` attached, what the guest reports (while the
/// VM runs) and the image's [`usage`] on the host.
pub(crate) fn api_status(
    attachment: &Attachment,
    guest: Option<&guest::DataDiskStatus>,
    image: Option<(u64, u64)>,
) -> api::DataDisk {
    let (state, path, error) = match attachment {
        Attachment::Disabled => (api::DataDiskState::Disabled, None, String::new()),
        Attachment::Failed { path, error } => {
            (api::DataDiskState::Failed, Some(path), error.clone())
        }
        Attachment::Attached(path) => {
            let (state, error) = match guest.map(guest::DataDiskStatus::state) {
                Some(guest::DataDiskState::Mounted) => (api::DataDiskState::Mounted, None),
                Some(guest::DataDiskState::Failed) => (api::DataDiskState::Failed, None),
                Some(guest::DataDiskState::None) => (
                    api::DataDiskState::Failed,
                    Some("the guest did not get the data disk".to_owned()),
                ),
                // Not running, or a guest older than the data disk status.
                Some(guest::DataDiskState::Unspecified) | None => {
                    (api::DataDiskState::Attached, None)
                }
            };
            let error = error
                .or_else(|| guest.map(|g| g.error.clone()))
                .unwrap_or_default();
            (state, Some(path), error)
        }
    };
    let (image_size_bytes, image_allocated_bytes) =
        image.filter(|_| path.is_some()).unwrap_or_default();
    let guest = guest.cloned().unwrap_or_default();
    api::DataDisk {
        state: state.into(),
        path: path.map_or_else(String::new, |p| p.display().to_string()),
        image_size_bytes,
        image_allocated_bytes,
        fs_size_bytes: guest.size_bytes,
        fs_used_bytes: guest.used_bytes,
        fs_available_bytes: guest.available_bytes,
        error,
        discard: guest.discard,
    }
}

/// The image's apparent size and the bytes it takes on the host (sparse: only what the guest
/// wrote), for `GetInfo`. `None` if it cannot be read.
pub(crate) fn usage(path: &Path) -> Option<(u64, u64)> {
    let meta = fs::metadata(path).ok()?;
    Some((meta.len(), meta.blocks().saturating_mul(512)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hafend-data-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create scratch dir");
        dir
    }

    /// A tiny stand-in for the ext4 template: the magic, then a hole.
    fn template(dir: &Path) -> PathBuf {
        let path = dir.join("data.ext4");
        let mut bytes = vec![0; 4096];
        bytes[EXT4_MAGIC.0..EXT4_MAGIC.0 + 2].copy_from_slice(&EXT4_MAGIC.1);
        bytes[0] = 0xaa;
        fs::write(&path, &bytes).expect("write template");
        path
    }

    #[test]
    fn names_guest_devices_in_disk_order() {
        assert_eq!(guest_device(0).as_deref(), Some("/dev/vda"));
        assert_eq!(guest_device(1).as_deref(), Some("/dev/vdb"));
        assert_eq!(guest_device(25).as_deref(), Some("/dev/vdz"));
        assert_eq!(guest_device(26), None);
    }

    fn mounted() -> guest::DataDiskStatus {
        guest::DataDiskStatus {
            state: guest::DataDiskState::Mounted.into(),
            device: "/dev/vdb".into(),
            size_bytes: 63 * GIB,
            used_bytes: GIB,
            available_bytes: 60 * GIB,
            error: String::new(),
            discard: true,
        }
    }

    #[test]
    fn reports_a_mounted_disk_with_host_and_guest_sizes() {
        let attached = Attachment::Attached(PathBuf::from("/vm/data.img"));
        let status = api_status(&attached, Some(&mounted()), Some((64 * GIB, 2 * GIB)));
        assert_eq!(
            status,
            api::DataDisk {
                state: api::DataDiskState::Mounted.into(),
                path: "/vm/data.img".into(),
                image_size_bytes: 64 * GIB,
                image_allocated_bytes: 2 * GIB,
                fs_size_bytes: 63 * GIB,
                fs_used_bytes: GIB,
                fs_available_bytes: 60 * GIB,
                error: String::new(),
                discard: true,
            }
        );
        // Before the guest answers, or from a guest that does not report it.
        let status = api_status(&attached, None, Some((64 * GIB, 0)));
        assert_eq!(status.state(), api::DataDiskState::Attached);
        let old_guest = guest::DataDiskStatus::default();
        assert_eq!(
            api_status(&attached, Some(&old_guest), None).state(),
            api::DataDiskState::Attached
        );
    }

    #[test]
    fn reports_failures_from_the_host_and_the_guest() {
        let failed = Attachment::Failed {
            path: PathBuf::from("/vm/data.img"),
            error: "broken".into(),
        };
        let status = api_status(&failed, None, Some((5, 5)));
        assert_eq!(status.state(), api::DataDiskState::Failed);
        assert_eq!(status.error, "broken");
        assert_eq!(status.path, "/vm/data.img");

        let attached = Attachment::Attached(PathBuf::from("/vm/data.img"));
        let not_mounted = guest::DataDiskStatus {
            state: guest::DataDiskState::Failed.into(),
            error: "cannot mount /dev/vdb (ext4) on /var/lib: EINVAL".into(),
            ..mounted()
        };
        let status = api_status(&attached, Some(&not_mounted), None);
        assert_eq!(status.state(), api::DataDiskState::Failed);
        assert!(status.error.contains("cannot mount"), "{status:?}");

        let tmpfs = guest::DataDiskStatus {
            state: guest::DataDiskState::None.into(),
            ..mounted()
        };
        assert_eq!(
            api_status(&attached, Some(&tmpfs), None).state(),
            api::DataDiskState::Failed
        );

        // A grow problem is reported, but the disk is still mounted.
        let not_grown = guest::DataDiskStatus {
            error: "cannot grow the file system: EXT4_IOC_RESIZE_FS failed".into(),
            ..mounted()
        };
        let status = api_status(&attached, Some(&not_grown), None);
        assert_eq!(status.state(), api::DataDiskState::Mounted);
        assert!(status.error.contains("cannot grow"));
    }

    #[test]
    fn a_disabled_disk_has_no_path_but_the_guest_usage() {
        let tmpfs = guest::DataDiskStatus {
            state: guest::DataDiskState::None.into(),
            device: String::new(),
            discard: false,
            ..mounted()
        };
        let status = api_status(&Attachment::Disabled, Some(&tmpfs), Some((1, 1)));
        assert_eq!(status.state(), api::DataDiskState::Disabled);
        assert_eq!(status.path, "");
        assert_eq!(status.image_size_bytes, 0);
        assert_eq!(status.fs_used_bytes, GIB);
    }

    #[test]
    fn parses_sizes() {
        assert_eq!(parse_size("64G"), Ok(64 * GIB));
        assert_eq!(parse_size("64g"), Ok(64 * GIB));
        assert_eq!(parse_size("64GiB"), Ok(64 * GIB));
        assert_eq!(parse_size("64GB"), Ok(64 * GIB));
        assert_eq!(parse_size("2048M"), Ok(2 * GIB));
        assert_eq!(parse_size("1T"), Ok(1024 * GIB));
        assert_eq!(parse_size("1073741824"), Ok(GIB));
        assert!(parse_size("512M").is_err(), "smaller than the template");
        assert!(parse_size("").is_err());
        assert!(parse_size("G").is_err());
        assert!(parse_size("-1G").is_err());
        assert!(parse_size("1.5G").is_err());
        assert!(parse_size("99999999999T").is_err(), "overflow");
    }

    #[test]
    fn plans_create_grow_and_never_shrink() {
        assert_eq!(Plan::new(None, 64 * GIB), Plan::Create { size: 64 * GIB });
        assert_eq!(
            Plan::new(Some(GIB), 64 * GIB),
            Plan::Grow {
                from: GIB,
                to: 64 * GIB
            }
        );
        assert_eq!(
            Plan::new(Some(64 * GIB), 64 * GIB),
            Plan::Keep {
                size: 64 * GIB,
                configured: None
            }
        );
        assert_eq!(
            Plan::new(Some(64 * GIB), 8 * GIB),
            Plan::Keep {
                size: 64 * GIB,
                configured: Some(8 * GIB)
            }
        );
    }

    #[test]
    fn creates_from_the_template_then_keeps_and_grows_the_image() {
        let dir = scratch("create");
        let template = template(&dir);
        let image = dir.join("data.img");

        prepare(&image, &template, 2 * GIB).expect("create");
        assert_eq!(fs::metadata(&image).expect("stat").len(), 2 * GIB);
        let (apparent, allocated) = usage(&image).expect("usage");
        assert_eq!(apparent, 2 * GIB);
        assert!(allocated < 1 << 20, "sparse: {allocated} bytes allocated");

        // What the guest wrote survives; a smaller size never shrinks it.
        let mut bytes = fs::read(&image).expect("read")[..4096].to_vec();
        bytes[1] = 0xbb;
        fs::OpenOptions::new()
            .write(true)
            .open(&image)
            .and_then(|f| std::os::unix::fs::FileExt::write_all_at(&f, &bytes, 0))
            .expect("write");
        prepare(&image, &template, GIB).expect("keep");
        assert_eq!(fs::metadata(&image).expect("stat").len(), 2 * GIB);
        prepare(&image, &template, 3 * GIB).expect("grow");
        assert_eq!(fs::metadata(&image).expect("stat").len(), 3 * GIB);
        assert_eq!(fs::read(&image).expect("read")[1], 0xbb, "contents kept");

        // No temporary file is left behind.
        let mut names: Vec<_> = fs::read_dir(&dir)
            .expect("list")
            .map(|e| e.expect("entry").file_name())
            .collect();
        names.sort();
        assert_eq!(names, ["data.ext4", "data.img"]);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_second_daemon_cannot_attach_the_same_image() {
        let dir = scratch("lock");
        let template = template(&dir);
        let image = dir.join("data.img");
        prepare(&image, &template, GIB).expect("first");
        // As Virtualization.framework holds it while a VM runs.
        let vm = File::open(&image).expect("open");
        vm.lock().expect("lock");
        assert!(matches!(
            prepare(&image, &template, GIB),
            Err(DataDiskError::InUse(_))
        ));
        drop(vm);
        prepare(&image, &template, GIB).expect("free again");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn never_touches_an_image_that_is_not_ext4() {
        let dir = scratch("broken");
        let template = template(&dir);
        let image = dir.join("data.img");
        fs::write(&image, b"not a file system").expect("write");
        let error = prepare(&image, &template, 2 * GIB).expect_err("broken");
        assert!(matches!(error, DataDiskError::NotExt4 { .. }), "{error}");
        assert_eq!(fs::read(&image).expect("read"), b"not a file system");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn without_a_template_nothing_is_created() {
        let dir = scratch("missing");
        let image = dir.join("data.img");
        let error = prepare(&image, &dir.join("data.ext4"), GIB).expect_err("no template");
        assert!(
            matches!(error, DataDiskError::TemplateMissing(_)),
            "{error}"
        );
        assert!(!image.exists());
        let _ = fs::remove_dir_all(dir);
    }
}

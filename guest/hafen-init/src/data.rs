//! The data file system on `/var/lib` (Linux runtime of [`crate::datadisk`]).
//!
//! [`mount`] runs once at boot: it mounts the disk named by `hafen.data=` (with `discard` if the
//! disk passes it through), grows its file system to the whole disk, and falls back to a tmpfs
//! if the disk cannot be mounted, so containers still run. It never formats a disk. What
//! happened is kept for [`status`], which `GetInfo` reports together with the current usage.
//!
//! `unsafe` is limited to the `EXT4_IOC_RESIZE_FS` ioctl.

#![allow(unsafe_code)]
#![warn(clippy::undocumented_unsafe_blocks)]

use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::FileExt as _;
use std::sync::OnceLock;
use std::time::Instant;

use anyhow::{Context as _, Result, bail};
use hafen_guest_api::v1::{DataDiskState, DataDiskStatus};
use nix::libc;
use nix::mount::{MsFlags, mount as mount2};
use nix::sys::statvfs::statvfs;
use tracing::{debug, error, info, warn};

use crate::datadisk::{
    SUPERBLOCK_LEN, SUPERBLOCK_OFFSET, Superblock, mount_options, parse_discard_max,
    parse_sysfs_size, sysfs_dir,
};
use crate::mounts::{DATA_MOUNT_POINT, DATA_TMPFS, DataMount, data_mount};

/// `EXT4_IOC_RESIZE_FS` = `_IOW('f', 16, __u64)`: grow a mounted ext4 to a block count.
const EXT4_IOC_RESIZE_FS: libc::c_ulong = 0x4008_6610;

/// What [`mount`] did; set once at boot.
static MOUNTED: OnceLock<Mounted> = OnceLock::new();

#[derive(Debug)]
struct Mounted {
    state: DataDiskState,
    device: String,
    error: String,
    discard: bool,
}

/// Mounts the data file system on `/var/lib`: the data disk, or a tmpfs if there is none or it
/// cannot be mounted (not formatted, wrong file system).
pub fn mount(disk: Option<&str>) {
    let mounted = match disk {
        None => {
            match mount_spec(&DATA_TMPFS, None) {
                Ok(()) => info!("no data disk: container data lives in memory (tmpfs on /var/lib)"),
                Err(error) => error!("{error:#}"),
            }
            Mounted {
                state: DataDiskState::None,
                device: String::new(),
                error: String::new(),
                discard: false,
            }
        }
        Some(device) => match mount_disk(device) {
            Ok((discard, grow_error)) => Mounted {
                state: DataDiskState::Mounted,
                device: device.to_owned(),
                error: grow_error.unwrap_or_default(),
                discard,
            },
            Err(error) => {
                error!("{error:#}; container data lives in memory instead");
                if let Err(error) = mount_spec(&DATA_TMPFS, None) {
                    error!("{error:#}");
                }
                Mounted {
                    state: DataDiskState::Failed,
                    device: device.to_owned(),
                    error: format!("{error:#}"),
                    discard: false,
                }
            }
        },
    };
    let _ = MOUNTED.set(mounted);
}

/// The state of `/var/lib` for `GetInfo`, with its current size and usage.
pub fn status() -> DataDiskStatus {
    let mut status = MOUNTED
        .get()
        .map_or_else(DataDiskStatus::default, |m| DataDiskStatus {
            state: m.state.into(),
            device: m.device.clone(),
            error: m.error.clone(),
            discard: m.discard,
            ..DataDiskStatus::default()
        });
    match statvfs(DATA_MOUNT_POINT) {
        Ok(stat) => {
            let fragment = stat.fragment_size();
            let (blocks, free, available) =
                (stat.blocks(), stat.blocks_free(), stat.blocks_available());
            status.size_bytes = blocks.saturating_mul(fragment);
            status.used_bytes = blocks.saturating_sub(free).saturating_mul(fragment);
            status.available_bytes = available.saturating_mul(fragment);
        }
        Err(error) => warn!(%error, "cannot statvfs {DATA_MOUNT_POINT}"),
    }
    status
}

/// Mounts the disk and grows its file system. Returns whether it discards, and a problem
/// growing it (the disk stays mounted at its old size).
fn mount_disk(device: &str) -> Result<(bool, Option<String>)> {
    let sysfs = sysfs_dir(device);
    let discard = sysfs
        .as_ref()
        .and_then(|dir| fs::read_to_string(format!("{dir}/queue/discard_max_bytes")).ok())
        .is_some_and(|max| parse_discard_max(&max));
    // Read before mounting: what the file system was when the host attached it.
    let superblock = read_superblock(device);
    mount_spec(&data_mount(Some(device)), mount_options(discard))?;
    info!(device, discard, "data disk mounted on /var/lib");
    let grow_error = grow(device, sysfs.as_deref(), superblock)
        .err()
        .map(|error| {
            warn!("cannot grow the data file system: {error:#}");
            format!("cannot grow the file system: {error:#}")
        });
    Ok((discard, grow_error))
}

fn mount_spec(spec: &DataMount<'_>, options: Option<&str>) -> Result<()> {
    fs::create_dir_all(DATA_MOUNT_POINT)
        .with_context(|| format!("cannot create {DATA_MOUNT_POINT}"))?;
    mount2(
        Some(spec.source),
        DATA_MOUNT_POINT,
        Some(spec.fstype),
        MsFlags::empty(),
        options.or(spec.data),
    )
    .with_context(|| {
        format!(
            "cannot mount {} ({}) on {DATA_MOUNT_POINT}",
            spec.source, spec.fstype
        )
    })
}

fn read_superblock(device: &str) -> io::Result<Option<Superblock>> {
    let mut bytes = [0; SUPERBLOCK_LEN];
    File::open(device)?.read_exact_at(&mut bytes, SUPERBLOCK_OFFSET)?;
    Ok(Superblock::parse(&bytes))
}

/// Grows the mounted file system to the whole disk if the disk is larger.
fn grow(
    device: &str,
    sysfs: Option<&str>,
    superblock: io::Result<Option<Superblock>>,
) -> Result<()> {
    let superblock = superblock
        .with_context(|| format!("cannot read the super block of {device}"))?
        .with_context(|| format!("{device} has no ext4 super block"))?;
    let Some(sysfs) = sysfs else {
        bail!("cannot find {device} in sysfs");
    };
    let size = fs::read_to_string(format!("{sysfs}/size"))
        .ok()
        .and_then(|size| parse_sysfs_size(&size))
        .with_context(|| format!("cannot read the size of {device}"))?;
    let Some(blocks) = superblock.grow_to(size) else {
        debug!(size, "the data file system fills its disk");
        return Ok(());
    };
    let started = Instant::now();
    let dir =
        File::open(DATA_MOUNT_POINT).with_context(|| format!("cannot open {DATA_MOUNT_POINT}"))?;
    #[allow(
        clippy::cast_possible_truncation,
        clippy::useless_conversion,
        reason = "the request number fits the request type, which is c_int on musl"
    )]
    let request = EXT4_IOC_RESIZE_FS as libc::Ioctl;
    // SAFETY: `dir` is an open file on the ext4 mount; the ioctl reads one `u64` from the
    // pointer, which points to `blocks`, alive for the whole call.
    let result = unsafe { libc::ioctl(dir.as_raw_fd(), request, &raw const blocks) };
    if result < 0 {
        return Err(io::Error::last_os_error()).context("EXT4_IOC_RESIZE_FS failed");
    }
    info!(
        from_bytes = superblock.size_bytes(),
        to_bytes = blocks * superblock.block_size,
        elapsed_ms = started.elapsed().as_millis(),
        "data file system grown to the disk"
    );
    Ok(())
}

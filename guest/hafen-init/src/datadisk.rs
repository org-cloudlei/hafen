//! The data disk on `/var/lib` (pure logic; applied by `data` in the guest).
//!
//! `hafend` clones a small, empty ext4 template (`cargo xtask rootfs`: 1 GiB) and makes the
//! clone as large as configured; the disk is then larger than its file system. After mounting,
//! `hafen-init` grows the file system to the whole disk online with `EXT4_IOC_RESIZE_FS`, so the
//! read-only root needs no `resize2fs`. A file system is only ever grown, never shrunk or
//! formatted.
//!
//! If the disk passes discard through (`queue/discard_max_bytes` in sysfs), it is mounted with
//! `discard`: ext4 discards freed blocks when the transaction that frees them commits, and the
//! host punches the holes back into its sparse image file. No timer runs for it.

/// Offset of the ext4 super block on the device.
pub const SUPERBLOCK_OFFSET: u64 = 1024;
/// Bytes of the super block that [`Superblock::parse`] needs.
pub const SUPERBLOCK_LEN: usize = 0x158;

/// `s_magic` of ext2/3/4.
const EXT4_MAGIC: u16 = 0xEF53;
/// `INCOMPAT_64BIT`: block numbers have 64 bits (`s_blocks_count_hi` is valid).
const INCOMPAT_64BIT: u32 = 0x80;
/// Size of a sysfs sector, whatever the device's logical block size.
const SYSFS_SECTOR: u64 = 512;

/// What the data disk's ext4 super block says about the file system's size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Superblock {
    /// Bytes per block.
    pub block_size: u64,
    /// Blocks in the file system.
    pub blocks: u64,
    /// Block numbers have 64 bits; without, the file system cannot have more than 2³² blocks.
    pub is_64bit: bool,
}

impl Superblock {
    /// Parses the super block (`bytes` starts at [`SUPERBLOCK_OFFSET`]). `None` unless it is an
    /// ext2/3/4 super block.
    #[must_use]
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let u32_at = |offset: usize| {
            bytes
                .get(offset..offset + 4)
                .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        };
        let magic = bytes
            .get(0x38..0x3a)
            .map(|b| u16::from_le_bytes([b[0], b[1]]));
        if magic != Some(EXT4_MAGIC) {
            return None;
        }
        let log_block_size = u32_at(0x18)?;
        // ext4 blocks are 1 KiB to 64 KiB.
        if log_block_size > 6 {
            return None;
        }
        let is_64bit = u32_at(0x60)? & INCOMPAT_64BIT != 0;
        let high = if is_64bit { u32_at(0x150)? } else { 0 };
        Some(Self {
            block_size: 1024 << log_block_size,
            blocks: u64::from(high) << 32 | u64::from(u32_at(0x04)?),
            is_64bit,
        })
    }

    /// The file system's size in bytes.
    #[must_use]
    pub fn size_bytes(&self) -> u64 {
        self.blocks.saturating_mul(self.block_size)
    }

    /// The block count to grow the file system to on a disk of `device_bytes`, or `None` if it
    /// already fills the disk (or the disk is smaller: never shrink).
    #[must_use]
    pub fn grow_to(&self, device_bytes: u64) -> Option<u64> {
        let mut target = device_bytes / self.block_size;
        if !self.is_64bit {
            target = target.min(u64::from(u32::MAX));
        }
        (target > self.blocks).then_some(target)
    }
}

/// The sysfs directory of a block device: `/dev/vdb` → `/sys/class/block/vdb`. `None` for a
/// path that is not directly below `/dev`.
#[must_use]
pub fn sysfs_dir(device: &str) -> Option<String> {
    let name = device.strip_prefix("/dev/")?;
    (!name.is_empty() && !name.contains('/') && name != "." && name != "..")
        .then(|| format!("/sys/class/block/{name}"))
}

/// The device size from sysfs `size` (in 512-byte sectors).
#[must_use]
pub fn parse_sysfs_size(content: &str) -> Option<u64> {
    content
        .trim()
        .parse::<u64>()
        .ok()?
        .checked_mul(SYSFS_SECTOR)
}

/// Whether the device discards, from sysfs `queue/discard_max_bytes` (0: no discard).
#[must_use]
pub fn parse_discard_max(content: &str) -> bool {
    content.trim().parse::<u64>().is_ok_and(|max| max > 0)
}

/// Mount options of the data disk.
#[must_use]
pub fn mount_options(discard: bool) -> Option<&'static str> {
    discard.then_some("discard")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A super block as `mke2fs` writes it: 4 KiB blocks, `blocks` blocks.
    fn superblock(blocks: u64, is_64bit: bool) -> Vec<u8> {
        let mut sb = vec![0; SUPERBLOCK_LEN];
        let low = u32::try_from(blocks & 0xffff_ffff).expect("low half");
        let high = u32::try_from(blocks >> 32).expect("high half");
        sb[0x04..0x08].copy_from_slice(&low.to_le_bytes());
        sb[0x18..0x1c].copy_from_slice(&2_u32.to_le_bytes());
        sb[0x38..0x3a].copy_from_slice(&EXT4_MAGIC.to_le_bytes());
        if is_64bit {
            sb[0x60..0x64].copy_from_slice(&(INCOMPAT_64BIT | 0x2c2).to_le_bytes());
            sb[0x150..0x154].copy_from_slice(&high.to_le_bytes());
        }
        sb
    }

    const GIB: u64 = 1 << 30;

    #[test]
    fn parses_the_template_super_block() {
        // The 1 GiB template: 262 144 blocks of 4 KiB.
        let sb = Superblock::parse(&superblock(262_144, true)).expect("ext4");
        assert_eq!(
            sb,
            Superblock {
                block_size: 4096,
                blocks: 262_144,
                is_64bit: true
            }
        );
        assert_eq!(sb.size_bytes(), GIB);

        let big = Superblock::parse(&superblock(5 << 32, true)).expect("ext4");
        assert_eq!(big.blocks, 5 << 32);
    }

    #[test]
    fn rejects_what_is_not_ext4() {
        assert_eq!(Superblock::parse(&[]), None);
        assert_eq!(Superblock::parse(&vec![0; SUPERBLOCK_LEN]), None);
        let mut bad_block_size = superblock(1, true);
        bad_block_size[0x18..0x1c].copy_from_slice(&20_u32.to_le_bytes());
        assert_eq!(Superblock::parse(&bad_block_size), None);
        // Truncated after the magic.
        assert_eq!(Superblock::parse(&superblock(1, true)[..0x40]), None);
    }

    #[test]
    fn without_64bit_the_high_half_is_ignored() {
        let mut sb = superblock(262_144, false);
        sb[0x150..0x154].copy_from_slice(&7_u32.to_le_bytes());
        let sb = Superblock::parse(&sb).expect("ext4");
        assert_eq!(sb.blocks, 262_144);
        assert!(!sb.is_64bit);
    }

    #[test]
    fn grows_to_the_disk_but_never_shrinks() {
        let sb = Superblock::parse(&superblock(262_144, true)).expect("ext4");
        assert_eq!(sb.grow_to(64 * GIB), Some(16 * 1024 * 1024));
        // A partial block at the end is not used.
        assert_eq!(sb.grow_to(2 * GIB + 4095), Some(524_288));
        assert_eq!(sb.grow_to(GIB), None, "already the disk's size");
        assert_eq!(sb.grow_to(GIB + 4095), None, "less than one more block");
        assert_eq!(sb.grow_to(GIB / 2), None, "never shrink");
    }

    #[test]
    fn a_32bit_file_system_grows_to_at_most_2_pow_32_blocks() {
        let sb = Superblock::parse(&superblock(262_144, false)).expect("ext4");
        assert_eq!(sb.grow_to(64 << 40), Some(u64::from(u32::MAX)));
        let full = Superblock {
            blocks: u64::from(u32::MAX),
            ..sb
        };
        assert_eq!(full.grow_to(64 << 40), None);
    }

    #[test]
    fn finds_the_sysfs_directory() {
        assert_eq!(
            sysfs_dir("/dev/vdb").as_deref(),
            Some("/sys/class/block/vdb")
        );
        assert_eq!(sysfs_dir("/dev/disk/by-id/x"), None);
        assert_eq!(sysfs_dir("/dev/"), None);
        assert_eq!(sysfs_dir("/dev/.."), None);
        assert_eq!(sysfs_dir("vdb"), None);
    }

    #[test]
    fn parses_sysfs_values() {
        assert_eq!(parse_sysfs_size("134217728\n"), Some(64 * GIB));
        assert_eq!(parse_sysfs_size("x"), None);
        assert_eq!(parse_sysfs_size(&u64::MAX.to_string()), None);
        assert!(parse_discard_max("2147483648\n"));
        assert!(!parse_discard_max("0\n"));
        assert!(!parse_discard_max(""));
        assert_eq!(mount_options(true), Some("discard"));
        assert_eq!(mount_options(false), None);
    }
}

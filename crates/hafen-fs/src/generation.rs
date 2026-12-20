//! A host file's data generation: APFS's `ATTR_CMN_GEN_COUNT`, read through an open descriptor
//! with `fgetattrlist(2)` (#79).
//!
//! Apple documents the generation as nonzero and unchanged exactly while the file's data is
//! unchanged. It changes with every write, truncation and extension, through any descriptor or
//! hard link, and stays when only timestamps or permissions change. While the file has a
//! writable mapping it is 0 ("unknown"). Volumes without generation counts don't return the
//! attribute. Both give `None` here, as does every other platform.
//!
//! `hafen-fuse`'s validated profile uses it to let the guest keep a file's pages across opens
//! only while the data provably did not change (`hafen_fuse::cache`).

use std::fs::File;
use std::num::NonZeroU64;

/// `ATTR_CMN_RETURNED_ATTRS`: the reply starts with the attributes it holds.
#[cfg(any(target_os = "macos", test))]
const RETURNED_ATTRS: u32 = 0x8000_0000;
/// `ATTR_CMN_GEN_COUNT`: the data generation, a `u32`.
#[cfg(any(target_os = "macos", test))]
const GEN_COUNT: u32 = 0x0008_0000;
/// `FSOPT_ATTR_CMN_EXTENDED`: needed to ask for `ATTR_CMN_GEN_COUNT`.
#[cfg(target_os = "macos")]
const OPT_ATTR_CMN_EXTENDED: u32 = 0x0000_0020;
/// `ATTR_BIT_MAP_COUNT`.
#[cfg(target_os = "macos")]
const BITMAP_COUNT: u16 = 5;
/// The reply: `u32` length, `attribute_set_t` (five `u32`), the generation (`u32`).
#[cfg(any(target_os = "macos", test))]
const REPLY_LEN: usize = 4 + 5 * 4 + 4;

/// The data generation of `file`, or `None` if it is unknown (see the module documentation).
#[must_use]
pub fn generation(file: &File) -> Option<NonZeroU64> {
    #[cfg(target_os = "macos")]
    {
        let mut buf = [0_u8; REPLY_LEN];
        query(file, &mut buf).ok()?;
        parse(&buf)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = file;
        None
    }
}

/// Parses a `fgetattrlist` reply asked for `ATTR_CMN_RETURNED_ATTRS | ATTR_CMN_GEN_COUNT`.
/// Anything but exactly that reply (length, returned attributes) is rejected, so that no
/// unexpected layout is ever taken for a generation.
#[cfg(any(target_os = "macos", test))]
fn parse(buf: &[u8]) -> Option<NonZeroU64> {
    if buf.len() != REPLY_LEN {
        return None;
    }
    let word = |i: usize| -> Option<u32> {
        let bytes = buf.get(i * 4..i * 4 + 4)?;
        Some(u32::from_ne_bytes(bytes.try_into().ok()?))
    };
    let returned = [word(1)?, word(2)?, word(3)?, word(4)?, word(5)?];
    if usize::try_from(word(0)?).ok()? != REPLY_LEN
        || returned != [RETURNED_ATTRS | GEN_COUNT, 0, 0, 0, 0]
    {
        return None;
    }
    NonZeroU64::new(u64::from(word(6)?))
}

#[cfg(target_os = "macos")]
#[repr(C)]
struct AttrList {
    bitmapcount: u16,
    reserved: u16,
    commonattr: u32,
    volattr: u32,
    dirattr: u32,
    fileattr: u32,
    forkattr: u32,
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn fgetattrlist(
        fd: std::ffi::c_int,
        attr_list: *mut AttrList,
        attr_buf: *mut std::ffi::c_void,
        attr_buf_size: usize,
        options: u32,
    ) -> std::ffi::c_int;
}

#[cfg(target_os = "macos")]
fn query(file: &File, buf: &mut [u8; REPLY_LEN]) -> std::io::Result<()> {
    use std::os::fd::AsRawFd as _;
    let mut list = AttrList {
        bitmapcount: BITMAP_COUNT,
        reserved: 0,
        commonattr: RETURNED_ATTRS | GEN_COUNT,
        volattr: 0,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    // SAFETY: `file` keeps the descriptor open for the call; `list` is a valid `attrlist`;
    // `buf` is writable for `REPLY_LEN` bytes, the size passed, and the kernel writes no more.
    let rc = unsafe {
        fgetattrlist(
            file.as_raw_fd(),
            &raw mut list,
            buf.as_mut_ptr().cast(),
            buf.len(),
            OPT_ATTR_CMN_EXTENDED,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(length: u32, common: u32, generation: u32) -> Vec<u8> {
        [length, common, 0, 0, 0, 0, generation]
            .iter()
            .flat_map(|w| w.to_ne_bytes())
            .collect()
    }

    #[test]
    fn reads_a_returned_nonzero_generation() {
        let generation = parse(&reply(28, RETURNED_ATTRS | GEN_COUNT, 42));
        assert_eq!(generation, NonZeroU64::new(42));
    }

    #[test]
    fn zero_missing_or_unexpected_means_unknown() {
        let full = RETURNED_ATTRS | GEN_COUNT;
        assert_eq!(parse(&reply(28, full, 0)), None, "writable mapping");
        assert_eq!(
            parse(&reply(28, RETURNED_ATTRS, 42)),
            None,
            "volume without generations"
        );
        assert_eq!(
            parse(&reply(28, GEN_COUNT, 42)),
            None,
            "no returned attributes"
        );
        assert_eq!(
            parse(&reply(28, full | 0x1, 42)),
            None,
            "unexpected attribute"
        );
        assert_eq!(parse(&reply(24, full, 42)), None, "short length");
        assert_eq!(parse(&reply(32, full, 42)), None, "long length");
        assert_eq!(parse(&reply(28, full, 42)[..24]), None, "short buffer");
        let mut other_group = reply(28, full, 42);
        other_group[8..12].copy_from_slice(&1_u32.to_ne_bytes());
        assert_eq!(parse(&other_group), None, "volume attribute returned");
        let mut long = reply(28, full, 42);
        long.extend_from_slice(&[0; 4]);
        assert_eq!(parse(&long), None, "long buffer");
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn other_platforms_have_no_generation() {
        let file = File::open("/").expect("open /");
        assert_eq!(generation(&file), None);
    }

    /// On the volume of the temporary directory; skipped with a notice if it has no
    /// generation counts (not APFS).
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn apfs_generations_follow_data_not_metadata() {
        use std::os::unix::fs::{DirBuilderExt as _, FileExt as _, PermissionsExt as _};
        let dir = std::env::temp_dir().join(format!(
            "hafen-gen-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("after 1970")
                .as_nanos()
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .expect("a new private directory");
        let path = dir.join("f");
        let file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .expect("a new file");
        file.write_all_at(b"one", 0).expect("write");
        let reader = File::open(&path).expect("open");
        let Some(first) = generation(&reader) else {
            eprintln!(
                "SKIPPED: {} has no data generations (not APFS?)",
                dir.display()
            );
            std::fs::remove_dir_all(&dir).expect("cleanup");
            return;
        };
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("chmod");
        assert_eq!(generation(&reader), Some(first), "metadata keeps it");
        file.write_all_at(b"two", 0).expect("same-size write");
        let second = generation(&reader).expect("still known");
        assert_ne!(second, first, "a same-size write changes it");
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }
}

//! Writer for the cpio "newc" format the Linux kernel unpacks as initramfs.
//!
//! Written by hand so the initramfs can be built on the Mac without root (device nodes) and
//! without a Linux machine. Format: `Documentation/driver-api/early-userspace/buffer-format.rst`
//! in the kernel sources.

/// File type bits of `st_mode`.
const S_IFDIR: u32 = 0o040_000;
const S_IFREG: u32 = 0o100_000;
const S_IFCHR: u32 = 0o020_000;

const MAGIC: &str = "070701";
const TRAILER: &str = "TRAILER!!!";

/// What an entry is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Kind {
    Dir,
    File(Vec<u8>),
    CharDevice { major: u32, minor: u32 },
}

/// One file system entry. `path` is relative (`dev/console`, not `/dev/console`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    pub(crate) path: String,
    /// Permission bits only (`0o755`); the type bits come from `kind`.
    pub(crate) perm: u32,
    pub(crate) kind: Kind,
}

impl Entry {
    pub(crate) fn dir(path: &str, perm: u32) -> Self {
        Self {
            path: path.into(),
            perm,
            kind: Kind::Dir,
        }
    }

    pub(crate) fn file(path: &str, perm: u32, data: Vec<u8>) -> Self {
        Self {
            path: path.into(),
            perm,
            kind: Kind::File(data),
        }
    }

    pub(crate) fn char_device(path: &str, perm: u32, major: u32, minor: u32) -> Self {
        Self {
            path: path.into(),
            perm,
            kind: Kind::CharDevice { major, minor },
        }
    }
}

/// Serializes `entries` (parents before children) plus the trailer. Owner is root, timestamps
/// are 0, so the output is reproducible.
pub(crate) fn archive(entries: &[Entry]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        if entry.path.is_empty() || entry.path.starts_with('/') || entry.path.contains('\0') {
            return Err(format!("invalid cpio path {:?}", entry.path));
        }
        if entry.perm & !0o7777 != 0 {
            return Err(format!(
                "{}: mode {:o} has type bits",
                entry.path, entry.perm
            ));
        }
        let ino = u32::try_from(index + 1).map_err(|_| "too many entries".to_string())?;
        let (mode, nlink, data, rdev): (u32, u32, &[u8], (u32, u32)) = match &entry.kind {
            Kind::Dir => (S_IFDIR | entry.perm, 2, &[], (0, 0)),
            Kind::File(data) => (S_IFREG | entry.perm, 1, data, (0, 0)),
            Kind::CharDevice { major, minor } => (S_IFCHR | entry.perm, 1, &[], (*major, *minor)),
        };
        write_entry(&mut out, &entry.path, ino, mode, nlink, data, rdev)?;
    }
    write_entry(&mut out, TRAILER, 0, 0, 1, &[], (0, 0))?;
    Ok(out)
}

fn write_entry(
    out: &mut Vec<u8>,
    name: &str,
    ino: u32,
    mode: u32,
    nlink: u32,
    data: &[u8],
    (rdev_major, rdev_minor): (u32, u32),
) -> Result<(), String> {
    let size = u32::try_from(data.len()).map_err(|_| format!("{name}: larger than 4 GiB"))?;
    let name_size = u32::try_from(name.len() + 1).map_err(|_| format!("{name}: name too long"))?;
    // ino, mode, uid, gid, nlink, mtime, filesize, devmajor, devminor, rdevmajor, rdevminor,
    // namesize, check (only used by the "crc" variant).
    let fields = [
        ino, mode, 0, 0, nlink, 0, size, 0, 0, rdev_major, rdev_minor, name_size, 0,
    ];
    out.extend_from_slice(MAGIC.as_bytes());
    for field in fields {
        out.extend_from_slice(format!("{field:08x}").as_bytes());
    }
    out.extend_from_slice(name.as_bytes());
    out.push(0);
    pad4(out);
    out.extend_from_slice(data);
    pad4(out);
    Ok(())
}

fn pad4(out: &mut Vec<u8>) {
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEADER_LEN: usize = 110;

    /// Reads field `n` (0 = ino) of the header starting at `offset`.
    fn field(archive: &[u8], offset: usize, n: usize) -> u32 {
        let start = offset + MAGIC.len() + n * 8;
        let hex = std::str::from_utf8(&archive[start..start + 8]).expect("ASCII");
        u32::from_str_radix(hex, 16).expect("hex")
    }

    #[test]
    fn empty_archive_is_just_the_trailer() {
        let archive = archive(&[]).expect("valid");
        assert!(archive.starts_with(b"070701"));
        // Header + "TRAILER!!!\0" (11 bytes) = 121, padded to 124.
        assert_eq!(archive.len(), 124);
        assert_eq!(&archive[HEADER_LEN..HEADER_LEN + 10], b"TRAILER!!!");
        assert_eq!(field(&archive, 0, 11), 11, "name size includes the NUL");
    }

    #[test]
    fn file_entry_layout_and_padding() {
        let archive = archive(&[Entry::file("init", 0o755, b"hello".to_vec())]).expect("valid");
        assert_eq!(field(&archive, 0, 0), 1, "ino");
        assert_eq!(field(&archive, 0, 1), 0o100_755, "mode");
        assert_eq!(field(&archive, 0, 2), 0, "uid");
        assert_eq!(field(&archive, 0, 4), 1, "nlink");
        assert_eq!(field(&archive, 0, 6), 5, "file size");
        assert_eq!(field(&archive, 0, 11), 5, "name size");
        // 110 + "init\0" = 115 → 116, then the data.
        assert_eq!(&archive[116..121], b"hello");
        // Data padded to 124, where the trailer starts.
        assert_eq!(&archive[121..124], [0, 0, 0]);
        assert_eq!(&archive[124..130], b"070701");
        assert_eq!(archive.len() % 4, 0);
    }

    #[test]
    fn device_node_carries_rdev() {
        let archive = archive(&[Entry::char_device("dev/console", 0o600, 5, 1)]).expect("valid");
        assert_eq!(field(&archive, 0, 1), 0o020_600, "mode");
        assert_eq!(field(&archive, 0, 6), 0, "no data");
        assert_eq!(field(&archive, 0, 9), 5, "rdev major");
        assert_eq!(field(&archive, 0, 10), 1, "rdev minor");
    }

    #[test]
    fn directories_have_two_links() {
        let archive = archive(&[Entry::dir("dev", 0o755)]).expect("valid");
        assert_eq!(field(&archive, 0, 1), 0o040_755);
        assert_eq!(field(&archive, 0, 4), 2);
    }

    #[test]
    fn inodes_are_unique_and_sequential() {
        let archive = archive(&[Entry::dir("a", 0o755), Entry::dir("b", 0o755)]).expect("valid");
        // "a\0" → 112, so the second header starts at 112.
        assert_eq!(field(&archive, 0, 0), 1);
        assert_eq!(field(&archive, 112, 0), 2);
    }

    #[test]
    fn rejects_bad_entries() {
        assert!(archive(&[Entry::dir("/abs", 0o755)]).is_err());
        assert!(archive(&[Entry::dir("", 0o755)]).is_err());
        assert!(archive(&[Entry::dir("x", 0o040_755)]).is_err());
    }
}

//! `cargo xtask install-vm`: builds the guest kernel and root file system and installs them where
//! `hafend` boots them from (`~/.hafen/vm/{Image,rootfs.erofs}`, see `hafen_core::paths`), plus
//! the empty data disk template `data.ext4` that `hafend` clones into `data.img` on its first
//! start. `data.img` itself, the user's images and containers, is never touched.
//!
//! Every file is copied to a temporary file in the target directory, synced and then renamed over
//! the old one, so `hafend` never sees a half-written image. A VM that is running keeps the old
//! file open; it boots the new one on its next start.

use std::env;
use std::fs::{self, File};
use std::io::{self, Read as _};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use crate::{Result, kernel, root, rootfs};

/// Where `cargo xtask kernel` puts the guest kernel, relative to the workspace root.
const KERNEL: &str = "target/kernel/Image";
/// Where `cargo xtask rootfs` puts the root file system, relative to the workspace root.
const ROOTFS: &str = "target/rootfs/rootfs.erofs";
/// The data disk template `cargo xtask rootfs` writes next to the root file system.
const DATA_TEMPLATE: &str = "data.ext4";

/// Magic of an arm64 Linux `Image` at offset 0x38 (`Documentation/arch/arm64/booting.rst`).
const ARM64_MAGIC: (usize, &[u8]) = (0x38, b"ARM\x64");
/// Magic of an erofs super block at offset 1024 (`EROFS_SUPER_MAGIC_V1`, little-endian).
const EROFS_MAGIC: (usize, &[u8]) = (1024, &0xE0F5_E1E2_u32.to_le_bytes());
/// Magic of an ext2/3/4 super block (`s_magic` at 1024 + 0x38, little-endian).
const EXT4_MAGIC: (usize, &[u8]) = (1024 + 0x38, &0xEF53_u16.to_le_bytes());

/// Parsed options of `cargo xtask install-vm`.
#[derive(Debug, Default, PartialEq, Eq)]
struct Options {
    /// Install the existing build outputs instead of building them first.
    no_build: bool,
    /// Install this kernel instead of building one.
    kernel: Option<PathBuf>,
    /// Install this root file system instead of building one.
    rootfs: Option<PathBuf>,
    /// Install this data disk template instead of the one next to the root file system.
    data: Option<PathBuf>,
    /// Target directory instead of `~/.hafen/vm`.
    dir: Option<PathBuf>,
}

impl Options {
    fn parse(args: &[String]) -> Result<Self> {
        let mut options = Self::default();
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let mut value = |name: &str| {
                args.next()
                    .map(PathBuf::from)
                    .ok_or_else(|| format!("{name} needs a path"))
            };
            match arg.as_str() {
                "--no-build" => options.no_build = true,
                "--kernel" => options.kernel = Some(value("--kernel")?),
                "--rootfs" => options.rootfs = Some(value("--rootfs")?),
                "--data" => options.data = Some(value("--data")?),
                "--dir" => options.dir = Some(value("--dir")?),
                other => {
                    return Err(format!("unknown option `{other}` (see `cargo xtask help`)"));
                }
            }
        }
        Ok(options)
    }
}

/// One file to install: where it comes from, its name in the target directory, how to check it.
struct Install {
    source: PathBuf,
    name: &'static str,
    magic: (usize, &'static [u8]),
    what: &'static str,
}

pub(crate) fn install_vm(args: &[String]) -> Result {
    let options = Options::parse(args)?;
    let dir = match options.dir {
        Some(dir) => dir,
        None => default_vm_dir()?,
    };

    // Build first (unless told otherwise), so a failed build leaves the installed files alone.
    let build = |given: Option<PathBuf>, build: fn(&[String]) -> Result, output: &str| {
        if given.is_none() && !options.no_build {
            build(&[])?;
        }
        Ok::<_, String>(given.unwrap_or_else(|| root().join(output)))
    };
    let kernel = build(options.kernel, kernel::kernel, KERNEL)?;
    let rootfs = build(options.rootfs, rootfs::rootfs, ROOTFS)?;
    let data = options
        .data
        .unwrap_or_else(|| rootfs.with_file_name(DATA_TEMPLATE));
    let files = [
        Install {
            source: kernel,
            name: "Image",
            magic: ARM64_MAGIC,
            what: "an uncompressed arm64 kernel Image",
        },
        Install {
            source: rootfs,
            name: "rootfs.erofs",
            magic: EROFS_MAGIC,
            what: "an erofs image",
        },
        // Only the template: hafend clones it once into `data.img` and never replaces that.
        Install {
            source: data,
            name: DATA_TEMPLATE,
            magic: EXT4_MAGIC,
            what: "an ext4 image",
        },
    ];
    // Check everything before touching the target directory.
    for file in &files {
        check_magic(&file.source, file.magic)
            .map_err(|e| format!("{e}; expected {}", file.what))?;
    }

    create_private_dir(&dir)?;
    let mut changed = false;
    for file in &files {
        let target = dir.join(file.name);
        if same_contents(&file.source, &target)? {
            eprintln!("= {} (unchanged)", target.display());
            continue;
        }
        install_atomically(&file.source, &target)?;
        eprintln!("→ {}", target.display());
        changed = true;
    }

    if changed {
        eprintln!(
            "note: a saved VM state must not be restored on top of a replaced image (the guest \
             would still describe the old one); discard saved states after installing"
        );
        if hafend_running() {
            eprintln!("note: hafend is running and keeps the old files; restart it to boot these");
        }
    }
    Ok(())
}

/// `~/.hafen/vm`, as in `hafen_core::paths::vm_dir` (xtask stays dependency-free).
fn default_vm_dir() -> Result<PathBuf> {
    env::home_dir()
        .map(|home| home.join(".hafen/vm"))
        .ok_or_else(|| "could not determine the home directory; pass --dir".into())
}

/// Whether a `hafend` answers on its default socket (`$HAFEN_SOCKET` or `~/.hafen/run/`).
fn hafend_running() -> bool {
    let socket = env::var_os("HAFEN_SOCKET")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| env::home_dir().map(|h| h.join(".hafen/run/hafend.sock")));
    socket.is_some_and(|s| UnixStream::connect(s).is_ok())
}

/// Fails unless `path` carries `magic` at its offset.
fn check_magic(path: &Path, (offset, magic): (usize, &[u8])) -> Result {
    let mut head = vec![0; offset + magic.len()];
    File::open(path)
        .and_then(|mut f| f.read_exact(&mut head))
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    if head.ends_with(magic) {
        Ok(())
    } else {
        Err(format!("{} has the wrong format", path.display()))
    }
}

/// Creates `dir` (and its parents) with mode `0700`, like `hafend` does; existing directories
/// are left as they are.
fn create_private_dir(dir: &Path) -> Result {
    use std::os::unix::fs::DirBuilderExt as _;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| format!("cannot create {}: {e}", dir.display()))
}

/// Whether `a` and `b` have the same contents; `false` if `b` does not exist.
fn same_contents(a: &Path, b: &Path) -> Result<bool> {
    let read = |p: &Path| fs::read(p).map_err(|e| format!("cannot read {}: {e}", p.display()));
    match fs::metadata(b) {
        Ok(meta) if meta.len() == fs::metadata(a).map_or(0, |m| m.len()) => {
            Ok(read(a)? == read(b)?)
        }
        Ok(_) => Ok(false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("cannot read {}: {e}", b.display())),
    }
}

/// Copies `source` to a temporary file next to `target`, syncs it and renames it over `target`.
/// Readers see either the old or the new file, never a partial one.
pub(crate) fn install_atomically(source: &Path, target: &Path) -> Result {
    let name = target
        .file_name()
        .ok_or_else(|| format!("{} has no file name", target.display()))?;
    let temporary = target.with_file_name(format!(
        ".{}.install-{}",
        name.to_string_lossy(),
        std::process::id()
    ));
    let result = (|| {
        fs::copy(source, &temporary)?;
        File::open(&temporary)?.sync_all()?;
        fs::rename(&temporary, target)?;
        // Make the rename itself durable.
        File::open(target.parent().unwrap_or(Path::new(".")))?.sync_all()
    })();
    result.map_err(|e: io::Error| {
        let _ = fs::remove_file(&temporary);
        format!(
            "cannot install {} as {}: {e}",
            source.display(),
            target.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|&s| s.to_owned()).collect()
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!("xtask-install-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create scratch dir");
        dir
    }

    #[test]
    fn parses_options() {
        assert_eq!(Options::parse(&[]), Ok(Options::default()));
        let options = Options::parse(&args(&[
            "--no-build",
            "--kernel",
            "/k/Image",
            "--dir",
            "/vm",
        ]))
        .expect("valid options");
        assert!(options.no_build);
        assert_eq!(options.kernel, Some(PathBuf::from("/k/Image")));
        assert_eq!(options.rootfs, None);
        assert_eq!(options.data, None);
        assert_eq!(options.dir, Some(PathBuf::from("/vm")));
        assert!(Options::parse(&args(&["--rootfs"])).is_err());
        assert!(Options::parse(&args(&["--verify"])).is_err());
    }

    #[test]
    fn checks_the_magic() {
        let dir = scratch("magic");
        let mut image = vec![0; 0x40];
        image[0x38..0x3c].copy_from_slice(b"ARM\x64");
        let path = dir.join("Image");
        fs::write(&path, &image).expect("write");
        assert!(check_magic(&path, ARM64_MAGIC).is_ok());
        assert!(check_magic(&path, EROFS_MAGIC).is_err(), "too short");

        let mut erofs = vec![0; 2048];
        erofs[1024..1028].copy_from_slice(&[0xe2, 0xe1, 0xf5, 0xe0]);
        fs::write(&path, &erofs).expect("write");
        assert!(check_magic(&path, EROFS_MAGIC).is_ok());
        assert!(check_magic(&path, ARM64_MAGIC).is_err());
        assert!(check_magic(&path, EXT4_MAGIC).is_err());

        let mut ext4 = vec![0; 2048];
        ext4[1080..1082].copy_from_slice(&[0x53, 0xef]);
        fs::write(&path, &ext4).expect("write");
        assert!(check_magic(&path, EXT4_MAGIC).is_ok());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn installs_atomically_and_detects_unchanged_files() {
        let dir = scratch("atomic");
        let (source, target) = (dir.join("source"), dir.join("vm/Image"));
        fs::write(&source, b"new").expect("write");
        create_private_dir(&dir.join("vm")).expect("create");
        assert!(!same_contents(&source, &target).expect("compare"));

        fs::write(&target, b"old").expect("write");
        assert!(!same_contents(&source, &target).expect("compare"));
        install_atomically(&source, &target).expect("install");
        assert_eq!(fs::read(&target).expect("read"), b"new");
        assert!(same_contents(&source, &target).expect("compare"));
        // No temporary file is left behind.
        let names: Vec<_> = fs::read_dir(dir.join("vm"))
            .expect("list")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(names, ["Image"]);
        let _ = fs::remove_dir_all(dir);
    }
}

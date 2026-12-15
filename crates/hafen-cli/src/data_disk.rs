//! The data disk in `hafen status` and `hafen doctor`.

use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, Read as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

use hafen_client::v1::{DataDisk, DataDiskState, GuestService, GuestServiceState};
use serde::Serialize;

/// Magic of an ext2/3/4 super block (`s_magic` at 1024 + 0x38, little-endian).
const EXT4_MAGIC: (usize, [u8; 2]) = (1024 + 0x38, [0x53, 0xef]);

/// The data disk as `hafen status --json` reports it.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub(crate) struct DataDiskReport {
    /// `disabled`, `attached`, `mounted` or `failed`.
    pub(crate) state: &'static str,
    pub(crate) path: Option<String>,
    pub(crate) image_size_bytes: u64,
    pub(crate) image_allocated_bytes: u64,
    /// The guest's `/var/lib`, while the VM runs.
    pub(crate) fs_size_bytes: Option<u64>,
    pub(crate) fs_used_bytes: Option<u64>,
    pub(crate) discard: bool,
    pub(crate) error: Option<String>,
}

impl DataDiskReport {
    pub(crate) fn from_api(disk: &DataDisk) -> Self {
        let state = match disk.state() {
            DataDiskState::Unspecified => "unknown",
            DataDiskState::Disabled => "disabled",
            DataDiskState::Attached => "attached",
            DataDiskState::Mounted => "mounted",
            DataDiskState::Failed => "failed",
        };
        let running = disk.fs_size_bytes > 0;
        Self {
            state,
            path: Some(disk.path.clone()).filter(|p| !p.is_empty()),
            image_size_bytes: disk.image_size_bytes,
            image_allocated_bytes: disk.image_allocated_bytes,
            fs_size_bytes: running.then_some(disk.fs_size_bytes),
            fs_used_bytes: running.then_some(disk.fs_used_bytes),
            discard: disk.discard,
            error: Some(disk.error.clone()).filter(|e| !e.is_empty()),
        }
    }

    /// One line for `hafen status`.
    pub(crate) fn line(&self) -> String {
        let mut line = match self.state {
            "failed" => format!("❌ {}", self.error.as_deref().unwrap_or("failed")),
            "disabled" => "none (container data lives in memory)".to_owned(),
            state => state.to_owned(),
        };
        if let (Some(size), Some(used)) = (self.fs_size_bytes, self.fs_used_bytes)
            && self.state != "disabled"
            && self.state != "failed"
        {
            let _ = write!(line, ", {} of {} used", bytes(used), bytes(size));
        }
        if let Some(path) = &self.path
            && self.state != "failed"
        {
            let _ = write!(
                line,
                " ({path}: {} on disk)",
                bytes(self.image_allocated_bytes)
            );
        }
        if self.state == "mounted"
            && let Some(error) = &self.error
        {
            let _ = write!(line, "; ⚠️ {error}");
        }
        line
    }
}

/// containerd's supervision as `hafen status --json` reports it.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub(crate) struct ServiceReport {
    /// `running`, `restarting`, `unavailable` or `stopped`.
    pub(crate) state: &'static str,
    pub(crate) pid: Option<u32>,
    pub(crate) restarts: u32,
    pub(crate) last_exit: Option<String>,
}

impl ServiceReport {
    pub(crate) fn from_api(service: &GuestService) -> Self {
        let state = match service.state() {
            GuestServiceState::Unspecified => "unknown",
            GuestServiceState::Running => "running",
            GuestServiceState::Restarting => "restarting",
            GuestServiceState::Unavailable => "unavailable",
            GuestServiceState::Stopped => "stopped",
        };
        Self {
            state,
            pid: Some(service.pid).filter(|&pid| pid != 0),
            restarts: service.restarts,
            last_exit: Some(service.last_exit.clone()).filter(|e| !e.is_empty()),
        }
    }

    /// The supervision part of the `containerd:` line, if there is anything to say.
    pub(crate) fn suffix(&self) -> Option<String> {
        match (self.state, self.restarts, &self.last_exit) {
            ("running", 0, _) => None,
            (state, 0, None) => Some(state.to_owned()),
            (state, restarts, last_exit) => Some(format!(
                "{state}, {restarts} restart(s){}",
                last_exit
                    .as_ref()
                    .map_or_else(String::new, |e| format!(", last {e}"))
            )),
        }
    }
}

/// What `hafen doctor` finds on disk, without the daemon.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub(crate) struct DataDiskCheck {
    /// `ready`, `new` (created on hafend's next start), `not installed` or `broken`.
    pub(crate) state: &'static str,
    pub(crate) path: String,
    /// Something the user has to fix; the disk is never reformatted for them.
    pub(crate) problem: Option<String>,
}

impl DataDiskCheck {
    /// Looks at the data disk `image` and the template it is created from.
    pub(crate) fn run(image: &Path, template: &Path) -> Self {
        let path = image.display().to_string();
        let (state, problem) = match is_ext4(image) {
            Ok(true) => ("ready", None),
            Ok(false) => (
                "broken",
                Some(format!(
                    "{path} is not an ext4 file system; hafend does not attach it and never \
                     reformats it (move it away to start with an empty data disk)"
                )),
            ),
            Err(error) if error.kind() == io::ErrorKind::NotFound => match is_ext4(template) {
                Ok(true) => ("new", None),
                _ => (
                    "not installed",
                    Some(format!(
                        "the data disk template {} is missing; install it with `cargo xtask \
                         install-vm`",
                        template.display()
                    )),
                ),
            },
            Err(error) => ("broken", Some(format!("cannot read {path}: {error}"))),
        };
        Self {
            state,
            path,
            problem,
        }
    }

    /// One line for `hafen doctor`.
    pub(crate) fn line(&self, image: &Path) -> String {
        match (&self.problem, self.state) {
            (Some(problem), "not installed") => format!("⚠️ {problem}"),
            (Some(problem), _) => format!("❌ {problem}"),
            (None, "new") => format!("{}: created on hafend's next start", self.path),
            (None, _) => match std::fs::metadata(image) {
                Ok(meta) => format!(
                    "✅ {} ({}, {} on disk)",
                    self.path,
                    bytes(meta.len()),
                    bytes(meta.blocks().saturating_mul(512))
                ),
                Err(_) => format!("✅ {}", self.path),
            },
        }
    }
}

fn is_ext4(path: &Path) -> io::Result<bool> {
    let (offset, magic) = EXT4_MAGIC;
    let mut head = vec![0; offset + magic.len()];
    match File::open(path)?.read_exact(&mut head) {
        Ok(()) => Ok(head.ends_with(&magic)),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        Err(error) => Err(error),
    }
}

/// `1.5 GiB`, `512 MiB`, `12 KiB`, `7 B`.
pub(crate) fn bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut unit = 0;
    let mut whole = n;
    while whole >= 1024 && unit < UNITS.len() - 1 {
        whole /= 1024;
        unit += 1;
    }
    if unit == 0 {
        return format!("{n} B");
    }
    // One decimal from integer arithmetic: tenths of the unit.
    let tenths = u128::from(n) * 10 / (1_u128 << (10 * unit));
    let (int, frac) = (tenths / 10, tenths % 10);
    if frac == 0 || int >= 100 {
        format!("{int} {}", UNITS[unit])
    } else {
        format!("{int}.{frac} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use super::*;

    const GIB: u64 = 1 << 30;

    #[test]
    fn formats_sizes() {
        assert_eq!(bytes(7), "7 B");
        assert_eq!(bytes(12 * 1024), "12 KiB");
        assert_eq!(bytes(1536 << 20), "1.5 GiB");
        assert_eq!(bytes(64 * GIB), "64 GiB");
        assert_eq!(bytes(150 * GIB + 1), "150 GiB");
    }

    #[test]
    fn status_lines() {
        let mounted = DataDiskReport::from_api(&DataDisk {
            state: DataDiskState::Mounted.into(),
            path: "/vm/data.img".into(),
            image_size_bytes: 64 * GIB,
            image_allocated_bytes: 2 * GIB,
            fs_size_bytes: 63 * GIB,
            fs_used_bytes: 1536 << 20,
            fs_available_bytes: 60 * GIB,
            error: String::new(),
            discard: true,
        });
        assert_eq!(
            mounted.line(),
            "mounted, 1.5 GiB of 63 GiB used (/vm/data.img: 2 GiB on disk)"
        );
        let failed = DataDiskReport::from_api(&DataDisk {
            state: DataDiskState::Failed.into(),
            path: "/vm/data.img".into(),
            error: "/vm/data.img is not an ext4 file system".into(),
            fs_size_bytes: GIB,
            ..DataDisk::default()
        });
        assert_eq!(failed.state, "failed");
        assert_eq!(failed.line(), "❌ /vm/data.img is not an ext4 file system");
        let disabled = DataDiskReport::from_api(&DataDisk {
            state: DataDiskState::Disabled.into(),
            ..DataDisk::default()
        });
        assert_eq!(disabled.path, None);
        assert_eq!(disabled.fs_size_bytes, None);
        assert_eq!(disabled.line(), "none (container data lives in memory)");
    }

    #[test]
    fn service_suffixes() {
        let running = GuestService {
            state: GuestServiceState::Running.into(),
            pid: 42,
            ..GuestService::default()
        };
        assert_eq!(ServiceReport::from_api(&running).suffix(), None);
        let restarted = GuestService {
            state: GuestServiceState::Running.into(),
            pid: 43,
            restarts: 2,
            last_exit: "killed by SIGKILL".into(),
        };
        assert_eq!(
            ServiceReport::from_api(&restarted).suffix().as_deref(),
            Some("running, 2 restart(s), last killed by SIGKILL")
        );
        let missing = GuestService {
            state: GuestServiceState::Unavailable.into(),
            ..GuestService::default()
        };
        let report = ServiceReport::from_api(&missing);
        assert_eq!(report.pid, None);
        assert_eq!(report.suffix().as_deref(), Some("unavailable"));
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hafen-cli-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create scratch dir");
        dir
    }

    fn ext4(path: &Path) {
        let mut bytes = vec![0; 2048];
        bytes[EXT4_MAGIC.0..EXT4_MAGIC.0 + 2].copy_from_slice(&EXT4_MAGIC.1);
        fs::write(path, bytes).expect("write");
    }

    #[test]
    fn doctor_checks_the_image_and_the_template() {
        let dir = scratch("doctor");
        let (image, template) = (dir.join("data.img"), dir.join("data.ext4"));
        let check = DataDiskCheck::run(&image, &template);
        assert_eq!(check.state, "not installed");
        assert!(check.problem.expect("problem").contains("install-vm"));

        ext4(&template);
        let check = DataDiskCheck::run(&image, &template);
        assert_eq!((check.state, check.problem.is_none()), ("new", true));

        ext4(&image);
        let check = DataDiskCheck::run(&image, &template);
        assert_eq!((check.state, check.problem.is_none()), ("ready", true));
        assert!(
            check.line(&image).starts_with("✅"),
            "{}",
            check.line(&image)
        );

        fs::write(&image, b"garbage").expect("write");
        let check = DataDiskCheck::run(&image, &template);
        assert_eq!(check.state, "broken");
        assert!(check.problem.expect("problem").contains("never reformats"));
        let _ = fs::remove_dir_all(dir);
    }
}

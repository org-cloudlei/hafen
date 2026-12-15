//! Echo suppression: forward a path only if its content-relevant state changed.
//!
//! The guest raises inotify events by setting a path's mode to its current value (see
//! `hafen-init`'s `shares` module). On the host that changes the ctime, and `FSEvents` reports
//! the path again. Forwarding that echo would make the guest touch the path again, forever. The
//! [`Debouncer`] remembers what it last forwarded for each path (type, size, mtime, or missing)
//! and drops events after which none of that changed: the echo, but also pure `chmod`/`chown`/
//! xattr changes on the host, which watchers do not care about.
//!
//! Memory is bounded: when [`Debouncer::CAPACITY`] paths are remembered, the table is cleared,
//! which at worst forwards one extra event per path.

use std::collections::HashMap;
use std::fs::Metadata;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

/// What matters about a path for file watchers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileState {
    /// The path does not exist.
    Missing,
    /// The path exists.
    Present {
        /// File type bits (`S_IFMT`).
        kind: u32,
        /// Size in bytes.
        size: u64,
        /// Modification time in nanoseconds since the epoch.
        mtime_ns: i128,
    },
}

impl FileState {
    /// The state of `path` (`lstat`); errors other than "not found" count as missing, too.
    #[must_use]
    pub fn of(path: &Path) -> Self {
        // An unreadable path is as good as gone for a watcher in the guest.
        std::fs::symlink_metadata(path).map_or(Self::Missing, |m| Self::from_metadata(&m))
    }

    /// The state described by `metadata`.
    #[must_use]
    pub fn from_metadata(metadata: &Metadata) -> Self {
        Self::Present {
            kind: metadata.mode() & 0o170_000,
            size: metadata.size(),
            mtime_ns: i128::from(metadata.mtime()) * 1_000_000_000
                + i128::from(metadata.mtime_nsec()),
        }
    }
}

/// Remembers the last forwarded state of each path.
#[derive(Debug, Default)]
pub struct Debouncer {
    last: HashMap<PathBuf, FileState>,
}

impl Debouncer {
    /// Most paths remembered before the table is cleared (about 2 MB).
    pub const CAPACITY: usize = 16 * 1024;

    /// An empty table.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether a change of `path` to `state` should be forwarded: `true` the first time and
    /// whenever the state differs from the one forwarded last.
    pub fn should_forward(&mut self, path: &Path, state: FileState) -> bool {
        if self.last.get(path) == Some(&state) {
            return false;
        }
        if self.last.len() >= Self::CAPACITY && !self.last.contains_key(path) {
            self.last.clear();
        }
        self.last.insert(path.to_owned(), state);
        true
    }

    /// Number of remembered paths.
    #[must_use]
    pub fn len(&self) -> usize {
        self.last.len()
    }

    /// Whether no path is remembered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.last.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use std::fs::{self, Permissions};
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    fn present(size: u64, mtime_ns: i128) -> FileState {
        FileState::Present {
            kind: 0o100_000,
            size,
            mtime_ns,
        }
    }

    #[test]
    fn forwards_changes_and_drops_repeats() {
        let mut debouncer = Debouncer::new();
        let path = Path::new("/Users/me/a.js");
        assert!(
            debouncer.should_forward(path, present(10, 1)),
            "first event"
        );
        assert!(!debouncer.should_forward(path, present(10, 1)), "echo");
        assert!(debouncer.should_forward(path, present(10, 2)), "new mtime");
        assert!(debouncer.should_forward(path, present(11, 2)), "new size");
        assert!(
            debouncer.should_forward(path, FileState::Missing),
            "deleted"
        );
        assert!(
            !debouncer.should_forward(path, FileState::Missing),
            "still deleted"
        );
        assert!(debouncer.should_forward(path, present(11, 2)), "recreated");
        assert_eq!(debouncer.len(), 1);
    }

    #[test]
    fn memory_is_bounded() {
        let mut debouncer = Debouncer::new();
        for i in 0..Debouncer::CAPACITY {
            debouncer.should_forward(&PathBuf::from(format!("/p{i}")), FileState::Missing);
        }
        assert_eq!(debouncer.len(), Debouncer::CAPACITY);
        // A known path does not clear the table.
        assert!(!debouncer.should_forward(Path::new("/p0"), FileState::Missing));
        assert_eq!(debouncer.len(), Debouncer::CAPACITY);
        // A new one does.
        assert!(debouncer.should_forward(Path::new("/new"), FileState::Missing));
        assert_eq!(debouncer.len(), 1);
    }

    #[test]
    fn a_chmod_to_the_same_mode_is_an_echo() {
        let dir = std::env::temp_dir().join(format!("hafen-fs-debounce-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("scratch");
        let file = dir.join("a.js");
        fs::write(&file, b"one").expect("write");
        let mut debouncer = Debouncer::new();
        assert!(debouncer.should_forward(&file, FileState::of(&file)));

        // What the guest does to raise an inotify event.
        fs::set_permissions(&file, Permissions::from_mode(0o644)).expect("chmod");
        assert!(!debouncer.should_forward(&file, FileState::of(&file)));

        fs::write(&file, b"two!").expect("write");
        assert!(debouncer.should_forward(&file, FileState::of(&file)));
        fs::remove_file(&file).expect("remove");
        assert_eq!(FileState::of(&file), FileState::Missing);
        assert!(debouncer.should_forward(&file, FileState::Missing));
        fs::remove_dir_all(&dir).expect("cleanup");
    }
}

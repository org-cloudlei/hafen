//! Bind mounts of Mac paths and the guest Docker socket.
//!
//! The VM sees the Mac only through the directories `hafend` shares over virtiofs (by default
//! `/Users`), each mounted at its own path in the guest. A Mac bind source must lie in one of them:
//! its canonical path on the Mac (symbolic links resolved, `/tmp` → `/private/tmp`) is mapped to
//! the same place below the share's mount point in the guest. Anything else is refused with a
//! clear error: shares are fixed while the VM runs (Virtualization.framework configures its
//! devices at boot), so a new one takes `hafend --share PATH` and a restart.
//!
//! As with Docker, `-v` creates a missing source directory (on the Mac, if it would be inside a
//! share); `--mount type=bind` fails instead unless `CreateMountpoint` is set.

use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

/// A Mac directory shared with the VM at the same path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedDir {
    /// The path as configured; also its mount point in the guest.
    pub path: PathBuf,
    pub read_only: bool,
}

/// The shared directories, with their canonical host paths.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Shares {
    dirs: Vec<(PathBuf, SharedDir)>,
}

/// Why a bind source cannot be mounted.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BindError {
    #[error("bind source path does not exist: {0}")]
    Missing(String),
    #[error(
        "Mounts denied: the path {path} is not shared from the host and is not known to Hafen. \
         Shared directories: {shared}. Share another one with `hafend --share PATH`"
    )]
    NotShared { path: String, shared: String },
    #[error("cannot create the bind source {path}: {message}")]
    Create { path: String, message: String },
}

impl Shares {
    #[must_use]
    pub fn new(dirs: impl IntoIterator<Item = SharedDir>) -> Self {
        Self {
            dirs: dirs
                .into_iter()
                .map(|dir| {
                    let canonical =
                        std::fs::canonicalize(&dir.path).unwrap_or_else(|_| dir.path.clone());
                    (canonical, dir)
                })
                .collect(),
        }
    }

    /// The guest path of the canonical host path `path`, if it is inside a share.
    fn guest_path(&self, path: &Path) -> Option<PathBuf> {
        self.dirs.iter().find_map(|(canonical, dir)| {
            let rest = path.strip_prefix(canonical).ok()?;
            Some(if rest.as_os_str().is_empty() {
                dir.path.clone()
            } else {
                dir.path.join(rest)
            })
        })
    }

    /// Whether the (not yet existing) path would be inside a share, judged by its text.
    fn would_be_shared(&self, path: &Path) -> bool {
        self.dirs
            .iter()
            .any(|(canonical, dir)| path.starts_with(canonical) || path.starts_with(&dir.path))
    }

    fn not_shared(&self, path: &str) -> BindError {
        let shared = if self.dirs.is_empty() {
            "none".to_owned()
        } else {
            self.dirs
                .iter()
                .map(|(_, dir)| dir.path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        };
        BindError::NotShared {
            path: path.to_owned(),
            shared,
        }
    }

    /// Only these exact bind sources refer to the VM. Never follow a Mac socket symlink
    /// (which might point at another engine) or create a directory for either spelling.
    pub(super) fn resolve_bind(&self, source: &str, create: bool) -> Result<String, BindError> {
        match source {
            "/var/run/docker.sock" | hafen_guest_api::DOCKER_SOCKET => {
                Ok(hafen_guest_api::DOCKER_SOCKET.to_owned())
            }
            _ => self.resolve(source, create),
        }
    }

    /// The guest path of the bind source `source` (absolute and clean). `create` makes a missing
    /// directory first, as `-v` does.
    pub fn resolve(&self, source: &str, create: bool) -> Result<String, BindError> {
        let path = Path::new(source);
        let clean = path
            .components()
            .all(|c| matches!(c, Component::RootDir | Component::Normal(_)));
        if !path.is_absolute() || !clean {
            return Err(self.not_shared(source));
        }
        match std::fs::symlink_metadata(path) {
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {
                if !create {
                    return Err(BindError::Missing(source.to_owned()));
                }
                if !self.would_be_shared(path) {
                    return Err(self.not_shared(source));
                }
                std::fs::create_dir_all(path).map_err(|error| BindError::Create {
                    path: source.to_owned(),
                    message: error.to_string(),
                })?;
            }
            Err(error) => {
                return Err(BindError::Create {
                    path: source.to_owned(),
                    message: error.to_string(),
                });
            }
        }
        let canonical = std::fs::canonicalize(path).map_err(|error| match error.kind() {
            // A dangling symbolic link.
            ErrorKind::NotFound => BindError::Missing(source.to_owned()),
            _ => BindError::Create {
                path: source.to_owned(),
                message: error.to_string(),
            },
        })?;
        self.guest_path(&canonical)
            .map(|guest| guest.display().to_string())
            .ok_or_else(|| self.not_shared(source))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A temporary directory, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "hafen-shares-{name}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .expect("time")
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).expect("create the temporary directory");
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn shares(dir: &Path) -> Shares {
        Shares::new([SharedDir {
            path: dir.to_owned(),
            read_only: false,
        }])
    }

    #[test]
    fn only_docker_socket_aliases_bypass_shares() {
        let map = Shares::default();
        for create in [false, true] {
            for source in ["/var/run/docker.sock", "/run/docker.sock"] {
                assert_eq!(
                    map.resolve_bind(source, create),
                    Ok("/run/docker.sock".into())
                );
            }
        }
        for source in ["/run", "/run/docker.sock/other", "/var/run/other.sock"] {
            assert!(matches!(
                map.resolve_bind(source, true),
                Err(BindError::NotShared { .. })
            ));
        }
    }

    #[test]
    fn maps_paths_inside_a_share_to_the_share_in_the_guest() {
        let temp = TempDir::new("map");
        let shared = temp.0.join("shared");
        std::fs::create_dir_all(shared.join("project")).expect("mkdir");
        let map = shares(&shared);
        let source = shared.join("project").display().to_string();
        assert_eq!(
            map.resolve_bind(&source, false),
            Ok(shared.join("project").display().to_string())
        );
        assert_eq!(
            map.resolve(&shared.display().to_string(), false),
            Ok(shared.display().to_string())
        );
    }

    #[test]
    fn resolves_symbolic_links_on_the_mac() {
        let temp = TempDir::new("links");
        let shared = temp.0.join("shared");
        let outside = temp.0.join("outside");
        std::fs::create_dir_all(shared.join("real")).expect("mkdir");
        std::fs::create_dir_all(&outside).expect("mkdir");
        std::os::unix::fs::symlink(shared.join("real"), shared.join("inside")).expect("link");
        std::os::unix::fs::symlink(&outside, shared.join("escape")).expect("link");
        let map = shares(&shared);
        assert_eq!(
            map.resolve(&shared.join("inside").display().to_string(), false),
            Ok(shared.join("real").display().to_string())
        );
        assert!(matches!(
            map.resolve(&shared.join("escape").display().to_string(), false),
            Err(BindError::NotShared { .. })
        ));
    }

    #[test]
    fn missing_sources_are_created_only_inside_shares_and_only_for_binds() {
        let temp = TempDir::new("missing");
        let shared = temp.0.join("shared");
        std::fs::create_dir_all(&shared).expect("mkdir");
        let map = shares(&shared);
        let new = shared.join("new/dir");
        let source = new.display().to_string();
        assert_eq!(
            map.resolve(&source, false),
            Err(BindError::Missing(source.clone()))
        );
        assert_eq!(map.resolve(&source, true), Ok(source.clone()));
        assert!(new.is_dir());

        let outside = temp.0.join("outside").display().to_string();
        let error = map.resolve(&outside, true).expect_err("not shared");
        assert!(matches!(error, BindError::NotShared { .. }));
        assert!(!temp.0.join("outside").exists(), "nothing created outside");
        assert!(error.to_string().contains("Mounts denied"), "{error}");
    }

    #[test]
    fn nothing_is_shared_without_shares() {
        let error = Shares::default()
            .resolve("/", false)
            .expect_err("not shared");
        assert_eq!(
            error.to_string(),
            "Mounts denied: the path / is not shared from the host and is not known to Hafen. \
             Shared directories: none. Share another one with `hafend --share PATH`"
        );
    }
}

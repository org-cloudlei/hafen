//! Host → guest path mapping and the coalescing of a batch of changed paths.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// One shared directory: where it is on the host and where the guest mounts it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mapping {
    /// Canonical host directory (as `FSEvents` reports paths: `/private/tmp`, not `/tmp`).
    pub host: PathBuf,
    /// The guest's mount point.
    pub guest: PathBuf,
}

/// The shared directories, for translating host paths into guest paths.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShareMap {
    mappings: Vec<Mapping>,
    excluded: Vec<PathBuf>,
}

impl ShareMap {
    /// Maps the given shares; paths under `excluded` (host paths) are never translated.
    #[must_use]
    pub fn new(mappings: Vec<Mapping>, excluded: Vec<PathBuf>) -> Self {
        Self { mappings, excluded }
    }

    /// The host directories, to watch.
    pub fn host_roots(&self) -> impl Iterator<Item = &Path> {
        self.mappings.iter().map(|m| m.host.as_path())
    }

    /// The excluded host paths.
    #[must_use]
    pub fn excluded(&self) -> &[PathBuf] {
        &self.excluded
    }

    /// The guest mount points.
    pub fn guest_roots(&self) -> impl Iterator<Item = &Path> {
        self.mappings.iter().map(|m| m.guest.as_path())
    }

    /// The guest path of `host`, through the share with the longest host directory that contains
    /// it (whole components only). `None` outside every share or under an excluded path.
    #[must_use]
    pub fn to_guest(&self, host: &Path) -> Option<PathBuf> {
        if self.excluded.iter().any(|e| host.starts_with(e)) {
            return None;
        }
        let mapping = self
            .mappings
            .iter()
            .filter(|m| host.starts_with(&m.host))
            .max_by_key(|m| m.host.as_os_str().len())?;
        let rest = host.strip_prefix(&mapping.host).ok()?;
        Some(if rest.as_os_str().is_empty() {
            mapping.guest.clone()
        } else {
            mapping.guest.join(rest)
        })
    }
}

/// Reduces `paths` to at most `max` paths: while there are more, the deepest paths are replaced
/// by their parent directories (duplicates merge), but never above the guest root they lie in. A
/// watcher of a directory sees an event either way; only which entry it names gets coarser, and
/// shallow paths keep their detail as long as possible.
///
/// Returns the paths in sorted order. If even the roots exceed `max`, the roots are returned.
#[must_use]
pub fn coalesce(paths: BTreeSet<PathBuf>, roots: &[PathBuf], max: usize) -> Vec<PathBuf> {
    let collapsible = |path: &Path| {
        !roots.iter().any(|r| r == path)
            && path
                .parent()
                .is_some_and(|parent| roots.iter().any(|r| parent.starts_with(r)))
    };
    let mut paths = paths;
    while paths.len() > max {
        let Some(deepest) = paths
            .iter()
            .filter(|p| collapsible(p))
            .map(|p| p.components().count())
            .max()
        else {
            break;
        };
        paths = paths
            .into_iter()
            .map(|path| {
                if path.components().count() == deepest && collapsible(&path) {
                    path.parent().map_or(path.clone(), Path::to_owned)
                } else {
                    path
                }
            })
            .collect();
    }
    paths.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map() -> ShareMap {
        ShareMap::new(
            vec![
                Mapping {
                    host: "/Users".into(),
                    guest: "/Users".into(),
                },
                Mapping {
                    host: "/Volumes/Work/src".into(),
                    guest: "/mnt/src".into(),
                },
                Mapping {
                    host: "/Users/me/data".into(),
                    guest: "/data".into(),
                },
            ],
            vec!["/Users/me/Library".into()],
        )
    }

    #[test]
    fn maps_through_the_longest_share() {
        let map = map();
        let guest = |p: &str| map.to_guest(Path::new(p));
        assert_eq!(
            guest("/Users/me/app/a.js"),
            Some("/Users/me/app/a.js".into())
        );
        assert_eq!(guest("/Users"), Some("/Users".into()));
        assert_eq!(guest("/Volumes/Work/src/x/y"), Some("/mnt/src/x/y".into()));
        assert_eq!(guest("/Volumes/Work/src"), Some("/mnt/src".into()));
        assert_eq!(guest("/Users/me/data/db"), Some("/data/db".into()));
        // Whole components only.
        assert_eq!(guest("/Volumes/Work/srcx"), None);
        assert_eq!(guest("/private/tmp/x"), None);
        // Excluded.
        assert_eq!(guest("/Users/me/Library/Caches/x"), None);
        assert_eq!(
            guest("/Users/me/Libraryx"),
            Some("/Users/me/Libraryx".into())
        );
    }

    #[test]
    fn roots_and_exclusions_are_listed() {
        let map = map();
        let hosts: Vec<_> = map.host_roots().collect();
        assert_eq!(hosts.len(), 3);
        assert_eq!(map.guest_roots().nth(1), Some(Path::new("/mnt/src")));
        assert_eq!(map.excluded(), [PathBuf::from("/Users/me/Library")]);
    }

    fn set(paths: &[&str]) -> BTreeSet<PathBuf> {
        paths.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn small_batches_stay_as_they_are() {
        let paths = set(&["/Users/me/a", "/Users/me/b"]);
        assert_eq!(
            coalesce(paths, &["/Users".into()], 2),
            [PathBuf::from("/Users/me/a"), PathBuf::from("/Users/me/b")]
        );
    }

    #[test]
    fn large_batches_collapse_into_directories() {
        let mut paths = BTreeSet::new();
        for package in 0..50 {
            for file in 0..20 {
                paths.insert(PathBuf::from(format!(
                    "/Users/me/app/node_modules/p{package}/lib/f{file}.js"
                )));
            }
        }
        paths.insert("/Users/me/app/src/index.js".into());
        let roots = ["/Users".into()];
        // 1001 files → 50 `lib` directories; the shallower `src/index.js` keeps its name.
        let out = coalesce(paths.clone(), &roots, 100);
        assert_eq!(out.len(), 51);
        assert!(out.contains(&PathBuf::from("/Users/me/app/node_modules/p7/lib")));
        assert!(out.contains(&PathBuf::from("/Users/me/app/src/index.js")));
        // Tighter: up to `node_modules` and `src`.
        let out = coalesce(paths, &roots, 3);
        assert_eq!(
            out,
            [
                PathBuf::from("/Users/me/app/node_modules"),
                PathBuf::from("/Users/me/app/src")
            ]
        );
    }

    #[test]
    fn never_collapses_above_a_root() {
        let roots = ["/Users".into(), "/mnt/src".into()];
        let paths = set(&["/Users/a", "/Users/b", "/mnt/src/c", "/mnt/src/d"]);
        assert_eq!(
            coalesce(paths, &roots, 1),
            [PathBuf::from("/Users"), PathBuf::from("/mnt/src")],
            "the roots, even though that is more than max"
        );
    }
}

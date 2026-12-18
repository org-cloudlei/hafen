//! Host-side test data of the read and install scenarios: a private work directory, the shared
//! read file and the npm project copies, and the manifest that checks an installed tree.
//!
//! Everything lives below one directory the run creates itself (`~/.hafen/bench/work-<run>` or
//! `<--work-dir>/run-<run>`): it is on the volume a project in `~` lives on and inside the
//! directories every Mac engine shares by default (`/Users`). Only that directory is removed at
//! the end; files outside it are never written.

use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{Read as _, Write as _};
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

/// The project files copied for an install; the originals are never written.
pub(crate) const NPM_FILES: [&str; 3] = ["package.json", "package-lock.json", ".npmrc"];

/// The run's private directory.
#[derive(Debug)]
pub(crate) struct Workspace {
    pub(crate) root: PathBuf,
    keep: bool,
}

impl Workspace {
    /// Creates `<base>/run-<run>` (or `~/.hafen/bench/work-<run>`). Fails if it exists: the run
    /// only ever removes a directory it created.
    pub(crate) fn create(base: Option<&Path>, run: &str, keep: bool) -> anyhow::Result<Self> {
        let root = match base {
            Some(b) => b.join(format!("run-{run}")),
            None => hafen_core::paths::home_dir()
                .context("could not determine the home directory")?
                .join("bench")
                .join(format!("work-{run}")),
        };
        if let Some(parent) = root.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("could not create {}", parent.display()))?;
        }
        fs::create_dir(&root).with_context(|| format!("could not create {}", root.display()))?;
        // The path is bind-mounted by absolute path; resolve symlinks (/tmp → /private/tmp).
        let root = fs::canonicalize(&root)?;
        Ok(Self { root, keep })
    }

    /// Removes the directory unless `--keep-work-dir` was given.
    pub(crate) fn finish(self) -> Option<PathBuf> {
        if self.keep {
            return Some(self.root);
        }
        if let Err(e) = fs::remove_dir_all(&self.root) {
            eprintln!("warning: could not remove {}: {e}", self.root.display());
        }
        None
    }
}

/// The file every engine reads, written once per run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ReadFile {
    /// Directory bind-mounted read-only at `/data`.
    pub(crate) dir: PathBuf,
    pub(crate) name: String,
    pub(crate) size: u64,
    /// Permission bits the container must see.
    pub(crate) mode: u32,
    pub(crate) sha256: String,
}

/// Mode of the read file: readable by everyone, so uid mapping does not matter.
const READ_MODE: u32 = 0o644;

/// Writes `size` bytes of incompressible, deterministic data (xorshift64*), `fsync`s them, sets
/// the mode, then reads the file once so the host's page cache holds it (warm host cache: the
/// read scenarios measure the engine's sharing path, not the SSD).
pub(crate) fn write_read_file(dir: &Path, size: u64) -> anyhow::Result<ReadFile> {
    fs::create_dir_all(dir)?;
    let name = "read.bin".to_owned();
    let path = dir.join(&name);
    let mut file =
        File::create(&path).with_context(|| format!("could not create {}", path.display()))?;
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut chunk = vec![0u8; 1 << 20];
    let mut left = size;
    while left > 0 {
        for word in chunk.as_chunks_mut::<8>().0 {
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            word.copy_from_slice(&state.wrapping_mul(0x2545_f491_4f6c_dd1d).to_le_bytes());
        }
        let k = usize::try_from(left).map_or(chunk.len(), |l| l.min(chunk.len()));
        file.write_all(&chunk[..k])?;
        left -= k as u64;
    }
    file.sync_all()?;
    drop(file);
    fs::set_permissions(&path, fs::Permissions::from_mode(READ_MODE))?;
    let sha256 = sha256_file(&path)?;
    Ok(ReadFile {
        dir: dir.to_owned(),
        name,
        size,
        mode: READ_MODE,
        sha256,
    })
}

/// SHA-256 of a file, read in 1 MiB chunks (this also warms the host's page cache).
pub(crate) fn sha256_file(path: &Path) -> anyhow::Result<String> {
    let mut file =
        File::open(path).with_context(|| format!("could not open {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex(&hasher.finalize()))
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// The install project: its lockfile hash and where each engine's copy lives.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct NpmProject {
    /// The source directory as given.
    pub(crate) source: PathBuf,
    pub(crate) lock_sha256: String,
    /// Packages in the lockfile (entries with a `resolved` URL).
    pub(crate) packages: usize,
}

/// Checks that `source` has a package.json and a package-lock.json and describes it.
pub(crate) fn npm_project(source: &Path) -> anyhow::Result<NpmProject> {
    for f in &NPM_FILES[..2] {
        let p = source.join(f);
        if !p.is_file() {
            bail!("{} not found", p.display());
        }
    }
    let lock = source.join("package-lock.json");
    let text = fs::read_to_string(&lock)?;
    Ok(NpmProject {
        source: source.to_owned(),
        lock_sha256: sha256_file(&lock)?,
        packages: text.matches("\"resolved\"").count(),
    })
}

/// Copies the project files into `dest` (created).
pub(crate) fn copy_project(source: &Path, dest: &Path) -> anyhow::Result<()> {
    fs::create_dir_all(dest)?;
    for f in NPM_FILES {
        let from = source.join(f);
        if from.is_file() {
            fs::copy(&from, dest.join(f))
                .with_context(|| format!("could not copy {}", from.display()))?;
        }
    }
    Ok(())
}

/// What a tree looks like: per entry its relative path, type, permission bits, size (files) or
/// target (links), sorted; summarized by counts and the SHA-256 of the listing. Two installs
/// produced the same result if the hashes are equal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Tree {
    pub(crate) files: u64,
    pub(crate) dirs: u64,
    pub(crate) links: u64,
    pub(crate) bytes: u64,
    pub(crate) sha256: String,
    /// The listing itself, kept to show differences; not serialized.
    #[serde(skip)]
    pub(crate) lines: Vec<String>,
}

/// Lists `top` the way `bench/npm-install.sh` does (`f path mode size`, `d path mode`,
/// `l path target`; modes in octal).
pub(crate) fn manifest(top: &Path) -> anyhow::Result<Tree> {
    let mut tree = Tree {
        files: 0,
        dirs: 0,
        links: 0,
        bytes: 0,
        sha256: String::new(),
        lines: Vec::new(),
    };
    walk(top, top, &mut tree)?;
    tree.sha256 = hex(&Sha256::digest(tree.lines.join("\n").as_bytes()));
    Ok(tree)
}

fn walk(top: &Path, dir: &Path, tree: &mut Tree) -> anyhow::Result<()> {
    let mut names: Vec<_> = fs::read_dir(dir)
        .with_context(|| format!("could not list {}", dir.display()))?
        .map(|e| e.map(|e| e.file_name()))
        .collect::<Result<_, _>>()?;
    names.sort();
    for name in names {
        let path = dir.join(&name);
        let rel = path
            .strip_prefix(top)
            .unwrap_or(&path)
            .display()
            .to_string();
        let meta = fs::symlink_metadata(&path)?;
        let mode = meta.mode() & 0o7777;
        if meta.file_type().is_symlink() {
            tree.links += 1;
            let target = fs::read_link(&path)?;
            tree.lines.push(format!("l {rel} {}", target.display()));
        } else if meta.is_dir() {
            tree.dirs += 1;
            tree.lines.push(format!("d {rel} {mode:o}"));
            walk(top, &path, tree)?;
        } else {
            tree.files += 1;
            tree.bytes += meta.len();
            tree.lines.push(format!("f {rel} {mode:o} {}", meta.len()));
        }
    }
    Ok(())
}

/// Lines only in `old` (`- …`) and only in `new` (`+ …`), at most `max`, for error messages.
pub(crate) fn first_differences(old: &[String], new: &[String], max: usize) -> Vec<String> {
    let in_old: std::collections::HashSet<&String> = old.iter().collect();
    let in_new: std::collections::HashSet<&String> = new.iter().collect();
    old.iter()
        .filter(|l| !in_new.contains(l))
        .map(|l| format!("- {l}"))
        .chain(
            new.iter()
                .filter(|l| !in_old.contains(l))
                .map(|l| format!("+ {l}")),
        )
        .take(max)
        .collect()
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("hafen-fixture-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        p
    }

    #[test]
    fn workspace_is_created_once_and_removed() {
        let base = scratch("ws");
        let ws = Workspace::create(Some(&base), "r1", false).expect("create");
        assert!(ws.root.ends_with("run-r1") && ws.root.is_dir());
        // A second run with the same id must not reuse (and later remove) the directory.
        assert!(Workspace::create(Some(&base), "r1", false).is_err());
        let root = ws.root.clone();
        assert_eq!(ws.finish(), None);
        assert!(!root.exists());
        let kept = Workspace::create(Some(&base), "r2", true).expect("create");
        assert_eq!(kept.finish().as_deref().map(Path::is_dir), Some(true));
        fs::remove_dir_all(&base).expect("cleanup");
    }

    #[test]
    fn read_file_is_deterministic_and_incompressible() {
        let dir = scratch("read");
        let a = write_read_file(&dir.join("a"), 3 * (1 << 20) + 5).expect("write");
        let b = write_read_file(&dir.join("b"), 3 * (1 << 20) + 5).expect("write");
        assert_eq!(a.sha256, b.sha256);
        assert_eq!(a.size, 3 * (1 << 20) + 5);
        let path = a.dir.join(&a.name);
        let meta = fs::metadata(&path).expect("stat");
        assert_eq!((meta.len(), meta.mode() & 0o7777), (a.size, 0o644));
        // No repeated 8-byte words in the first MiB: nothing to compress or deduplicate.
        let data = fs::read(&path).expect("read");
        let mut words: Vec<&[u8]> = data[..1 << 20].chunks(8).collect();
        words.sort_unstable();
        words.dedup();
        assert_eq!(words.len(), (1 << 20) / 8);
        fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn manifests_record_types_modes_sizes_and_links() {
        let dir = scratch("tree");
        fs::create_dir_all(dir.join("pkg/bin")).expect("mkdir");
        fs::write(dir.join("pkg/index.js"), "x").expect("write");
        fs::write(dir.join("pkg/bin/cli"), "#!").expect("write");
        fs::set_permissions(dir.join("pkg/bin/cli"), fs::Permissions::from_mode(0o755))
            .expect("chmod");
        fs::set_permissions(dir.join("pkg/index.js"), fs::Permissions::from_mode(0o644))
            .expect("chmod");
        fs::set_permissions(dir.join("pkg"), fs::Permissions::from_mode(0o755)).expect("chmod");
        fs::set_permissions(dir.join("pkg/bin"), fs::Permissions::from_mode(0o755)).expect("chmod");
        symlink("../pkg/bin/cli", dir.join("cli")).expect("symlink");

        let tree = manifest(&dir).expect("manifest");
        assert_eq!(
            tree.lines,
            [
                "l cli ../pkg/bin/cli",
                "d pkg 755",
                "d pkg/bin 755",
                "f pkg/bin/cli 755 2",
                "f pkg/index.js 644 1",
            ]
        );
        assert_eq!(
            (tree.files, tree.dirs, tree.links, tree.bytes),
            (2, 2, 1, 3)
        );

        // A mode change alone changes the hash.
        fs::set_permissions(dir.join("pkg/index.js"), fs::Permissions::from_mode(0o600))
            .expect("chmod");
        let changed = manifest(&dir).expect("manifest");
        assert_ne!(changed.sha256, tree.sha256);
        assert_eq!(
            first_differences(&tree.lines, &changed.lines, 5),
            ["- f pkg/index.js 644 1", "+ f pkg/index.js 600 1"]
        );
        fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn copies_only_the_project_files() {
        let dir = scratch("npm");
        let src = dir.join("src");
        fs::create_dir_all(src.join("node_modules")).expect("mkdir");
        assert!(npm_project(&src).is_err());
        fs::write(src.join("package.json"), "{}").expect("write");
        fs::write(
            src.join("package-lock.json"),
            r#"{"packages":{"node_modules/a":{"resolved":"x"},"node_modules/b":{"resolved":"y"}}}"#,
        )
        .expect("write");
        let p = npm_project(&src).expect("project");
        assert_eq!(p.packages, 2);
        assert_eq!(p.lock_sha256.len(), 64);
        copy_project(&src, &dir.join("copy")).expect("copy");
        let mut copied: Vec<_> = fs::read_dir(dir.join("copy"))
            .expect("list")
            .map(|e| e.expect("entry").file_name().into_string().expect("utf-8"))
            .collect();
        copied.sort();
        assert_eq!(copied, ["package-lock.json", "package.json"]);
        fs::remove_dir_all(&dir).expect("cleanup");
    }
}

//! A deterministic `npm install`-like workload: many small files, metadata-heavy.
//!
//! What `npm install` does to the file system once the tarballs are in its cache (the part a
//! bind mount slows down; downloads and JavaScript work are left out, so the ratio to native is a
//! pessimistic bound for a real `npm install`):
//!
//! 1. **extract**: create `node_modules/<package>/…` with a few to a hundred files per package,
//!    sizes log-uniform between 64 B and 64 KiB (median 2 KiB, mean 9 KiB), each `create` + `write` +
//!    `fchmod` + `close` (like `node-tar`), then the package's `package.json`;
//! 2. **resolve**: Node's module resolution for three dependencies per package: `stat` the
//!    `node_modules` candidates from the requiring file upwards (two of them miss: negative
//!    lookups), read the found `package.json`, `stat` its `main`;
//! 3. **scan**: walk the whole tree with `readdir` + `lstat` (npm's tree loading, `npm ls`).
//!
//! Each phase runs on [`Workload::threads`] threads (4, like libuv's pool under Node), every
//! thread taking every n-th package (the scan: every n-th top-level entry).
//!
//! Everything is plain `std::fs`, so the host benchmark runs the same code natively on macOS
//! and the guest server over virtiofs. The tree depends only on [`Workload`].

use std::fs::{self, File, Permissions};
use std::io::{self, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Parameters of the workload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Workload {
    /// Number of packages in `node_modules`.
    pub packages: u32,
    /// Seed of the pseudo-random tree.
    pub seed: u64,
    /// Threads doing the work in parallel, like the 4 threads of libuv's pool that run npm's
    /// (Node's) file system calls. Each phase splits the packages among them.
    pub threads: u32,
}

impl Default for Workload {
    /// 1500 packages: about 20 000 files and 180 MB, a mid-sized web project.
    fn default() -> Self {
        Self {
            packages: 1500,
            seed: 1,
            threads: 4,
        }
    }
}

/// How long each phase took.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Timings {
    /// Creating and writing the tree.
    pub extract: Duration,
    /// Module resolution.
    pub resolve: Duration,
    /// Walking the tree.
    pub scan: Duration,
    /// Files written (`package.json` included).
    pub files: u64,
    /// Bytes written.
    pub bytes: u64,
}

impl Timings {
    /// The three phases together.
    #[must_use]
    pub fn total(&self) -> Duration {
        self.extract + self.resolve + self.scan
    }
}

/// xorshift64*: small, fast, good enough to spread file sizes.
#[derive(Debug, Clone)]
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        // Never zero; spread small seeds.
        Self(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    /// Uniform in `0..n` (`n > 0`).
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    /// Uniform index into a slice of `len > 0` elements.
    fn index(&mut self, len: usize) -> usize {
        let len = u64::try_from(len).expect("a slice length fits u64");
        usize::try_from(self.below(len)).expect("below a slice length")
    }
}

/// Subdirectories files are spread over (`""` is the package root).
const DIRS: &[&str] = &[
    "",
    "lib",
    "lib/internal",
    "dist",
    "dist/esm",
    "src",
    "types",
];
const EXTENSIONS: &[&str] = &["js", "js", "js", "d.ts", "map", "json", "md"];
/// Largest file.
const MAX_FILE: usize = 64 * 1024;

/// One package of the tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Package {
    /// Name, possibly scoped (`@scope3/pkg-17`).
    pub name: String,
    /// Files relative to the package directory, with their sizes. The first is `index.js`.
    pub files: Vec<(String, usize)>,
    /// Indexes of the packages it requires.
    pub dependencies: Vec<usize>,
}

/// The packages of `workload`, deterministically.
#[must_use]
pub fn plan(workload: &Workload) -> Vec<Package> {
    let mut rng = Rng::new(workload.seed);
    let count = workload.packages as usize;
    (0..count)
        .map(|i| {
            let name = if rng.below(10) == 0 {
                format!("@scope{}/pkg-{i}", rng.below(20))
            } else {
                format!("pkg-{i}")
            };
            // Most packages are small; one in ten is large.
            let file_count = if rng.below(10) == 0 {
                20 + rng.below(100)
            } else {
                3 + rng.below(8)
            };
            let files = (0..file_count)
                .map(|k| {
                    let path = if k == 0 {
                        "index.js".to_owned()
                    } else {
                        let dir = DIRS[rng.index(DIRS.len())];
                        let ext = EXTENSIONS[rng.index(EXTENSIONS.len())];
                        if dir.is_empty() {
                            format!("f{k}.{ext}")
                        } else {
                            format!("{dir}/f{k}.{ext}")
                        }
                    };
                    // Log-uniform from 64 B to 64 KiB: 64 · 2^(10 · u).
                    let exponent =
                        f64::from(u32::try_from(rng.below(10_000)).expect("small")) / 1000.0;
                    #[allow(
                        clippy::cast_possible_truncation,
                        clippy::cast_sign_loss,
                        reason = "at most 64 KiB, positive"
                    )]
                    let size = (64.0 * exponent.exp2()) as usize;
                    (path, size.min(MAX_FILE))
                })
                .collect();
            let dependencies = if count > 1 {
                (0..3).map(|_| rng.index(count)).collect()
            } else {
                Vec::new()
            };
            Package {
                name,
                files,
                dependencies,
            }
        })
        .collect()
}

fn package_json(package: &Package, packages: &[Package]) -> String {
    let dependencies: Vec<String> = package
        .dependencies
        .iter()
        .map(|&d| format!("\"{}\": \"^1.0.0\"", packages[d].name))
        .collect();
    format!(
        "{{\n  \"name\": \"{}\",\n  \"version\": \"1.0.0\",\n  \"main\": \"index.js\",\n  \"dependencies\": {{ {} }}\n}}\n",
        package.name,
        dependencies.join(", ")
    )
}

/// Runs the three phases in `dir` (created if missing; must not contain `node_modules` yet).
///
/// # Errors
///
/// The first file system error, with the path.
pub fn run(dir: &Path, workload: &Workload) -> io::Result<Timings> {
    let packages = plan(workload);
    let modules = dir.join("node_modules");
    fs::create_dir_all(dir)?;
    if modules.exists() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} exists already", modules.display()),
        ));
    }
    let threads = usize::try_from(workload.threads.max(1)).unwrap_or(1);
    let mut timings = Timings::default();

    let started = Instant::now();
    fs::create_dir_all(&modules)?;
    for (files, bytes) in parallel(threads, |thread| {
        extract(&modules, &packages, thread, threads)
    })? {
        timings.files += files;
        timings.bytes += bytes;
    }
    timings.extract = started.elapsed();

    let started = Instant::now();
    parallel(threads, |thread| {
        resolve(&modules, &packages, thread, threads)
    })?;
    timings.resolve = started.elapsed();

    let started = Instant::now();
    let top: Vec<PathBuf> = with_path(&modules, fs::read_dir(&modules))?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<io::Result<_>>()?;
    let entries: u64 = parallel(threads, |thread| {
        scan(top.iter().skip(thread).step_by(threads))
    })?
    .into_iter()
    .sum();
    timings.scan = started.elapsed();
    if entries < timings.files {
        return Err(io::Error::other(format!(
            "the scan found {entries} entries, {} files were written",
            timings.files
        )));
    }
    Ok(timings)
}

/// Runs `work(thread)` for `thread` in `0..threads` in parallel; the first error wins.
fn parallel<T: Send>(
    threads: usize,
    work: impl Fn(usize) -> io::Result<T> + Sync,
) -> io::Result<Vec<T>> {
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..threads)
            .map(|thread| {
                let work = &work;
                scope.spawn(move || work(thread))
            })
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err(io::Error::other("a workload thread panicked")))
            })
            .collect()
    })
}

/// `stat`s `path` `count` times; the time for all calls and how many found it.
#[must_use]
pub fn stat_loop(path: &Path, count: u32) -> crate::protocol::StatReply {
    let started = Instant::now();
    let found = (0..count)
        .map(|_| u32::from(fs::metadata(path).is_ok()))
        .sum();
    crate::protocol::StatReply {
        elapsed: started.elapsed(),
        found,
    }
}

fn with_path<T>(path: &Path, result: io::Result<T>) -> io::Result<T> {
    result.map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))
}

/// Writes every `threads`-th package from `thread` on; returns the files and bytes written.
fn extract(
    modules: &Path,
    packages: &[Package],
    thread: usize,
    threads: usize,
) -> io::Result<(u64, u64)> {
    let content = vec![b'x'; MAX_FILE];
    let mode = Permissions::from_mode(0o644);
    let (mut files, mut bytes) = (0, 0);
    for package in packages.iter().skip(thread).step_by(threads) {
        let root = modules.join(&package.name);
        for (relative, size) in &package.files {
            let path = root.join(relative);
            if let Some(parent) = path.parent() {
                with_path(parent, fs::create_dir_all(parent))?;
            }
            let mut file = with_path(&path, File::create(&path))?;
            with_path(&path, file.write_all(&content[..*size]))?;
            with_path(&path, file.set_permissions(mode.clone()))?;
            files += 1;
            bytes += *size as u64;
        }
        let path = root.join("package.json");
        let json = package_json(package, packages);
        with_path(&path, fs::write(&path, &json))?;
        files += 1;
        bytes += json.len() as u64;
    }
    Ok((files, bytes))
}

/// Node's lookup of `require(name)` from `<package>/lib/index.js`: every `node_modules` from the
/// requiring directory up to the project. Every `threads`-th package from `thread` on.
fn resolve(modules: &Path, packages: &[Package], thread: usize, threads: usize) -> io::Result<()> {
    for package in packages.iter().skip(thread).step_by(threads) {
        let root = modules.join(&package.name);
        for &dependency in &package.dependencies {
            let name = &packages[dependency].name;
            let candidates: [PathBuf; 3] = [
                root.join("lib/node_modules").join(name),
                root.join("node_modules").join(name),
                modules.join(name),
            ];
            let found = candidates
                .iter()
                .find(|candidate| fs::metadata(candidate).is_ok_and(|m| m.is_dir()))
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::NotFound, format!("cannot resolve {name}"))
                })?;
            let manifest = found.join("package.json");
            let json = with_path(&manifest, fs::read_to_string(&manifest))?;
            if !json.contains("\"main\": \"index.js\"") {
                return Err(io::Error::other(format!("{}: no main", manifest.display())));
            }
            let main = found.join("index.js");
            with_path(&main, fs::metadata(&main))?;
        }
    }
    Ok(())
}

/// Walks the `roots` with `readdir` + `lstat`; returns the number of files and symlinks.
fn scan<'a>(roots: impl Iterator<Item = &'a PathBuf>) -> io::Result<u64> {
    let mut files = 0;
    let mut pending: Vec<PathBuf> = roots.cloned().collect();
    while let Some(dir) = pending.pop() {
        for entry in with_path(&dir, fs::read_dir(&dir))? {
            let path = entry?.path();
            let metadata = with_path(&path, fs::symlink_metadata(&path))?;
            if metadata.is_dir() {
                pending.push(path);
            } else {
                files += 1;
            }
        }
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_plan_is_deterministic_and_realistic() {
        let workload = Workload::default();
        let plan_a = plan(&workload);
        assert_eq!(plan_a, plan(&workload));
        assert_ne!(
            plan_a,
            plan(&Workload {
                seed: 2,
                ..workload
            })
        );
        assert_eq!(plan_a.len(), 1500);

        let files: usize = plan_a.iter().map(|p| p.files.len() + 1).sum();
        let bytes: usize = plan_a
            .iter()
            .flat_map(|p| p.files.iter().map(|(_, size)| size))
            .sum();
        assert!((15_000..30_000).contains(&files), "{files} files");
        assert!((100_000_000..250_000_000).contains(&bytes), "{bytes} bytes");
        let scoped = plan_a.iter().filter(|p| p.name.starts_with('@')).count();
        assert!((50..300).contains(&scoped), "{scoped} scoped");
        assert!(plan_a.iter().all(|p| p.files[0].0 == "index.js"));
        assert!(
            plan_a
                .iter()
                .flat_map(|p| &p.files)
                .all(|(_, size)| (64..=MAX_FILE).contains(size))
        );
    }

    #[test]
    fn runs_natively() {
        let dir = std::env::temp_dir().join(format!("hafen-fsbench-{}", std::process::id()));
        let workload = Workload {
            packages: 40,
            seed: 3,
            threads: 3,
        };
        let timings = run(&dir, &workload).expect("workload");
        let expected: usize = plan(&workload).iter().map(|p| p.files.len() + 1).sum();
        assert_eq!(timings.files, expected as u64);
        assert!(timings.total() > Duration::ZERO);
        // A second run in the same directory is refused instead of measuring overwrites.
        assert_eq!(
            run(&dir, &workload).expect_err("exists").kind(),
            io::ErrorKind::AlreadyExists
        );
        fs::remove_dir_all(&dir).expect("cleanup");
    }
}

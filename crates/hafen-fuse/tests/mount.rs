//! The server behind the real Linux FUSE client: semantics a bind mount must keep.
//!
//! Each test re-runs itself in a user and mount namespace (`unshare --user --map-root-user
//! --mount`), where an unprivileged user may mount FUSE, mounts the server on a scratch
//! directory through `/dev/fuse` and works on the mount with ordinary file system calls, as a
//! container in the guest would. "Host" below is the shared directory the server works on,
//! "guest" the mount.
//!
//! Linux only: on the Mac, the same server is reached from the VM (`hafend
//! --experimental-fuse-shares`), measured with `bench/npm-install.sh`.

#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, reason = "tests")]

use std::fs::{self, File, OpenOptions};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{
    FileExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _, symlink,
};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use std::os::unix::net::UnixStream;

use hafen_fuse::{
    Config, Generations, MessageFd, Profile, Server, StreamSink, StreamSource, serve,
};

const IN_NAMESPACE: &str = "HAFEN_FUSE_TEST_IN_USERNS";

/// Runs `body` in a fresh user and mount namespace (by re-running this test there). Without
/// user namespaces (some hardened kernels) the test reports that and passes.
fn in_userns(test: &str, body: impl FnOnce()) {
    if std::env::var_os(IN_NAMESPACE).is_some() {
        body();
        return;
    }
    let probe = Command::new("unshare")
        .args(["--user", "--map-root-user", "--mount", "true"])
        .status();
    if !probe.is_ok_and(|s| s.success()) {
        eprintln!("SKIPPED {test}: no unprivileged user namespaces (unshare -rm failed)");
        return;
    }
    run_in_userns(test, &[]);
}

/// Runs the test named `test` of this binary in a fresh user and mount namespace, with `env`.
fn run_in_userns(test: &str, env: &[(&str, &str)]) {
    let exe = std::env::current_exe().unwrap();
    let output = Command::new("unshare")
        .args([
            "--user",
            "--map-root-user",
            "--mount",
            "--propagation",
            "private",
        ])
        .arg(exe)
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env(IN_NAMESPACE, "1")
        .envs(env.iter().copied())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{test} in the namespace with {env:?}:\n{stdout}\n{stderr}"
    );
}

/// A mounted server: `host` is the shared directory, `guest` the mount.
struct Mounted {
    host: PathBuf,
    guest: PathBuf,
    scratch: PathBuf,
    server: Arc<Server>,
    thread: Option<JoinHandle<()>>,
}

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn scratch() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "hafen-fuse-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

impl Mounted {
    fn new(profile: Profile) -> Self {
        Self::new_with(profile, false)
    }

    fn new_with(profile: Profile, relay: bool) -> Self {
        Self::new_config(
            Config {
                profile,
                ..Config::default()
            },
            relay,
            4,
        )
    }

    fn new_config(config: Config, relay: bool, workers: usize) -> Self {
        let scratch = scratch();
        let host = scratch.join("host/share");
        let guest = scratch.join("guest/deep/mnt");
        fs::create_dir_all(&host).unwrap();
        fs::create_dir_all(&guest).unwrap();
        Self::mount_config(scratch, host, guest, config, relay, workers, None)
    }

    /// Through the relay with a backing: `backing(host)` names the directory the relay reads
    /// from (the share itself, or something else to test what it refuses).
    fn new_config_backed(config: Config, backing: impl FnOnce(&Path) -> PathBuf) -> Self {
        Self::new_config_backed_memory(config, backing, None)
    }

    /// As [`Self::new_config_backed`], with the relay judging files by `memory` bytes of
    /// available memory instead of the machine's (`Backing::with_memory`).
    fn new_config_backed_memory(
        config: Config,
        backing: impl FnOnce(&Path) -> PathBuf,
        memory: Option<u64>,
    ) -> Self {
        let scratch = scratch();
        let host = scratch.join("host/share");
        let guest = scratch.join("guest/deep/mnt");
        fs::create_dir_all(&host).unwrap();
        fs::create_dir_all(&guest).unwrap();
        let backing = backing(&host);
        fs::create_dir_all(&backing).unwrap();
        Self::mount_config(
            scratch,
            host,
            guest,
            config,
            true,
            8,
            Some((backing, memory)),
        )
    }

    fn mount(scratch: PathBuf, host: PathBuf, guest: PathBuf, profile: Profile) -> Self {
        let config = Config {
            profile,
            ..Config::default()
        };
        Self::mount_config(scratch, host, guest, config, false, 4, None)
    }

    /// `relay`: through `hafen_fuse::relay` and a socket pair, as `hafen-init` and `hafend`
    /// do over vsock, instead of serving `/dev/fuse` directly.
    fn mount_config(
        scratch: PathBuf,
        host: PathBuf,
        guest: PathBuf,
        config: Config,
        relay: bool,
        workers: usize,
        backing: Option<(PathBuf, Option<u64>)>,
    ) -> Self {
        let dev = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/fuse")
            .unwrap();
        let data = format!(
            "fd={},rootmode=40000,user_id=0,group_id=0,default_permissions,allow_other",
            dev.as_raw_fd()
        );
        let data = std::ffi::CString::new(data).unwrap();
        rustix::mount::mount(
            "hafen-test",
            &guest,
            "fuse.hafen",
            rustix::mount::MountFlags::NOSUID | rustix::mount::MountFlags::NODEV,
            data.as_c_str(),
        )
        .unwrap();
        let server = Arc::new(Server::new(&host, config).unwrap());
        let thread = if relay {
            let (guest_end, host_end) = UnixStream::pair().unwrap();
            let relay = thread::spawn(move || match backing {
                Some((dir, memory)) => {
                    let root = std::os::fd::OwnedFd::from(File::open(dir).unwrap());
                    let mut backing = hafen_fuse::backing::Backing::new(root);
                    if let Some(memory) = memory {
                        backing = backing.with_memory(memory);
                    }
                    hafen_fuse::relay::relay_backed(dev, guest_end, backing).unwrap();
                }
                None => hafen_fuse::relay::relay(dev, guest_end).unwrap(),
            });
            let server = Arc::clone(&server);
            thread::spawn(move || {
                let reader = host_end.try_clone().unwrap();
                serve(
                    &server,
                    StreamSource::requests(reader),
                    Arc::new(StreamSink::new(host_end)),
                    workers,
                )
                .unwrap();
                relay.join().unwrap();
            })
        } else {
            let source = MessageFd::new(dev);
            let sink = Arc::new(source.sink());
            let server = Arc::clone(&server);
            thread::spawn(move || serve(&server, source, sink, workers).unwrap())
        };
        Self {
            host,
            guest,
            scratch,
            server,
            thread: Some(thread),
        }
    }

    fn h(&self, rel: &str) -> PathBuf {
        self.host.join(rel)
    }

    fn g(&self, rel: &str) -> PathBuf {
        self.guest.join(rel)
    }

    fn unmount(&mut self) {
        if let Some(thread) = self.thread.take() {
            rustix::mount::unmount(&self.guest, rustix::mount::UnmountFlags::DETACH).unwrap();
            thread.join().unwrap();
        }
    }

    /// Unmounts and mounts a fresh server on the same directories.
    fn remount(mut self, profile: Profile) -> Self {
        self.unmount();
        let scratch = std::mem::take(&mut self.scratch);
        let host = self.host.clone();
        let guest = self.guest.clone();
        std::mem::forget(self);
        Self::mount(scratch, host, guest, profile)
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        self.unmount();
        if !self.scratch.as_os_str().is_empty() {
            let _ = fs::remove_dir_all(&self.scratch);
        }
    }
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
}

fn errno(result: std::io::Result<impl std::fmt::Debug>) -> i32 {
    result.unwrap_err().raw_os_error().unwrap()
}

#[test]
fn files_directories_and_links_round_trip() {
    in_userns("files_directories_and_links_round_trip", || {
        let m = Mounted::new(Profile::lean());
        // The guest writes; the host sees it at once (no write-back cache).
        fs::create_dir(m.g("pkg")).unwrap();
        let mut file = File::create(m.g("pkg/index.js")).unwrap();
        file.write_all(b"module.exports = 1;\n").unwrap();
        assert_eq!(
            fs::read(m.h("pkg/index.js")).unwrap(),
            b"module.exports = 1;\n"
        );
        drop(file);
        let mut file = OpenOptions::new()
            .append(true)
            .open(m.g("pkg/index.js"))
            .unwrap();
        file.write_all(b"// end\n").unwrap();
        drop(file);
        assert_eq!(
            fs::read_to_string(m.g("pkg/index.js")).unwrap(),
            "module.exports = 1;\n// end\n"
        );
        // Random access and truncation.
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(m.g("pkg/index.js"))
            .unwrap();
        file.seek(SeekFrom::Start(7)).unwrap();
        file.write_all(b"EXPORTS").unwrap();
        file.set_len(14).unwrap();
        drop(file);
        assert_eq!(fs::read(m.h("pkg/index.js")).unwrap(), b"module.EXPORTS");

        // Modes as requested, also those the server's umask would change.
        fs::set_permissions(m.g("pkg/index.js"), fs::Permissions::from_mode(0o751)).unwrap();
        assert_eq!(mode(&m.h("pkg/index.js")), 0o751);
        assert_eq!(mode(&m.g("pkg/index.js")), 0o751);
        let old = rustix::process::umask(rustix::fs::Mode::empty());
        fs::create_dir(m.g("open")).unwrap();
        File::create(m.g("open/w")).unwrap();
        rustix::process::umask(old);
        assert_eq!(mode(&m.h("open")), 0o777, "mkdir 0777 with umask 0");
        assert_eq!(mode(&m.h("open/w")), 0o666, "create 0666 with umask 0");

        // Symlinks are stored as links, not followed.
        symlink("index.js", m.g("pkg/main.js")).unwrap();
        assert_eq!(
            fs::read_link(m.h("pkg/main.js")).unwrap(),
            Path::new("index.js")
        );
        assert_eq!(fs::read(m.g("pkg/main.js")).unwrap(), b"module.EXPORTS");
        // Hard links share the inode.
        fs::hard_link(m.g("pkg/index.js"), m.g("pkg/hard.js")).unwrap();
        let a = fs::metadata(m.g("pkg/index.js")).unwrap();
        let b = fs::metadata(m.g("pkg/hard.js")).unwrap();
        assert_eq!(a.ino(), b.ino());
        assert_eq!(a.nlink(), 2);
        // Rename and remove.
        fs::rename(m.g("pkg/hard.js"), m.g("open/moved.js")).unwrap();
        assert!(m.h("open/moved.js").exists() && !m.h("pkg/hard.js").exists());
        fs::remove_file(m.g("open/moved.js")).unwrap();
        fs::remove_file(m.g("open/w")).unwrap();
        fs::remove_dir(m.g("open")).unwrap();
        assert!(!m.h("open").exists());
        let mut names: Vec<_> = fs::read_dir(m.g("pkg"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["index.js", "main.js"]);
        // Owner: as with Apple's server, the guest sees root.
        assert_eq!(a.uid(), 0);
        assert_eq!(a.gid(), 0);
        // statfs answers.
        assert!(rustix::fs::statvfs(&m.guest).unwrap().f_blocks > 0);
        // user.* extended attributes live on the host.
        rustix::fs::setxattr(
            m.g("pkg/index.js"),
            "user.test",
            b"v",
            rustix::fs::XattrFlags::empty(),
        )
        .unwrap();
        let mut buf = [0u8; 8];
        let n = rustix::fs::getxattr(m.h("pkg/index.js"), "user.test", &mut buf[..]).unwrap();
        assert_eq!(&buf[..n], b"v");
    });
}

#[test]
fn errors_have_linux_numbers() {
    in_userns("errors_have_linux_numbers", || {
        let m = Mounted::new(Profile::lean());
        fs::create_dir(m.g("d")).unwrap();
        fs::write(m.g("d/f"), b"x").unwrap();
        assert_eq!(errno(fs::metadata(m.g("missing"))), libc_errno::ENOENT);
        assert_eq!(errno(fs::create_dir(m.g("d"))), libc_errno::EEXIST);
        assert_eq!(errno(fs::remove_dir(m.g("d"))), libc_errno::ENOTEMPTY);
        assert_eq!(errno(fs::remove_file(m.g("d"))), libc_errno::EISDIR);
        assert_eq!(errno(fs::metadata(m.g("d/f/x"))), libc_errno::ENOTDIR);
        assert_eq!(
            errno(
                OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(m.g("d/f"))
            ),
            libc_errno::EEXIST
        );
        assert_eq!(errno(fs::read_link(m.g("d/f"))), libc_errno::EINVAL);
        // Device nodes are never created on the host.
        let dev = rustix::fs::mknodat(
            rustix::fs::CWD,
            m.g("d/null"),
            rustix::fs::FileType::CharacterDevice,
            rustix::fs::Mode::from_bits_truncate(0o666),
            rustix::fs::makedev(1, 3),
        );
        assert!(dev.is_err());
        assert!(!m.h("d/null").exists());
        // `chown` to the reported owner is accepted (npm does it as root), nothing else.
        std::os::unix::fs::chown(m.g("d/f"), Some(0), Some(0)).unwrap();
    });
}

/// Linux errno values the tests expect (this crate has no `libc` dependency).
mod libc_errno {
    pub(crate) const ENOENT: i32 = 2;
    pub(crate) const EEXIST: i32 = 17;
    pub(crate) const ENOTDIR: i32 = 20;
    pub(crate) const EISDIR: i32 = 21;
    pub(crate) const EINVAL: i32 = 22;
    pub(crate) const ENOTEMPTY: i32 = 39;
}

#[test]
fn symlinks_resolve_in_the_guest_never_on_the_host() {
    in_userns("symlinks_resolve_in_the_guest_never_on_the_host", || {
        let m = Mounted::new(Profile::lean());
        // `../secret` from the share root: on the host that is scratch/host/secret, in the
        // guest scratch/guest/deep/secret. The guest must see its own.
        fs::write(m.scratch.join("host/secret"), b"host secret").unwrap();
        fs::write(m.scratch.join("guest/deep/secret"), b"guest file").unwrap();
        symlink("../secret", m.h("escape")).unwrap();
        assert_eq!(fs::read(m.g("escape")).unwrap(), b"guest file");
        // A directory symlink pointing out of the share is not traversed on the host either.
        symlink("..", m.h("up")).unwrap();
        assert_eq!(fs::read(m.g("up/secret")).unwrap(), b"guest file");
        // chmod through the link changes the guest's target, not the host's.
        fs::set_permissions(m.g("escape"), fs::Permissions::from_mode(0o600)).unwrap();
        assert_ne!(mode(&m.scratch.join("host/secret")), 0o600);
        // A host directory swapped for a symlink after the guest looked it up: the guest's
        // next lookup sees the link (and resolves it itself), the host's file outside stays
        // untouched.
        fs::create_dir(m.h("dir")).unwrap();
        fs::write(m.h("dir/a"), b"a").unwrap();
        assert_eq!(fs::read(m.g("dir/a")).unwrap(), b"a");
        fs::rename(m.h("dir"), m.h("dir.old")).unwrap();
        symlink("../secret", m.h("dir")).unwrap();
        m.server.invalidate(&["dir"]);
        assert!(
            fs::symlink_metadata(m.g("dir"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read(m.g("dir")).unwrap(), b"guest file");
    });
}

/// Waits until `f` holds, for at most `limit`.
fn eventually(limit: Duration, mut f: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < limit {
        if f() {
            return true;
        }
        thread::sleep(Duration::from_millis(20));
    }
    f()
}

#[test]
fn host_changes_reach_the_guest_through_invalidation() {
    in_userns("host_changes_reach_the_guest_through_invalidation", || {
        // 10 s caches: without invalidation the guest would see stale data for 10 s.
        let m = Mounted::new(Profile::notified());
        fs::create_dir(m.h("src")).unwrap();
        fs::write(m.h("src/a.js"), b"one").unwrap();
        assert_eq!(fs::read(m.g("src/a.js")).unwrap(), b"one");
        assert!(!m.g("src/new.js").exists(), "cached as missing");
        let before = m
            .server
            .stats()
            .snapshot()
            .get("LOOKUP")
            .map_or(0, |s| s.count);
        assert!(!m.g("src/new.js").exists());
        let after = m
            .server
            .stats()
            .snapshot()
            .get("LOOKUP")
            .map_or(0, |s| s.count);
        assert_eq!(before, after, "the miss is served from the guest's cache");

        // New file after a cached miss.
        fs::write(m.h("src/new.js"), b"new").unwrap();
        assert!(
            !m.g("src/new.js").exists(),
            "still cached before the invalidation"
        );
        assert!(m.server.invalidate(&["src/new.js"]) > 0);
        assert_eq!(fs::read(m.g("src/new.js")).unwrap(), b"new");

        // Changed contents and size of a file the guest has cached.
        fs::write(m.h("src/a.js"), b"two, longer").unwrap();
        m.server.invalidate(&["src/a.js"]);
        assert_eq!(fs::read(m.g("src/a.js")).unwrap(), b"two, longer");
        assert_eq!(fs::metadata(m.g("src/a.js")).unwrap().len(), 11);

        // Mode change.
        fs::set_permissions(m.h("src/a.js"), fs::Permissions::from_mode(0o600)).unwrap();
        m.server.invalidate(&["src/a.js"]);
        assert_eq!(mode(&m.g("src/a.js")), 0o600);

        // Atomic replace (editors): rename over the name.
        fs::write(m.h("src/.a.js.tmp"), b"three").unwrap();
        fs::rename(m.h("src/.a.js.tmp"), m.h("src/a.js")).unwrap();
        m.server.invalidate(&["src/.a.js.tmp", "src/a.js"]);
        assert_eq!(fs::read(m.g("src/a.js")).unwrap(), b"three");

        // Deletion.
        fs::remove_file(m.h("src/new.js")).unwrap();
        m.server.invalidate(&["src/new.js"]);
        assert!(!m.g("src/new.js").exists());

        // Directory listing and a coalesced report of the directory only (the bridge reports
        // directories when a burst is too large).
        let listed = |m: &Mounted| {
            let mut v: Vec<_> = fs::read_dir(m.g("src"))
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            v.sort();
            v
        };
        assert_eq!(listed(&m), ["a.js"]);
        assert!(!m.g("src/b.js").exists());
        fs::write(m.h("src/b.js"), b"b").unwrap();
        fs::create_dir(m.h("src/lib")).unwrap();
        m.server.invalidate(&["src"]);
        assert_eq!(listed(&m), ["a.js", "b.js", "lib"]);
        assert_eq!(fs::read(m.g("src/b.js")).unwrap(), b"b");

        // A renamed directory.
        fs::rename(m.h("src"), m.h("app")).unwrap();
        m.server.invalidate(&["src", "app"]);
        assert!(!m.g("src").exists());
        assert_eq!(fs::read(m.g("app/b.js")).unwrap(), b"b");
    });
}

#[test]
fn without_invalidation_the_timeouts_bound_staleness() {
    in_userns("without_invalidation_the_timeouts_bound_staleness", || {
        // The Apple-like profile (1 s, misses not cached) needs no invalidation at all.
        let m = Mounted::new(Profile::apple());
        fs::write(m.h("a"), b"one").unwrap();
        assert_eq!(fs::read(m.g("a")).unwrap(), b"one");
        assert!(!m.g("b").exists());
        fs::write(m.h("b"), b"b").unwrap();
        assert!(m.g("b").exists(), "misses are not cached");
        fs::write(m.h("a"), b"two, longer").unwrap();
        assert!(eventually(Duration::from_secs(3), || fs::read(m.g("a"))
            .is_ok_and(|v| v == b"two, longer")));
        // `lean` caches misses for 1 s: the new file appears within that.
        drop(m);
        let m = Mounted::new(Profile::lean());
        assert!(!m.g("c").exists());
        fs::write(m.h("c"), b"c").unwrap();
        assert!(eventually(Duration::from_secs(3), || m.g("c").exists()));
    });
}

#[test]
fn guest_writes_are_visible_and_persist() {
    in_userns("guest_writes_are_visible_and_persist", || {
        let m = Mounted::new(Profile::notified());
        fs::create_dir_all(m.g("a/b")).unwrap();
        let mut f = File::create(m.g("a/b/data")).unwrap();
        let block = vec![0x5a; 300_000];
        f.write_all(&block).unwrap();
        // Visible on the host before close (no write-back cache) ...
        assert_eq!(fs::metadata(m.h("a/b/data")).unwrap().len(), 300_000);
        f.sync_all().unwrap();
        drop(f);
        // ... and after the guest's own write, the guest's cache is still right.
        let mut back = Vec::new();
        File::open(m.g("a/b/data"))
            .unwrap()
            .read_to_end(&mut back)
            .unwrap();
        assert_eq!(back, block);
        // Remount with a fresh server: everything is on the host.
        let m = m.remount(Profile::lean());
        assert_eq!(fs::read(m.g("a/b/data")).unwrap(), block);
        assert_eq!(
            m.server.nodes(),
            m.server.nodes().min(16),
            "a few inodes, not leaked"
        );
    });
}

#[test]
fn large_sequential_reads() {
    in_userns("large_sequential_reads", || {
        let m = Mounted::new(Profile::notified());
        let data: Vec<u8> = (0..8 << 20).map(|i: u32| (i % 251) as u8).collect();
        fs::write(m.h("big"), &data).unwrap();
        let mut f = File::open(m.g("big")).unwrap();
        let mut buf = vec![0; 1 << 20];
        let mut got = Vec::new();
        loop {
            let n = f.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            got.extend_from_slice(&buf[..n]);
        }
        assert_eq!(got, data);
    });
}

/// Raises the mount's BDI read-ahead window after `INIT`, as `hafen-init` does for virtiofs
/// shares (#79). Writing sysfs needs real root: in an unprivileged user namespace this returns
/// `None` and the caller runs with the kernel's window (run the test binary under `sudo` for
/// the raised one).
fn raise_read_ahead(mount: &Path, kb: u32) -> Option<PathBuf> {
    rustix::fs::statfs(mount).unwrap();
    let dev = fs::metadata(mount).unwrap().dev();
    let (major, minor) = (rustix::fs::major(dev), rustix::fs::minor(dev));
    let path = PathBuf::from(format!("/sys/class/bdi/{major}:{minor}/read_ahead_kb"));
    match fs::write(&path, format!("{kb}\n")) {
        Ok(()) => {
            assert_eq!(fs::read_to_string(&path).unwrap().trim(), kb.to_string());
            Some(path)
        }
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            eprintln!(
                "NOTE: no real root, {} stays at the kernel's default",
                path.display()
            );
            None
        }
        Err(e) => panic!("{}: {e}", path.display()),
    }
}

fn read_all(path: &Path) -> Vec<u8> {
    let mut f = File::open(path).unwrap();
    let mut buf = vec![0; 1 << 20];
    let mut got = Vec::new();
    loop {
        let n = f.read(&mut buf).unwrap();
        if n == 0 {
            return got;
        }
        got.extend_from_slice(&buf[..n]);
    }
}

/// Issue #79: a larger read-ahead window only changes how far the guest reads ahead of a
/// sequential reader. What stays cached across opens is still the server's decision. With an
/// Apple-like server (no `FOPEN_KEEP_CACHE`, 1 s timeouts, 128 KiB `READ`s), every open reads
/// from the host again. So host changes are seen exactly as with the kernel's window: changed
/// in place, replaced by rename, truncated, extended. Another mount keeps its own window.
#[test]
fn a_raised_read_ahead_window_keeps_host_changes_visible() {
    in_userns(
        "a_raised_read_ahead_window_keeps_host_changes_visible",
        || {
            let apple = Profile {
                max_write: 128 << 10,
                ..Profile::apple()
            };
            let m = Mounted::new(apple.clone());
            let other = Mounted::new(apple);
            let raised = raise_read_ahead(&m.guest, 512);
            let reads = |m: &Mounted| {
                m.server
                    .stats()
                    .snapshot()
                    .get("READ")
                    .map_or(0, |s| s.count)
            };
            let len = 4 << 20;
            let mut data: Vec<u8> = (0..len).map(|i: u32| (i % 253) as u8).collect();
            fs::write(m.h("f"), &data).unwrap();
            assert_eq!(read_all(&m.g("f")), data);

            // A reopen reads from the host again: the window fills no cache across opens.
            let before = reads(&m);
            assert_eq!(read_all(&m.g("f")), data);
            assert!(
                reads(&m) - before >= u64::from(len >> 17),
                "a reopen without FOPEN_KEEP_CACHE reads the whole file again"
            );

            // Changed in place, same size and name: visible on the next open, no waiting.
            let mut f = OpenOptions::new().write(true).open(m.h("f")).unwrap();
            f.seek(SeekFrom::Start(1 << 20)).unwrap();
            f.write_all(&[0xee; 4096]).unwrap();
            drop(f);
            data[1 << 20..(1 << 20) + 4096].fill(0xee);
            assert_eq!(read_all(&m.g("f")), data, "changed in place");

            // Replaced by rename (editors, `git checkout`), within the 1 s entry timeout.
            let replaced: Vec<u8> = (0..len).map(|i: u32| (i % 241) as u8).collect();
            fs::write(m.h(".f.tmp"), &replaced).unwrap();
            fs::rename(m.h(".f.tmp"), m.h("f")).unwrap();
            assert!(
                eventually(Duration::from_secs(3), || read_all(&m.g("f")) == replaced),
                "replaced by rename"
            );

            // Truncated and extended, within the 1 s attribute timeout.
            File::options()
                .write(true)
                .open(m.h("f"))
                .unwrap()
                .set_len(1 << 20)
                .unwrap();
            assert!(
                eventually(Duration::from_secs(3), || read_all(&m.g("f"))
                    == replaced[..1 << 20]),
                "truncated"
            );
            let mut f = OpenOptions::new().append(true).open(m.h("f")).unwrap();
            f.write_all(&replaced[1 << 20..]).unwrap();
            drop(f);
            assert!(
                eventually(Duration::from_secs(3), || read_all(&m.g("f")) == replaced),
                "extended"
            );

            // Isolation: the other mount keeps the kernel's window and reads its own files.
            if let Some(path) = raised {
                let dev = fs::metadata(&other.guest).unwrap().dev();
                let theirs = format!(
                    "/sys/class/bdi/{}:{}/read_ahead_kb",
                    rustix::fs::major(dev),
                    rustix::fs::minor(dev)
                );
                assert_ne!(Path::new(&theirs), path);
                assert_eq!(fs::read_to_string(&theirs).unwrap().trim(), "128");
            }
            fs::write(other.h("f"), b"other").unwrap();
            assert_eq!(read_all(&other.g("f")), b"other");
            assert_eq!(read_all(&m.g("f")), replaced);
        },
    );
}

/// A test-controlled data generation per inode, standing in for APFS's (`hafen_fs::generation`
/// on the Mac): the test bumps it after every host change, as APFS does on every write. Values
/// are unique across files, like APFS's `(inode, generation)` pairs. 0 means unknown (a
/// writable mapping on the Mac).
#[derive(Debug, Default)]
struct FakeGenerations {
    by_ino: std::sync::Mutex<std::collections::HashMap<u64, u64>>,
    next: std::sync::atomic::AtomicU64,
}

impl FakeGenerations {
    fn bump(&self, path: &Path) {
        let ino = fs::metadata(path).unwrap().ino();
        let next = self.next.fetch_add(1, Ordering::SeqCst) + 1;
        self.by_ino.lock().unwrap().insert(ino, next);
    }

    fn unknown(&self, path: &Path) {
        let ino = fs::metadata(path).unwrap().ino();
        self.by_ino.lock().unwrap().insert(ino, 0);
    }
}

impl Generations for FakeGenerations {
    fn generation(&self, file: &File) -> Option<std::num::NonZeroU64> {
        let ino = file.metadata().ok()?.ino();
        std::num::NonZeroU64::new(*self.by_ino.lock().unwrap().get(&ino)?)
    }
}

/// Names the profile the `validated` tests run with instead of `validated`
/// (`validated_checks_hold_with_cached_names` runs them again with `validated+names+relay`).
const VALIDATED_AS: &str = "HAFEN_FUSE_TEST_VALIDATED_AS";

fn validated_profile() -> Profile {
    match std::env::var(VALIDATED_AS) {
        Ok(name) => Profile::named(&name).expect("a profile name"),
        Err(_) => Profile::validated(),
    }
}

/// A `validated` mount with `generations`, on 8 workers like `hafend`. Its profile caches no
/// entries or attributes, so no host change needs an invalidation or a wait to be seen.
fn validated(generations: Option<Arc<FakeGenerations>>) -> Mounted {
    Mounted::new_config(
        Config {
            profile: validated_profile(),
            generations: generations.map(|g| g as Arc<dyn Generations>),
            ..Config::default()
        },
        false,
        8,
    )
}

/// Writes `data` at `offset` of the host file and restores its timestamps, as a tool that
/// hides its change would.
fn write_hidden(path: &Path, offset: u64, data: &[u8]) {
    let meta = fs::metadata(path).unwrap();
    let f = OpenOptions::new().write(true).open(path).unwrap();
    std::os::unix::fs::FileExt::write_all_at(&f, data, offset).unwrap();
    f.set_times(
        fs::FileTimes::new()
            .set_modified(meta.modified().unwrap())
            .set_accessed(meta.accessed().unwrap()),
    )
    .unwrap();
}

/// Sets `stop` when dropped, so that helper threads end even if an assertion fails.
struct StopOnDrop(Arc<std::sync::atomic::AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

fn reads(m: &Mounted) -> u64 {
    m.server
        .stats()
        .snapshot()
        .get("READ")
        .map_or(0, |s| s.count)
}

/// Reads `rel` in the guest; returns its data and whether that took `READ`s from the host.
fn read_counted(m: &Mounted, rel: &str) -> (Vec<u8>, bool) {
    let before = reads(m);
    let data = read_all(&m.g(rel));
    (data, reads(m) > before)
}

/// Issue #79, experimental: the guest keeps a file's pages across opens only while the host
/// file's data generation proves it unchanged. Every kind of host change a bind mount must show
/// is visible on the next open, with no waiting; metadata changes keep the cache.
#[test]
fn validated_cache_keeps_pages_only_while_the_generation_holds() {
    in_userns(
        "validated_cache_keeps_pages_only_while_the_generation_holds",
        || {
            let gens = Arc::new(FakeGenerations::default());
            let m = validated(Some(Arc::clone(&gens)));
            let len: u32 = 1 << 20;
            let mut data: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            fs::write(m.h("f"), &data).unwrap();
            gens.bump(&m.h("f"));

            assert_eq!(
                read_counted(&m, "f"),
                (data.clone(), true),
                "first open reads"
            );
            assert_eq!(
                read_counted(&m, "f"),
                (data.clone(), false),
                "unchanged: kept"
            );

            // Metadata only: permissions keep the generation and the cache.
            fs::set_permissions(m.h("f"), fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(read_counted(&m, "f"), (data.clone(), false), "chmod keeps");

            // Same size, in place, timestamps restored: only the generation tells.
            let mtime = fs::metadata(m.h("f")).unwrap().modified().unwrap();
            let f = OpenOptions::new().write(true).open(m.h("f")).unwrap();
            std::os::unix::fs::FileExt::write_all_at(&f, &[0xee; 4096], 4096).unwrap();
            f.set_modified(mtime).unwrap();
            drop(f);
            gens.bump(&m.h("f"));
            data[4096..8192].fill(0xee);
            assert_eq!(
                read_counted(&m, "f"),
                (data.clone(), true),
                "same size, old mtime"
            );
            assert_eq!(read_counted(&m, "f"), (data.clone(), false), "kept again");

            // Through a hard link.
            fs::hard_link(m.h("f"), m.h("link")).unwrap();
            let f = OpenOptions::new().write(true).open(m.h("link")).unwrap();
            std::os::unix::fs::FileExt::write_all_at(&f, &[0x11; 100], 0).unwrap();
            drop(f);
            gens.bump(&m.h("f"));
            data[..100].fill(0x11);
            assert_eq!(read_counted(&m, "f").0, data, "written through a hard link");

            // Truncated, then extended again.
            let half = data.len() / 2;
            File::options()
                .write(true)
                .open(m.h("f"))
                .unwrap()
                .set_len(half as u64)
                .unwrap();
            gens.bump(&m.h("f"));
            assert_eq!(read_counted(&m, "f").0, data[..half], "truncated");
            let mut f = OpenOptions::new().append(true).open(m.h("f")).unwrap();
            f.write_all(&data[half..]).unwrap();
            drop(f);
            gens.bump(&m.h("f"));
            assert_eq!(read_counted(&m, "f").0, data, "extended");

            // Unknown generation (a writable mapping on the Mac): every open reads.
            gens.unknown(&m.h("f"));
            assert_eq!(read_counted(&m, "f"), (data.clone(), true), "unknown: read");
            assert_eq!(
                read_counted(&m, "f"),
                (data.clone(), true),
                "unknown: read again"
            );
            gens.bump(&m.h("f"));
            assert_eq!(
                read_counted(&m, "f"),
                (data.clone(), true),
                "known again: read once"
            );
            assert_eq!(read_counted(&m, "f"), (data.clone(), false), "then kept");

            // Replaced by rename: another inode.
            let replaced: Vec<u8> = (0..len).map(|i| (i % 241) as u8).collect();
            fs::write(m.h(".f.tmp"), &replaced).unwrap();
            gens.bump(&m.h(".f.tmp"));
            fs::rename(m.h(".f.tmp"), m.h("f")).unwrap();
            assert_eq!(read_counted(&m, "f"), (replaced.clone(), true), "replaced");

            // Unlinked and created again.
            fs::remove_file(m.h("f")).unwrap();
            fs::write(m.h("f"), &data).unwrap();
            gens.bump(&m.h("f"));
            assert_eq!(read_counted(&m, "f"), (data.clone(), true), "recreated");

            // Guest writes: the next open reads, even before the host's generation moves.
            let f = OpenOptions::new().write(true).open(m.g("f")).unwrap();
            std::os::unix::fs::FileExt::write_all_at(&f, &[0x22; 10], 0).unwrap();
            drop(f);
            data[..10].fill(0x22);
            assert_eq!(
                read_counted(&m, "f"),
                (data.clone(), true),
                "after a guest write"
            );
            assert_eq!(fs::read(m.h("f")).unwrap(), data, "on the host");
            fs::write(m.g("f"), b"short").unwrap();
            assert_eq!(
                read_counted(&m, "f"),
                (b"short".to_vec(), true),
                "after O_TRUNC"
            );
        },
    );
}

/// Without a generation source, `validated` keeps nothing: every open reads from the host,
/// as with Apple's server.
#[test]
fn validated_cache_without_generations_keeps_nothing() {
    in_userns("validated_cache_without_generations_keeps_nothing", || {
        let m = validated(None);
        fs::write(m.h("f"), vec![7; 1 << 20]).unwrap();
        for _ in 0..3 {
            assert!(read_counted(&m, "f").1, "every open reads");
        }
    });
}

/// Concurrent, overlapping opens on several workers while the host rewrites the file: once a
/// host change (and its generation) is complete, every open that starts afterwards sees it,
/// whatever opens and reads overlapped it, including a handle held open throughout.
#[test]
fn validated_cache_with_overlapping_opens() {
    in_userns("validated_cache_with_overlapping_opens", || {
        let gens = Arc::new(FakeGenerations::default());
        let m = Arc::new(validated(Some(Arc::clone(&gens))));
        let len = 256 << 10;
        fs::write(m.h("f"), vec![0; len]).unwrap();
        gens.bump(&m.h("f"));

        let mut held = File::open(m.g("f")).unwrap();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let guard = StopOnDrop(Arc::clone(&stop));
        let readers: Vec<_> = (0..4)
            .map(|_| {
                let m = Arc::clone(&m);
                let stop = Arc::clone(&stop);
                thread::spawn(move || {
                    while !stop.load(Ordering::SeqCst) {
                        assert_eq!(read_all(&m.g("f")).len(), len);
                    }
                })
            })
            .collect();
        for round in 1..=40_u8 {
            write_hidden(&m.h("f"), 0, &vec![round; len]);
            gens.bump(&m.h("f"));
            let mut buf = vec![0; 4096];
            held.seek(SeekFrom::Start(0)).unwrap();
            held.read_exact(&mut buf).unwrap();
            assert!(
                read_all(&m.g("f")).iter().all(|&b| b == round),
                "round {round}"
            );
        }
        drop(guard);
        for reader in readers {
            reader.join().unwrap();
        }
        drop(held);
        assert!(read_all(&m.g("f")).iter().all(|&b| b == 40), "final");
        assert!(!read_counted(&m, "f").1, "kept once settled");
    });
}

/// The race found on the Mac with the first version: after a small hidden host change, eight
/// synchronized threads open and read at once. The first open that sees the new generation
/// drops the pages, but a parallel open's `KEEP_CACHE` reply could reach the guest before that
/// drop. Now an open keeps only after a read on a handle whose open dropped the pages.
/// On a local Linux mount the window is too narrow to hit: the first version passes this test
/// here too. The deterministic check is the unit test
/// `cache::tests::only_a_read_on_the_pending_handle_confirms`; the Mac reproduces the race
/// over vsock.
#[test]
fn validated_cache_synchronized_reopens_after_a_hidden_change() {
    in_userns(
        "validated_cache_synchronized_reopens_after_a_hidden_change",
        || {
            const THREADS: usize = 8;
            let gens = Arc::new(FakeGenerations::default());
            let m = Arc::new(validated(Some(Arc::clone(&gens))));
            let len = 64 << 10;
            fs::write(m.h("f"), vec![0; len]).unwrap();
            gens.bump(&m.h("f"));
            let host_fd = OpenOptions::new().write(true).open(m.h("f")).unwrap();
            let start = Arc::new(std::sync::Barrier::new(THREADS + 1));
            let done = Arc::new(std::sync::Barrier::new(THREADS + 1));
            let rounds = 100_u8;
            let threads: Vec<_> = (0..THREADS)
                .map(|_| {
                    let (m, start, done) = (Arc::clone(&m), Arc::clone(&start), Arc::clone(&done));
                    thread::spawn(move || {
                        let mut stale = 0;
                        for round in 1..=rounds {
                            start.wait();
                            let data = read_all(&m.g("f"));
                            if data[..256].iter().any(|&b| b != round) {
                                stale += 1;
                            }
                            done.wait();
                        }
                        stale
                    })
                })
                .collect();
            for round in 1..=rounds {
                let meta = fs::metadata(m.h("f")).unwrap();
                std::os::unix::fs::FileExt::write_all_at(&host_fd, &[round; 256], 0).unwrap();
                host_fd
                    .set_times(fs::FileTimes::new().set_modified(meta.modified().unwrap()))
                    .unwrap();
                gens.bump(&m.h("f"));
                start.wait();
                done.wait();
            }
            let stale: usize = threads.into_iter().map(|t| t.join().unwrap()).sum();
            assert_eq!(
                stale,
                0,
                "stale opens out of {}",
                THREADS * usize::from(rounds)
            );
        },
    );
}

/// Found on the Mac: the guest holds a file open through a hard link, the host replaces the
/// other name with a file of the same length and old mtime, and the next open of that name
/// must see the replacement at once, not the linked inode's cached pages. Then the file is
/// truncated and grown back with the old mtime: the next open sees the full new size and
/// data. No invalidation is sent (no notifier), no waiting.
#[test]
fn validated_cache_replacement_after_an_alias_and_regrow() {
    in_userns(
        "validated_cache_replacement_after_an_alias_and_regrow",
        || {
            let gens = Arc::new(FakeGenerations::default());
            let m = validated(Some(Arc::clone(&gens)));
            let len: usize = 8 << 20;
            let old = vec![0xaa; len];
            fs::write(m.h("f"), &old).unwrap();
            gens.bump(&m.h("f"));
            fs::hard_link(m.h("f"), m.h("alias")).unwrap();
            let mtime = fs::metadata(m.h("f")).unwrap().modified().unwrap();

            let held = File::open(m.g("alias")).unwrap();
            assert_eq!(read_all(&m.g("alias")), old);
            assert_eq!(read_all(&m.g("f")), old);
            assert_eq!(read_counted(&m, "f"), (old.clone(), false), "kept");

            // Replaced by a file of the same length and mtime.
            let new = vec![0x55; len];
            fs::write(m.h(".f.tmp"), &new).unwrap();
            File::options()
                .write(true)
                .open(m.h(".f.tmp"))
                .unwrap()
                .set_modified(mtime)
                .unwrap();
            gens.bump(&m.h(".f.tmp"));
            fs::rename(m.h(".f.tmp"), m.h("f")).unwrap();
            assert_eq!(read_all(&m.g("f")), new, "replacement seen at once");
            assert_eq!(
                read_all(&m.g("alias")),
                old,
                "the alias is still the old file"
            );
            drop(held);

            // Truncated, then grown back, with the old mtime.
            let f = OpenOptions::new().write(true).open(m.h("f")).unwrap();
            assert_eq!(read_counted(&m, "f").0, new);
            f.set_len(8192).unwrap();
            f.set_modified(mtime).unwrap();
            gens.bump(&m.h("f"));
            assert_eq!(read_all(&m.g("f")), new[..8192], "truncated, at once");
            let grown = vec![0x77; len];
            std::os::unix::fs::FileExt::write_all_at(&f, &grown, 0).unwrap();
            f.set_modified(mtime).unwrap();
            gens.bump(&m.h("f"));
            assert_eq!(read_all(&m.g("f")), grown, "grown back, full size at once");
        },
    );
}

/// Guest writers through an alias, and through the same name, while other threads open and
/// read: whatever was kept, after the writers finish every open reads what the host has.
#[test]
fn validated_cache_with_guest_writers_and_aliases() {
    in_userns("validated_cache_with_guest_writers_and_aliases", || {
        let gens = Arc::new(FakeGenerations::default());
        let m = Arc::new(validated(Some(Arc::clone(&gens))));
        let len = 128 << 10;
        fs::write(m.h("f"), vec![0; len]).unwrap();
        gens.bump(&m.h("f"));
        fs::hard_link(m.h("f"), m.h("alias")).unwrap();
        assert!(read_counted(&m, "f").1, "a miss first");

        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let guard = StopOnDrop(Arc::clone(&stop));
        let readers: Vec<_> = (0..4)
            .map(|_| {
                let (m, stop) = (Arc::clone(&m), Arc::clone(&stop));
                thread::spawn(move || {
                    while !stop.load(Ordering::SeqCst) {
                        assert_eq!(read_all(&m.g("f")).len(), len);
                    }
                })
            })
            .collect();
        let writers: Vec<_> = ["f", "alias"]
            .into_iter()
            .enumerate()
            .map(|(i, name)| {
                let m = Arc::clone(&m);
                thread::spawn(move || {
                    let f = OpenOptions::new().write(true).open(m.g(name)).unwrap();
                    for round in 0..50_u8 {
                        let offset = (i * len / 2) as u64;
                        std::os::unix::fs::FileExt::write_all_at(&f, &vec![round; len / 2], offset)
                            .unwrap();
                    }
                })
            })
            .collect();
        for writer in writers {
            writer.join().unwrap();
        }
        // The host's generation moves with the guest's writes on the Mac; here the test does.
        gens.bump(&m.h("f"));
        drop(guard);
        for reader in readers {
            reader.join().unwrap();
        }
        let host = fs::read(m.h("f")).unwrap();
        assert!(host.iter().all(|&b| b == 49));
        assert_eq!(read_all(&m.g("f")), host);
        assert_eq!(read_all(&m.g("alias")), host);
    });
}

fn random_bytes(len: usize) -> Vec<u8> {
    let mut data = vec![0; len];
    File::open("/dev/urandom")
        .unwrap()
        .read_exact(&mut data)
        .unwrap();
    data
}

/// A `validated` mount through the relay with a backing (`backing(host)`), 8 workers.
fn backed(generations: &Arc<FakeGenerations>, backing: impl FnOnce(&Path) -> PathBuf) -> Mounted {
    Mounted::new_config_backed(
        Config {
            profile: validated_profile(),
            generations: Some(Arc::clone(generations) as Arc<dyn Generations>),
            backing: true,
            ..Config::default()
        },
        backing,
    )
}

/// Issue #79, experimental: with a backing, large reads come from the relay's private mount
/// (here the shared directory itself), checked against the host's digest; the validated cache
/// still keeps them across opens. Random data, a size that is no multiple of a page.
#[test]
fn backed_reads_come_from_the_backing_and_match() {
    in_userns("backed_reads_come_from_the_backing_and_match", || {
        let gens = Arc::new(FakeGenerations::default());
        let m = backed(&gens, Path::to_path_buf);
        let data = random_bytes((5 << 20) + 123);
        fs::create_dir(m.h("dir")).unwrap();
        fs::write(m.h("dir/f"), &data).unwrap();
        gens.bump(&m.h("dir/f"));
        let _ = raise_read_ahead(&m.guest, 4096);
        assert_eq!(read_counted(&m, "dir/f"), (data.clone(), true));
        let (hints, direct) = m.server.backing_counts();
        assert!(hints > 0, "large reads were hinted");
        assert_eq!(direct, 0, "and all served from the backing");
        assert_eq!(read_counted(&m, "dir/f"), (data.clone(), false), "kept");

        // A hidden same-size change: the next open reads the new bytes, again from the backing.
        write_hidden(&m.h("dir/f"), 1 << 20, &random_bytes(4096));
        gens.bump(&m.h("dir/f"));
        let new = fs::read(m.h("dir/f")).unwrap();
        assert_eq!(read_counted(&m, "dir/f"), (new, true));
        assert_eq!(m.server.backing_counts().1, 0);
    });
}

/// Whatever the backing holds that is not the host's bytes is refused, and the data comes over
/// the stream: other contents at the same path, a symbolic link to the right contents, a
/// missing file, a directory.
#[test]
fn backed_reads_refuse_everything_that_is_not_the_hosts_bytes() {
    in_userns(
        "backed_reads_refuse_everything_that_is_not_the_hosts_bytes",
        || {
            let gens = Arc::new(FakeGenerations::default());
            let m = backed(&gens, |host| host.parent().unwrap().join("other"));
            let other = m.host.parent().unwrap().join("other");
            let len = 1 << 20;
            let cases = ["different", "link", "missing", "dir"];
            for name in cases {
                let data = random_bytes(len);
                fs::write(m.h(name), &data).unwrap();
                gens.bump(&m.h(name));
            }
            fs::write(other.join("different"), random_bytes(len)).unwrap();
            fs::write(other.join("target"), fs::read(m.h("link")).unwrap()).unwrap();
            symlink("target", other.join("link")).unwrap();
            fs::create_dir(other.join("dir")).unwrap();
            for name in cases {
                let before = m.server.backing_counts();
                assert_eq!(read_all(&m.g(name)), fs::read(m.h(name)).unwrap(), "{name}");
                let after = m.server.backing_counts();
                assert!(after.0 > before.0, "{name}: hinted");
                assert_eq!(
                    after.0 - before.0,
                    after.1 - before.1,
                    "{name}: all refused"
                );
            }
        },
    );
}

/// The host hints only a path that still leads to the open file: after a rename on the host
/// (and with another file now at the old path, with the same bytes) reads of the open
/// descriptor come over the stream, and still return the open file's bytes.
#[test]
fn backed_reads_are_never_hinted_for_a_moved_file() {
    in_userns("backed_reads_are_never_hinted_for_a_moved_file", || {
        let gens = Arc::new(FakeGenerations::default());
        let m = backed(&gens, Path::to_path_buf);
        let data = random_bytes(2 << 20);
        fs::write(m.h("f"), &data).unwrap();
        gens.bump(&m.h("f"));
        let mut file = File::open(m.g("f")).unwrap();
        let mut first = vec![0; 1 << 20];
        file.read_exact(&mut first).unwrap();
        assert_eq!(first, data[..1 << 20]);
        fs::rename(m.h("f"), m.h("moved")).unwrap();
        fs::write(m.h("f"), &data).unwrap();
        let before = m.server.backing_counts();
        let mut rest = Vec::new();
        file.read_to_end(&mut rest).unwrap();
        assert_eq!(rest, data[1 << 20..]);
        assert_eq!(m.server.backing_counts(), before, "nothing hinted");
        close_and_wait(&m, file);
    });
}

/// Closes `file` and waits until the server handled its `RELEASE` (sent in the background), so
/// the reply does not meet a relay already gone with the unmount.
fn close_and_wait(m: &Mounted, file: File) {
    let released = || {
        m.server
            .stats()
            .snapshot()
            .get("RELEASE")
            .map_or(0, |op| op.count)
    };
    let before = released();
    drop(file);
    let deadline = Instant::now() + Duration::from_secs(5);
    while released() == before {
        assert!(Instant::now() < deadline, "no RELEASE");
        thread::sleep(Duration::from_millis(1));
    }
    // The reply follows the count; one more round trip lets it through.
    let _ = fs::metadata(&m.guest);
}

/// Negotiation: hints only when the host configured a backing *and* the relay offered one.
#[test]
fn backed_reads_need_both_sides() {
    in_userns("backed_reads_need_both_sides", || {
        let gens = Arc::new(FakeGenerations::default());
        // The relay offers, the host does not want it.
        let m = Mounted::new_config_backed(
            Config {
                profile: validated_profile(),
                generations: Some(Arc::clone(&gens) as Arc<dyn Generations>),
                ..Config::default()
            },
            Path::to_path_buf,
        );
        let data = random_bytes(1 << 20);
        fs::write(m.h("f"), &data).unwrap();
        assert_eq!(read_all(&m.g("f")), data);
        assert_eq!(m.server.backing_counts(), (0, 0));
        drop(m);
        // The host wants it, the relay (an older guest) does not offer.
        let m = Mounted::new_config(
            Config {
                profile: validated_profile(),
                backing: true,
                ..Config::default()
            },
            true,
            8,
        );
        fs::write(m.h("f"), &data).unwrap();
        assert_eq!(read_all(&m.g("f")), data);
        assert_eq!(m.server.backing_counts(), (0, 0));
    });
}

/// Hidden host changes while eight threads reopen and read, through the backing: every open
/// that starts after a change (and its generation) is complete reads exactly that version;
/// a backing read that races a change is refused, never delivered.
#[test]
fn backed_reads_with_hidden_changes_and_concurrent_reopens() {
    in_userns(
        "backed_reads_with_hidden_changes_and_concurrent_reopens",
        || {
            const THREADS: usize = 8;
            let gens = Arc::new(FakeGenerations::default());
            let m = Arc::new(backed(&gens, Path::to_path_buf));
            let len = 512 << 10;
            fs::write(m.h("f"), vec![0; len]).unwrap();
            gens.bump(&m.h("f"));
            let start = Arc::new(std::sync::Barrier::new(THREADS + 1));
            let done = Arc::new(std::sync::Barrier::new(THREADS + 1));
            let rounds = 30_u8;
            let threads: Vec<_> = (0..THREADS)
                .map(|_| {
                    let (m, start, done) = (Arc::clone(&m), Arc::clone(&start), Arc::clone(&done));
                    thread::spawn(move || {
                        let mut stale = 0;
                        for round in 1..=rounds {
                            start.wait();
                            if read_all(&m.g("f")).iter().any(|&b| b != round) {
                                stale += 1;
                            }
                            done.wait();
                        }
                        stale
                    })
                })
                .collect();
            for round in 1..=rounds {
                write_hidden(&m.h("f"), 0, &vec![round; len]);
                gens.bump(&m.h("f"));
                start.wait();
                done.wait();
            }
            let stale: usize = threads.into_iter().map(|t| t.join().unwrap()).sum();
            assert_eq!(stale, 0);
            assert!(m.server.backing_counts().0 > 0);
        },
    );
}

/// A writer on the host while the guest reads through the backing, with no generation
/// source (nothing cached across opens): every read returns bytes the host had, and once the
/// writer is done, an open reads the final contents.
#[test]
fn backed_reads_while_the_host_writes() {
    in_userns("backed_reads_while_the_host_writes", || {
        let m = Arc::new(Mounted::new_config_backed(
            Config {
                profile: validated_profile(),
                backing: true,
                ..Config::default()
            },
            Path::to_path_buf,
        ));
        let len = 1 << 20;
        fs::write(m.h("f"), vec![0; len]).unwrap();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let guard = StopOnDrop(Arc::clone(&stop));
        let readers: Vec<_> = (0..4)
            .map(|_| {
                let (m, stop) = (Arc::clone(&m), Arc::clone(&stop));
                thread::spawn(move || {
                    while !stop.load(Ordering::SeqCst) {
                        let data = read_all(&m.g("f"));
                        // Whole 4 KiB blocks of one round each: writes are block-sized.
                        for block in data.chunks(4096) {
                            assert!(block.iter().all(|&b| b == block[0]), "torn block");
                        }
                    }
                })
            })
            .collect();
        let f = OpenOptions::new().write(true).open(m.h("f")).unwrap();
        for round in 1..=200_u32 {
            let offset = u64::from(round % 256) * 4096;
            std::os::unix::fs::FileExt::write_all_at(&f, &[round.to_le_bytes()[0]; 4096], offset)
                .unwrap();
        }
        f.set_len(len as u64 / 2).unwrap();
        drop(guard);
        for reader in readers {
            reader.join().unwrap();
        }
        assert_eq!(read_all(&m.g("f")), fs::read(m.h("f")).unwrap());
    });
}

/// Size of the files the retention tests read: above `MIN_RETAINED_SIZE` (64 MiB), and long
/// enough that pages are dropped behind the reader (beyond the prefix and `LAG`, 64 MiB), not
/// only when it closes the file.
const RETAINED: usize = 128 << 20;

/// What the relay of the retention tests takes for the guest's available memory: a 128 MiB
/// file does not fit, and the relay keeps a prefix of 24 MiB.
const SMALL_MEMORY: u64 = 48 << 20;

/// A backed `validated` mount whose relay judges files by `memory` bytes of available memory.
fn retained(generations: &Arc<FakeGenerations>, memory: u64) -> Mounted {
    Mounted::new_config_backed_memory(
        Config {
            profile: validated_profile(),
            generations: Some(Arc::clone(generations) as Arc<dyn Generations>),
            backing: true,
            ..Config::default()
        },
        Path::to_path_buf,
        Some(memory),
    )
}

/// `READ`s that reading `rel` in the guest took, after checking its bytes against the host's.
fn reads_for(m: &Mounted, rel: &str) -> u64 {
    let before = reads(m);
    assert_eq!(read_all(&m.g(rel)), fs::read(m.h(rel)).unwrap(), "{rel}");
    reads(m) - before
}

/// Issue #43: a file larger than the guest's available memory keeps a prefix across opens
/// instead of evicting itself: the first pass reads everything, every reopen reads the rest
/// and the same amount again (not more with every pass). A file that fits is left alone.
#[test]
fn retained_reads_keep_a_prefix_of_a_file_larger_than_memory() {
    in_userns(
        "retained_reads_keep_a_prefix_of_a_file_larger_than_memory",
        || {
            let gens = Arc::new(FakeGenerations::default());
            let m = retained(&gens, SMALL_MEMORY);
            fs::write(m.h("f"), random_bytes(RETAINED)).unwrap();
            gens.bump(&m.h("f"));
            let first = reads_for(&m, "f");
            let second = reads_for(&m, "f");
            let third = reads_for(&m, "f");
            assert!(second > 0, "the part beyond the prefix was dropped");
            // The prefix is 24 of 128 MiB: at least a tenth of the reads are saved.
            assert!(10 * second <= 9 * first, "{second} of {first}: prefix kept");
            assert!(
                third.abs_diff(second) <= first / 16,
                "stable across reopens: {second} then {third} of {first}"
            );
            assert_eq!(m.server.backing_counts().1, 0, "all from the backing");
            drop(m);

            // The same file with memory to spare stays cached whole.
            let m = retained(&gens, 256 << 20);
            fs::write(m.h("f"), random_bytes(RETAINED)).unwrap();
            gens.bump(&m.h("f"));
            assert!(reads_for(&m, "f") > 0);
            assert_eq!(reads_for(&m, "f"), 0, "fits: kept whole");
        },
    );
}

/// Issue #43: while the relay keeps a prefix of a large file and drops the rest, every host
/// change is seen on the next open, in the prefix and beyond it: a hidden write (same size,
/// old mtime), a hidden write through a hard link, a replacement by rename with the old mtime
/// (an open alias keeps the old file), and a truncation and regrowth with the old mtime. No
/// notifier is installed, so no invalidation from the host reaches the guest: as if every one
/// were lost, only the validation on open stands between the guest and stale pages. After each
/// change, a second open keeps the prefix again and still reads the host's bytes.
#[test]
fn retained_reads_see_every_host_change() {
    in_userns("retained_reads_see_every_host_change", || {
        let gens = Arc::new(FakeGenerations::default());
        let m = retained(&gens, SMALL_MEMORY);
        fs::write(m.h("f"), random_bytes(RETAINED)).unwrap();
        gens.bump(&m.h("f"));
        fs::hard_link(m.h("f"), m.h("alias")).unwrap();
        let mtime = fs::metadata(m.h("f")).unwrap().modified().unwrap();
        let full = reads_for(&m, "f");
        let kept = |m: &Mounted, what: &str| {
            let changed = reads_for(m, "f");
            let again = reads_for(m, "f");
            assert!(
                again < full,
                "{what}: prefix kept again ({again} of {full})"
            );
            changed
        };
        kept(&m, "start");

        // Hidden writes: in the kept prefix, beyond it, and through the hard link.
        for (what, path, offset) in [
            ("in the prefix", "f", 1 << 20),
            ("beyond the prefix", "f", 100 << 20),
            ("through the hard link", "alias", 5 << 20),
        ] {
            write_hidden(&m.h(path), offset, &random_bytes(4096));
            gens.bump(&m.h(path));
            assert_eq!(fs::metadata(m.h("f")).unwrap().modified().unwrap(), mtime);
            let changed = kept(&m, what);
            assert!(changed > 0, "{what}: read again");
        }

        // Replaced by a file of the same length and mtime, while the alias is open.
        let held = File::open(m.g("alias")).unwrap();
        let old = fs::read(m.h("alias")).unwrap();
        fs::write(m.h(".f.tmp"), random_bytes(RETAINED)).unwrap();
        File::options()
            .write(true)
            .open(m.h(".f.tmp"))
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        gens.bump(&m.h(".f.tmp"));
        fs::rename(m.h(".f.tmp"), m.h("f")).unwrap();
        kept(&m, "replaced");
        assert_eq!(read_all(&m.g("alias")), old, "the alias is the old file");
        drop(held);

        // Truncated, then grown back with other bytes, with the old mtime.
        let f = OpenOptions::new().write(true).open(m.h("f")).unwrap();
        f.set_len(8192).unwrap();
        f.set_modified(mtime).unwrap();
        gens.bump(&m.h("f"));
        assert_eq!(
            read_all(&m.g("f")),
            fs::read(m.h("f")).unwrap(),
            "truncated"
        );
        std::os::unix::fs::FileExt::write_all_at(&f, &random_bytes(RETAINED), 0).unwrap();
        f.set_modified(mtime).unwrap();
        gens.bump(&m.h("f"));
        kept(&m, "grown back");
        assert_eq!(m.server.backing_counts().1, 0);
    });
}

/// Issue #43: hidden host changes while four threads reopen and read a file the relay keeps
/// only a prefix of, so drops behind each reader race the others' `READ`s and their replies
/// in flight: every open that starts after a change reads exactly that version.
#[test]
fn retained_reads_with_hidden_changes_and_concurrent_reopens() {
    in_userns(
        "retained_reads_with_hidden_changes_and_concurrent_reopens",
        || {
            const THREADS: usize = 4;
            let gens = Arc::new(FakeGenerations::default());
            let m = Arc::new(retained(&gens, SMALL_MEMORY));
            fs::write(m.h("f"), vec![0; RETAINED]).unwrap();
            gens.bump(&m.h("f"));
            let start = Arc::new(std::sync::Barrier::new(THREADS + 1));
            let done = Arc::new(std::sync::Barrier::new(THREADS + 1));
            let rounds = 3_u8;
            let threads: Vec<_> = (0..THREADS)
                .map(|_| {
                    let (m, start, done) = (Arc::clone(&m), Arc::clone(&start), Arc::clone(&done));
                    thread::spawn(move || {
                        let mut stale = 0;
                        for round in 1..=rounds {
                            start.wait();
                            // Twice: the second open may keep the prefix of the first.
                            for _ in 0..2 {
                                if read_all(&m.g("f")).iter().any(|&b| b != round) {
                                    stale += 1;
                                }
                            }
                            done.wait();
                        }
                        stale
                    })
                })
                .collect();
            for round in 1..=rounds {
                write_hidden(&m.h("f"), 0, &vec![round; RETAINED]);
                gens.bump(&m.h("f"));
                start.wait();
                done.wait();
            }
            let stale: usize = threads.into_iter().map(|t| t.join().unwrap()).sum();
            assert_eq!(stale, 0);
            assert!(m.server.backing_counts().0 > 0);
        },
    );
}

/// Documents why the write-back cache stays off: with it, the guest kernel keeps its own size
/// of a cached regular file and ignores the host's, even after `INVAL_INODE`. A host append
/// stays invisible while the guest holds the inode (here: an open file).
#[test]
fn writeback_keeps_a_stale_size() {
    in_userns("writeback_keeps_a_stale_size", || {
        let m = Mounted::new(Profile::named("notified+writeback").unwrap());
        fs::write(m.h("log"), b"line 1\n").unwrap();
        let mut reader = File::open(m.g("log")).unwrap();
        let mut first = String::new();
        reader.read_to_string(&mut first).unwrap();
        assert_eq!(first, "line 1\n");
        OpenOptions::new()
            .append(true)
            .open(m.h("log"))
            .unwrap()
            .write_all(b"line 2\n")
            .unwrap();
        m.server.invalidate(&["log"]);
        let size = reader.metadata().unwrap().len();
        assert_eq!(
            size, 7,
            "the guest keeps its size: the reason write-back stays off"
        );
        drop(reader);
        // Without write-back the same sequence shows the new size.
        drop(m);
        let m = Mounted::new(Profile::notified());
        fs::write(m.h("log"), b"line 1\n").unwrap();
        let mut reader = File::open(m.g("log")).unwrap();
        reader.read_to_string(&mut String::new()).unwrap();
        OpenOptions::new()
            .append(true)
            .open(m.h("log"))
            .unwrap()
            .write_all(b"line 2\n")
            .unwrap();
        m.server.invalidate(&["log"]);
        assert_eq!(reader.metadata().unwrap().len(), 14);
        let mut rest = String::new();
        reader.read_to_string(&mut rest).unwrap();
        assert_eq!(rest, "line 2\n");
    });
}

/// What `npm`'s tar extraction does per file: create, write in chunks, chmod, utimes, close.
fn extract_like_npm(root: &Path, files: usize) {
    for i in 0..files {
        let dir = root.join(format!("node_modules/pkg{}/lib", i / 10));
        // npm checks for the directory first (a miss the first time).
        if !dir.exists() {
            fs::create_dir_all(&dir).unwrap();
        }
        let path = dir.join(format!("f{i}.js"));
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        for _ in 0..3 {
            f.write_all(&[b'x'; 5000]).unwrap();
        }
        f.set_permissions(fs::Permissions::from_mode(0o644))
            .unwrap();
        f.set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_mins(8_319_375))
            .unwrap();
        drop(f);
    }
}

#[test]
fn lean_profile_needs_fewer_requests_per_file() {
    in_userns("lean_profile_needs_fewer_requests_per_file", || {
        const FILES: usize = 300;
        let count = |profile: Profile| {
            let m = Mounted::new(profile);
            extract_like_npm(&m.guest, FILES);
            let snap = m.server.stats().snapshot();
            let get = |op: &str| snap.get(op).map_or(0, |s| s.count);
            let sync: u64 = snap
                .iter()
                .filter(|(op, _)| !matches!(**op, "FORGET" | "BATCH_FORGET" | "RELEASE" | "INIT"))
                .map(|(_, s)| s.count)
                .sum();
            eprintln!("{}", m.server.stats().to_json());
            (sync, get("FLUSH"), get("GETXATTR"))
        };
        let (apple, apple_flush, apple_xattr) = count(Profile::apple());
        let (lean, lean_flush, lean_xattr) = count(Profile::lean());
        eprintln!("synchronous requests: apple {apple}, lean {lean} for {FILES} files");
        assert!(apple_flush >= FILES as u64, "one FLUSH per close");
        assert!(
            apple_xattr >= FILES as u64,
            "security.capability before writes"
        );
        assert!(lean_flush <= 1, "FLUSH answered ENOSYS once");
        // HANDLE_KILLPRIV_V2 sets SB_NOSEC: the kernel checks `security.capability` at most
        // once per inode (then marks it S_NOSEC) instead of before every write, and not at all
        // through the direct handles new files get (`new_files_are_written_without_detours`).
        assert!(
            lean_xattr <= FILES as u64,
            "at most one capability check per new file: {lean_xattr}"
        );
        assert!(
            lean_xattr * 2 < apple_xattr,
            "{lean_xattr} vs {apple_xattr}"
        );
        assert!(
            lean * 10 < apple * 9,
            "at least 10 % fewer: {lean} vs {apple}"
        );
    });
}

#[test]
fn works_through_the_stream_relay() {
    in_userns("works_through_the_stream_relay", || {
        let m = Mounted::new_with(Profile::notified(), true);
        extract_like_npm(&m.guest, 50);
        let data: Vec<u8> = (0..3 << 20).map(|i: u32| (i % 253) as u8).collect();
        fs::write(m.g("big"), &data).unwrap();
        assert_eq!(fs::read(m.h("big")).unwrap(), data);
        assert_eq!(fs::read(m.g("big")).unwrap(), data);
        // Notifications travel through the relay on their own thread.
        assert!(!m.g("late").exists());
        fs::write(m.h("late"), b"x").unwrap();
        assert!(m.server.invalidate(&["late"]) > 0);
        assert_eq!(fs::read(m.g("late")).unwrap(), b"x");
        // Unmounting ends the relay and the session (Drop joins both).
    });
}

#[test]
fn a_lost_host_fails_requests_instead_of_hanging() {
    in_userns("a_lost_host_fails_requests_instead_of_hanging", || {
        let scratch = scratch();
        let guest = scratch.join("mnt");
        fs::create_dir_all(&guest).unwrap();
        let dev = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/fuse")
            .unwrap();
        let data = format!(
            "fd={},rootmode=40000,user_id=0,group_id=0,default_permissions,allow_other",
            dev.as_raw_fd()
        );
        rustix::mount::mount(
            "hafen-test",
            &guest,
            "fuse.hafen",
            rustix::mount::MountFlags::empty(),
            std::ffi::CString::new(data).unwrap().as_c_str(),
        )
        .unwrap();
        let (guest_end, host_end) = UnixStream::pair().unwrap();
        let relay = thread::spawn(move || hafen_fuse::relay::relay(dev, guest_end).unwrap());
        // The host goes away before answering anything (not even INIT).
        drop(host_end);
        let started = Instant::now();
        let error = fs::metadata(guest.join("x")).unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(5), "did not hang");
        assert_eq!(error.raw_os_error(), Some(107), "ENOTCONN: {error}");
        relay.join().unwrap();
        rustix::mount::unmount(&guest, rustix::mount::UnmountFlags::DETACH).unwrap();
        let _ = fs::remove_dir_all(&scratch);
    });
}

/// The host takes `INIT` and goes away without answering: the relay, waiting in `/dev/fuse`
/// for a request that cannot come (everything waits for `INIT`), still ends and aborts the
/// mount.
#[test]
fn a_host_lost_after_init_fails_requests_instead_of_hanging() {
    in_userns(
        "a_host_lost_after_init_fails_requests_instead_of_hanging",
        || {
            let scratch = scratch();
            let guest = scratch.join("mnt");
            fs::create_dir_all(&guest).unwrap();
            let dev = OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/fuse")
                .unwrap();
            let data = format!(
                "fd={},rootmode=40000,user_id=0,group_id=0,default_permissions,allow_other",
                dev.as_raw_fd()
            );
            rustix::mount::mount(
                "hafen-test",
                &guest,
                "fuse.hafen",
                rustix::mount::MountFlags::empty(),
                std::ffi::CString::new(data).unwrap().as_c_str(),
            )
            .unwrap();
            let (guest_end, mut host_end) = UnixStream::pair().unwrap();
            let relay = thread::spawn(move || hafen_fuse::relay::relay(dev, guest_end).unwrap());
            // The relay forwarded `INIT`: then the host goes away.
            let mut header = [0; 8];
            host_end.read_exact(&mut header).unwrap();
            assert_eq!(
                u32::from_ne_bytes(header[4..8].try_into().unwrap()),
                26,
                "INIT"
            );
            drop(host_end);
            let started = Instant::now();
            let error = fs::metadata(guest.join("x")).unwrap_err();
            assert!(started.elapsed() < Duration::from_secs(5), "did not hang");
            assert_eq!(error.raw_os_error(), Some(107), "ENOTCONN: {error}");
            relay.join().unwrap();
            rustix::mount::unmount(&guest, rustix::mount::UnmountFlags::DETACH).unwrap();
            let _ = fs::remove_dir_all(&scratch);
        },
    );
}

// Direct writes to new files (#43, `bench/fuse-create.md`).

/// Waits until the server answered a `RELEASE` for every file the guest opened (sent in the
/// background after `close`), so no release is still on its way when the test unmounts.
fn settle(m: &Mounted) {
    let count = |op: &str| m.server.stats().snapshot().get(op).map_or(0, |s| s.count);
    let deadline = Instant::now() + Duration::from_secs(5);
    while count("RELEASE") < count("OPEN") + count("CREATE") {
        assert!(Instant::now() < deadline, "RELEASE missing");
        thread::sleep(Duration::from_millis(1));
    }
    // The reply follows the count; one more round trip lets it through.
    let _ = fs::metadata(&m.guest);
}

/// Creates `count` new files in the guest and writes each in three unaligned 5000-byte calls,
/// write-only or read-write; returns the `GETXATTR` and `WRITE` requests it took.
fn create_and_write(m: &Mounted, count: usize, read_write: bool) -> (u64, u64) {
    let get = |op: &str| m.server.stats().snapshot().get(op).map_or(0, |s| s.count);
    let (xattr, writes) = (get("GETXATTR"), get("WRITE"));
    for i in 0..count {
        let mut f = OpenOptions::new()
            .write(true)
            .read(read_write)
            .create_new(true)
            .open(m.g(&format!("new{i}")))
            .unwrap();
        for _ in 0..3 {
            f.write_all(&[b'x'; 5000]).unwrap();
        }
    }
    for i in 0..count {
        assert_eq!(fs::read(m.h(&format!("new{i}"))).unwrap(), [b'x'; 15000]);
    }
    settle(m);
    (get("GETXATTR") - xattr, get("WRITE") - writes)
}

/// A write-only handle on a file `CREATE` just made is answered with `FOPEN_DIRECT_IO`: no
/// `security.capability` query before the first write, and one `WRITE` per write call even
/// where a call starts inside a page an earlier one filled partly (the page cache sends two).
/// Read-write handles, profiles without `HANDLE_KILLPRIV_V2` and `keep_cache` keep the page
/// cache and its requests.
#[test]
fn new_files_are_written_without_detours() {
    in_userns("new_files_are_written_without_detours", || {
        const FILES: usize = 20;
        for profile in [
            Profile::lean(),
            Profile::validated(),
            Profile::validated_names(),
        ] {
            let m = Mounted::new(profile);
            assert_eq!(create_and_write(&m, FILES, false), (0, 3 * FILES as u64));
            // Through the relay, as in `hafend`.
            let m = Mounted::new_with(m.server.profile().clone(), true);
            assert_eq!(create_and_write(&m, FILES, false), (0, 3 * FILES as u64));
        }
        let page_cache = |profile: Profile, read_write: bool| {
            let m = Mounted::new(profile);
            let (xattr, writes) = create_and_write(&m, FILES, read_write);
            assert!(
                xattr >= FILES as u64 && writes >= 3 * FILES as u64,
                "{xattr} capability checks, {writes} writes"
            );
        };
        page_cache(Profile::lean(), true);
        page_cache(Profile::apple(), false);
        page_cache(Profile::notified(), false);
        // An existing file opened for writing (`OPEN`, not `CREATE`) is not affected either.
        let m = Mounted::new(Profile::lean());
        fs::write(m.h("old"), b"").unwrap();
        let mut f = OpenOptions::new().write(true).open(m.g("old")).unwrap();
        f.write_all(b"data").unwrap();
        drop(f);
        settle(&m);
        let snap = m.server.stats().snapshot();
        assert_eq!(snap.get("GETXATTR").map_or(0, |s| s.count), 1);
        assert_eq!(fs::read(m.h("old")).unwrap(), b"data");
    });
}

/// Direct writes to a new file stay coherent with the guest's other opens of it: a reader
/// whose page cache holds a partly written page, concurrent writers through direct and
/// page-cache handles, and setuid bits, which a writer without `CAP_FSETID` clears through
/// either kind of handle (the user namespace's root lacks it in the initial namespace). A
/// shared mapping is checked in `bench/fuse-create.md` (no `unsafe` in this crate).
#[test]
fn direct_writes_to_new_files_stay_coherent() {
    in_userns("direct_writes_to_new_files_stay_coherent", || {
        for profile in [
            Profile::lean(),
            Profile::validated(),
            Profile::validated_names(),
        ] {
            let m = Mounted::new(profile);
            let mut writer = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(m.g("f"))
                .unwrap();
            writer.write_all(b"aaaa").unwrap();
            let reader = File::open(m.g("f")).unwrap();
            let read = |at: u64| {
                let mut buf = vec![0; 16_384];
                let n = reader.read_at(&mut buf, at).unwrap();
                buf.truncate(n);
                buf
            };
            assert_eq!(read(0), b"aaaa");
            writer.write_all(b"bbbb").unwrap();
            assert_eq!(read(0), b"aaaabbbb", "the cached partial page was dropped");
            writer.write_all_at(b"XY", 1).unwrap();
            assert_eq!(read(0), b"aXYabbbb");
            writer.write_all_at(&[b'a'; 8192], 0).unwrap();
            assert_eq!(read(0), [b'a'; 8192]);
            assert_eq!(fs::read(m.h("f")).unwrap(), [b'a'; 8192]);

            // Concurrent writers: per new file, its direct handle writes the even 3000-byte
            // blocks and a page-cache handle the odd ones, which share pages with them.
            let files: Vec<(File, File)> = (0..4)
                .map(|i| {
                    let path = m.g(&format!("p{i}"));
                    let direct = OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&path)
                        .unwrap();
                    let cached = OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open(&path)
                        .unwrap();
                    (direct, cached)
                })
                .collect();
            thread::scope(|s| {
                for (i, (direct, cached)) in files.iter().enumerate() {
                    let byte = b'0' + u8::try_from(i).unwrap();
                    s.spawn(move || {
                        for block in (0..32_u64).step_by(2) {
                            direct.write_all_at(&[byte; 3000], block * 3000).unwrap();
                        }
                    });
                    s.spawn(move || {
                        for block in (1..32_u64).step_by(2) {
                            cached
                                .write_all_at(&[byte + 10; 3000], block * 3000)
                                .unwrap();
                        }
                    });
                }
            });
            for (i, (_, cached)) in files.iter().enumerate() {
                let byte = b'0' + u8::try_from(i).unwrap();
                let expected: Vec<u8> = (0..32)
                    .flat_map(|block| [if block % 2 == 0 { byte } else { byte + 10 }; 3000])
                    .collect();
                assert_eq!(fs::read(m.h(&format!("p{i}"))).unwrap(), expected);
                assert_eq!(read_all(&m.g(&format!("p{i}"))), expected);
                let mut through = vec![0; expected.len()];
                cached.read_exact_at(&mut through, 0).unwrap();
                assert_eq!(through, expected, "the page-cache handle's pages");
            }

            // setuid and setgid go with the first write, as through the page cache.
            for read_write in [false, true] {
                let name = format!("suid-{read_write}");
                let mut f = OpenOptions::new()
                    .write(true)
                    .read(read_write)
                    .create_new(true)
                    .mode(0o6775)
                    .open(m.g(&name))
                    .unwrap();
                assert_eq!(mode(&m.h(&name)) & 0o6000, 0o6000);
                f.write_all(b"x").unwrap();
                drop(f);
                assert_eq!(mode(&m.h(&name)), 0o775, "read-write: {read_write}");
                assert_eq!(mode(&m.g(&name)), 0o775);
            }
            drop((writer, reader, files));
            settle(&m);
        }
    });
}

fn count(m: &Mounted, op: &str) -> u64 {
    m.server.stats().snapshot().get(op).map_or(0, |s| s.count)
}

/// Every test of the validated cache, the backing reads and the kept prefix again, with the
/// profile that caches names (`validated+names`) and lets the relay answer some
/// (`+relay`, used by the tests that go through the relay): what they check about a file's
/// data, size and replacement must hold unchanged.
#[test]
fn validated_checks_hold_with_cached_names() {
    if std::env::var_os(IN_NAMESPACE).is_some() {
        return;
    }
    let probe = Command::new("unshare")
        .args(["--user", "--map-root-user", "--mount", "true"])
        .status();
    if !probe.is_ok_and(|s| s.success()) {
        eprintln!("SKIPPED: no unprivileged user namespaces (unshare -rm failed)");
        return;
    }
    for test in [
        "validated_cache_keeps_pages_only_while_the_generation_holds",
        "validated_cache_without_generations_keeps_nothing",
        "validated_cache_with_overlapping_opens",
        "validated_cache_synchronized_reopens_after_a_hidden_change",
        "validated_cache_replacement_after_an_alias_and_regrow",
        "validated_cache_with_guest_writers_and_aliases",
        "backed_reads_come_from_the_backing_and_match",
        "backed_reads_refuse_everything_that_is_not_the_hosts_bytes",
        "backed_reads_are_never_hinted_for_a_moved_file",
        "backed_reads_need_both_sides",
        "backed_reads_with_hidden_changes_and_concurrent_reopens",
        "backed_reads_while_the_host_writes",
        "retained_reads_keep_a_prefix_of_a_file_larger_than_memory",
        "retained_reads_see_every_host_change",
        "retained_reads_with_hidden_changes_and_concurrent_reopens",
    ] {
        run_in_userns(test, &[(VALIDATED_AS, "validated+names+relay")]);
    }
}

/// `validated+names` (#43) and hard links: the node of a file follows the name looked up
/// last, so a replacement of an earlier name must not go unnoticed behind it. A file that has
/// several names is asked for every time; one that got its second name after the guest
/// cached the first is checked at that first name too.
#[test]
fn validated_names_see_a_replaced_file_behind_every_hard_link() {
    in_userns(
        "validated_names_see_a_replaced_file_behind_every_hard_link",
        || {
            let gens = Arc::new(FakeGenerations::default());
            let m = Mounted::new_config(
                Config {
                    profile: Profile::validated_names(),
                    generations: Some(Arc::clone(&gens) as Arc<dyn Generations>),
                    ..Config::default()
                },
                false,
                8,
            );
            let replace = |name: &str, with: &[u8]| {
                fs::write(m.h(".tmp"), with).unwrap();
                gens.bump(&m.h(".tmp"));
                fs::rename(m.h(".tmp"), m.h(name)).unwrap();
            };

            // Linked before the guest saw either name.
            fs::write(m.h("f"), b"old").unwrap();
            gens.bump(&m.h("f"));
            fs::hard_link(m.h("f"), m.h("alias")).unwrap();
            assert_eq!(read_all(&m.g("f")), b"old");
            assert_eq!(read_all(&m.g("alias")), b"old");
            replace("f", b"new");
            // No error through the name that still is the old file, asked for first.
            assert_eq!(read_all(&m.g("alias")), b"old");
            assert_eq!(read_all(&m.g("f")), b"new");
            assert_eq!(fs::metadata(m.g("f")).unwrap().len(), 3);

            // Linked after the guest cached the first name, replaced within its timeout.
            fs::write(m.h("g"), b"first").unwrap();
            gens.bump(&m.h("g"));
            assert_eq!(read_all(&m.g("g")), b"first");
            fs::hard_link(m.h("g"), m.h("g-alias")).unwrap();
            assert_eq!(read_all(&m.g("g-alias")), b"first");
            replace("g", b"second!");
            assert_eq!(read_all(&m.g("g")), b"second!");
            assert_eq!(fs::metadata(m.g("g")).unwrap().len(), 7);
            // The other name is the old file, at the latest once the first has expired.
            assert!(eventually(Duration::from_secs(3), || {
                fs::read(m.g("g-alias")).is_ok_and(|v| v == b"first")
            }));

            // Renamed on the host (no other file behind the old name): no error for the new.
            fs::write(m.h("h"), b"moved").unwrap();
            gens.bump(&m.h("h"));
            assert_eq!(read_all(&m.g("h")), b"moved");
            fs::rename(m.h("h"), m.h("h2")).unwrap();
            assert_eq!(read_all(&m.g("h2")), b"moved");

            // The guest's own link and unlink (how a file is put in place atomically).
            fs::write(m.g("t.tmp"), b"placed").unwrap();
            fs::hard_link(m.g("t.tmp"), m.g("t")).unwrap();
            assert_eq!(read_all(&m.g("t")), b"placed");
            fs::remove_file(m.g("t.tmp")).unwrap();
            assert_eq!(read_all(&m.g("t")), b"placed");
            fs::write(m.h("t.tmp"), b"another").unwrap();
            assert_eq!(read_all(&m.g("t")), b"placed");
            assert_eq!(read_all(&m.h("t")), b"placed");
        },
    );
}

/// `validated+names` (#43): a path walk costs no request per component, and what a file is
/// (its data, size, mode, a replacement, its removal) is still seen at once, with neither an
/// invalidation nor a wait. Names are bounded by the timeout, as in `lean`.
#[test]
fn validated_names_cache_paths_and_show_file_changes_at_once() {
    in_userns(
        "validated_names_cache_paths_and_show_file_changes_at_once",
        || {
            let requests = |profile: Profile| {
                let m = Mounted::new(profile);
                fs::create_dir_all(m.h("a/b/c/d")).unwrap();
                fs::write(m.h("a/b/c/d/f"), b"x").unwrap();
                assert_eq!(fs::metadata(m.g("a/b/c/d/f")).unwrap().len(), 1);
                let before = count(&m, "LOOKUP") + count(&m, "GETATTR");
                for _ in 0..10 {
                    assert_eq!(fs::metadata(m.g("a/b/c/d/f")).unwrap().len(), 1);
                }
                count(&m, "LOOKUP") + count(&m, "GETATTR") - before
            };
            let (validated, names) = (
                requests(Profile::validated()),
                requests(Profile::validated_names()),
            );
            eprintln!("10 stats of a/b/c/d/f: validated {validated}, validated+names {names}");
            assert!(validated >= 90, "two per component: {validated}");
            assert_eq!(names, 10, "the file's attributes only");

            let gens = Arc::new(FakeGenerations::default());
            let m = Mounted::new_config(
                Config {
                    profile: Profile::validated_names(),
                    generations: Some(Arc::clone(&gens) as Arc<dyn Generations>),
                    ..Config::default()
                },
                false,
                8,
            );
            fs::create_dir_all(m.h("src/lib")).unwrap();
            let path = "src/lib/a.js";
            fs::write(m.h(path), b"one").unwrap();
            gens.bump(&m.h(path));
            assert_eq!(read_all(&m.g(path)), b"one");
            assert_eq!(read_counted(&m, path), (b"one".to_vec(), false), "kept");

            // Grown, with new data: size and contents at once.
            fs::write(m.h(path), b"two, longer").unwrap();
            gens.bump(&m.h(path));
            assert_eq!(fs::metadata(m.g(path)).unwrap().len(), 11);
            assert_eq!(read_all(&m.g(path)), b"two, longer");
            // Shrunk.
            fs::write(m.h(path), b"3").unwrap();
            gens.bump(&m.h(path));
            assert_eq!(read_all(&m.g(path)), b"3");
            assert_eq!(fs::metadata(m.g(path)).unwrap().len(), 1);
            // Mode.
            fs::set_permissions(m.h(path), fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(mode(&m.g(path)), 0o600);
            // Replaced by rename, as editors save: the open finds another inode behind the
            // name, the guest looks it up again.
            fs::write(m.h("src/lib/.tmp"), b"replaced").unwrap();
            gens.bump(&m.h("src/lib/.tmp"));
            fs::rename(m.h("src/lib/.tmp"), m.h(path)).unwrap();
            assert_eq!(read_all(&m.g(path)), b"replaced");
            assert_eq!(fs::metadata(m.g(path)).unwrap().len(), 8);
            // Replaced again, seen by `stat` first.
            fs::write(m.h("src/lib/.tmp"), b"replaced again").unwrap();
            gens.bump(&m.h("src/lib/.tmp"));
            fs::rename(m.h("src/lib/.tmp"), m.h(path)).unwrap();
            assert_eq!(fs::metadata(m.g(path)).unwrap().len(), 14);
            assert_eq!(read_all(&m.g(path)), b"replaced again");
            // Removed.
            fs::remove_file(m.h(path)).unwrap();
            assert_eq!(errno(fs::metadata(m.g(path))), libc_enoent());
            assert_eq!(errno(File::open(m.g(path))), libc_enoent());

            // Names: a new file where the guest cached a miss appears within the timeout
            // without an invalidation, and at once with one.
            assert!(!m.g("src/lib/new.js").exists());
            fs::write(m.h("src/lib/new.js"), b"new").unwrap();
            assert!(eventually(Duration::from_secs(3), || m
                .g("src/lib/new.js")
                .exists()));
            assert!(!m.g("src/lib/newer.js").exists());
            fs::write(m.h("src/lib/newer.js"), b"newer").unwrap();
            assert!(m.server.invalidate(&["src/lib/newer.js"]) > 0);
            assert_eq!(read_all(&m.g("src/lib/newer.js")), b"newer");
            // A directory renamed away and replaced: within the timeout, or at once with the
            // invalidation.
            assert_eq!(read_all(&m.g("src/lib/new.js")), b"new");
            fs::rename(m.h("src/lib"), m.h("src/old")).unwrap();
            fs::create_dir(m.h("src/lib")).unwrap();
            fs::write(m.h("src/lib/new.js"), b"other").unwrap();
            assert!(eventually(Duration::from_secs(3), || {
                fs::read(m.g("src/lib/new.js")).is_ok_and(|v| v == b"other")
            }));
            fs::rename(m.h("src/lib"), m.h("src/older")).unwrap();
            fs::rename(m.h("src/old"), m.h("src/lib")).unwrap();
            m.server.invalidate(&["src/lib", "src/old", "src/older"]);
            assert_eq!(read_all(&m.g("src/lib/new.js")), b"new");
        },
    );
}

fn libc_enoent() -> i32 {
    rustix::io::Errno::NOENT.raw_os_error()
}

/// Like npm's tar: `mkdir` of the parent before every file, although it exists.
fn extract_with_mkdir(root: &Path, dirs: usize, files: usize) {
    for d in 0..dirs {
        let dir = root.join(format!("node_modules/pkg{d}/lib"));
        for f in 0..files {
            match fs::create_dir_all(&dir) {
                Ok(()) => {}
                Err(error) => panic!("mkdir {}: {error}", dir.display()),
            }
            let _ = fs::create_dir(&dir);
            fs::write(dir.join(format!("f{f}.js")), [b'x'; 3000]).unwrap();
        }
    }
}

/// `+relay` (#43): the relay answers the lookups an install forces (the parent directory
/// before each file, the miss before each new file), so they no longer reach the host, and
/// the tree is the same.
#[test]
fn relay_names_answer_the_lookups_of_an_install() {
    in_userns("relay_names_answer_the_lookups_of_an_install", || {
        const DIRS: usize = 20;
        const FILES: usize = 15;
        let run = |profile: Profile| {
            let m = Mounted::new_with(profile, true);
            extract_with_mkdir(&m.guest, DIRS, FILES);
            settle(&m);
            let snap = m.server.stats().snapshot();
            let sync: u64 = snap
                .iter()
                .filter(|(op, _)| !matches!(**op, "FORGET" | "BATCH_FORGET" | "RELEASE" | "INIT"))
                .map(|(_, s)| s.count)
                .sum();
            eprintln!("{}", m.server.stats().to_json());
            for d in 0..DIRS {
                for f in 0..FILES {
                    let rel = format!("node_modules/pkg{d}/lib/f{f}.js");
                    assert_eq!(fs::read(m.h(&rel)).unwrap(), [b'x'; 3000]);
                    assert_eq!(fs::read(m.g(&rel)).unwrap(), [b'x'; 3000]);
                }
                let rel = format!("node_modules/pkg{d}/lib");
                assert_eq!(fs::read_dir(m.g(&rel)).unwrap().count(), FILES);
            }
            (count(&m, "LOOKUP"), count(&m, "GETATTR"), sync)
        };
        let files = (DIRS * FILES) as u64;
        let (lean_lookups, lean_attrs, lean) = run(Profile::lean());
        let relayed = Profile::named("lean+relay").unwrap();
        let (lookups, attrs, sync) = run(relayed);
        eprintln!(
            "{files} files: lean {lean_lookups} LOOKUP, {lean_attrs} GETATTR, {lean} synchronous; \
             lean+relay {lookups}, {attrs}, {sync}"
        );
        assert!(lean_lookups >= 2 * files, "{lean_lookups}");
        assert!(lookups * 5 < lean_lookups, "{lookups} vs {lean_lookups}");
        assert!(attrs <= lean_attrs + files / 10, "{attrs} vs {lean_attrs}");
        assert!(
            sync * 10 < lean * 7,
            "at least 30 % fewer: {sync} vs {lean}"
        );
        // Without the grant (a profile that does not ask for it) the relay forwards all.
        let (again, _, _) = run(Profile::lean());
        assert!(again >= 2 * files);
    });
}

/// What the relay answers must be what the host would answer: the guest's own changes at
/// once, the host's changes at once with an invalidation and within the timeout without.
#[test]
#[allow(
    clippy::too_many_lines,
    reason = "one mount, a step per kind of change"
)]
fn relay_names_keep_guest_and_host_changes_visible() {
    in_userns("relay_names_keep_guest_and_host_changes_visible", || {
        for name in ["lean+relay", "validated+names+relay"] {
            let m = Mounted::new_with(Profile::named(name).unwrap(), true);
            let exists = |error: std::io::Result<()>| {
                error.is_err_and(|e| e.kind() == std::io::ErrorKind::AlreadyExists)
            };
            let host_mtime = |rel: &str| fs::metadata(m.h(rel)).unwrap().modified().unwrap();
            let guest_mtime = |rel: &str| fs::metadata(m.g(rel)).unwrap().modified().unwrap();

            // The guest's own changes. A directory's times after each file created in it,
            // although the relay answers the lookup that `mkdir` forces in between.
            fs::create_dir(m.g("d")).unwrap();
            let before = count(&m, "LOOKUP");
            for i in 0..50 {
                assert!(exists(fs::create_dir(m.g("d"))), "{name}");
                fs::write(m.g(&format!("d/f{i}")), b"x").unwrap();
                assert!(exists(fs::create_dir(m.g("d"))), "{name}");
                assert_eq!(guest_mtime("d"), host_mtime("d"), "{name}: after file {i}");
                assert_eq!(fs::metadata(m.g("d")).unwrap().nlink(), 2);
            }
            let lookups = count(&m, "LOOKUP") - before;
            assert!(lookups < 20, "{name}: {lookups} lookups reached the host");
            // Subdirectories change the link count; a removal changes the times again.
            fs::create_dir(m.g("d/sub")).unwrap();
            assert!(exists(fs::create_dir(m.g("d"))));
            let nlink = fs::metadata(m.h("d")).unwrap().nlink();
            assert_eq!(fs::metadata(m.g("d")).unwrap().nlink(), nlink, "{name}");
            fs::remove_file(m.g("d/f0")).unwrap();
            assert!(exists(fs::create_dir(m.g("d"))));
            assert_eq!(guest_mtime("d"), host_mtime("d"), "{name}: after a removal");
            // `chmod` and `utimes` of the directory itself.
            fs::set_permissions(m.g("d"), fs::Permissions::from_mode(0o700)).unwrap();
            assert!(exists(fs::create_dir(m.g("d"))));
            assert_eq!(mode(&m.g("d")), 0o700, "{name}");
            fs::set_permissions(m.g("d"), fs::Permissions::from_mode(0o755)).unwrap();
            // Several writers in one directory: once they are done, the times are the host's.
            thread::scope(|scope| {
                for t in 0..4 {
                    let m = &m;
                    scope.spawn(move || {
                        for i in 0..50 {
                            let _ = fs::create_dir(m.g("d"));
                            fs::write(m.g(&format!("d/t{t}-{i}")), b"x").unwrap();
                        }
                    });
                }
            });
            assert!(exists(fs::create_dir(m.g("d"))));
            assert_eq!(
                guest_mtime("d"),
                host_mtime("d"),
                "{name}: after the writers"
            );
            assert_eq!(fs::read_dir(m.g("d")).unwrap().count(), 50 - 1 + 1 + 200);

            // Removed and created again, renamed, replaced: never an answer from before.
            fs::create_dir(m.g("e")).unwrap();
            assert!(exists(fs::create_dir(m.g("e"))));
            fs::remove_dir(m.g("e")).unwrap();
            assert!(!m.g("e").exists(), "{name}");
            fs::create_dir(m.g("e")).unwrap();
            assert!(m.h("e").is_dir());
            fs::rename(m.g("e"), m.g("e2")).unwrap();
            assert!(!m.g("e").exists(), "{name}");
            assert!(exists(fs::create_dir(m.g("e2"))));
            fs::create_dir(m.g("e")).unwrap();
            fs::write(m.g("e/only-here"), b"x").unwrap();
            fs::create_dir(m.g("e3")).unwrap();
            fs::rename(m.g("e3"), m.g("e2")).unwrap();
            assert!(exists(fs::create_dir(m.g("e2"))));
            assert_eq!(fs::read_dir(m.g("e2")).unwrap().count(), 0, "{name}");
            // A file the guest creates, removes and looks up in a new directory.
            fs::create_dir(m.g("n")).unwrap();
            assert!(!m.g("n/a").exists());
            fs::write(m.g("n/a"), b"a").unwrap();
            assert_eq!(fs::read(m.g("n/a")).unwrap(), b"a", "{name}");
            fs::remove_file(m.g("n/a")).unwrap();
            assert!(!m.g("n/a").exists());
            fs::hard_link(m.g("d/f1"), m.g("n/hard")).unwrap();
            std::os::unix::fs::symlink("../d/f1", m.g("n/soft")).unwrap();
            fs::rename(m.g("d/f2"), m.g("n/moved")).unwrap();
            for rel in ["n/hard", "n/soft", "n/moved"] {
                assert_eq!(fs::read(m.g(rel)).unwrap(), b"x", "{name}: {rel}");
            }

            // The host's changes with an invalidation: at once.
            // A file in a directory the guest just created, after the relay answered a miss.
            fs::create_dir(m.g("h")).unwrap();
            assert!(!m.g("h/x").exists());
            assert!(!m.g("h/y").exists());
            fs::write(m.h("h/x"), b"host").unwrap();
            m.server.invalidate(&["h/x"]);
            assert_eq!(fs::read(m.g("h/x")).unwrap(), b"host", "{name}");
            // The bridge may report the directory only.
            fs::create_dir(m.g("h2")).unwrap();
            assert!(!m.g("h2/x").exists());
            fs::write(m.h("h2/x"), b"host").unwrap();
            m.server.invalidate(&["h2"]);
            assert_eq!(fs::read(m.g("h2/x")).unwrap(), b"host", "{name}");
            // A directory removed on the host: `mkdir` creates it again.
            fs::create_dir(m.g("gone")).unwrap();
            assert!(exists(fs::create_dir(m.g("gone"))));
            fs::remove_dir(m.h("gone")).unwrap();
            m.server.invalidate(&["gone"]);
            fs::create_dir(m.g("gone")).unwrap();
            assert!(m.h("gone").is_dir(), "{name}");
            // A directory replaced on the host.
            fs::create_dir(m.g("r")).unwrap();
            fs::write(m.g("r/old"), b"old").unwrap();
            assert!(exists(fs::create_dir(m.g("r"))));
            fs::rename(m.h("r"), m.h("r-old")).unwrap();
            fs::create_dir(m.h("r")).unwrap();
            fs::write(m.h("r/new"), b"new").unwrap();
            m.server.invalidate(&["r", "r-old"]);
            assert!(exists(fs::create_dir(m.g("r"))));
            assert!(!m.g("r/old").exists(), "{name}");
            assert_eq!(fs::read(m.g("r/new")).unwrap(), b"new", "{name}");
            // Its mode and times changed on the host.
            fs::set_permissions(m.h("d"), fs::Permissions::from_mode(0o711)).unwrap();
            fs::write(m.h("d/from-host"), b"h").unwrap();
            m.server.invalidate(&["d"]);
            assert!(exists(fs::create_dir(m.g("d"))));
            assert_eq!(mode(&m.g("d")), 0o711, "{name}");
            assert_eq!(guest_mtime("d"), host_mtime("d"), "{name}");
            fs::set_permissions(m.h("d"), fs::Permissions::from_mode(0o755)).unwrap();
            m.server.invalidate(&["d"]);

            // The host's changes without any invalidation: within the timeout.
            let soon = Duration::from_secs(3);
            fs::create_dir(m.g("q")).unwrap();
            assert!(!m.g("q/x").exists());
            fs::write(m.h("q/x"), b"host").unwrap();
            assert!(eventually(soon, || m.g("q/x").exists()), "{name}");
            fs::create_dir(m.g("q2")).unwrap();
            assert!(exists(fs::create_dir(m.g("q2"))));
            fs::remove_dir(m.h("q2")).unwrap();
            assert!(
                eventually(soon, || fs::create_dir(m.g("q2")).is_ok()),
                "{name}"
            );
            assert!(m.h("q2").is_dir());
            fs::set_permissions(m.h("q"), fs::Permissions::from_mode(0o700)).unwrap();
            assert!(
                eventually(soon, || {
                    let _ = fs::create_dir(m.g("q"));
                    mode(&m.g("q")) == 0o700
                }),
                "{name}"
            );
            settle(&m);
        }
    });
}

/// The references the relay hands out with its answers are subtracted from what the kernel
/// forgets, so the host frees a node exactly when the guest has forgotten it.
#[test]
fn relay_names_keep_the_hosts_node_count_exact() {
    in_userns("relay_names_keep_the_hosts_node_count_exact", || {
        let m = Mounted::new_with(Profile::named("lean+relay").unwrap(), true);
        fs::create_dir(m.g("keep")).unwrap();
        let _ = fs::metadata(m.g("keep"));
        let baseline = m.server.nodes();
        for round in 0..20 {
            let rel = format!("d{round}");
            fs::create_dir(m.g(&rel)).unwrap();
            // Each of these is answered by the relay with one more reference.
            let before = count(&m, "LOOKUP");
            for _ in 0..10 {
                assert!(fs::create_dir(m.g(&rel)).is_err());
            }
            assert_eq!(count(&m, "LOOKUP"), before, "answered by the relay");
            fs::write(m.g(&format!("{rel}/f")), b"x").unwrap();
            assert!(fs::create_dir(m.g(&rel)).is_err());
            fs::remove_file(m.g(&format!("{rel}/f"))).unwrap();
            fs::remove_dir(m.g(&rel)).unwrap();
        }
        // The kernel forgets removed inodes at once; the host must end where it began, and
        // the directory still in use must still be known.
        assert!(
            eventually(Duration::from_secs(5), || m.server.nodes() == baseline),
            "{} nodes, {baseline} before",
            m.server.nodes()
        );
        for _ in 0..10 {
            assert!(fs::create_dir(m.g("keep")).is_err());
        }
        fs::write(m.g("keep/f"), b"x").unwrap();
        assert_eq!(fs::read(m.h("keep/f")).unwrap(), b"x");
        settle(&m);
    });
}

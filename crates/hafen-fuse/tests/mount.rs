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
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use std::os::unix::net::UnixStream;

use hafen_fuse::{Config, MessageFd, Profile, Server, StreamSink, StreamSource, serve};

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
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{test} in the namespace:\n{stdout}\n{stderr}"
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
        let scratch = scratch();
        let host = scratch.join("host/share");
        let guest = scratch.join("guest/deep/mnt");
        fs::create_dir_all(&host).unwrap();
        fs::create_dir_all(&guest).unwrap();
        Self::mount_with(scratch, host, guest, profile, relay)
    }

    fn mount(scratch: PathBuf, host: PathBuf, guest: PathBuf, profile: Profile) -> Self {
        Self::mount_with(scratch, host, guest, profile, false)
    }

    /// `relay`: through `hafen_fuse::relay` and a socket pair, as `hafen-init` and `hafend`
    /// do over vsock, instead of serving `/dev/fuse` directly.
    fn mount_with(
        scratch: PathBuf,
        host: PathBuf,
        guest: PathBuf,
        profile: Profile,
        relay: bool,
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
        let server = Arc::new(
            Server::new(
                &host,
                Config {
                    profile,
                    ..Config::default()
                },
            )
            .unwrap(),
        );
        let thread = if relay {
            let (guest_end, host_end) = UnixStream::pair().unwrap();
            let relay = thread::spawn(move || hafen_fuse::relay::relay(dev, guest_end).unwrap());
            let server = Arc::clone(&server);
            thread::spawn(move || {
                let reader = host_end.try_clone().unwrap();
                serve(
                    &server,
                    StreamSource::requests(reader),
                    Arc::new(StreamSink::new(host_end)),
                    4,
                )
                .unwrap();
                relay.join().unwrap();
            })
        } else {
            let source = MessageFd::new(dev);
            let sink = Arc::new(source.sink());
            let server = Arc::clone(&server);
            thread::spawn(move || serve(&server, source, sink, 4).unwrap())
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
        // HANDLE_KILLPRIV_V2 sets SB_NOSEC: the kernel checks `security.capability` once per
        // inode (then marks it S_NOSEC) instead of before every write.
        assert!(
            lean_xattr <= FILES as u64,
            "one capability check per new file: {lean_xattr}"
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

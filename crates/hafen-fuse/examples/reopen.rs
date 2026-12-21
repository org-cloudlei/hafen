//! Reopen benchmark for `validated+backing` shares, the Linux proxy of `bench/fuse-reopen.sh`
//! (#43). **Linux results only:** the backing is a local directory, not Apple's virtiofs
//! server, and the transport a Unix socket pair, not vsock. What carries over to the Mac is
//! how much of a file the guest keeps across opens under a memory limit, the bytes it reads
//! again, and the relay's memory, not the throughput.
//!
//! ```text
//! systemd-run --user --scope -p MemoryMax=1G -p MemorySwapMax=0 \
//!   unshare --user --map-root-user --mount --propagation private \
//!     target/release/examples/reopen [--passes N] HOST_DIR MOUNT_POINT FILE...
//! ```
//!
//! For each `FILE` (relative to `HOST_DIR`, created before, outside the memory limit), the
//! program mounts a fresh `validated` server with backing reads through the relay (as
//! `hafen-init` and `hafend` do over vsock), with the share itself as the backing. It then
//! reads the file `--passes` times through the mount, opening it anew each time, in 1 MiB
//! `read`s. Pass 1 starts with nothing cached; later passes are reopens.
//!
//! Every pass is checked: its bytes must hash (XXH3-64) to the host file's. Only the `read`
//! calls are timed; hashing happens between them, outside the clock. Right after each open
//! (which decides whether the cache is kept) the page cache of the memory cgroup is compared
//! with its size before the first open: the file's pages the pass can hit. One JSON line per
//! pass goes to stdout.
//!
//! The data generation the validated cache needs (APFS's on the Mac) is stood in for by the
//! file's inode number, size, mtime and ctime: enough while nothing changes the files, which
//! the benchmark guarantees. The coherence rules are tested in `tests/mount.rs`.

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    match linux::run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("reopen: {error}");
            std::process::ExitCode::from(2)
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("Linux only: the Mac acceptance uses `hafen bench` (bench/fs.md)");
}

#[cfg(target_os = "linux")]
mod linux {
    use std::fs::{File, OpenOptions};
    use std::io::Read as _;
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::MetadataExt as _;
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    use hafen_fuse::{Config, Generations, Profile, Server, serve_socket};

    type Error = Box<dyn std::error::Error>;

    /// The generation stand-in: unchanged exactly while inode, size, mtime and ctime are.
    #[derive(Debug)]
    struct StatGenerations;

    impl Generations for StatGenerations {
        fn generation(&self, file: &File) -> Option<std::num::NonZeroU64> {
            let m = file.metadata().ok()?;
            let mut h = std::hash::DefaultHasher::new();
            for v in [
                m.ino(),
                m.size(),
                m.mtime().cast_unsigned(),
                m.mtime_nsec().cast_unsigned(),
                m.ctime().cast_unsigned(),
                m.ctime_nsec().cast_unsigned(),
            ] {
                std::hash::Hasher::write_u64(&mut h, v);
            }
            std::num::NonZeroU64::new(std::hash::Hasher::finish(&h) | 1)
        }
    }

    const CHUNK: usize = 1 << 20;

    pub(super) fn run() -> Result<(), Error> {
        let mut args = std::env::args().skip(1);
        let mut passes = 3_u32;
        let mut rest = Vec::new();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--passes" => passes = args.next().ok_or("--passes needs N")?.parse()?,
                _ => rest.push(arg),
            }
        }
        let [host, mount, files @ ..] = rest.as_slice() else {
            return Err("usage: reopen [--passes N] HOST_DIR MOUNT_POINT FILE...".into());
        };
        if files.is_empty() {
            return Err("no FILE".into());
        }
        let host = PathBuf::from(host);
        let mount = PathBuf::from(mount);
        for name in files {
            let expected = hash_file(&host.join(name))?;
            measure(&host, &mount, name, passes, expected)?;
        }
        Ok(())
    }

    /// The hash of a stream, over whole 1 MiB blocks (and the shorter last one).
    #[derive(Default)]
    struct Hash(u128);

    impl Hash {
        fn block(&mut self, data: &[u8]) {
            #[allow(clippy::cast_possible_truncation, reason = "folds the 128-bit chain")]
            let seed = (self.0 as u64) ^ ((self.0 >> 64) as u64);
            self.0 = hafen_fuse::abi::digest(seed, data);
        }
    }

    /// Fills `buf` from `file` (fewer bytes only at the end), timing only the `read` calls.
    fn fill(file: &mut File, buf: &mut [u8], took: &mut Duration) -> std::io::Result<usize> {
        let mut done = 0;
        while done < buf.len() {
            let start = Instant::now();
            let n = file.read(&mut buf[done..])?;
            *took += start.elapsed();
            if n == 0 {
                break;
            }
            done += n;
        }
        Ok(done)
    }

    fn hash_file(path: &Path) -> Result<u128, Error> {
        let mut file = File::open(path)?;
        let mut buf = vec![0; CHUNK];
        let mut h = Hash::default();
        let mut took = Duration::ZERO;
        loop {
            let n = fill(&mut file, &mut buf, &mut took)?;
            if n == 0 {
                return Ok(h.0);
            }
            h.block(&buf[..n]);
        }
    }

    fn measure(
        host: &Path,
        mount: &Path,
        name: &str,
        passes: u32,
        expected: u128,
    ) -> Result<(), Error> {
        let dev = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/fuse")?;
        let data = format!(
            "fd={},rootmode=40000,user_id=0,group_id=0,default_permissions,allow_other",
            dev.as_raw_fd()
        );
        rustix::mount::mount(
            "hafen-reopen",
            mount,
            "fuse.hafen",
            rustix::mount::MountFlags::NOSUID | rustix::mount::MountFlags::NODEV,
            std::ffi::CString::new(data)?.as_c_str(),
        )?;
        let server = Arc::new(Server::new(
            host,
            Config {
                profile: Profile::validated(),
                generations: Some(Arc::new(StatGenerations)),
                backing: true,
                ..Config::default()
            },
        )?);
        let (guest_end, host_end) = UnixStream::pair()?;
        let root = std::os::fd::OwnedFd::from(File::open(host)?);
        let relay = thread::spawn(move || {
            hafen_fuse::relay::relay_backed(dev, guest_end, hafen_fuse::backing::Backing::new(root))
        });
        let session = {
            let server = Arc::clone(&server);
            thread::spawn(move || {
                let result = serve_socket(&server, host_end, 8);
                let _ = relay.join();
                result
            })
        };
        let result = passes_on(&server, &mount.join(name), name, passes, expected);
        let unmounted = rustix::mount::unmount(mount, rustix::mount::UnmountFlags::DETACH);
        let _ = session.join();
        unmounted?;
        result
    }

    fn passes_on(
        server: &Server,
        path: &Path,
        name: &str,
        passes: u32,
        expected: u128,
    ) -> Result<(), Error> {
        let mut buf = vec![0; CHUNK];
        // Page cache of the cgroup before the file is opened: the program, mostly.
        let baseline = memory().2;
        for pass in 1..=passes {
            let before = counts(server);
            let mut file = File::open(path)?;
            let size = file.metadata()?.len();
            let resident = memory().2.saturating_sub(baseline);
            let mut h = Hash::default();
            let mut took = Duration::ZERO;
            let mut total = 0_u64;
            loop {
                let n = fill(&mut file, &mut buf, &mut took)?;
                if n == 0 {
                    break;
                }
                total += n as u64;
                h.block(&buf[..n]);
            }
            drop(file);
            let after = counts(server);
            let (current, peak, file_bytes) = memory();
            #[allow(
                clippy::cast_precision_loss,
                reason = "bytes and seconds as floating point for the report"
            )]
            let gbps = total as f64 / took.as_secs_f64() / 1e9;
            println!(
                "{{\"file\":\"{name}\",\"size\":{size},\"pass\":{pass},\"secs\":{:.6},\
                 \"gbps\":{gbps:.3},\"cached_at_open\":{resident},\"read_requests\":{},\
                 \"hints\":{},\"direct\":{},\"hash_ok\":{},\"cgroup_current\":{current},\
                 \"cgroup_peak\":{peak},\"cgroup_file\":{file_bytes}}}",
                took.as_secs_f64(),
                after.0 - before.0,
                after.1 - before.1,
                after.2 - before.2,
                h.0 == expected && total == size,
            );
            if h.0 != expected || total != size {
                return Err(format!("{name}: pass {pass} read other bytes than the host's").into());
            }
        }
        Ok(())
    }

    /// `READ` requests, hints and direct fallbacks so far.
    fn counts(server: &Server) -> (u64, u64, u64) {
        let reads = server.stats().snapshot().get("READ").map_or(0, |s| s.count);
        let (hints, direct) = server.backing_counts();
        (reads, hints, direct)
    }

    /// This process's cgroup: memory now, its peak, and page cache (`file`) now, in bytes; 0
    /// where unknown.
    fn memory() -> (u64, u64, u64) {
        let Some(dir) = std::fs::read_to_string("/proc/self/cgroup")
            .ok()
            .and_then(|s| {
                s.lines()
                    .find_map(|l| l.strip_prefix("0::").map(str::to_owned))
            })
            .map(|p| PathBuf::from("/sys/fs/cgroup").join(p.trim_start_matches('/')))
        else {
            return (0, 0, 0);
        };
        let read = |name: &str| {
            std::fs::read_to_string(dir.join(name))
                .ok()
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(0)
        };
        let file = std::fs::read_to_string(dir.join("memory.stat"))
            .ok()
            .and_then(|s| {
                s.lines()
                    .find_map(|l| l.strip_prefix("file ").and_then(|v| v.parse().ok()))
            })
            .unwrap_or(0);
        (read("memory.current"), read("memory.peak"), file)
    }
}

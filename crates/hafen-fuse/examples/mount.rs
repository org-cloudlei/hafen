//! Mounts the experimental server on Linux, runs one command on the mount, prints the request
//! counts: the Linux half of the measurements in `bench/fs.md` (`bench/fuse-linux.sh` drives it).
//!
//! ```text
//! unshare --user --map-root-user --mount --propagation private \
//!     target/release/examples/mount [--profile NAME] [--relay] [--threads N] \
//!     [--max-request-kib N] [--reply-delay-us N] [--read-ahead-kb N] \
//!     [--stats FILE] HOST_DIR MOUNT_POINT -- COMMAND [ARGS...]
//! ```
//!
//! For the read-ahead control of #79 (`bench/fs.md`): `--max-request-kib 128` limits `READ`s
//! to 128 KiB, as without `FUSE_MAX_PAGES`. `--reply-delay-us` holds every reply in its worker,
//! to stand in for the round trip to a remote server. `--read-ahead-kb` raises the mount's BDI
//! window after `INIT`, as `hafen-init` does for virtiofs shares. That needs real root for
//! sysfs, e.g. `sudo unshare --mount --propagation private …` instead of a user namespace.
//!
//! `--relay` goes through `hafen_fuse::relay` and a socket pair, the path `hafen-init` and
//! `hafend` take over vsock, instead of serving `/dev/fuse` directly. The command's exit status
//! becomes this program's; the counts (JSON) go to `--stats` or stderr. The profile is any name
//! `Profile::named` knows, such as `lean`, `lean+relay` or `validated+names`. With a `+relay`
//! profile, the lookups the relay answered itself are counted as `RELAY_LOOKUP_DIR` and
//! `RELAY_LOOKUP_MISS`; they never reached the server.

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    match linux::run() {
        Ok(code) => code,
        Err(error) => {
            eprintln!("mount: {error}");
            std::process::ExitCode::from(2)
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("Linux only: on the Mac the server runs in hafend (--experimental-fuse-shares)");
}

#[cfg(target_os = "linux")]
mod linux {
    use std::fs::{File, OpenOptions};
    use std::os::fd::AsRawFd as _;
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};
    use std::process::{Command, ExitCode};
    use std::sync::Arc;
    use std::thread;

    use std::time::Duration;

    use hafen_fuse::names::Counts;
    use hafen_fuse::{
        Config, MessageFd, Profile, Server, Sink, StreamSink, StreamSource, serve, serve_socket,
    };

    /// Holds every reply for a fixed time in the worker that sends it.
    struct Delayed<S> {
        inner: S,
        delay: Duration,
    }

    impl<S: Sink> Sink for Delayed<S> {
        fn send(&self, message: &[u8]) -> std::io::Result<()> {
            thread::sleep(self.delay);
            self.inner.send(message)
        }

        fn synchronous(&self) -> bool {
            self.inner.synchronous()
        }

        fn send_after(
            &self,
            first: &mut dyn FnMut() -> Vec<u8>,
            message: &[u8],
        ) -> std::io::Result<()> {
            thread::sleep(self.delay);
            self.inner.send_after(first, message)
        }
    }

    fn sink<S: Sink + 'static>(inner: S, delay: Duration) -> Arc<dyn Sink> {
        if delay.is_zero() {
            Arc::new(inner)
        } else {
            Arc::new(Delayed { inner, delay })
        }
    }

    type Error = Box<dyn std::error::Error>;

    /// Largest `--read-ahead-kb`: the bound `hafen-init` accepts for shares.
    const MAX_READ_AHEAD_KB: u32 = 16_384;
    /// Largest `--max-request-kib`: the server's largest `WRITE`/`READ`, 1 MiB
    /// (`hafen_fuse::session::MAX_MESSAGE` leaves room for the headers only).
    const MAX_REQUEST_KIB: u32 = 1024;

    /// `text` as a multiple of 4 from 4 to `max`, or why not.
    fn bounded(text: &str, max: u32, flag: &str) -> Result<u32, Error> {
        match text.parse::<u32>() {
            Ok(n) if (4..=max).contains(&n) && n.is_multiple_of(4) => Ok(n),
            _ => Err(format!("{flag}: {text:?} is not a multiple of 4 from 4 to {max}").into()),
        }
    }

    pub(super) fn run() -> Result<ExitCode, Error> {
        let mut args = std::env::args().skip(1);
        let mut profile = Profile::lean();
        let mut relay = false;
        let mut threads = 8;
        let mut stats = None;
        let mut delay = Duration::ZERO;
        let mut read_ahead_kb = None;
        let mut max_request = None;
        let mut dirs = Vec::new();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--profile" => {
                    let name = args.next().ok_or("--profile needs a name")?;
                    profile = Profile::named(&name).ok_or("unknown profile")?;
                }
                "--relay" => relay = true,
                "--threads" => threads = args.next().ok_or("--threads needs N")?.parse()?,
                "--stats" => stats = Some(PathBuf::from(args.next().ok_or("--stats FILE")?)),
                "--reply-delay-us" => {
                    let us = args.next().ok_or("--reply-delay-us needs N")?.parse()?;
                    delay = Duration::from_micros(us);
                }
                "--read-ahead-kb" => {
                    let kb = args.next().ok_or("--read-ahead-kb N")?;
                    read_ahead_kb = Some(bounded(&kb, MAX_READ_AHEAD_KB, "--read-ahead-kb")?);
                }
                "--max-request-kib" => {
                    let kib = args.next().ok_or("--max-request-kib N")?;
                    max_request = Some(bounded(&kib, MAX_REQUEST_KIB, "--max-request-kib")? * 1024);
                }
                "--" => break,
                _ => dirs.push(PathBuf::from(arg)),
            }
        }
        if let Some(bytes) = max_request {
            profile.max_write = bytes;
        }
        let [host, mount] = <[PathBuf; 2]>::try_from(dirs).map_err(|_| "HOST_DIR MOUNT_POINT")?;
        let command: Vec<String> = args.collect();
        let (program, rest) = command.split_first().ok_or("no command after --")?;

        let dev = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/fuse")?;
        mount_fuse(&dev, &mount)?;
        let server = Arc::new(Server::new(
            &host,
            Config {
                profile,
                ..Config::default()
            },
        )?);
        let answered = Arc::new(std::sync::Mutex::new(Counts::default()));
        let session = {
            let server = Arc::clone(&server);
            if relay {
                let (guest_end, host_end) = UnixStream::pair()?;
                let answered = Arc::clone(&answered);
                let relay = thread::spawn(move || {
                    let counts = hafen_fuse::relay::relay_counted(dev, guest_end);
                    if let (Ok(counts), Ok(mut answered)) = (counts, answered.lock()) {
                        *answered = counts;
                    }
                });
                thread::spawn(move || {
                    // As in `hafend`; `--reply-delay-us` needs the explicit sink.
                    let result = if delay.is_zero() {
                        serve_socket(&server, host_end, threads)
                    } else {
                        let reader = host_end.try_clone()?;
                        serve(
                            &server,
                            StreamSource::requests(reader),
                            sink(StreamSink::new(host_end), delay),
                            threads,
                        )
                    };
                    let _ = relay.join();
                    result
                })
            } else {
                thread::spawn(move || {
                    let source = MessageFd::new(dev);
                    let sink = sink(source.sink(), delay);
                    serve(&server, source, sink, threads)
                })
            }
        };
        let exit = run_mounted(&mount, read_ahead_kb, session, || {
            Command::new(program).args(rest).status()
        })?;
        let counts = answered.lock().map_or_default(|counts| *counts);
        let json = with_relay_counts(server.stats().to_json(), counts);
        match stats {
            Some(path) => std::fs::write(path, json + "\n")?,
            None => eprintln!("{json}"),
        }
        let code = exit.code().unwrap_or(1);
        Ok(ExitCode::from(u8::try_from(code).unwrap_or(1)))
    }

    /// Sets the read-ahead window (if asked), runs `command` on the mount, then always unmounts
    /// and waits for the session. A failed setting skips the command but never leaves the mount
    /// behind: its error is reported after the cleanup.
    /// Mounts a FUSE file system served through `dev` at `mount`.
    fn mount_fuse(dev: &File, mount: &Path) -> Result<(), Error> {
        let data = format!(
            "fd={},rootmode=40000,user_id=0,group_id=0,default_permissions,allow_other",
            dev.as_raw_fd()
        );
        rustix::mount::mount(
            "hafen-fuse",
            mount,
            "fuse.hafen",
            rustix::mount::MountFlags::NOSUID | rustix::mount::MountFlags::NODEV,
            std::ffi::CString::new(data)?.as_c_str(),
        )?;
        Ok(())
    }

    /// `json` (the server's counts per opcode) with the `LOOKUP`s the relay answered itself,
    /// if it answered any.
    fn with_relay_counts(mut json: String, counts: Counts) -> String {
        use std::fmt::Write as _;
        if counts == Counts::default() {
            return json;
        }
        json.pop();
        // Writing to a `String` cannot fail.
        let _ = write!(
            json,
            ",\"RELAY_LOOKUP_DIR\":{{\"count\":{},\"failed\":0,\"us\":0}},\
             \"RELAY_LOOKUP_MISS\":{{\"count\":{},\"failed\":0,\"us\":0}}}}",
            counts.directories, counts.misses
        );
        json
    }

    fn run_mounted<T>(
        mount: &std::path::Path,
        read_ahead_kb: Option<u32>,
        session: thread::JoinHandle<std::io::Result<()>>,
        command: impl FnOnce() -> std::io::Result<T>,
    ) -> Result<T, Error> {
        let prepared = read_ahead_kb.map_or(Ok(()), |kb| read_ahead(mount, kb));
        let ran = prepared.is_ok().then(command);
        let unmounted = rustix::mount::unmount(mount, rustix::mount::UnmountFlags::DETACH);
        let _ = session.join();
        prepared?;
        unmounted?;
        Ok(ran.ok_or("the command was skipped")??)
    }

    /// Sets the mount's BDI read-ahead window after `INIT`, as `hafen-init` does for virtiofs
    /// (`guest/hafen-init/src/shares.rs`, `set_read_ahead`): `statfs` waits for the `INIT`
    /// reply, which lowers the window to the server's `max_readahead`.
    fn read_ahead(mount: &std::path::Path, kb: u32) -> Result<(), Error> {
        use std::os::unix::fs::MetadataExt as _;
        rustix::fs::statfs(mount)?;
        let dev = std::fs::metadata(mount)?.dev();
        let (major, minor) = (rustix::fs::major(dev), rustix::fs::minor(dev));
        let path = format!("/sys/class/bdi/{major}:{minor}/read_ahead_kb");
        std::fs::write(&path, format!("{kb}\n"))?;
        let now = std::fs::read_to_string(&path)?;
        eprintln!("mount: {path} = {}", now.trim());
        Ok(())
    }
}

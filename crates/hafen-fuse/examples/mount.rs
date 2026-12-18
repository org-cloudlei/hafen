//! Mounts the experimental server on Linux, runs one command on the mount, prints the request
//! counts: the Linux half of the measurements in `bench/fs.md` (`bench/fuse-linux.sh` drives it).
//!
//! ```text
//! unshare --user --map-root-user --mount --propagation private \
//!     target/release/examples/mount [--profile apple|lean|notified] [--relay] [--threads N] \
//!     [--stats FILE] HOST_DIR MOUNT_POINT -- COMMAND [ARGS...]
//! ```
//!
//! `--relay` goes through `hafen_fuse::relay` and a socket pair, the path `hafen-init` and
//! `hafend` take over vsock, instead of serving `/dev/fuse` directly. The command's exit status
//! becomes this program's; the counts (JSON) go to `--stats` or stderr.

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
    use std::fs::OpenOptions;
    use std::os::fd::AsRawFd as _;
    use std::os::unix::net::UnixStream;
    use std::path::PathBuf;
    use std::process::{Command, ExitCode};
    use std::sync::Arc;
    use std::thread;

    use hafen_fuse::{Config, MessageFd, Profile, Server, StreamSink, StreamSource, serve};

    type Error = Box<dyn std::error::Error>;

    pub(super) fn run() -> Result<ExitCode, Error> {
        let mut args = std::env::args().skip(1);
        let mut profile = Profile::lean();
        let mut relay = false;
        let mut threads = 8;
        let mut stats = None;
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
                "--" => break,
                _ => dirs.push(PathBuf::from(arg)),
            }
        }
        let [host, mount] = <[PathBuf; 2]>::try_from(dirs).map_err(|_| "HOST_DIR MOUNT_POINT")?;
        let command: Vec<String> = args.collect();
        let (program, rest) = command.split_first().ok_or("no command after --")?;

        let dev = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/fuse")?;
        let data = format!(
            "fd={},rootmode=40000,user_id=0,group_id=0,default_permissions,allow_other",
            dev.as_raw_fd()
        );
        rustix::mount::mount(
            "hafen-fuse",
            &mount,
            "fuse.hafen",
            rustix::mount::MountFlags::NOSUID | rustix::mount::MountFlags::NODEV,
            std::ffi::CString::new(data)?.as_c_str(),
        )?;
        let server = Arc::new(Server::new(
            &host,
            Config {
                profile,
                ..Config::default()
            },
        )?);
        let session = {
            let server = Arc::clone(&server);
            if relay {
                let (guest_end, host_end) = UnixStream::pair()?;
                let relay = thread::spawn(move || hafen_fuse::relay::relay(dev, guest_end));
                thread::spawn(move || {
                    let reader = host_end.try_clone()?;
                    let result = serve(
                        &server,
                        StreamSource::requests(reader),
                        Arc::new(StreamSink::new(host_end)),
                        threads,
                    );
                    let _ = relay.join();
                    result
                })
            } else {
                thread::spawn(move || {
                    let source = MessageFd::new(dev);
                    let sink = Arc::new(source.sink());
                    serve(&server, source, sink, threads)
                })
            }
        };
        let exit = Command::new(program).args(rest).status();
        rustix::mount::unmount(&mount, rustix::mount::UnmountFlags::DETACH)?;
        let _ = session.join();
        let json = server.stats().to_json();
        match stats {
            Some(path) => std::fs::write(path, json + "\n")?,
            None => eprintln!("{json}"),
        }
        let code = exit?.code().unwrap_or(1);
        Ok(ExitCode::from(u8::try_from(code).unwrap_or(1)))
    }
}

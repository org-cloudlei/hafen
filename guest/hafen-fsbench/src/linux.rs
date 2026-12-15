//! The Linux runtime: fork + exec of `hafen-init`, the vsock server and the requests.
//!
//! `unsafe` is limited to `fork(2)`, which has no safe wrapper in `nix`.

#![allow(unsafe_code)]
#![warn(clippy::undocumented_unsafe_blocks)]

use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::{AsFd, AsRawFd};
use std::path::Path;
use std::process::ExitCode;
use std::thread;
use std::time::{Duration, Instant};

use nix::libc;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::inotify::{AddWatchFlags, InitFlags, Inotify};
use nix::sys::socket::{
    AddressFamily, Backlog, SockFlag, SockType, VsockAddr, accept, bind, listen, socket,
};
use nix::unistd::{ForkResult, Pid, execv, fork, getpid, sync};

use crate::INIT_PATH;
use crate::protocol::{self, Caches, FNV_OFFSET, PORT, ReadReply, Request, WatchReply, fnv1a};
use crate::workload;

/// Read size of `read` requests.
const BUFFER: usize = 1024 * 1024;

/// Entry point on Linux.
pub fn main() -> ExitCode {
    if getpid() == Pid::from_raw(1) {
        // SAFETY: nothing else runs in this process yet (no threads), so the child may do
        // anything after the fork.
        match unsafe { fork() } {
            Ok(ForkResult::Parent { .. }) => exec_init(),
            Ok(ForkResult::Child) => {}
            Err(error) => {
                log(&format!(
                    "fork failed ({error}); starting hafen-init without the server"
                ));
                exec_init();
            }
        }
    }
    match serve() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            log(&format!("fatal: {error}"));
            ExitCode::FAILURE
        }
    }
}

/// Replaces this process (PID 1) with `hafen-init`, keeping the environment the kernel passed.
fn exec_init() -> ! {
    let path = CString::new(INIT_PATH).expect("INIT_PATH has no NUL byte");
    let Err(error) = execv(&path, &[&path]);
    log(&format!("cannot exec {INIT_PATH}: {error}"));
    // PID 1 exiting panics the kernel, which then reboots (`panic=-1`): the VM stops.
    std::process::exit(1)
}

/// Writes one line to the console (best effort: there may be none).
fn log(message: &str) {
    let _ = writeln!(io::stderr(), "hafen-fsbench: {message}");
}

fn serve() -> io::Result<()> {
    let vsock = socket(
        AddressFamily::Vsock,
        SockType::Stream,
        SockFlag::SOCK_CLOEXEC,
        None,
    )?;
    bind(
        vsock.as_raw_fd(),
        &VsockAddr::new(libc::VMADDR_CID_ANY, PORT),
    )?;
    listen(&vsock, Backlog::new(16)?)?;
    log(&format!("listening on vsock port {PORT}"));
    loop {
        match accept(vsock.as_fd()) {
            Ok(fd) => {
                let stream = File::from(fd);
                let spawned = thread::Builder::new()
                    .name("connection".into())
                    .spawn(move || {
                        if let Err(error) = handle(stream) {
                            log(&format!("connection: {error}"));
                        }
                    });
                if let Err(error) = spawned {
                    log(&format!("cannot start a connection thread: {error}"));
                }
            }
            Err(error) => log(&format!("vsock accept: {error}")),
        }
    }
}

/// Serves the one request of a connection (protocol: [`crate::protocol`]).
fn handle(stream: File) -> io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut writer = stream;
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let reply = match Request::decode(&line) {
        Err(error) => protocol::error_reply(&error),
        Ok(Request::Read { caches, path }) => match read(Path::new(&path), caches) {
            Ok(reply) => protocol::read_reply(&reply),
            Err(error) => protocol::error_reply(&format!("{path}: {error}")),
        },
        Ok(Request::Workload { workload, dir }) => {
            match workload::run(Path::new(&dir), &workload) {
                Ok(timings) => protocol::workload_reply(&timings),
                Err(error) => protocol::error_reply(&error.to_string()),
            }
        }
        Ok(Request::Stat { count, path }) => {
            protocol::stat_reply(&crate::workload::stat_loop(Path::new(&path), count))
        }
        Ok(Request::Watch { timeout, dir }) => match watch(Path::new(&dir), timeout, &mut writer) {
            Ok(Some(reply)) => protocol::watch_reply(&reply),
            Ok(None) => protocol::error_reply("timeout"),
            Err(error) => protocol::error_reply(&format!("{dir}: {error}")),
        },
    };
    writer.write_all(format!("{reply}\n").as_bytes())
}

/// Reads `path` to its end, after dropping the guest's caches for [`Caches::Cold`].
fn read(path: &Path, caches: Caches) -> io::Result<ReadReply> {
    if caches == Caches::Cold {
        sync();
        fs::write("/proc/sys/vm/drop_caches", "3")?;
    }
    let mut buffer = vec![0; BUFFER];
    let started = Instant::now();
    let mut file = File::open(path)?;
    let mut bytes = 0;
    let mut checksum = FNV_OFFSET;
    loop {
        let n = match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        bytes += n as u64;
        // Only the first block: hashing the whole file would measure the CPU, not the share.
        if bytes == n as u64 {
            checksum = fnv1a(checksum, &buffer[..n.min(4096)]);
        }
    }
    let elapsed = started.elapsed();
    Ok(ReadReply {
        bytes,
        elapsed,
        checksum,
    })
}

/// Watches `dir` like a typical watcher does (Node's `fs.watch`: attribute changes, writes,
/// creates, deletes, moves), tells the host it is ready, and waits for the first event.
fn watch(dir: &Path, timeout: Duration, ready: &mut File) -> io::Result<Option<WatchReply>> {
    let inotify = Inotify::init(InitFlags::IN_CLOEXEC | InitFlags::IN_NONBLOCK)?;
    let mask = AddWatchFlags::IN_ATTRIB
        | AddWatchFlags::IN_CREATE
        | AddWatchFlags::IN_MODIFY
        | AddWatchFlags::IN_DELETE
        | AddWatchFlags::IN_DELETE_SELF
        | AddWatchFlags::IN_MOVE_SELF
        | AddWatchFlags::IN_MOVED_FROM
        | AddWatchFlags::IN_MOVED_TO;
    inotify.add_watch(dir, mask)?;
    ready.write_all(b"ready\n")?;
    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(None);
        }
        let mut fds = [PollFd::new(inotify.as_fd(), PollFlags::POLLIN)];
        let timeout = PollTimeout::try_from(left).unwrap_or(PollTimeout::MAX);
        match poll(&mut fds, timeout) {
            Ok(_) | Err(nix::errno::Errno::EINTR) => {}
            Err(error) => return Err(error.into()),
        }
        match inotify.read_events() {
            Ok(events) => {
                if let Some(event) = events.into_iter().next() {
                    return Ok(Some(WatchReply {
                        mask: event.mask.bits(),
                        name: event
                            .name
                            .map_or_else(String::new, |n| n.to_string_lossy().into_owned()),
                    }));
                }
            }
            Err(nix::errno::Errno::EAGAIN) => {}
            Err(error) => return Err(error.into()),
        }
    }
}

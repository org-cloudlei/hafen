//! Standard streams of container processes: FIFOs in the guest, relayed to the host over vsock.
//!
//! containerd's shim connects a process's stdin, stdout and stderr to FIFO paths it is given at
//! `tasks.Create`/`tasks.Exec`. `hafend` cannot create FIFOs in the guest, so it opens a
//! connection to `STDIO_PORT` per process instead: `hafen-init` creates the FIFOs under
//! [`DIR`], answers with their paths (`StdioReady`), and from then on relays bytes between the
//! FIFOs and the connection as chunks (`hafen_guest_api::stdio`). When the process side has closed
//! every output FIFO, the connection is closed, or, if the host asked for it
//! (`StdioOpen.end_of_output`), an empty stdout chunk marks the end and the session waits for the
//! host to close the connection: the host has then read all output before the vsock connection
//! goes away, whatever the transport does with data still in flight when one end closes. When the
//! host closes the connection, the session ends. The FIFOs are removed either way.
//!
//! Each session runs on its own small thread, which sleeps in `poll(2)` over the connection and
//! the FIFOs: no CPU while idle, no timers. All descriptors are non-blocking. The output FIFOs are
//! opened for reading before the shim opens them for writing, so the shim never blocks on them;
//! Linux reports no hang-up on a FIFO until a writer has come and gone, so an output FIFO the
//! shim has not opened yet just stays quiet. The stdin FIFO is opened read-write (as containerd's
//! own clients do), so opening it never blocks and the shim sees its end only when the host closes
//! stdin.

use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use hafen_guest_api::stdio::{self as chunks, ChunkDecoder, STDERR, STDIN, STDOUT};
use hafen_guest_api::v1::{StdioOpen, StdioReady};
use hafen_guest_api::{FrameDecoder, encode_frame};
use nix::errno::Errno;
use nix::libc;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::stat::Mode;
use nix::unistd::mkfifo;
use tracing::{debug, warn};

/// Where the FIFOs of each session live, one directory per session.
pub const DIR: &str = "/run/hafen/stdio";

/// Stack of a session thread; its buffers live on the heap.
const STACK_SIZE: usize = 128 * 1024;

/// How long the host may take to send `StdioOpen`.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Largest read from a FIFO at a time.
const READ_LEN: usize = 32 << 10;

/// Output buffered for the host before the FIFOs are no longer read (back-pressure).
const MAX_PENDING_OUTPUT: usize = 256 << 10;

/// Input buffered for the process before the connection is no longer read (back-pressure).
const MAX_PENDING_INPUT: usize = 256 << 10;

/// The running sessions, at most `max` at a time.
#[derive(Debug, Clone)]
pub struct Sessions {
    active: Arc<AtomicUsize>,
    next: Arc<AtomicU64>,
    max: usize,
}

struct Slot(Arc<AtomicUsize>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Sessions {
    #[must_use]
    pub fn new(max: usize) -> Self {
        Self {
            active: Arc::new(AtomicUsize::new(0)),
            next: Arc::new(AtomicU64::new(0)),
            max,
        }
    }

    /// Serves `socket` (an accepted `STDIO_PORT` connection) on a new thread; returns at once.
    /// Fails if `max` sessions run already or no thread can be started; the socket is closed then.
    pub fn spawn(&self, socket: OwnedFd) -> io::Result<()> {
        let taken = self
            .active
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                (n < self.max).then_some(n + 1)
            });
        if taken.is_err() {
            return Err(io::Error::other(format!(
                "{} stdio sessions already running",
                self.max
            )));
        }
        let slot = Slot(Arc::clone(&self.active));
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        thread::Builder::new()
            .name("stdio".to_owned())
            .stack_size(STACK_SIZE)
            .spawn(move || {
                let dir = Path::new(DIR).join(id.to_string());
                if let Err(error) = session(UnixStream::from(socket), &dir) {
                    debug!(session = id, %error, "stdio session ended with an error");
                }
                if let Err(error) = fs::remove_dir_all(&dir)
                    && error.kind() != ErrorKind::NotFound
                {
                    warn!(session = id, %error, "cannot remove the stdio FIFOs");
                }
                drop(slot);
            })
            .map(drop)
    }
}

/// The FIFOs of one session.
struct Fifos {
    stdin: Option<File>,
    stdout: Option<File>,
    stderr: Option<File>,
    ready: StdioReady,
}

fn create_fifos(dir: &Path, open: StdioOpen) -> io::Result<Fifos> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let make = |name: &str| -> io::Result<PathBuf> {
        let path = dir.join(name);
        mkfifo(&path, Mode::S_IRUSR | Mode::S_IWUSR).map_err(io::Error::from)?;
        Ok(path)
    };
    let reader = |path: &Path| {
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)
    };
    let text = |path: &Path| path.to_string_lossy().into_owned();
    let mut ready = StdioReady::default();
    let stdin = if open.stdin {
        let path = make("stdin")?;
        ready.stdin = text(&path);
        Some(
            OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
                .open(&path)?,
        )
    } else {
        None
    };
    let stdout_path = make("stdout")?;
    ready.stdout = text(&stdout_path);
    let stdout = Some(reader(&stdout_path)?);
    let stderr = if open.terminal {
        None
    } else {
        let path = make("stderr")?;
        ready.stderr = text(&path);
        Some(reader(&path)?)
    };
    Ok(Fifos {
        stdin,
        stdout,
        stderr,
        ready,
    })
}

/// Reads the `StdioOpen` frame within [`HANDSHAKE_TIMEOUT`].
fn handshake(socket: &mut UnixStream) -> io::Result<StdioOpen> {
    let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    let mut decoder = FrameDecoder::new();
    let mut buf = [0; 512];
    loop {
        if let Some(open) = decoder
            .next_frame::<StdioOpen>()
            .map_err(io::Error::other)?
        {
            if decoder.buffered() > 0 {
                return Err(io::Error::other("data after StdioOpen before StdioReady"));
            }
            return Ok(open);
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(ErrorKind::TimedOut, "no StdioOpen"));
        }
        let mut fds = [PollFd::new(socket.as_fd(), PollFlags::POLLIN)];
        let millis = u16::try_from(left.as_millis()).unwrap_or(u16::MAX);
        match poll(&mut fds, PollTimeout::from(millis)) {
            Ok(_) | Err(Errno::EINTR) => {}
            Err(error) => return Err(error.into()),
        }
        match socket.read(&mut buf) {
            Ok(0) => return Err(io::Error::from(ErrorKind::UnexpectedEof)),
            Ok(n) => decoder.push(&buf[..n]),
            Err(error) if retry(&error) => {}
            Err(error) => return Err(error),
        }
    }
}

/// Writes all of `bytes` to the non-blocking `socket`.
fn send_all(socket: &mut UnixStream, mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        match socket.write(bytes) {
            Ok(0) => return Err(io::Error::from(ErrorKind::WriteZero)),
            Ok(n) => bytes = &bytes[n..],
            Err(error) if retry(&error) => {
                let mut fds = [PollFd::new(socket.as_fd(), PollFlags::POLLOUT)];
                match poll(&mut fds, PollTimeout::NONE) {
                    Ok(_) | Err(Errno::EINTR) => {}
                    Err(error) => return Err(error.into()),
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn retry(error: &io::Error) -> bool {
    matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted)
}

/// One session: handshake, FIFOs, relay until the outputs end or the host leaves.
pub(crate) fn session(mut socket: UnixStream, dir: &Path) -> io::Result<()> {
    socket.set_nonblocking(true)?;
    let open = handshake(&mut socket)?;
    let fifos = match create_fifos(dir, open) {
        Ok(fifos) => fifos,
        Err(error) => {
            let ready = StdioReady {
                error: format!("cannot create the stdio FIFOs: {error}"),
                ..StdioReady::default()
            };
            send_all(
                &mut socket,
                &encode_frame(&ready).map_err(io::Error::other)?,
            )?;
            return Err(error);
        }
    };
    send_all(
        &mut socket,
        &encode_frame(&fifos.ready).map_err(io::Error::other)?,
    )?;
    debug!(
        stdin = open.stdin,
        terminal = open.terminal,
        end_of_output = open.end_of_output,
        "stdio session ready"
    );
    Relay {
        socket,
        stdin: fifos.stdin,
        outputs: [(STDOUT, fifos.stdout), (STDERR, fifos.stderr)],
        to_host: Vec::new(),
        sent: 0,
        to_process: Vec::new(),
        close_stdin: false,
        decoder: ChunkDecoder::new(),
        end: if open.end_of_output {
            End::Marker
        } else {
            End::Close
        },
    }
    .run()
}

struct Relay {
    socket: UnixStream,
    stdin: Option<File>,
    outputs: [(u8, Option<File>); 2],
    /// Chunks for the host; `sent` bytes of it are written already.
    to_host: Vec<u8>,
    sent: usize,
    /// Input for the process, not written yet.
    to_process: Vec<u8>,
    /// The host closed stdin: close the FIFO once `to_process` is written.
    close_stdin: bool,
    decoder: ChunkDecoder,
    end: End,
}

/// How a session ends once the process side closed every output FIFO.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    /// Close the connection once the output is sent (hosts that do not ask for a marker).
    Close,
    /// Send the end-of-output marker once the output is sent.
    Marker,
    /// The marker is queued: wait for the host to close the connection.
    MarkerSent,
}

/// What a session's `poll` waits for, by index.
const SOCKET: usize = 0;
const STDIN_FIFO: usize = 1;
const OUTPUT_FIFOS: usize = 2;

impl Relay {
    fn pending_output(&self) -> usize {
        self.to_host.len() - self.sent
    }

    fn run(mut self) -> io::Result<()> {
        let mut buf = vec![0; READ_LEN];
        loop {
            let outputs_open = self.outputs.iter().any(|(_, fifo)| fifo.is_some());
            if !outputs_open && self.pending_output() == 0 {
                match self.end {
                    End::Close => return Ok(()),
                    End::Marker => self.end_output(),
                    End::MarkerSent => {}
                }
            }
            let mut ready = [PollFlags::empty(); 4];
            {
                let mut socket_events = PollFlags::empty();
                if self.to_process.len() < MAX_PENDING_INPUT {
                    socket_events |= PollFlags::POLLIN;
                }
                if self.pending_output() > 0 {
                    socket_events |= PollFlags::POLLOUT;
                }
                let mut fds = vec![PollFd::new(self.socket.as_fd(), socket_events)];
                let mut slots = vec![SOCKET];
                if let Some(stdin) = &self.stdin
                    && !self.to_process.is_empty()
                {
                    fds.push(PollFd::new(stdin.as_fd(), PollFlags::POLLOUT));
                    slots.push(STDIN_FIFO);
                }
                if self.pending_output() < MAX_PENDING_OUTPUT {
                    for (index, (_, fifo)) in self.outputs.iter().enumerate() {
                        if let Some(fifo) = fifo {
                            fds.push(PollFd::new(fifo.as_fd(), PollFlags::POLLIN));
                            slots.push(OUTPUT_FIFOS + index);
                        }
                    }
                }
                match poll(&mut fds, PollTimeout::NONE) {
                    Ok(_) | Err(Errno::EINTR) => {}
                    Err(error) => return Err(error.into()),
                }
                for (fd, slot) in fds.iter().zip(slots) {
                    ready[slot] = fd.revents().unwrap_or_else(PollFlags::empty);
                }
            }

            let readable = PollFlags::POLLIN | PollFlags::POLLHUP | PollFlags::POLLERR;
            if ready[SOCKET].intersects(readable) && !self.read_host(&mut buf)? {
                debug!("the host closed the stdio connection");
                return Ok(());
            }
            if ready[SOCKET].contains(PollFlags::POLLOUT) {
                self.write_host()?;
            }
            if !ready[STDIN_FIFO].is_empty() {
                self.write_process();
            }
            for index in 0..self.outputs.len() {
                if ready[OUTPUT_FIFOS + index].intersects(readable) {
                    self.read_output(index, &mut buf);
                }
            }
            if self.close_stdin && self.to_process.is_empty() {
                self.stdin = None;
            }
        }
    }

    /// Queues the end-of-output marker. The process side is done, as before a session without
    /// the marker ended: input for it is dropped from now on.
    fn end_output(&mut self) {
        chunks::encode(STDOUT, b"", &mut self.to_host);
        self.end = End::MarkerSent;
        self.stdin = None;
        self.to_process.clear();
    }

    /// Reads from the host. `false` once the host has closed the connection.
    fn read_host(&mut self, buf: &mut [u8]) -> io::Result<bool> {
        match self.socket.read(buf) {
            Ok(0) => return Ok(false),
            Ok(n) => self.decoder.push(&buf[..n]),
            Err(error) if retry(&error) => return Ok(true),
            Err(error) => return Err(error),
        }
        while let Some((stream, data)) = self.decoder.next_chunk().map_err(io::Error::other)? {
            if stream != STDIN {
                return Err(io::Error::other(format!(
                    "the host sent a chunk on stream {stream}"
                )));
            }
            if data.is_empty() {
                self.close_stdin = true;
            } else if self.stdin.is_some() && !self.close_stdin {
                self.to_process.extend_from_slice(&data);
            }
        }
        Ok(true)
    }

    fn write_host(&mut self) -> io::Result<()> {
        match self.socket.write(&self.to_host[self.sent..]) {
            Ok(n) => self.sent += n,
            Err(error) if retry(&error) => {}
            Err(error) => return Err(error),
        }
        if self.sent == self.to_host.len() {
            self.to_host.clear();
            self.sent = 0;
        }
        Ok(())
    }

    /// Writes pending input to the stdin FIFO; drops it if the process side is gone.
    fn write_process(&mut self) {
        let Some(stdin) = &mut self.stdin else {
            return;
        };
        match stdin.write(&self.to_process) {
            Ok(n) => {
                self.to_process.drain(..n);
            }
            Err(error) if retry(&error) => {}
            Err(error) => {
                debug!(%error, "stdin closed by the process side");
                self.stdin = None;
                self.to_process.clear();
            }
        }
    }

    fn read_output(&mut self, index: usize, buf: &mut [u8]) {
        let (stream, slot) = &mut self.outputs[index];
        let Some(fifo) = slot else {
            return;
        };
        match fifo.read(buf) {
            Ok(0) => *slot = None,
            Ok(n) => chunks::encode(*stream, &buf[..n], &mut self.to_host),
            Err(error) if retry(&error) => {}
            Err(error) => {
                debug!(%error, stream = *stream, "cannot read an output FIFO");
                *slot = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads chunks from the host end until the guest closes the connection.
    fn read_chunks(host: &mut UnixStream) -> Vec<(u8, Vec<u8>)> {
        let mut decoder = ChunkDecoder::new();
        let mut rest = Vec::new();
        host.read_to_end(&mut rest).expect("read to the end");
        decoder.push(&rest);
        let mut chunks = Vec::new();
        while let Some(chunk) = decoder.next_chunk().expect("valid chunks") {
            chunks.push(chunk);
        }
        chunks
    }

    #[test]
    fn relays_fifos_like_the_shim_uses_them() {
        let dir = std::env::temp_dir().join(format!("hafen-stdio-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (mut host, guest) = UnixStream::pair().expect("pair");
        let session_dir = dir.clone();
        let session = thread::spawn(move || session(guest, &session_dir));

        let open = StdioOpen {
            stdin: true,
            terminal: false,
            end_of_output: false,
        };
        host.write_all(&encode_frame(&open).expect("encode"))
            .expect("send StdioOpen");
        let mut decoder = FrameDecoder::new();
        let ready = loop {
            let mut buf = [0; 512];
            let n = host.read(&mut buf).expect("read StdioReady");
            assert!(n > 0, "closed before StdioReady");
            decoder.push(&buf[..n]);
            if let Some(ready) = decoder.next_frame::<StdioReady>().expect("decode") {
                break ready;
            }
        };
        assert_eq!(ready.error, "");
        assert!(ready.stdin.ends_with("/stdin"), "{ready:?}");

        // The shim's side: stdin for reading, the outputs for writing.
        let mut stdin = File::open(&ready.stdin).expect("open stdin");
        let mut stdout = OpenOptions::new()
            .write(true)
            .open(&ready.stdout)
            .expect("open stdout");
        let mut stderr = OpenOptions::new()
            .write(true)
            .open(&ready.stderr)
            .expect("open stderr");

        let mut input = Vec::new();
        chunks::encode(STDIN, b"hello", &mut input);
        chunks::encode(STDIN, b"", &mut input);
        host.write_all(&input).expect("send stdin");
        let mut received = Vec::new();
        stdin
            .read_to_end(&mut received)
            .expect("stdin ends when closed");
        assert_eq!(received, b"hello");

        stdout.write_all(b"out\n").expect("write stdout");
        stderr.write_all(b"err\n").expect("write stderr");
        drop(stdout);
        drop(stderr);
        let chunks = read_chunks(&mut host);
        assert!(chunks.contains(&(STDOUT, b"out\n".to_vec())), "{chunks:?}");
        assert!(chunks.contains(&(STDERR, b"err\n".to_vec())), "{chunks:?}");
        session.join().expect("thread").expect("session");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ends_when_the_host_leaves_before_the_shim_opened_anything() {
        let dir = std::env::temp_dir().join(format!("hafen-stdio-gone-{}", std::process::id()));
        let (mut host, guest) = UnixStream::pair().expect("pair");
        let session_dir = dir.clone();
        let session = thread::spawn(move || session(guest, &session_dir));
        let open = StdioOpen {
            stdin: false,
            terminal: true,
            end_of_output: false,
        };
        host.write_all(&encode_frame(&open).expect("encode"))
            .expect("send StdioOpen");
        let mut buf = [0; 512];
        assert!(host.read(&mut buf).expect("StdioReady") > 0);
        drop(host);
        session.join().expect("thread").expect("session");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Sends `open` on `host` and reads the `StdioReady` answer.
    fn host_handshake(host: &mut UnixStream, open: StdioOpen) -> StdioReady {
        host.write_all(&encode_frame(&open).expect("encode"))
            .expect("send StdioOpen");
        let mut decoder = FrameDecoder::new();
        loop {
            let mut buf = [0; 512];
            let n = host.read(&mut buf).expect("read StdioReady");
            assert!(n > 0, "closed before StdioReady");
            decoder.push(&buf[..n]);
            if let Some(ready) = decoder.next_frame::<StdioReady>().expect("decode") {
                assert_eq!(decoder.buffered(), 0, "nothing but StdioReady yet");
                assert_eq!(ready.error, "");
                return ready;
            }
        }
    }

    /// The shim's side of a process: writes `stdout` and `stderr` to the FIFOs, then closes them.
    fn shim_writes(ready: &StdioReady, stdout: Vec<u8>, stderr: Vec<u8>) -> thread::JoinHandle<()> {
        let open = |path: &str| {
            OpenOptions::new()
                .write(true)
                .open(path)
                .expect("open an output FIFO")
        };
        let (mut out, mut err) = (open(&ready.stdout), open(&ready.stderr));
        thread::spawn(move || {
            let err_writer = thread::spawn(move || err.write_all(&stderr).expect("write stderr"));
            out.write_all(&stdout).expect("write stdout");
            err_writer.join().expect("stderr writer");
        })
    }

    fn pattern(len: usize, seed: usize) -> Vec<u8> {
        (0..len)
            .map(|i| u8::try_from((i + seed) % 251).expect("< 251"))
            .collect()
    }

    /// Output chunks decoded from `bytes`: payload per stream, and whether the end marker (an
    /// empty stdout chunk) came last.
    fn decode_output(bytes: &[u8]) -> (Vec<u8>, Vec<u8>, bool) {
        let mut decoder = ChunkDecoder::new();
        decoder.push(bytes);
        let (mut stdout, mut stderr, mut ended) = (Vec::new(), Vec::new(), false);
        while let Some((stream, data)) = decoder.next_chunk().expect("valid chunks") {
            assert!(!ended, "output after the end marker");
            match stream {
                STDOUT if data.is_empty() => ended = true,
                STDOUT => stdout.extend_from_slice(&data),
                STDERR => {
                    assert!(!data.is_empty(), "the guest sends no empty stderr chunks");
                    stderr.extend_from_slice(&data);
                }
                other => panic!("chunk on stream {other}"),
            }
        }
        (stdout, stderr, ended)
    }

    /// #55: with `end_of_output`, a slowly reading host gets all output and the end marker, and
    /// the session keeps the connection until the host closes it.
    #[test]
    fn marks_the_end_of_the_output_and_waits_for_the_host_to_close() {
        let dir = std::env::temp_dir().join(format!("hafen-stdio-end-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (mut host, guest) = UnixStream::pair().expect("pair");
        let session_dir = dir.clone();
        let session = thread::spawn(move || session(guest, &session_dir));
        let open = StdioOpen {
            stdin: true,
            terminal: false,
            end_of_output: true,
        };
        let ready = host_handshake(&mut host, open);
        let (stdout, stderr) = (pattern(1 << 20, 0), pattern(100_000, 7));
        let shim = shim_writes(&ready, stdout.clone(), stderr.clone());

        let mut received = Vec::new();
        let mut buf = vec![0; 16 << 10];
        loop {
            let n = host.read(&mut buf).expect("read output");
            assert_ne!(
                n, 0,
                "the guest closed the connection before the end marker"
            );
            received.extend_from_slice(&buf[..n]);
            if decode_output(&received).2 {
                break;
            }
            // A slow client.
            thread::sleep(Duration::from_micros(200));
        }
        shim.join().expect("shim");
        let (got_stdout, got_stderr, _) = decode_output(&received);
        assert_eq!(got_stdout.len(), stdout.len());
        assert!(got_stdout == stdout, "byte-exact stdout");
        assert!(got_stderr == stderr, "byte-exact stderr");

        // Input after the end goes nowhere; the session still waits for the host.
        let mut input = Vec::new();
        chunks::encode(STDIN, b"late", &mut input);
        host.write_all(&input).expect("late input");
        thread::sleep(Duration::from_millis(50));
        assert!(
            !session.is_finished(),
            "the guest must not close the connection itself"
        );
        drop(host);
        session.join().expect("thread").expect("session");
        let _ = fs::remove_dir_all(&dir);
    }

    /// A transport between the session and the host that, like a vsock connection whose guest
    /// end closes while output is still buffered for the host, drops that output. Everything the
    /// session writes is held until the test releases it.
    struct LossyClose {
        state: std::sync::Mutex<LossyState>,
        changed: std::sync::Condvar,
    }

    #[derive(Default)]
    struct LossyState {
        held: Vec<u8>,
        guest_closed: bool,
        released: bool,
    }

    impl LossyClose {
        /// Connects `guest` (the session's end) and returns the host's end.
        fn connect(guest: &UnixStream) -> (Arc<Self>, UnixStream) {
            let (host, host_proxy) = UnixStream::pair().expect("pair");
            let lossy = Arc::new(Self {
                state: std::sync::Mutex::new(LossyState {
                    released: true,
                    ..LossyState::default()
                }),
                changed: std::sync::Condvar::new(),
            });
            let (mut from_guest, mut to_guest) = (
                guest.try_clone().expect("clone"),
                guest.try_clone().expect("clone"),
            );
            let (mut from_host, mut to_host) = (
                host_proxy.try_clone().expect("clone"),
                host_proxy.try_clone().expect("clone"),
            );
            let up = Arc::clone(&lossy);
            thread::spawn(move || {
                let mut buf = vec![0; 64 << 10];
                loop {
                    let n = from_guest.read(&mut buf).unwrap_or(0);
                    let mut state = up.state.lock().expect("lock");
                    if n == 0 {
                        state.guest_closed = true;
                    } else {
                        state.held.extend_from_slice(&buf[..n]);
                    }
                    up.changed.notify_all();
                    if n == 0 {
                        return;
                    }
                }
            });
            thread::spawn(move || {
                let mut buf = vec![0; 64 << 10];
                loop {
                    match from_host.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if to_guest.write_all(&buf[..n]).is_err() {
                                break;
                            }
                        }
                    }
                }
                let _ = to_guest.shutdown(std::net::Shutdown::Both);
            });
            let forward = Arc::clone(&lossy);
            thread::spawn(move || {
                loop {
                    let mut state = forward.state.lock().expect("lock");
                    while !(state.released && (state.guest_closed || !state.held.is_empty())) {
                        state = forward.changed.wait(state).expect("wait");
                    }
                    if state.guest_closed {
                        // The guest end is gone: what was not delivered yet is lost.
                        state.held.clear();
                        drop(state);
                        let _ = to_host.shutdown(std::net::Shutdown::Write);
                        return;
                    }
                    let data = std::mem::take(&mut state.held);
                    drop(state);
                    if to_host.write_all(&data).is_err() {
                        return;
                    }
                }
            });
            (lossy, host)
        }

        fn hold(&self) {
            self.state.lock().expect("lock").released = false;
        }

        fn release(&self) {
            self.state.lock().expect("lock").released = true;
            self.changed.notify_all();
        }

        /// Waits until the guest closed its end or the held output ends with the end marker.
        fn wait_for_end(&self) {
            let mut state = self.state.lock().expect("lock");
            while !state.guest_closed && !decode_output(&state.held).2 {
                state = self.changed.wait(state).expect("wait");
            }
        }
    }

    /// Runs a process writing `stdout` through [`LossyClose`]: what the host receives.
    fn through_a_lossy_close(end_of_output: bool, stdout: &[u8]) -> (Vec<u8>, bool) {
        let dir = std::env::temp_dir().join(format!(
            "hafen-stdio-lossy-{}-{end_of_output}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let (guest_proxy, guest) = UnixStream::pair().expect("pair");
        let session_dir = dir.clone();
        let session = thread::spawn(move || session(guest, &session_dir));
        let (lossy, mut host) = LossyClose::connect(&guest_proxy);
        let open = StdioOpen {
            stdin: false,
            terminal: false,
            end_of_output,
        };
        let ready = host_handshake(&mut host, open);
        lossy.hold();
        shim_writes(&ready, stdout.to_vec(), Vec::new())
            .join()
            .expect("shim");
        lossy.wait_for_end();
        lossy.release();
        let mut received = Vec::new();
        let mut buf = vec![0; 64 << 10];
        loop {
            let n = host.read(&mut buf).expect("read");
            if n == 0 {
                break;
            }
            received.extend_from_slice(&buf[..n]);
            if decode_output(&received).2 {
                // The host has everything: it closes the connection.
                break;
            }
        }
        drop(host);
        session.join().expect("thread").expect("session");
        let _ = fs::remove_dir_all(&dir);
        let (got, _, ended) = decode_output(&received);
        (got, ended)
    }

    /// #55: a guest that closes the connection right after its output leaves the output in
    /// flight to the transport; with the end marker nothing is lost.
    #[test]
    fn the_end_marker_survives_a_transport_that_drops_output_on_close() {
        let stdout = pattern(256 << 10, 3);
        let (got, ended) = through_a_lossy_close(false, &stdout);
        assert!(!ended);
        assert!(got.len() < stdout.len(), "the old way loses output here");
        let (got, ended) = through_a_lossy_close(true, &stdout);
        assert!(ended, "the end marker arrives");
        assert!(got == stdout, "byte-exact output");
    }
}

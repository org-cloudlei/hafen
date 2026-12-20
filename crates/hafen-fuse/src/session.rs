//! Moving messages between a transport and the [`Server`]: one reader, a pool of workers.
//!
//! Two transports carry FUSE messages:
//!
//! - a **message device** ([`MessageFd`]): `/dev/fuse` itself, where every `read` returns one
//!   request and every `write` takes one reply (the Linux tests and the guest's relay);
//! - a **byte stream** ([`StreamSource`], [`StreamSink`]): the vsock connection between
//!   `hafen-init` and `hafend`. FUSE headers carry their own length, so the stream needs no
//!   framing of its own: the relay in the guest copies requests from `/dev/fuse` into the
//!   stream and replies back, one whole message at a time.
//!
//! Workers answer requests in parallel (the guest sends reads and unrelated lookups
//! concurrently). Replies and notifications go through the same [`Sink`]; a message device is
//! written without a lock, because the kernel may hold a notification until a pending request
//! in the same directory is answered, and a lock shared by both would deadlock.

use std::fs::File;
use std::io::{self, Read, Write};
use std::sync::mpsc::sync_channel;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use crate::abi::{
    HAFEN_BARRIER_ACK, IN_HEADER_LEN, InHeader, OUT_HEADER_LEN, backing_ready_version, barrier,
    in_len, out_len,
};
use crate::server::{Notifier, Server};

/// Largest message accepted from a stream: a 1 MiB write plus headers, with room to spare.
pub const MAX_MESSAGE: usize = (1 << 20) + 64 * 1024;

/// Where whole messages come from.
pub trait Source: Send {
    /// Reads the next message into `buf` (replacing its contents). `Ok(false)` at the end.
    ///
    /// # Errors
    ///
    /// The transport's error, or `InvalidData` for a message with an impossible length.
    fn next(&mut self, buf: &mut Vec<u8>) -> io::Result<bool>;
}

/// Where whole messages go.
pub trait Sink: Send + Sync {
    /// Writes one complete message.
    ///
    /// # Errors
    ///
    /// The transport's error.
    fn send(&self, message: &[u8]) -> io::Result<()>;

    /// Whether a notification has reached the kernel when [`send`](Self::send) returns
    /// (`/dev/fuse`). A stream needs a barrier through the relay instead.
    fn synchronous(&self) -> bool {
        false
    }
}

/// A file descriptor that reads and writes whole messages (`/dev/fuse`).
#[derive(Debug)]
pub struct MessageFd {
    file: Arc<File>,
    buf: Vec<u8>,
}

impl MessageFd {
    /// Wraps an open `/dev/fuse` (or anything with the same message semantics).
    #[must_use]
    pub fn new(file: File) -> Self {
        Self {
            file: Arc::new(file),
            buf: vec![0; MAX_MESSAGE],
        }
    }

    /// The descriptor, to wait for it.
    #[must_use]
    pub fn fd(&self) -> std::os::fd::BorrowedFd<'_> {
        std::os::fd::AsFd::as_fd(&*self.file)
    }

    /// A writer for the same descriptor.
    #[must_use]
    pub fn sink(&self) -> MessageSink {
        MessageSink {
            file: Arc::clone(&self.file),
        }
    }
}

impl Source for MessageFd {
    fn next(&mut self, buf: &mut Vec<u8>) -> io::Result<bool> {
        loop {
            match (&*self.file).read(&mut self.buf) {
                Ok(0) => return Ok(false),
                Ok(n) => {
                    buf.clear();
                    buf.extend_from_slice(&self.buf[..n]);
                    return Ok(true);
                }
                // ENOENT: the request was interrupted before we read it; EINTR: a signal.
                Err(e)
                    if e.kind() == io::ErrorKind::Interrupted
                        || e.raw_os_error() == Some(rustix::io::Errno::NOENT.raw_os_error()) => {}
                // ENODEV: the file system was unmounted.
                Err(e) if e.raw_os_error() == Some(rustix::io::Errno::NODEV.raw_os_error()) => {
                    return Ok(false);
                }
                Err(e) => return Err(e),
            }
        }
    }
}

/// Writes whole messages to a message device, without a lock.
#[derive(Debug, Clone)]
pub struct MessageSink {
    file: Arc<File>,
}

impl Sink for MessageSink {
    fn synchronous(&self) -> bool {
        true
    }

    fn send(&self, message: &[u8]) -> io::Result<()> {
        match (&*self.file).write(message) {
            Ok(n) if n == message.len() => Ok(()),
            Ok(_) => Err(io::Error::new(io::ErrorKind::WriteZero, "short FUSE write")),
            // ENOENT: the request was interrupted and the kernel no longer waits for it.
            Err(e) if e.raw_os_error() == Some(rustix::io::Errno::NOENT.raw_os_error()) => Ok(()),
            Err(e) => Err(e),
        }
    }
}

/// Reads length-prefixed FUSE messages (requests or replies) from a byte stream.
#[derive(Debug)]
pub struct StreamSource<R> {
    reader: R,
    /// Smallest valid message: a request header or a reply header.
    min: usize,
}

impl<R: Read + Send> StreamSource<R> {
    /// Requests, as the host reads them.
    pub fn requests(reader: R) -> Self {
        Self {
            reader,
            min: IN_HEADER_LEN,
        }
    }

    /// Replies and notifications, as the guest's relay reads them.
    pub fn replies(reader: R) -> Self {
        Self {
            reader,
            min: OUT_HEADER_LEN,
        }
    }
}

impl<R: Read + Send> Source for StreamSource<R> {
    fn next(&mut self, buf: &mut Vec<u8>) -> io::Result<bool> {
        buf.clear();
        buf.resize(4, 0);
        match self.reader.read_exact(&mut buf[..4]) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(false),
            Err(e) => return Err(e),
        }
        let len = in_len(buf).unwrap_or(0);
        if len < self.min || len > MAX_MESSAGE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("FUSE message of {len} bytes"),
            ));
        }
        buf.resize(len, 0);
        self.reader.read_exact(&mut buf[4..])?;
        Ok(true)
    }
}

/// Writes whole messages to a byte stream, one at a time.
#[derive(Debug)]
pub struct StreamSink<W> {
    writer: Mutex<W>,
}

impl<W: Write + Send> StreamSink<W> {
    /// Wraps the writing half of a stream.
    pub fn new(writer: W) -> Self {
        Self {
            writer: Mutex::new(writer),
        }
    }
}

impl<W: Write + Send> Sink for StreamSink<W> {
    fn send(&self, message: &[u8]) -> io::Result<()> {
        debug_assert_eq!(out_len(message), Some(message.len()));
        let mut writer = self
            .writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        writer.write_all(message)?;
        writer.flush()
    }
}

/// At the end of a session with backing reads: its `READ`s, hints and fallbacks (debug).
fn log_backing(server: &Server) {
    if !server.backing_active() {
        return;
    }
    let (hints, direct) = server.backing_counts();
    let read = server
        .stats()
        .snapshot()
        .get("READ")
        .copied()
        .unwrap_or_default();
    tracing::debug!(
        reads = read.count,
        failed = read.failed,
        read_us = read.nanos / 1000,
        hints,
        direct,
        "backing reads of the session"
    );
}

/// Whether a write failed because the other end of the connection is closed.
fn peer_gone(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
    )
}

/// How long [`Notifier::barrier`] waits for the relay.
const BARRIER_TIMEOUT: Duration = Duration::from_secs(2);

/// Barrier ids sent and acknowledged.
#[derive(Debug, Default)]
struct Barriers {
    state: Mutex<(u64, u64)>,
    acked: Condvar,
}

impl Barriers {
    fn ack(&self, id: u64) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.1 = state.1.max(id);
        self.acked.notify_all();
    }
}

/// Sends notifications through a [`Sink`]; on a stream, barriers wait for the relay.
struct SinkNotifier {
    sink: Arc<dyn Sink>,
    barriers: Option<Arc<Barriers>>,
}

impl Notifier for SinkNotifier {
    fn notify(&self, message: &[u8]) -> io::Result<()> {
        self.sink.send(message)
    }

    fn barrier(&self) -> io::Result<()> {
        let Some(barriers) = &self.barriers else {
            return Ok(());
        };
        let id = {
            let mut state = barriers
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            state.0 += 1;
            state.0
        };
        self.sink.send(&barrier(id))?;
        let state = barriers
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (state, timeout) = barriers
            .acked
            .wait_timeout_while(state, BARRIER_TIMEOUT, |s| s.1 < id)
            .unwrap_or_else(PoisonError::into_inner);
        if timeout.timed_out() && state.1 < id {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the guest did not confirm the invalidations",
            ));
        }
        Ok(())
    }
}

/// Serves requests from `source` until it ends, with `workers` threads answering. Installs
/// `sink` as the server's notifier.
///
/// # Errors
///
/// The first transport error (reading or writing); the session ends with it.
pub fn serve(
    server: &Arc<Server>,
    mut source: impl Source,
    sink: Arc<dyn Sink>,
    workers: usize,
) -> io::Result<()> {
    let barriers = (!sink.synchronous()).then(|| Arc::new(Barriers::default()));
    server.set_notifier(Arc::new(SinkNotifier {
        sink: Arc::clone(&sink),
        barriers: barriers.clone(),
    }));
    let (sender, receiver) = sync_channel::<Vec<u8>>(workers.max(1) * 2);
    let receiver = Arc::new(Mutex::new(receiver));
    let failure: Arc<Mutex<Option<io::Error>>> = Arc::new(Mutex::new(None));
    let mut threads = Vec::new();
    for index in 0..workers.max(1) {
        let receiver = Arc::clone(&receiver);
        let server = Arc::clone(server);
        let sink = Arc::clone(&sink);
        let failure = Arc::clone(&failure);
        threads.push(
            thread::Builder::new()
                .name(format!("fuse-{index}"))
                .spawn(move || {
                    loop {
                        let message = {
                            let receiver = receiver
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            receiver.recv()
                        };
                        let Ok(message) = message else { return };
                        if let Some(reply) = server.handle(&message)
                            && let Err(error) = sink.send(&reply)
                        {
                            // The other side closed the connection (the guest unmounted or
                            // went away): the session ends, as when the source ends.
                            if peer_gone(&error) {
                                return;
                            }
                            failure
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .get_or_insert(error);
                            return;
                        }
                    }
                })?,
        );
    }
    // The workers and the notifier hold their own references. Without the loop's copy of the
    // receiver, sending fails once every worker has stopped (a reply it could not write), so
    // a full queue cannot block the loop forever.
    drop(receiver);
    drop(sink);
    let mut result = Ok(());
    loop {
        let mut buf = Vec::new();
        match source.next(&mut buf) {
            Ok(true) => {
                if let (Some(barriers), Ok(header)) = (&barriers, InHeader::parse(&buf))
                    && header.opcode == HAFEN_BARRIER_ACK
                {
                    barriers.ack(header.unique);
                    continue;
                }
                if barriers.is_some()
                    && let Some(version) = backing_ready_version(&buf)
                {
                    let accepted = server.accept_backing(version);
                    tracing::info!(version, accepted, "the relay offers verified backing reads");
                    continue;
                }
                if sender.send(buf).is_err() {
                    break;
                }
            }
            Ok(false) => break,
            Err(error) => {
                result = Err(error);
                break;
            }
        }
    }
    drop(sender);
    for thread in threads {
        let _ = thread.join();
    }
    log_backing(server);
    if let Some(error) = failure
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
        && result.is_ok()
    {
        result = Err(error);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::{Out, opcode, reply};

    /// `count` `GETATTR` requests on the root, then the end.
    struct Requests {
        left: usize,
        unique: u64,
    }

    impl Source for Requests {
        fn next(&mut self, buf: &mut Vec<u8>) -> io::Result<bool> {
            if self.left == 0 {
                return Ok(false);
            }
            self.left -= 1;
            self.unique += 1;
            let mut out = Out::default();
            out.u32(u32::try_from(IN_HEADER_LEN + 16).expect("small"))
                .u32(opcode::GETATTR)
                .u64(self.unique)
                .u64(1)
                .u32(0)
                .u32(0)
                .u32(0)
                .u16(0)
                .u16(0)
                .u32(0)
                .u32(0)
                .u64(0);
            *buf = out.bytes;
            Ok(true)
        }
    }

    /// A sink whose every write fails with `kind`.
    struct Failing(io::ErrorKind);

    impl Sink for Failing {
        fn send(&self, _message: &[u8]) -> io::Result<()> {
            Err(io::Error::from(self.0))
        }
    }

    /// Runs [`serve`] with one worker over more requests than its queue holds and a sink that
    /// fails with `kind`; its result, or `None` if it did not end within 10 seconds.
    fn serve_failing(kind: io::ErrorKind) -> Option<io::Result<()>> {
        let root = std::env::temp_dir();
        let server =
            Arc::new(Server::new(&root, crate::server::Config::default()).expect("server"));
        let (done, result) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let requests = Requests {
                left: 100,
                unique: 0,
            };
            let _ = done.send(serve(&server, requests, Arc::new(Failing(kind)), 1));
        });
        result.recv_timeout(Duration::from_secs(10)).ok()
    }

    /// The only worker stops at the first reply it cannot write, with requests still coming:
    /// the session ends instead of waiting forever for room in the queue. A closed peer ends
    /// it like the end of the source; any other error is returned.
    #[test]
    fn a_session_whose_workers_stop_ends() {
        let gone = serve_failing(io::ErrorKind::BrokenPipe).expect("ended");
        assert!(gone.is_ok(), "peer gone: {gone:?}");
        let reset = serve_failing(io::ErrorKind::ConnectionReset).expect("ended");
        assert!(reset.is_ok(), "peer gone: {reset:?}");
        let error = serve_failing(io::ErrorKind::PermissionDenied).expect("ended");
        assert_eq!(
            error.expect_err("returned").kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn stream_framing_round_trips() {
        let mut bytes = Vec::new();
        for unique in 1..=3u64 {
            bytes.extend_from_slice(&reply(
                unique,
                0,
                &vec![7; usize::try_from(unique).expect("small") * 10],
            ));
        }
        let mut source = StreamSource::replies(&bytes[..]);
        let mut buf = Vec::new();
        for unique in 1..=3usize {
            assert!(source.next(&mut buf).expect("message"));
            assert_eq!(buf.len(), OUT_HEADER_LEN + unique * 10);
        }
        assert!(!source.next(&mut buf).expect("end"));
    }

    #[test]
    fn stream_rejects_impossible_lengths() {
        let mut header = Out::default();
        header.u32(3).u32(opcode::LOOKUP);
        let mut source = StreamSource::requests(&header.bytes[..]);
        let mut buf = Vec::new();
        assert_eq!(
            source.next(&mut buf).expect_err("too short").kind(),
            io::ErrorKind::InvalidData
        );
        let mut header = Out::default();
        header.u32(u32::MAX);
        let mut source = StreamSource::requests(&header.bytes[..]);
        assert!(source.next(&mut buf).is_err(), "too long");
    }
}

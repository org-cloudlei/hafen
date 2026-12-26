//! Moving messages between a transport and the [`Server`]: a pool of workers that take turns
//! reading.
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
use std::sync::atomic::{AtomicBool, Ordering};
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

    /// Capacity the source reserves in every buffer it reads into (a message device reads a
    /// whole message in one call and needs room for the largest). [`serve`]'s workers keep
    /// buffers up to this capacity, or 64 KiB, between messages; 0 by default.
    fn buffer_capacity(&self) -> usize {
        0
    }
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

    /// Writes `message` and, in front of it, the messages `first` returns (already framed,
    /// possibly none), such that `first` runs after every message sent before was written
    /// and nothing is written in between. Only a stream can promise that
    /// ([`StreamSink`]); any other sink sends `message` alone and never calls `first`.
    ///
    /// # Errors
    ///
    /// The transport's error.
    fn send_after(&self, first: &mut dyn FnMut() -> Vec<u8>, message: &[u8]) -> io::Result<()> {
        let _ = first;
        self.send(message)
    }
}

/// A file descriptor that reads and writes whole messages (`/dev/fuse`).
#[derive(Debug)]
pub struct MessageFd {
    file: Arc<File>,
}

impl MessageFd {
    /// Wraps an open `/dev/fuse` (or anything with the same message semantics).
    #[must_use]
    pub fn new(file: File) -> Self {
        Self {
            file: Arc::new(file),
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
    fn buffer_capacity(&self) -> usize {
        MAX_MESSAGE
    }

    fn next(&mut self, buf: &mut Vec<u8>) -> io::Result<bool> {
        // Straight into `buf`'s spare room: no copy and no zeroing of up to 1 MiB per message.
        // The device needs room for the largest message in every read: `buf` keeps a capacity
        // of at least `MAX_MESSAGE` (pages the kernel never filled are never touched).
        buf.clear();
        buf.reserve(MAX_MESSAGE);
        loop {
            match rustix::io::read(&*self.file, rustix::buffer::spare_capacity(buf)) {
                // ENODEV: the file system was unmounted.
                Ok(0) | Err(rustix::io::Errno::NODEV) => return Ok(false),
                // The spare room may exceed `MAX_MESSAGE`; the limit holds all the same.
                Ok(n) if n > MAX_MESSAGE => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("FUSE message of {n} bytes"),
                    ));
                }
                Ok(_) => return Ok(true),
                // ENOENT: the request was interrupted before we read it; EINTR: a signal.
                Err(rustix::io::Errno::INTR | rustix::io::Errno::NOENT) => {}
                Err(e) => return Err(e.into()),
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
        // The length prefix, by hand rather than `read_exact`: the end of the stream before
        // its first byte is a clean end, after one to three bytes a cut-off message. Usually
        // one `read` returns all four bytes, as with `read_exact`.
        let mut length = [0; 4];
        let mut have = 0;
        while have < length.len() {
            match self.reader.read(&mut length[have..]) {
                Ok(0) if have == 0 => return Ok(false),
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => have += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        let len = in_len(&length).unwrap_or(0);
        if len < self.min || len > MAX_MESSAGE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("FUSE message of {len} bytes"),
            ));
        }
        // The body goes into `buf`'s spare room (`read_to_end` of exactly its length), so a
        // 1 MiB message is not zeroed before it is read.
        buf.clear();
        buf.reserve(len);
        buf.extend_from_slice(&length);
        let body = len - length.len();
        let read = (&mut self.reader).take(body as u64).read_to_end(buf)?;
        if read != body {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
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

    fn send_after(&self, first: &mut dyn FnMut() -> Vec<u8>, message: &[u8]) -> io::Result<()> {
        let mut writer = self
            .writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Under the lock: whatever `first` reads now is newer than every reply written so far.
        let first = first();
        if !first.is_empty() {
            writer.write_all(&first)?;
        }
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
/// The workers take turns at the source (leader/follower): the one holding it reads one
/// message, lets the next worker read, and answers the message itself. A request therefore
/// wakes one thread on the host, the one already waiting for it, instead of a reader that
/// then wakes a worker: one thread hand-off less per request, which on Linux was most of
/// what a small request cost beyond the server's own work (`bench/fs.md`, "Fewer hand-offs
/// per request"). Requests are still answered in parallel, up to `workers` at a time; a
/// message is read whole before the next one starts, and control messages from the relay
/// (barrier acknowledgements, the backing offer) are taken in stream order, before any later
/// request is read.
///
/// If a reply cannot be written or a worker panics, the session ends, but a worker already
/// waiting inside `source` only returns when the source yields. Over a socket, use
/// [`serve_socket`], which wakes it.
///
/// # Errors
///
/// The first transport error (reading or writing); the session ends with it.
pub fn serve(
    server: &Arc<Server>,
    source: impl Source,
    sink: Arc<dyn Sink>,
    workers: usize,
) -> io::Result<()> {
    serve_waking(server, source, sink, workers, || {})
}

/// [`serve`] over a connected stream socket (the vsock connection to the guest's relay): it
/// reads requests from the socket and writes replies to it. When the session ends early (a
/// reply that cannot be written, a panicking worker), it shuts down the socket's receiving
/// side, so a worker blocked reading wakes at once; replies still being written are not cut
/// off. At the end of the stream, requests already read are answered before it returns.
///
/// # Errors
///
/// As [`serve`]; also if the socket cannot be duplicated.
pub fn serve_socket(
    server: &Arc<Server>,
    socket: impl Into<std::os::fd::OwnedFd>,
    workers: usize,
) -> io::Result<()> {
    let socket = std::os::unix::net::UnixStream::from(socket.into());
    let reader = socket.try_clone()?;
    let waker = socket.try_clone()?;
    let result = serve_waking(
        server,
        StreamSource::requests(reader),
        Arc::new(StreamSink::new(socket)),
        workers,
        || {
            // Wakes a blocked read with the end of the stream; the reply side stays open.
            let _ = waker.shutdown(std::net::Shutdown::Read);
        },
    );
    // The server can outlive the session and still hold the notifier's socket. Signal EOF
    // after joining the workers, once all replies have been written.
    let _ = waker.shutdown(std::net::Shutdown::Write);
    result
}

/// [`serve`], calling `wake` once when the session ends early so that a worker blocked in
/// `source` returns.
fn serve_waking(
    server: &Arc<Server>,
    source: impl Source,
    sink: Arc<dyn Sink>,
    workers: usize,
    wake: impl Fn() + Send + Sync,
) -> io::Result<()> {
    let barriers = (!sink.synchronous()).then(|| Arc::new(Barriers::default()));
    server.set_notifier(Arc::new(SinkNotifier {
        sink: Arc::clone(&sink),
        barriers: barriers.clone(),
    }));
    let keep = RETAIN_BUFFER.max(source.buffer_capacity());
    let session = Session {
        server,
        source: Mutex::new(source),
        sink,
        barriers: barriers.as_deref(),
        keep,
        ended: AtomicBool::new(false),
        woken: std::sync::Once::new(),
        wake: &wake,
        read_error: Mutex::new(None),
        failure: Mutex::new(None),
    };
    thread::scope(|scope| {
        let mut threads = Vec::new();
        for index in 0..workers.max(1) {
            let session = &session;
            match thread::Builder::new()
                .name(format!("fuse-{index}"))
                .spawn_scoped(scope, move || session.work())
            {
                Ok(thread) => threads.push(thread),
                // Serve with the workers that started; none at all is the session's error.
                Err(error) => {
                    if threads.is_empty() {
                        session.end();
                        session.fail(error);
                    } else {
                        tracing::warn!(%error, "cannot start a FUSE worker");
                    }
                    break;
                }
            }
        }
        for thread in threads {
            if thread.join().is_err() {
                session.fail(io::Error::other("a FUSE worker panicked"));
            }
        }
    });
    log_backing(server);
    let read_error = lock(&session.read_error).take();
    let failure = lock(&session.failure).take();
    match (read_error, failure) {
        (Some(error), _) | (None, Some(error)) => Err(error),
        (None, None) => Ok(()),
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Capacity of a worker's buffer that it keeps for the next message (at least what the
/// source needs, [`Source::buffer_capacity`]). A larger one is freed after its message.
const RETAIN_BUFFER: usize = 64 * 1024;

/// What the workers of one [`serve`] share.
struct Session<'a, S> {
    server: &'a Server,
    /// Held by the worker reading the next message (the leader).
    source: Mutex<S>,
    sink: Arc<dyn Sink>,
    barriers: Option<&'a Barriers>,
    /// Largest buffer capacity a worker keeps between messages.
    keep: usize,
    /// The source ended or failed, or the session ended early: no worker reads or answers
    /// again.
    ended: AtomicBool,
    woken: std::sync::Once,
    /// Wakes a worker blocked in the source ([`serve_socket`]).
    wake: &'a (dyn Fn() + Send + Sync),
    read_error: Mutex<Option<io::Error>>,
    failure: Mutex<Option<io::Error>>,
}

/// What a worker read.
enum Next {
    /// A request to answer.
    Request,
    /// The session is over for this worker.
    Done,
}

impl<S: Source> Session<'_, S> {
    fn end(&self) {
        self.ended.store(true, Ordering::SeqCst);
    }

    fn ended(&self) -> bool {
        self.ended.load(Ordering::SeqCst)
    }

    /// Ends the session before the source did and wakes a worker blocked in it.
    fn end_early(&self) {
        self.end();
        self.woken.call_once(|| (self.wake)());
    }

    fn fail(&self, error: io::Error) {
        lock(&self.failure).get_or_insert(error);
    }

    /// Reads the next request into `buf` while holding the source. Control messages are
    /// handled here, before the source is released, so no later request overtakes them.
    fn read(&self, buf: &mut Vec<u8>) -> Next {
        // Poisoned: a worker panicked while reading, and the stream may be cut mid-message.
        let Ok(mut source) = self.source.lock() else {
            self.end_early();
            return Next::Done;
        };
        loop {
            if self.ended() {
                return Next::Done;
            }
            let message = source.next(buf);
            // A local shutdown can interrupt the next frame mid-read. Neither the resulting
            // short read nor a late request should replace the outcome that woke this reader.
            if self.ended() {
                return Next::Done;
            }
            match message {
                Ok(true) => {}
                Ok(false) => {
                    self.end();
                    return Next::Done;
                }
                Err(error) => {
                    self.end();
                    lock(&self.read_error).get_or_insert(error);
                    return Next::Done;
                }
            }
            if let (Some(barriers), Ok(header)) = (self.barriers, InHeader::parse(buf))
                && header.opcode == HAFEN_BARRIER_ACK
            {
                barriers.ack(header.unique);
                continue;
            }
            if self.barriers.is_some()
                && let Some(version) = crate::abi::names_ready_version(buf)
            {
                // Only on a stream (the relay is its other end), in the version this code
                // speaks, and only if the profile asks for it. Without the grant the relay
                // forwards everything.
                let granted = self.server.grant_names(version);
                if let Some(negative) = granted
                    && let Err(error) = self.sink.send(&crate::abi::names_grant(negative))
                {
                    tracing::debug!(%error, "cannot grant the relay its names");
                }
                let granted = granted.is_some();
                tracing::info!(version, granted, "the relay offers to answer names");
                continue;
            }
            if self.barriers.is_some()
                && let Some(version) = backing_ready_version(buf)
            {
                let accepted = self.server.accept_backing(version);
                tracing::info!(version, accepted, "the relay offers verified backing reads");
                continue;
            }
            return Next::Request;
        }
    }

    /// One worker: read a request while holding the source, then answer it, until the
    /// session ends. A worker that panics ends the session and wakes the others (its guard),
    /// so no request waits for a reader that is gone.
    fn work(&self) {
        struct EndOnPanic<'g>(&'g dyn Fn());
        impl Drop for EndOnPanic<'_> {
            fn drop(&mut self) {
                if thread::panicking() {
                    (self.0)();
                }
            }
        }
        let end_early = || self.end_early();
        let _guard = EndOnPanic(&end_early);
        let mut buf = Vec::new();
        while let Next::Request = self.read(&mut buf) {
            let reply = self.server.handle(&buf);
            // Directories the request changed, whose attributes the relay gets with the reply.
            let changed = match &reply {
                Some(reply) if self.barriers.is_some() => {
                    self.server.changed_directories(&buf, reply)
                }
                _ => [0; 2],
            };
            // Keep a worker's buffer only up to `keep`: a larger one is freed, as before, so
            // the workers of an idle stream session do not each hold a 1 MiB buffer.
            if buf.capacity() > self.keep {
                buf = Vec::new();
            }
            let sent = reply.map(|reply| {
                if changed == [0; 2] {
                    self.sink.send(&reply)
                } else {
                    let mut notes = || self.server.attribute_notes(changed);
                    self.sink.send_after(&mut notes, &reply)
                }
            });
            if let Some(Err(error)) = sent {
                // The guest cannot get replies any more: end the session. A closed peer ends
                // it like the end of the stream; anything else is its error.
                if !peer_gone(&error) {
                    self.fail(error);
                }
                self.end_early();
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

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

    /// `GETATTR`s whose `next` records the reading thread, optionally failing or panicking
    /// after `left` messages.
    struct Recording {
        left: usize,
        unique: u64,
        end: End,
        readers: Arc<Mutex<HashMap<u64, thread::ThreadId>>>,
    }

    #[derive(Clone, Copy)]
    enum End {
        Eof,
        Error,
        Panic,
    }

    impl Source for Recording {
        fn next(&mut self, buf: &mut Vec<u8>) -> io::Result<bool> {
            if self.left == 0 {
                return match self.end {
                    End::Eof => Ok(false),
                    End::Error => Err(io::Error::from(io::ErrorKind::InvalidData)),
                    End::Panic => panic!("the source fails"),
                };
            }
            let mut requests = Requests {
                left: 1,
                unique: self.unique,
            };
            requests.next(buf)?;
            self.left -= 1;
            self.unique += 1;
            lock(&self.readers).insert(self.unique, thread::current().id());
            Ok(true)
        }
    }

    /// Records which thread sent the reply of each request.
    #[derive(Default)]
    struct Senders(Mutex<HashMap<u64, thread::ThreadId>>);

    impl Sink for Senders {
        fn send(&self, message: &[u8]) -> io::Result<()> {
            let unique = u64::from_ne_bytes(message[8..16].try_into().expect("header"));
            lock(&self.0).insert(unique, thread::current().id());
            // Long enough that the other workers read while this one answers.
            thread::sleep(Duration::from_micros(200));
            Ok(())
        }
    }

    fn serve_recording(
        count: usize,
        end: End,
    ) -> (
        io::Result<()>,
        HashMap<u64, thread::ThreadId>,
        HashMap<u64, thread::ThreadId>,
    ) {
        let server = Arc::new(
            Server::new(&std::env::temp_dir(), crate::server::Config::default()).expect("server"),
        );
        let readers = Arc::new(Mutex::new(HashMap::new()));
        let senders = Arc::new(Senders::default());
        let source = Recording {
            left: count,
            unique: 0,
            end,
            readers: Arc::clone(&readers),
        };
        let sink: Arc<dyn Sink> = senders.clone();
        let result = serve(&server, source, sink, 4);
        let readers = lock(&readers).clone();
        let senders = lock(&senders.0).clone();
        (result, readers, senders)
    }

    /// Every request is answered, by the very thread that read it (no hand-off), and the
    /// workers answer in parallel: more than one thread answers.
    #[test]
    fn the_worker_that_reads_a_request_answers_it() {
        let (result, readers, senders) = serve_recording(200, End::Eof);
        result.expect("session");
        assert_eq!(readers.len(), 200);
        assert_eq!(
            senders, readers,
            "each reply from the thread that read the request"
        );
        let threads: std::collections::HashSet<_> = senders.values().collect();
        assert!(threads.len() > 1, "answered by {} thread(s)", threads.len());
    }

    /// A failing source ends every worker and the session with its error, after the requests
    /// read before it were answered.
    #[test]
    fn a_failing_source_ends_the_session_with_its_error() {
        let (result, readers, senders) = serve_recording(50, End::Error);
        assert_eq!(
            result.expect_err("source error").kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(senders, readers);
        assert_eq!(senders.len(), 50);
    }

    /// A worker that panics ends the session instead of leaving the others waiting for a
    /// source nobody reads.
    #[test]
    fn a_panicking_worker_ends_the_session() {
        let (done, result) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let _ = done.send(serve_recording(10, End::Panic).0);
        });
        let result = result
            .recv_timeout(Duration::from_secs(10))
            .expect("the session ended");
        assert!(result.is_err(), "{result:?}");
    }

    /// A `GETATTR` of the root with `unique` (from 1).
    fn getattr(unique: u64) -> Vec<u8> {
        let mut requests = Requests {
            left: 1,
            unique: unique - 1,
        };
        let mut buf = Vec::new();
        assert!(requests.next(&mut buf).expect("request"));
        buf
    }

    fn temp_server(config: crate::server::Config) -> Arc<Server> {
        Arc::new(Server::new(&std::env::temp_dir(), config).expect("server"))
    }

    /// Runs `session` on its own thread and returns its result. If it has not ended after
    /// 10 s (a worker hangs), runs `cleanup` to release it and fails the test.
    fn within<T: Send + 'static>(
        session: impl FnOnce() -> T + Send + 'static,
        cleanup: impl FnOnce(),
    ) -> T {
        let (done, result) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let _ = done.send(session());
        });
        if let Ok(result) = result.recv_timeout(Duration::from_secs(10)) {
            return result;
        }
        cleanup();
        panic!("the session hung with a worker blocked in the source");
    }

    /// Replies of a session over a socket: the uniques it was asked to send, then (for
    /// `fail_unique`) an error or a panic, after a pause in which the other worker blocks
    /// reading.
    struct Breaking {
        fail_unique: u64,
        panic: bool,
        sent: Mutex<Vec<u64>>,
    }

    impl Sink for Breaking {
        fn send(&self, message: &[u8]) -> io::Result<()> {
            let unique = u64::from_ne_bytes(message[8..16].try_into().expect("header"));
            lock(&self.sent).push(unique);
            if unique == self.fail_unique {
                thread::sleep(Duration::from_millis(50));
                assert!(!self.panic, "the sink panics");
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            Ok(())
        }
    }

    /// The peer keeps its socket open and sends one request; a second worker can block reading
    /// the next one. Close our write half to force `EPIPE` on both macOS and Linux. Shutting
    /// down the peer's read half alone still lets writes succeed on macOS.
    /// `serve_socket` wakes the blocked worker and ends cleanly instead of hanging.
    #[test]
    fn a_failed_reply_wakes_the_worker_blocked_on_the_socket() {
        use std::os::unix::net::UnixStream;
        let (ours, peer) = UnixStream::pair().expect("pair");
        (&peer).write_all(&getattr(1)).expect("request");
        ours.shutdown(std::net::Shutdown::Write).expect("shutdown");
        let server = temp_server(crate::server::Config::default());
        let release = peer.try_clone().expect("clone");
        let result = within(
            move || serve_socket(&server, ours, 2),
            move || {
                let _ = release.shutdown(std::net::Shutdown::Both);
            },
        );
        result.expect("a closed peer ends the session without an error");
        drop(peer);
    }

    /// The server keeps its notifier after a session. The peer must still get the full reply
    /// followed by EOF, without having to drop the server to close the notifier's socket.
    #[test]
    fn socket_end_follows_the_last_reply_while_the_server_is_alive() {
        use std::os::unix::net::UnixStream;
        let (ours, peer) = UnixStream::pair().expect("pair");
        peer.set_read_timeout(Some(Duration::from_secs(2)))
            .expect("timeout");
        (&peer).write_all(&getattr(42)).expect("request");
        peer.shutdown(std::net::Shutdown::Write).expect("shutdown");
        let server = temp_server(crate::server::Config::default());
        serve_socket(&server, ours, 2).expect("ended cleanly");
        let mut replies = StreamSource::replies(peer);
        let mut buf = Vec::new();
        assert!(replies.next(&mut buf).expect("complete reply"));
        assert_eq!(&buf[8..16], &42_u64.to_ne_bytes());
        assert!(!replies.next(&mut buf).expect("EOF after reply"));
        drop(server);
    }

    /// An error or panic while answering must wake a blocked reader. If part of the next
    /// frame was already read, the resulting short read must not hide the original error.
    #[test]
    fn a_reply_error_or_panic_wakes_the_worker_blocked_on_the_socket() {
        use std::os::unix::net::UnixStream;
        for (panic, tail) in [(false, 0), (true, 0), (false, 2), (true, 14)] {
            let (ours, peer) = UnixStream::pair().expect("pair");
            (&peer).write_all(&getattr(1)).expect("request");
            (&peer)
                .write_all(&getattr(2)[..tail])
                .expect("partial request");
            let server = temp_server(crate::server::Config::default());
            let sink = Arc::new(Breaking {
                fail_unique: 1,
                panic,
                sent: Mutex::new(Vec::new()),
            });
            let release = peer.try_clone().expect("clone");
            let result = within(
                {
                    let sink: Arc<dyn Sink> = sink.clone();
                    move || {
                        let waker = ours.try_clone().expect("clone");
                        serve_waking(&server, StreamSource::requests(ours), sink, 2, move || {
                            let _ = waker.shutdown(std::net::Shutdown::Read);
                        })
                    }
                },
                move || {
                    let _ = release.shutdown(std::net::Shutdown::Both);
                },
            );
            let error = result.expect_err("the session's error");
            if panic {
                assert_eq!(error.kind(), io::ErrorKind::Other, "{error}");
            } else {
                assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            }
            assert_eq!(*lock(&sink.sent), [1]);
            drop(peer);
        }
    }

    /// A request a blocked worker reads after another worker's reply failed is not answered:
    /// here the wake-up itself delivers one more request.
    #[test]
    fn nothing_is_answered_after_a_failed_reply() {
        struct Channel(std::sync::mpsc::Receiver<Vec<u8>>);
        impl Source for Channel {
            fn next(&mut self, buf: &mut Vec<u8>) -> io::Result<bool> {
                Ok(self.0.recv().map(|message| *buf = message).is_ok())
            }
        }
        let (feed, requests) = std::sync::mpsc::channel();
        feed.send(getattr(1)).expect("feed");
        let sink = Arc::new(Breaking {
            fail_unique: 1,
            panic: false,
            sent: Mutex::new(Vec::new()),
        });
        let server = temp_server(crate::server::Config::default());
        let late = Mutex::new(Some(feed));
        let result = within(
            {
                let sink: Arc<dyn Sink> = sink.clone();
                move || {
                    serve_waking(&server, Channel(requests), sink, 2, move || {
                        // Delivers request 2, then ends the source.
                        if let Some(feed) = lock(&late).take() {
                            let _ = feed.send(getattr(2));
                        }
                    })
                }
            },
            || {},
        );
        assert_eq!(
            result.expect_err("reply error").kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(*lock(&sink.sent), [1], "request 2 was answered");
    }

    /// A worker that panics inside the source poisons it; no worker reads from it again,
    /// because the stream may be cut in the middle of a message. Checked on a poisoned
    /// source before the panicking worker's guard has ended the session.
    #[test]
    fn a_poisoned_source_is_not_read_again() {
        struct Counting(Arc<std::sync::atomic::AtomicUsize>);
        impl Source for Counting {
            fn next(&mut self, buf: &mut Vec<u8>) -> io::Result<bool> {
                self.0.fetch_add(1, Ordering::SeqCst);
                *buf = getattr(1);
                Ok(true)
            }
        }
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let server = temp_server(crate::server::Config::default());
        let woken = std::sync::atomic::AtomicBool::new(false);
        let wake = || woken.store(true, Ordering::SeqCst);
        let session = Session {
            server: &server,
            source: Mutex::new(Counting(Arc::clone(&calls))),
            sink: Arc::new(Senders::default()),
            barriers: None,
            keep: RETAIN_BUFFER,
            ended: AtomicBool::new(false),
            woken: std::sync::Once::new(),
            wake: &wake,
            read_error: Mutex::new(None),
            failure: Mutex::new(None),
        };
        thread::scope(|scope| {
            let poisoner = scope.spawn(|| {
                let _source = session.source.lock();
                panic!("a worker panics while reading");
            });
            assert!(poisoner.join().is_err());
        });
        assert!(session.source.is_poisoned());
        assert!(!session.ended(), "nothing ended the session yet");
        let mut buf = Vec::new();
        assert!(matches!(session.read(&mut buf), Next::Done));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "read from a poisoned source"
        );
        assert!(session.ended() && woken.load(Ordering::SeqCst));
    }

    /// The relay's backing offer takes effect before the next message is read, so no later
    /// request overtakes it.
    #[test]
    fn control_messages_are_handled_before_the_next_read() {
        struct Offer {
            server: Arc<Server>,
            calls: usize,
            active_at_second_read: Arc<Mutex<Option<bool>>>,
        }
        impl Source for Offer {
            fn next(&mut self, buf: &mut Vec<u8>) -> io::Result<bool> {
                self.calls += 1;
                if self.calls == 1 {
                    *buf = crate::abi::backing_ready(crate::abi::BACKING_VERSION);
                    // The worker handling the offer must not release the source first.
                    thread::sleep(Duration::from_millis(1));
                    return Ok(true);
                }
                lock(&self.active_at_second_read).get_or_insert(self.server.backing_active());
                Ok(false)
            }
        }
        for _ in 0..20 {
            let server = temp_server(crate::server::Config {
                backing: true,
                ..crate::server::Config::default()
            });
            let seen = Arc::new(Mutex::new(None));
            let source = Offer {
                server: Arc::clone(&server),
                calls: 0,
                active_at_second_read: Arc::clone(&seen),
            };
            let sink: Arc<dyn Sink> = Arc::new(Senders::default());
            serve(&server, source, sink, 4).expect("session");
            assert_eq!(*lock(&seen), Some(true), "a read overtook the offer");
        }
    }

    /// A barrier acknowledgement that a worker reads releases [`Notifier::barrier`] at once
    /// and is not answered as a request.
    #[test]
    fn workers_deliver_barrier_acknowledgements() {
        struct Acks(std::sync::mpsc::Receiver<Vec<u8>>);
        impl Source for Acks {
            fn next(&mut self, buf: &mut Vec<u8>) -> io::Result<bool> {
                Ok(self.0.recv().map(|message| *buf = message).is_ok())
            }
        }
        /// Feeds the acknowledgement of every barrier back to the source; notes replies.
        struct Echo {
            feed: Mutex<Option<std::sync::mpsc::Sender<Vec<u8>>>>,
            replied: AtomicBool,
        }
        impl Sink for Echo {
            fn send(&self, message: &[u8]) -> io::Result<()> {
                if let Some(id) = crate::abi::barrier_id(message) {
                    if let Some(feed) = &*lock(&self.feed) {
                        let _ = feed.send(crate::abi::barrier_ack(id));
                    }
                } else if message[8..16] != [0; 8] {
                    self.replied.store(true, Ordering::SeqCst);
                }
                Ok(())
            }
        }
        let server = Arc::new(
            Server::new(&std::env::temp_dir(), crate::server::Config::default()).expect("server"),
        );
        let (feed, acks) = std::sync::mpsc::channel();
        let echo = Arc::new(Echo {
            feed: Mutex::new(Some(feed)),
            replied: AtomicBool::new(false),
        });
        let session = {
            let server = Arc::clone(&server);
            let sink: Arc<dyn Sink> = echo.clone();
            thread::spawn(move || serve(&server, Acks(acks), sink, 2))
        };
        // `serve` installs the notifier; until then nothing is sent.
        let started = std::time::Instant::now();
        while server.invalidate(&[""]) == 0 {
            assert!(started.elapsed() < Duration::from_secs(10), "no notifier");
            thread::sleep(Duration::from_millis(5));
        }
        for _ in 0..3 {
            let started = std::time::Instant::now();
            assert!(server.invalidate(&[""]) > 0);
            assert!(
                started.elapsed() < BARRIER_TIMEOUT / 2,
                "barrier waited {:?}",
                started.elapsed()
            );
        }
        assert!(!echo.replied.load(Ordering::SeqCst), "an ack was answered");
        lock(&echo.feed).take();
        session.join().expect("session").expect("ended cleanly");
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

    /// A message cut off by the end of the stream is an error, not a shorter message; a
    /// shorter message after a longer one leaves nothing of the longer one behind.
    #[test]
    fn stream_reads_exact_messages() {
        let mut bytes = reply(1, 0, &[7; 300]);
        bytes.extend_from_slice(&reply(2, 0, &[9; 3]));
        let cut = reply(3, 0, &[5; 100]);
        bytes.extend_from_slice(&cut[..cut.len() - 1]);
        let mut source = StreamSource::replies(&bytes[..]);
        let mut buf = Vec::new();
        assert!(source.next(&mut buf).expect("first"));
        assert_eq!(buf, reply(1, 0, &[7; 300]));
        assert!(source.next(&mut buf).expect("second"));
        assert_eq!(buf, reply(2, 0, &[9; 3]));
        assert_eq!(
            source.next(&mut buf).expect_err("cut off").kind(),
            io::ErrorKind::UnexpectedEof
        );
        // The end of the stream inside the length prefix is a cut-off message, not the end.
        for cut in 1..4 {
            let bytes = reply(4, 0, &[1; 8]);
            let mut source = StreamSource::replies(&bytes[..cut]);
            assert_eq!(
                source.next(&mut buf).expect_err("cut-off prefix").kind(),
                io::ErrorKind::UnexpectedEof,
                "{cut} byte(s)"
            );
        }
        assert!(
            !StreamSource::replies(&[][..])
                .next(&mut buf)
                .expect("clean end")
        );
    }

    /// A message device yields each message whole, straight into the caller's buffer, and
    /// ends when the peer is gone.
    #[cfg(target_os = "linux")]
    #[test]
    fn message_fd_reads_whole_messages() {
        use rustix::net::{AddressFamily, SocketFlags, SocketType, socketpair};
        let (ours, theirs) = socketpair(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None,
        )
        .expect("socketpair");
        let mut source = MessageFd::new(File::from(ours));
        let big = vec![3; 200_000];
        for message in [&big[..], b"small"] {
            rustix::io::write(&theirs, message).expect("write");
        }
        drop(theirs);
        let mut buf = Vec::new();
        assert!(source.next(&mut buf).expect("big"));
        assert_eq!(buf, big);
        assert!(source.next(&mut buf).expect("small"));
        assert_eq!(buf, b"small");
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

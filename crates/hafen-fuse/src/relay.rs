//! The guest half of the transport: copies FUSE messages between `/dev/fuse` and a byte stream
//! to the host (vsock in `hafen-init`).
//!
//! Three threads, each blocking in a `read` or `write` (no polling, no CPU while idle):
//!
//! - **requests**: `/dev/fuse` → stream, one whole request per `read`. It waits in `poll` on
//!   `/dev/fuse` and on the end of the replies thread, so a host gone before answering ends
//!   the relay even while no request can come;
//! - **replies**: stream → `/dev/fuse`, one whole reply per `write`;
//! - **notifications**: stream messages with `unique == 0` (cache invalidations) go to their
//!   own thread. The kernel may block a notification until a pending request in the same
//!   directory is answered; written by the replies thread, that reply could never arrive.
//!   After the notifications before a barrier ([`crate::abi::HAFEN_BARRIER`]) are written, this
//!   thread confirms the barrier to the host.
//!
//! With a [`Backing`](crate::backing::Backing) (Linux), the relay offers verified backing reads
//! once ([`crate::abi::HAFEN_BACKING_READY`]) and serves the host's
//! [`ReadHint`](crate::abi::ReadHint)s on [`WORKERS`](crate::backing::WORKERS) more threads; a
//! hint it cannot serve goes back to the host as [`crate::abi::HAFEN_READ_DIRECT`].
//! After `INIT`, the relay offers to answer some `LOOKUP`s itself
//! ([`crate::abi::HAFEN_NAMES_READY`]);
//! once the host granted that, the requests thread writes those answers and every message in
//! either direction passes [`Names`](crate::names::Names) first.
//!
//! For a file larger than the guest's memory, it drops the pages a sequential reader left
//! behind beyond a kept prefix ([`Retention`](crate::backing::Retention)) on one more thread,
//! started with the first such drop: the invalidation may wait for pages still being read, so
//! no thread that forwards requests or replies writes it. When the relay ends, it stops that
//! thread (queued drops are discarded) before it closes its descriptor of `/dev/fuse`.
//!
//! When the host closes the stream, the relay closes its descriptors of `/dev/fuse`; the last
//! close aborts the FUSE connection, so processes in the guest get `ENOTCONN` instead of hanging.
//! When the file system is unmounted, reading `/dev/fuse` ends and the relay shuts the stream
//! down.

use std::fs::File;
use std::io::{self, Write as _};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::mpsc;
use std::thread;

use std::sync::{Arc, Mutex, PoisonError};

use std::time::Instant;

use crate::abi::{
    BACKING_VERSION, HAFEN_READ_HINT, IN_HEADER_LEN, InHeader, NAMES_VERSION, ReadHint, attr_noted,
    backing_ready, barrier_ack, barrier_id, names_granted, names_ready, opcode, read_direct,
};
use crate::names::Names;
use crate::session::{MessageFd, Sink as _, Source as _, StreamSource};

/// Stack of a relay thread: buffers are on the heap.
const STACK_SIZE: usize = 128 * 1024;

/// Relays between `dev` (`/dev/fuse` of one mount) and `stream` to the host until either side
/// ends. Blocks; returns when all three threads are done. (A vsock socket is wrapped as a
/// [`UnixStream`]: only `read`, `write` and `shutdown` are used.)
///
/// # Errors
///
/// The stream cannot be cloned or a thread could not be started.
pub fn relay(dev: File, stream: UnixStream) -> io::Result<()> {
    relay_with(dev, stream, None).map(drop)
}

/// [`relay`], returning what the relay answered itself ([`crate::names`]), for benchmarks.
///
/// # Errors
///
/// As [`relay`].
pub fn relay_counted(dev: File, stream: UnixStream) -> io::Result<crate::names::Counts> {
    relay_with(dev, stream, None)
}

/// [`relay`] with verified backing reads from `backing`.
///
/// # Errors
///
/// As [`relay`].
#[cfg(target_os = "linux")]
pub fn relay_backed(
    dev: File,
    stream: UnixStream,
    backing: crate::backing::Backing,
) -> io::Result<()> {
    relay_with(dev, stream, Some(backing)).map(drop)
}

#[cfg(target_os = "linux")]
type BackingOption = Option<crate::backing::Backing>;
#[cfg(not(target_os = "linux"))]
type BackingOption = Option<std::convert::Infallible>;

#[allow(
    clippy::too_many_lines,
    reason = "the relay's threads and their wiring in one place"
)]
fn relay_with(
    dev: File,
    stream: UnixStream,
    backing: BackingOption,
) -> io::Result<crate::names::Counts> {
    let from_host = stream.try_clone()?;
    // Closed when the replies thread ends (the host closed the stream): wakes the requests
    // thread, which may wait in `/dev/fuse` for a request that only the host could unblock.
    let (host_gone, host_gone_tx) = UnixStream::pair()?;
    // Requests and barrier acknowledgements share the way to the host, one message at a time.
    let to_host = Arc::new(Mutex::new(stream));
    let ack_to_host = Arc::clone(&to_host);
    let send = |to_host: &Mutex<UnixStream>, message: &[u8]| {
        let mut stream = to_host.lock().unwrap_or_else(PoisonError::into_inner);
        stream.write_all(message).and_then(|()| stream.flush())
    };
    let mut requests = MessageFd::new(dev);
    let replies = requests.sink();
    let notifications = requests.sink();
    // Answers of the relay itself, written by the requests thread.
    let answers = requests.sink();
    let names = Arc::new(Names::default());
    let names_from_host = Arc::clone(&names);
    let (notify_tx, notify_rx) = mpsc::channel::<Vec<u8>>();
    #[cfg(target_os = "linux")]
    let hints = backing.map(|backing| {
        Arc::new(hints::Hints::new(
            requests.sink(),
            requests.sink(),
            Arc::clone(&to_host),
            backing,
        ))
    });
    #[cfg(not(target_os = "linux"))]
    let hints: Option<Arc<hints::Hints>> = backing.map(|backing| match backing {});
    let hints_from_host = hints.clone();
    let fallback_to_host = Arc::clone(&to_host);

    let notifier = thread::Builder::new()
        .name("fuse-notify".into())
        .stack_size(STACK_SIZE)
        .spawn(move || {
            for message in notify_rx {
                if let Some(id) = barrier_id(&message) {
                    // Everything before it is written to the kernel: confirm.
                    if let Err(error) = send(&ack_to_host, &barrier_ack(id)) {
                        tracing::debug!(%error, "cannot confirm a barrier");
                    }
                    continue;
                }
                if let Err(error) = notifications.send(&message) {
                    tracing::debug!(%error, "cannot deliver a FUSE notification");
                }
            }
        })?;
    let from_host = thread::Builder::new()
        .name("fuse-replies".into())
        .stack_size(STACK_SIZE)
        .spawn(move || {
            let _host_gone = host_gone_tx;
            let mut source = StreamSource::replies(from_host);
            let mut buf = Vec::new();
            loop {
                match source.next(&mut buf) {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(error) => {
                        tracing::warn!(%error, "FUSE stream from the host failed");
                        break;
                    }
                }
                // A message too short to name a request is a reply the kernel rejects, not a
                // notification.
                let unique = if buf.len() < 16 { 1 } else { unique_of(&buf) };
                if unique == 0 {
                    if let Some(negative) = names_granted(&buf) {
                        tracing::debug!(?negative, "the host lets the relay answer names");
                        names_from_host.grant(negative);
                        continue;
                    }
                    if let Some((node, valid, attr)) = attr_noted(&buf) {
                        names_from_host.attributes(node, valid, attr, Instant::now());
                        continue;
                    }
                    // Misses the relay answered that this notification makes doubtful are
                    // invalidated first, in front of the host's barrier.
                    let extra = if names_from_host.enabled() {
                        names_from_host.notification(&buf, Instant::now())
                    } else {
                        Vec::new()
                    };
                    let mut queued = extra.into_iter().chain([std::mem::take(&mut buf)]);
                    if queued.any(|message| notify_tx.send(message).is_err()) {
                        break;
                    }
                } else if is_hint(&buf) {
                    // Only after our offer; without a backing, ask for the data.
                    let hint = std::mem::take(&mut buf);
                    let unserved = match &hints_from_host {
                        Some(hints) => hints.submit(hint).err(),
                        None => Some(hint),
                    };
                    if let Some(hint) = unserved
                        && let Err(error) = send(&fallback_to_host, &direct_request(&hint))
                    {
                        tracing::debug!(%error, "cannot ask the host for a READ's data");
                        break;
                    }
                } else {
                    if let Some(hints) = &hints_from_host {
                        hints.answered(unique);
                    }
                    // Before the kernel sees the reply, so what it asks next finds it.
                    if names_from_host.enabled() {
                        names_from_host.reply(&buf, Instant::now());
                    }
                    if let Err(error) = replies.send(&buf) {
                        tracing::debug!(%error, "cannot deliver a FUSE reply");
                        break;
                    }
                }
            }
            // Dropping `replies` and `notify_tx` releases this thread's descriptors.
        })?;

    if hints.is_some()
        && let Err(error) = send(&to_host, &backing_ready(BACKING_VERSION))
    {
        tracing::warn!(%error, "cannot offer backing reads");
    }
    // Offered after the first request (`INIT`), which stays the first message of a session.
    let mut names_offered = false;
    let mut buf = Vec::new();
    loop {
        match wait_for_request(requests.fd(), &host_gone) {
            Ok(true) => {}
            Ok(false) => break,
            Err(error) => {
                tracing::warn!(%error, "cannot wait for /dev/fuse");
                break;
            }
        }
        match requests.next(&mut buf) {
            Ok(true) => {
                if names.enabled()
                    && let Some(answer) = names.request(&mut buf, Instant::now())
                {
                    if let Err(error) = answers.send(&answer) {
                        tracing::warn!(%error, "cannot answer a FUSE request");
                        break;
                    }
                    continue;
                }
                // An early read's slot exists before the request reaches the host.
                if let Some(hints) = &hints
                    && let Some((unique, node, fh, offset, size)) = read_request(&buf)
                {
                    hints.requested(unique, node, fh, offset, size);
                }
                if let Err(error) = send(&to_host, &buf) {
                    tracing::warn!(%error, "FUSE stream to the host failed");
                    break;
                }
                if !names_offered {
                    names_offered = true;
                    if let Err(error) = send(&to_host, &names_ready(NAMES_VERSION)) {
                        tracing::warn!(%error, "cannot offer to answer names");
                    }
                }
                // After forwarding: closing the backing file (and maybe freeing the buffers)
                // does not delay the host's answer.
                if let Some(hints) = &hints
                    && let Some(fh) = released_handle(&buf)
                {
                    hints.released(fh);
                }
            }
            Ok(false) => break,
            Err(error) => {
                tracing::warn!(%error, "cannot read /dev/fuse");
                break;
            }
        }
    }
    // Unmounted or the host is gone: end the stream in both directions (the host may keep its
    // end open for notifications; the replies thread must not wait for it), and close our
    // descriptor of /dev/fuse.
    let _ = to_host
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .shutdown(Shutdown::Both);
    // Pending drops are pointless now; the drop thread must not keep writing to /dev/fuse
    // after our descriptor is closed.
    if let Some(hints) = &hints {
        hints.stopping();
    }
    drop(requests);
    let _ = from_host.join();
    let _ = notifier.join();
    if let Some(hints) = hints {
        hints.finish();
    }
    let counts = names.counts();
    if names.enabled() {
        tracing::info!(
            directories = counts.directories,
            misses = counts.misses,
            invalidated = counts.invalidated,
            "names answered by the FUSE relay"
        );
    }
    Ok(counts)
}

/// Waits until `/dev/fuse` has a request (or an error, such as an unmount) to read: `true`;
/// or until the host is gone (`host_gone` readable: its other end closed): `false`. Blocks
/// without a timeout, so an idle relay never wakes.
fn wait_for_request(dev: std::os::fd::BorrowedFd<'_>, host_gone: &UnixStream) -> io::Result<bool> {
    use rustix::event::{PollFd, PollFlags, poll};
    loop {
        let mut fds = [
            PollFd::from_borrowed_fd(dev, PollFlags::IN),
            PollFd::new(host_gone, PollFlags::IN),
        ];
        match poll(&mut fds, None) {
            Ok(_) => {}
            Err(rustix::io::Errno::INTR) => continue,
            Err(error) => return Err(error.into()),
        }
        if !fds[1].revents().is_empty() {
            return Ok(false);
        }
        if !fds[0].revents().is_empty() {
            return Ok(true);
        }
    }
}

/// Whether a message from the host is a [`ReadHint`] (by its code; parsed by the worker).
fn is_hint(message: &[u8]) -> bool {
    message
        .get(4..8)
        .is_some_and(|code| code == HAFEN_READ_HINT.to_ne_bytes())
}

/// The [`HAFEN_READ_DIRECT`](crate::abi::HAFEN_READ_DIRECT) request for a hint the relay does
/// not serve. A hint too malformed to name its request gets a request for nothing, which the
/// host answers with an error the kernel never sees.
fn direct_request(hint: &[u8]) -> Vec<u8> {
    if let Some(hint) = ReadHint::parse(hint) {
        return read_direct(hint.unique, hint.fh, hint.offset, hint.requested);
    }
    let unique = hint
        .get(8..16)
        .map_or(0, |b| u64::from_ne_bytes(b.try_into().unwrap_or([0; 8])));
    read_direct(unique, 0, 0, 0)
}

/// The request id of a message from the host (bytes 8..16 of the reply header).
fn unique_of(message: &[u8]) -> u64 {
    message
        .get(8..16)
        .map_or(0, |b| u64::from_ne_bytes(b.try_into().unwrap_or([0; 8])))
}

/// Request id, node, handle, offset and size of a `READ` request.
fn read_request(request: &[u8]) -> Option<(u64, u64, u64, u64, u32)> {
    let header = InHeader::parse(request).ok()?;
    if header.opcode != opcode::READ {
        return None;
    }
    let body = request.get(IN_HEADER_LEN..IN_HEADER_LEN + 20)?;
    let fh = u64::from_ne_bytes(body[0..8].try_into().ok()?);
    let offset = u64::from_ne_bytes(body[8..16].try_into().ok()?);
    let size = u32::from_ne_bytes(body[16..20].try_into().ok()?);
    Some((header.unique, header.nodeid, fh, offset, size))
}

/// The handle of a `RELEASE` request.
fn released_handle(request: &[u8]) -> Option<u64> {
    let header = InHeader::parse(request).ok()?;
    if header.opcode != opcode::RELEASE {
        return None;
    }
    let fh = request.get(IN_HEADER_LEN..IN_HEADER_LEN + 8)?;
    Some(u64::from_ne_bytes(fh.try_into().ok()?))
}

/// The threads serving hints from a backing, started with the first hint.
///
/// Once a handle's file is known from a hint, a later large `READ` on it is read from the
/// backing *while* the host reads it ([`Backing::read_early`]): the request gets a slot by its
/// id before it goes to the host, a worker reads into the slot, and the hint, whenever it
/// arrives, is checked against the slot's bytes ([`Backing::finish_early`]) or waits in the
/// slot for them. No thread waits for another: the worker that completes the slot's read
/// finishes a waiting hint itself. A reply other than a hint frees the slot.
#[cfg(target_os = "linux")]
mod hints {
    use std::collections::HashMap;
    use std::io::{self, Write as _};
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{SyncSender, TrySendError, sync_channel};
    use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
    use std::thread::{self, JoinHandle};

    use crate::abi::ReadHint;
    use crate::backing::{Backing, DropRange, Early, WORKERS};
    use crate::session::{MessageSink, Sink};

    use super::{STACK_SIZE, direct_request};

    /// Work for the backing's threads.
    enum Job {
        /// A hint without an early read.
        Hint(Vec<u8>),
        /// Read early for the request with this id.
        Early {
            unique: u64,
            fh: u64,
            offset: u64,
            size: u32,
        },
        /// A hint and the early read of its request.
        Finish(Vec<u8>, Early),
    }

    /// An early read by request id.
    enum Slot {
        /// Queued for a worker, or being read; holds the hint if it came first.
        Pending {
            reading: bool,
            hint: Option<Vec<u8>>,
        },
        /// Read; waiting for the hint.
        Done(Early),
    }

    type Workers = (SyncSender<Job>, Vec<JoinHandle<()>>);

    /// Ranges waiting for the drop thread; more are skipped (a skipped drop only costs memory).
    const DROPS_QUEUED: usize = 16;

    pub(super) struct Hints {
        backing: Arc<Backing>,
        replies: MessageSink,
        to_host: Arc<Mutex<UnixStream>>,
        workers: Mutex<Option<Workers>>,
        slots: Arc<Mutex<HashMap<u64, Slot>>>,
        drops: Dropper<MessageSink>,
    }

    /// The thread that writes drops (`INVAL_INODE` with a range) to `/dev/fuse`, started with
    /// the first one. The kernel may hold such a write until pages still being read are
    /// filled, so no thread that forwards requests or replies writes it.
    ///
    /// It ends in order: [`Dropper::stop`] discards what is queued (the relay is ending; a
    /// skipped drop only costs memory), lets a write in progress finish and joins the thread.
    /// After a failed write (the connection is gone) the thread ends by itself. Once stopped
    /// or ended, no drop starts a new thread.
    pub(super) struct Dropper<S> {
        sink: S,
        stopped: Arc<AtomicBool>,
        state: Mutex<DropperState>,
    }

    #[derive(Default)]
    struct DropperState {
        /// Present while drops are taken.
        sender: Option<SyncSender<DropRange>>,
        thread: Option<JoinHandle<()>>,
    }

    impl<S: Sink + Clone + 'static> Dropper<S> {
        pub(super) fn new(sink: S) -> Self {
            Self {
                sink,
                stopped: Arc::default(),
                state: Mutex::default(),
            }
        }

        /// Queues `range`; `false` if it was skipped (queue full, stopping or ended, no
        /// thread).
        pub(super) fn submit(&self, range: DropRange) -> bool {
            let mut state = lock(&self.state);
            if self.stopped.load(Ordering::SeqCst) {
                return false;
            }
            if state.thread.is_none() {
                let (sender, receiver) = sync_channel::<DropRange>(DROPS_QUEUED);
                let sink = self.sink.clone();
                let stopped = Arc::clone(&self.stopped);
                let spawned = thread::Builder::new()
                    .name("fuse-drop".into())
                    .stack_size(STACK_SIZE)
                    .spawn(move || {
                        for range in receiver {
                            if stopped.load(Ordering::SeqCst) {
                                break;
                            }
                            if let Err(error) = sink.send(&range.notification()) {
                                tracing::debug!(%error, "cannot drop pages behind a reader");
                                stopped.store(true, Ordering::SeqCst);
                                break;
                            }
                        }
                    });
                match spawned {
                    Ok(thread) => {
                        state.sender = Some(sender);
                        state.thread = Some(thread);
                    }
                    Err(error) => {
                        tracing::debug!(%error, "cannot start the drop thread");
                        self.stopped.store(true, Ordering::SeqCst);
                        return false;
                    }
                }
            }
            state
                .sender
                .as_ref()
                .is_some_and(|sender| sender.try_send(range).is_ok())
        }

        /// Takes no more drops and discards the queued ones; a write in progress finishes.
        /// Does not wait.
        pub(super) fn stopping(&self) {
            self.stopped.store(true, Ordering::SeqCst);
            lock(&self.state).sender = None;
        }

        /// [`Self::stopping`], then waits for the thread.
        pub(super) fn stop(&self) {
            self.stopping();
            let thread = lock(&self.state).thread.take();
            if let Some(thread) = thread {
                let _ = thread.join();
            }
        }
    }

    fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
        mutex.lock().unwrap_or_else(PoisonError::into_inner)
    }

    impl Hints {
        pub(super) fn new(
            replies: MessageSink,
            drop_sink: MessageSink,
            to_host: Arc<Mutex<UnixStream>>,
            backing: Backing,
        ) -> Self {
            Self {
                backing: Arc::new(backing),
                replies,
                to_host,
                workers: Mutex::new(None),
                slots: Arc::new(Mutex::new(HashMap::new())),
                drops: Dropper::new(drop_sink),
            }
        }

        /// Hands `range` to the drop thread, or skips it.
        fn drop_behind(&self, range: DropRange) {
            let _ = self.drops.submit(range);
        }

        /// The relay is ending: no more drops (see [`Dropper::stopping`]).
        pub(super) fn stopping(&self) {
            self.drops.stopping();
        }

        fn sender(&self) -> Option<SyncSender<Job>> {
            let mut workers = lock(&self.workers);
            if workers.is_none() {
                match self.start() {
                    Ok(started) => *workers = Some(started),
                    Err(error) => {
                        tracing::warn!(%error, "cannot start the backing readers");
                        return None;
                    }
                }
            }
            workers.as_ref().map(|(sender, _)| sender.clone())
        }

        /// Queues a hint for the workers (started now if this is the first), or hands it to its
        /// early read. Returns the hint if no worker can take it.
        pub(super) fn submit(&self, hint: Vec<u8>) -> Result<(), Vec<u8>> {
            if let Some(parsed) = ReadHint::parse(&hint) {
                self.backing.sized(parsed.fh, parsed.identity.size);
            }
            let unique = super::unique_of(&hint);
            let job = {
                let mut slots = lock(&self.slots);
                match slots.remove(&unique) {
                    Some(Slot::Pending {
                        reading,
                        hint: None,
                    }) => {
                        slots.insert(
                            unique,
                            Slot::Pending {
                                reading,
                                hint: Some(hint),
                            },
                        );
                        return Ok(());
                    }
                    Some(Slot::Done(early)) => Job::Finish(hint, early),
                    // A second hint for one request is never sent; serve it alone.
                    Some(Slot::Pending { hint: Some(_), .. }) | None => Job::Hint(hint),
                }
            };
            let Some(sender) = self.sender() else {
                return Err(job_hint(job));
            };
            sender.send(job).map_err(|e| job_hint(e.0))
        }

        /// A `READ` of `node` on to the host: drop pages behind it if its file is too large
        /// to keep, and read it early if it is large, the handle's file is known and a worker is
        /// free. Called before the request is sent, so its hint finds the slot.
        pub(super) fn requested(&self, unique: u64, node: u64, fh: u64, offset: u64, size: u32) {
            if let Some(range) = self.backing.requested(fh, node, offset, size) {
                self.drop_behind(range);
            }
            if !self.backing.knows(fh, size) {
                return;
            }
            let Some(sender) = lock(&self.workers).as_ref().map(|(s, _)| s.clone()) else {
                return;
            };
            let mut slots = lock(&self.slots);
            if slots.len() >= WORKERS || slots.contains_key(&unique) {
                return;
            }
            slots.insert(
                unique,
                Slot::Pending {
                    reading: false,
                    hint: None,
                },
            );
            let job = Job::Early {
                unique,
                fh,
                offset,
                size,
            };
            match sender.try_send(job) {
                Ok(()) => {}
                Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
                    slots.remove(&unique);
                }
            }
        }

        /// The host answered request `unique` with something other than a hint: its early read
        /// is not needed.
        pub(super) fn answered(&self, unique: u64) {
            let mut slots = lock(&self.slots);
            if slots.is_empty() {
                return;
            }
            if let Some(Slot::Done(early)) = slots.remove(&unique) {
                drop(slots);
                self.backing.recycle(early.into_buffer());
            }
        }

        pub(super) fn released(&self, fh: u64) {
            if let Some(range) = self.backing.released(fh) {
                self.drop_behind(range);
            }
        }

        /// Ends the workers after the hints queued so far.
        pub(super) fn finish(&self) {
            let workers = lock(&self.workers).take();
            if let Some((sender, threads)) = workers {
                drop(sender);
                for thread in threads {
                    let _ = thread.join();
                }
            }
            lock(&self.slots).clear();
            self.drops.stop();
            let counts = self.backing.counts();
            tracing::info!(
                served = counts.served,
                early = counts.early,
                no_file = counts.open,
                identity = counts.identity,
                unreadable = counts.read,
                digest = counts.digest,
                drops = counts.drops,
                dropped_bytes = counts.dropped,
                "backing reads of the FUSE relay"
            );
        }

        fn start(&self) -> io::Result<Workers> {
            let (sender, receiver) = sync_channel::<Job>(2 * WORKERS);
            let receiver = Arc::new(Mutex::new(receiver));
            let mut threads = Vec::with_capacity(WORKERS);
            for index in 0..WORKERS {
                let worker = Worker {
                    backing: Arc::clone(&self.backing),
                    replies: self.replies.clone(),
                    to_host: Arc::clone(&self.to_host),
                    slots: Arc::clone(&self.slots),
                };
                let receiver = Arc::clone(&receiver);
                threads.push(
                    thread::Builder::new()
                        .name(format!("fuse-backing-{index}"))
                        .stack_size(STACK_SIZE)
                        .spawn(move || {
                            loop {
                                let job = lock(&receiver).recv();
                                let Ok(job) = job else { return };
                                worker.run(job);
                            }
                        })?,
                );
            }
            Ok((sender, threads))
        }
    }

    /// The hint in a job that could not be queued.
    fn job_hint(job: Job) -> Vec<u8> {
        match job {
            Job::Hint(hint) | Job::Finish(hint, _) => hint,
            // Never returned by `submit`.
            Job::Early { .. } => Vec::new(),
        }
    }

    struct Worker {
        backing: Arc<Backing>,
        replies: MessageSink,
        to_host: Arc<Mutex<UnixStream>>,
        slots: Arc<Mutex<HashMap<u64, Slot>>>,
    }

    impl Worker {
        fn run(&self, job: Job) {
            match job {
                Job::Hint(hint) => self.hint(&hint),
                Job::Finish(hint, early) => self.finish(&hint, early),
                Job::Early {
                    unique,
                    fh,
                    offset,
                    size,
                } => self.early(unique, fh, offset, size),
            }
        }

        fn early(&self, unique: u64, fh: u64, offset: u64, size: u32) {
            match lock(&self.slots).get_mut(&unique) {
                Some(Slot::Pending { reading, .. }) => *reading = true,
                // Answered before a worker got to it.
                _ => return,
            }
            let read = self
                .backing
                .read_early(fh, offset, size, self.backing.buffer());
            let mut slots = lock(&self.slots);
            let hint = match slots.remove(&unique) {
                Some(Slot::Pending { hint, .. }) => hint,
                // Answered without a hint meanwhile.
                other => {
                    if let Some(other) = other {
                        slots.insert(unique, other);
                    }
                    drop(slots);
                    if let Ok(early) = read {
                        self.backing.recycle(early.into_buffer());
                    }
                    return;
                }
            };
            match (hint, read) {
                (Some(hint), Ok(early)) => {
                    drop(slots);
                    self.finish(&hint, early);
                }
                (Some(hint), Err(buf)) => {
                    drop(slots);
                    self.backing.recycle(buf);
                    self.hint(&hint);
                }
                (None, Ok(early)) => {
                    slots.insert(unique, Slot::Done(early));
                }
                // The hint, when it comes, is served without an early read.
                (None, Err(buf)) => {
                    drop(slots);
                    self.backing.recycle(buf);
                }
            }
        }

        fn hint(&self, message: &[u8]) {
            let mut buf = self.backing.buffer();
            let served =
                ReadHint::parse(message).and_then(|hint| self.backing.serve(&hint, &mut buf));
            let result = match served {
                Some(reply) => self.replies.send(reply),
                None => self.direct(message),
            };
            self.backing.recycle(buf);
            if let Err(error) = result {
                tracing::debug!(%error, "cannot answer a READ hint");
            }
        }

        fn finish(&self, message: &[u8], early: Early) {
            let Some(hint) = ReadHint::parse(message) else {
                self.backing.recycle(early.into_buffer());
                if let Err(error) = self.direct(message) {
                    tracing::debug!(%error, "cannot answer a READ hint");
                }
                return;
            };
            let (buf, range) = self.backing.finish_early(&hint, early);
            let result = match range {
                Some(range) => self.replies.send(&buf[range]),
                None => self.direct(message),
            };
            self.backing.recycle(buf);
            if let Err(error) = result {
                tracing::debug!(%error, "cannot answer a READ hint");
            }
        }

        /// Asks the host for the data of a hint's `READ`.
        fn direct(&self, message: &[u8]) -> io::Result<()> {
            let mut stream = lock(&self.to_host);
            stream
                .write_all(&direct_request(message))
                .and_then(|()| stream.flush())
        }
    }

    #[cfg(test)]
    mod tests {
        use std::sync::{Condvar, mpsc};
        use std::time::Duration;

        use super::*;

        /// A sink that records what it writes, holds its writes while closed (as the kernel
        /// holds a drop on a page still being read) and can fail.
        #[derive(Clone, Default)]
        struct Gate {
            written: Arc<Mutex<Vec<Vec<u8>>>>,
            open: Arc<(Mutex<bool>, Condvar)>,
            fail: Arc<AtomicBool>,
            entered: Arc<Mutex<Option<mpsc::Sender<()>>>>,
        }

        impl Gate {
            fn open(&self) {
                *lock(&self.open.0) = true;
                self.open.1.notify_all();
            }

            fn written(&self) -> usize {
                lock(&self.written).len()
            }
        }

        impl Sink for Gate {
            fn send(&self, message: &[u8]) -> io::Result<()> {
                if let Some(entered) = lock(&self.entered).as_ref() {
                    let _ = entered.send(());
                }
                let mut open = lock(&self.open.0);
                while !*open {
                    open = self
                        .open
                        .1
                        .wait(open)
                        .unwrap_or_else(PoisonError::into_inner);
                }
                drop(open);
                if self.fail.load(Ordering::SeqCst) {
                    return Err(io::Error::from_raw_os_error(19)); // ENODEV: aborted
                }
                lock(&self.written).push(message.to_vec());
                Ok(())
            }
        }

        fn range(offset: u64) -> DropRange {
            DropRange {
                node: 5,
                offset,
                len: 8 << 20,
            }
        }

        #[test]
        fn stopping_discards_queued_drops_and_ends_in_order() {
            let gate = Gate::default();
            let (entered, inside) = mpsc::channel();
            *lock(&gate.entered) = Some(entered);
            let dropper = Dropper::new(gate.clone());
            assert!(dropper.submit(range(0)));
            // The first write is held in the "kernel"; more queue up behind it.
            inside
                .recv_timeout(Duration::from_secs(10))
                .expect("writing");
            for i in 1..=3 {
                assert!(dropper.submit(range(i << 23)));
            }
            dropper.stopping();
            assert!(!dropper.submit(range(99 << 23)), "no drops once stopping");
            gate.open();
            dropper.stop();
            assert_eq!(
                gate.written(),
                1,
                "the write in progress finished, the queue did not"
            );
            assert_eq!(
                gate.written.lock().expect("written")[0],
                range(0).notification()
            );
            assert!(!dropper.submit(range(0)), "no new thread after the stop");
            assert!(lock(&dropper.state).thread.is_none());
        }

        #[test]
        fn a_failed_write_ends_the_thread() {
            let gate = Gate::default();
            gate.fail.store(true, Ordering::SeqCst);
            gate.open();
            let dropper = Dropper::new(gate.clone());
            assert!(dropper.submit(range(0)));
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !lock(&dropper.state)
                .thread
                .as_ref()
                .is_some_and(JoinHandle::is_finished)
            {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the thread did not end"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(
                !dropper.submit(range(1 << 23)),
                "nothing taken after the failure"
            );
            dropper.stop();
            assert_eq!(gate.written(), 0);
        }

        #[test]
        fn a_full_queue_skips_drops() {
            let gate = Gate::default();
            let (entered, inside) = mpsc::channel();
            *lock(&gate.entered) = Some(entered);
            let dropper = Dropper::new(gate.clone());
            assert!(dropper.submit(range(0)));
            inside
                .recv_timeout(Duration::from_secs(10))
                .expect("writing");
            let taken = (1..=DROPS_QUEUED as u64 + 4)
                .filter(|&i| dropper.submit(range(i << 23)))
                .count();
            assert_eq!(taken, DROPS_QUEUED, "the rest skipped");
            gate.open();
            dropper.stop();
            assert_eq!(gate.written(), 1, "stopped: the queue was discarded");
        }

        #[test]
        fn an_unused_dropper_starts_no_thread() {
            let dropper = Dropper::new(Gate::default());
            dropper.stop();
            assert!(lock(&dropper.state).thread.is_none());
        }
    }
}

/// No backings outside Linux (the relay runs in the guest).
#[cfg(not(target_os = "linux"))]
mod hints {
    pub(super) enum Hints {}

    impl Hints {
        pub(super) fn submit(&self, _hint: Vec<u8>) -> Result<(), Vec<u8>> {
            match *self {}
        }

        pub(super) fn released(&self, _fh: u64) {
            match *self {}
        }

        pub(super) fn requested(
            &self,
            _unique: u64,
            _node: u64,
            _fh: u64,
            _offset: u64,
            _size: u32,
        ) {
            match *self {}
        }

        pub(super) fn answered(&self, _unique: u64) {
            match *self {}
        }

        pub(super) fn stopping(&self) {
            match *self {}
        }

        pub(super) fn finish(&self) {
            match *self {}
        }
    }
}

//! [`Engine::Blocking`]: a moved connection copied with blocking system calls on threads of its
//! own, instead of on the shared pool.
//!
//! Per direction one thread reads the source into chunks and a second one writes them to the
//! destination, so the two copies overlap as on the pool. The difference is where a thread waits:
//! a blocking `write` that does not fit the send buffer waits for space inside the kernel and
//! goes on there, and a blocking `read` sleeps until data is there. The pool's threads instead
//! return to user space for every wakeup and go through the event queue (`epoll`/`kqueue`) again.
//! On macOS a socket is reported writable once 2 KiB of its send buffer are free
//! (`SO_SNDLOWAT`), so the pool's writer can wake for small amounts of space. Whether that
//! matters is measured on the Mac (`bench/network.md`).
//!
//! Semantics as on the pool: EOF becomes a write shutdown of the other socket while the other
//! direction continues; the first error, a panic in a copy thread, or dropping the future (the
//! container stops) shuts both sockets down, which wakes every thread blocked on them. At most
//! [`Chunks::count`] buffers exist per direction (backpressure), allocated with the first byte.
//! The connection's [`Lease`] lives as long as the last of its threads: an aborted connection
//! counts against the bounds until its threads have exited.

use std::io::{self, Read as _, Write as _};
use std::net::{Shutdown, TcpStream};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};

use super::lease::Lease;
use super::{Chunk, Chunks, Handover};

/// How a connection moved off the inline copy ([`super::TcpCopy::Offload`]) is copied.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Engine {
    /// On the forwarder's shared pool of threads, waiting for socket events without blocking.
    #[default]
    Pool,
    /// On four threads of its own (a reader and a writer per direction) with blocking sockets.
    /// At most [`super::lease::MAX_BLOCKING`] connections at once; further bulk connections
    /// move to the pool.
    Blocking,
}

/// Stack of each copy thread: it only moves bytes between a socket and a buffer on the heap.
const STACK: usize = 128 * 1024;

/// Both sockets of a connection and its lease, shared by its threads and its task.
#[derive(Debug)]
struct Sockets {
    client: TcpStream,
    upstream: TcpStream,
    /// Given back with the last reference, i.e. after the last thread has ended.
    lease: Lease,
}

impl Sockets {
    /// Wakes every thread blocked on either socket; they see EOF or an error and end.
    fn close(&self) {
        let _ = self.client.shutdown(Shutdown::Both);
        let _ = self.upstream.shutdown(Shutdown::Both);
    }

    fn get(&self, side: Side) -> &TcpStream {
        match side {
            Side::Client => &self.client,
            Side::Upstream => &self.upstream,
        }
    }
}

/// Closes the sockets when the connection's future ends or is dropped (aborted).
struct CloseOnDrop(Arc<Sockets>);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// Which socket a thread reads or writes.
#[derive(Debug, Clone, Copy)]
enum Side {
    Client,
    Upstream,
}

/// Copies both directions of a connection on blocking threads, starting from where each stands,
/// until both have passed their EOF on, or until the first error. `chunks.down` sizes the
/// guest-to-client direction, `chunks.up` the other.
pub(super) async fn copy(
    client: TcpStream,
    upstream: TcpStream,
    to_guest: Handover,
    to_client: Handover,
    chunks: Chunks,
    lease: Lease,
) -> io::Result<()> {
    client.set_nonblocking(false)?;
    upstream.set_nonblocking(false)?;
    let sockets = Arc::new(Sockets {
        client,
        upstream,
        lease,
    });
    let _close = CloseOnDrop(Arc::clone(&sockets));
    let (done, mut finished) = tokio::sync::mpsc::unbounded_channel();
    let mut threads = 0;
    for (from, to, handover, size, name) in [
        (
            Side::Client,
            Side::Upstream,
            to_guest,
            chunks.up,
            "hafend-fwd-up",
        ),
        (
            Side::Upstream,
            Side::Client,
            to_client,
            chunks.down,
            "hafend-fwd-down",
        ),
    ] {
        let (full, filled) = sync_channel(chunks.count);
        let (empty, free) = sync_channel(chunks.count);
        let mut allocated = 0;
        if let Some(chunk) = handover.pending {
            // A new channel with room for `chunks.count` (at least 2) always takes it.
            full.try_send(Some(chunk))
                .map_err(|_| io::Error::other("the handed-over chunk was not queued"))?;
            allocated = 1;
        }
        let reader = Reader {
            full,
            free,
            allocated,
            eof: handover.eof,
            size,
            count: chunks.count,
        };
        let writer = Writer {
            filled,
            empty,
            shut: handover.shut,
        };
        spawn(name, &sockets, &done, move |sockets| {
            reader.run(sockets.get(from))
        })?;
        threads += 1;
        spawn(name, &sockets, &done, move |sockets| {
            writer.run(sockets.get(to))
        })?;
        threads += 1;
    }
    drop(done);
    for _ in 0..threads {
        match finished.recv().await {
            Some(Ok(())) => {}
            Some(Err(error)) => return Err(error),
            // Every thread reports, also when it panics ([`Finish`]); defensive only.
            None => return Err(io::Error::other("a forwarding thread ended")),
        }
    }
    Ok(())
}

/// Reports a copy thread's end, also when it unwinds from a panic: an error or a panic closes
/// both sockets, so the connection's other threads wake up and end instead of waiting for a
/// partner that is gone.
struct Finish {
    sockets: Arc<Sockets>,
    done: tokio::sync::mpsc::UnboundedSender<io::Result<()>>,
    /// `None` until the work returned: a panic.
    result: Option<io::Result<()>>,
}

impl Finish {
    fn set(&mut self, result: Option<io::Result<()>>) {
        self.result = result;
    }
}

impl Drop for Finish {
    fn drop(&mut self) {
        let result = self
            .result
            .take()
            .unwrap_or_else(|| Err(io::Error::other("a forwarding thread panicked")));
        if result.is_err() {
            self.sockets.close();
        }
        #[cfg(test)]
        exited::record();
        self.sockets.lease.moved().thread_ended();
        let _ = self.done.send(result);
        // `sockets` (and with the last one the lease) is released after this.
    }
}

/// Starts `work` on a thread of its own; its result goes to `done` ([`Finish`]).
fn spawn(
    name: &str,
    sockets: &Arc<Sockets>,
    done: &tokio::sync::mpsc::UnboundedSender<io::Result<()>>,
    work: impl FnOnce(&Sockets) -> io::Result<()> + Send + 'static,
) -> io::Result<()> {
    sockets.lease.moved().thread_started();
    // If the thread cannot start, the closure is dropped unrun and reports this error.
    let mut finish = Finish {
        sockets: Arc::clone(sockets),
        done: done.clone(),
        result: Some(Err(io::Error::other("cannot start a forwarding thread"))),
    };
    std::thread::Builder::new()
        .name(name.to_owned())
        .stack_size(STACK)
        .spawn(move || {
            finish.set(None);
            let result = work(&finish.sockets);
            finish.set(Some(result));
        })
        .map(drop)
}

/// One direction's reading thread: fills chunks from the source.
struct Reader {
    /// Filled chunks for the writer; `None` is the source's EOF.
    full: SyncSender<Option<Chunk>>,
    /// Chunks the writer is done with.
    free: Receiver<Box<[u8]>>,
    allocated: usize,
    /// The source reached EOF before the move.
    eof: bool,
    /// Size of this direction's chunks, and how many there may be.
    size: usize,
    count: usize,
}

/// The other thread of a direction ended without passing EOF on: it failed or panicked (and
/// closed the connection).
fn partner_gone() -> io::Error {
    io::Error::other("the other copy thread of this direction ended")
}

impl Reader {
    fn run(self, mut source: &TcpStream) -> io::Result<()> {
        let Self {
            full,
            free,
            mut allocated,
            eof,
            size,
            count,
        } = self;
        if eof {
            let _ = full.send(None);
            return Ok(());
        }
        // No buffer while the direction is idle: wait for its first byte (or EOF) without one.
        if allocated == 0 && source.peek(&mut [0; 1])? == 0 {
            let _ = full.send(None);
            return Ok(());
        }
        loop {
            let mut buffer = match free.try_recv() {
                Ok(buffer) => buffer,
                Err(_) if allocated < count => {
                    allocated += 1;
                    vec![0; size].into_boxed_slice()
                }
                // Every buffer is with the writer: wait (backpressure).
                Err(_) => free.recv().map_err(|_| partner_gone())?,
            };
            if buffer.len() != size {
                // The inline copy's buffer, handed over: freed before its replacement, so a
                // direction never holds more than `count` buffers.
                drop(buffer);
                buffer = vec![0; size].into_boxed_slice();
            }
            let read = source.read(&mut buffer)?;
            if read == 0 {
                full.send(None).map_err(|_| partner_gone())?;
                return Ok(());
            }
            full.send(Some((buffer, read)))
                .map_err(|_| partner_gone())?;
        }
    }
}

/// One direction's writing thread: writes the chunks to the destination, then passes EOF on.
struct Writer {
    filled: Receiver<Option<Chunk>>,
    empty: SyncSender<Box<[u8]>>,
    /// The destination's write half was shut down before the move.
    shut: bool,
}

impl Writer {
    fn run(self, mut destination: &TcpStream) -> io::Result<()> {
        loop {
            match self.filled.recv() {
                Ok(Some((buffer, len))) => {
                    destination.write_all(&buffer[..len])?;
                    // At most `count` buffers exist, so there is always room.
                    let _ = self.empty.try_send(buffer);
                }
                Ok(None) => break,
                Err(_) => return Err(partner_gone()),
            }
        }
        if !self.shut {
            destination.shutdown(Shutdown::Write)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::time::{Duration, Instant};

    use super::super::lease::Moved;
    use super::*;

    const PROMPT: Duration = Duration::from_secs(10);

    /// A connected pair on loopback: (the application's end, the forwarder's end).
    fn pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let near = TcpStream::connect(listener.local_addr().expect("addr")).expect("connect");
        let (far, _) = listener.accept().expect("accept");
        (near, far)
    }

    async fn until(what: &str, done: impl Fn() -> bool) {
        let start = Instant::now();
        while !done() {
            assert!(start.elapsed() < PROMPT, "timed out waiting for {what}");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    /// Aborting a connection (the container stops) wakes its blocked threads; its lease, the
    /// place counted against the bounds, is given back only after every thread has ended, so
    /// churn cannot run more threads than the bounds allow.
    #[tokio::test]
    async fn an_aborted_copy_keeps_its_lease_until_its_threads_end() {
        let (client_app, client) = pair();
        let (mut guest_app, upstream) = pair();
        let moved = Arc::new(Moved::default());
        let lease = Lease::take(&moved, Chunks::DEFAULT.bytes(), true).expect("lease");
        let task = tokio::spawn(copy(
            client,
            upstream,
            Handover::default(),
            Handover::default(),
            Chunks::DEFAULT,
            lease,
        ));
        // The guest sends more than the client reads: the download's writer blocks in `write`,
        // its reader waits for a buffer, the upload's reader in `peek`.
        guest_app
            .set_write_timeout(Some(PROMPT))
            .expect("write timeout");
        let source = std::thread::spawn(move || {
            let chunk = vec![7; 1024 * 1024];
            while guest_app.write_all(&chunk).is_ok() {}
        });
        until("four copy threads", || moved.threads() == 4).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(moved.blocking(), 1);

        task.abort();
        assert!(task.await.expect_err("aborted").is_cancelled());
        until("the lease to be given back", || moved.bytes() == 0).await;
        assert_eq!(moved.threads(), 0, "the lease outlived no thread");
        assert_eq!(moved.blocking(), 0);
        source
            .join()
            .expect("the source ends once the connection is closed");
        drop(client_app);
    }

    /// A copy thread that panics closes both sockets, so its partners blocked on them wake up
    /// and end, and the connection ends with an error instead of hanging half-open.
    #[tokio::test]
    async fn a_panicking_copy_thread_closes_the_connection() {
        let (mut client_app, client) = pair();
        let (_guest_app, upstream) = pair();
        let moved = Arc::new(Moved::default());
        let lease = Lease::take(&moved, 1024, true).expect("lease");
        let sockets = Arc::new(Sockets {
            client,
            upstream,
            lease,
        });
        let (done, mut finished) = tokio::sync::mpsc::unbounded_channel();
        // A sibling blocked reading the client, as the upload's reader would be.
        spawn("fwd-test-sibling", &sockets, &done, |sockets| {
            let read = (&sockets.client).read(&mut [0; 16])?;
            assert_eq!(read, 0, "woken by the shutdown, not by data");
            Ok(())
        })
        .expect("sibling");
        until("the sibling", || moved.threads() == 1).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        spawn("fwd-test-panic", &sockets, &done, |_| {
            panic!("a copy thread panics (test)")
        })
        .expect("panicking thread");
        drop(done);

        let mut results = Vec::new();
        for _ in 0..2 {
            let result = tokio::time::timeout(PROMPT, finished.recv())
                .await
                .expect("every thread reports in time")
                .expect("a result");
            results.push(result.map_err(|error| error.to_string()));
        }
        assert!(
            results.contains(&Err("a forwarding thread panicked".to_owned())),
            "{results:?}"
        );
        assert!(results.contains(&Ok(())), "{results:?}");
        // The client sees the connection end.
        client_app
            .set_read_timeout(Some(PROMPT))
            .expect("read timeout");
        assert_eq!(client_app.read(&mut [0; 16]).expect("EOF"), 0);
        assert_eq!(moved.threads(), 0);
        drop(sockets);
        assert_eq!((moved.bytes(), moved.blocking()), (0, 0));
    }
}

/// CPU time and wakeups of copy threads that have exited, for the benchmark: Linux drops them
/// from `/proc/self/task` with the thread.
#[cfg(test)]
pub(super) mod exited {
    use std::sync::atomic::{AtomicU64, Ordering};

    pub(crate) static TICKS: AtomicU64 = AtomicU64::new(0);
    pub(crate) static SWITCHES: AtomicU64 = AtomicU64::new(0);

    pub(super) fn record() {
        if !cfg!(target_os = "linux") {
            return;
        }
        if let Ok(stat) = std::fs::read_to_string("/proc/thread-self/stat")
            && let Some((_, rest)) = stat.rsplit_once(')')
        {
            let fields: Vec<&str> = rest.split_whitespace().collect();
            let ticks = [11, 12]
                .iter()
                .filter_map(|&i| fields.get(i)?.parse::<u64>().ok())
                .sum();
            TICKS.fetch_add(ticks, Ordering::Relaxed);
        }
        if let Ok(status) = std::fs::read_to_string("/proc/thread-self/status") {
            let switches = status
                .lines()
                .filter_map(|line| {
                    line.strip_prefix("voluntary_ctxt_switches:")
                        .or_else(|| line.strip_prefix("nonvoluntary_ctxt_switches:"))
                })
                .filter_map(|value| value.trim().parse::<u64>().ok())
                .sum();
            SWITCHES.fetch_add(switches, Ordering::Relaxed);
        }
    }
}

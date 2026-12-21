//! What connections moved off the inline copy ([`super::TcpCopy::Offload`]) may hold at once.
//!
//! A moved connection takes a [`Lease`] before it moves: the most its chunks can use, and with
//! [`super::Engine::Blocking`] one of [`MAX_BLOCKING`] places (four threads each). The lease is
//! held by whatever holds the buffers (the blocking threads, or the pool's tasks) and given back
//! when the last of them is gone, not when the connection's task ends or is aborted: until then
//! the threads and buffers still exist. A connection that gets no lease stays on the inline copy
//! and asks again after the next backlog.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Bytes the chunks of all moved connections of a forwarder may use together: 64 connections
/// at the default chunks (4 MiB each), fewer with larger ones.
pub(super) const BUDGET: usize = 256 * 1024 * 1024;

/// Connections on blocking threads at once (4 threads each).
pub(super) const MAX_BLOCKING: usize = 64;

/// What the moved connections of a forwarder hold right now.
#[derive(Debug, Default)]
pub(super) struct Moved {
    /// Reserved chunk bytes, at most [`BUDGET`].
    bytes: AtomicUsize,
    /// Connections with blocking threads, at most [`MAX_BLOCKING`].
    blocking: AtomicUsize,
    /// Blocking copy threads that are running.
    threads: AtomicUsize,
}

impl Moved {
    #[cfg(test)]
    pub(super) fn bytes(&self) -> usize {
        self.bytes.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(super) fn blocking(&self) -> usize {
        self.blocking.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(super) fn threads(&self) -> usize {
        self.threads.load(Ordering::Acquire)
    }

    pub(super) fn thread_started(&self) {
        self.threads.fetch_add(1, Ordering::AcqRel);
    }

    pub(super) fn thread_ended(&self) {
        self.threads.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Takes `amount` from `counter` if it stays within `limit`.
fn reserve(counter: &AtomicUsize, amount: usize, limit: usize) -> bool {
    counter
        .try_update(Ordering::AcqRel, Ordering::Acquire, |held| {
            held.checked_add(amount).filter(|&total| total <= limit)
        })
        .is_ok()
}

/// A moved connection's share of [`Moved`], given back when dropped.
#[derive(Debug)]
pub(super) struct Lease {
    moved: Arc<Moved>,
    bytes: usize,
    blocking: bool,
}

impl Lease {
    /// `bytes` of chunks, and with `blocking` a place for blocking threads; `None` if either
    /// would exceed its bound.
    pub(super) fn take(moved: &Arc<Moved>, bytes: usize, blocking: bool) -> Option<Self> {
        if !reserve(&moved.bytes, bytes, BUDGET) {
            return None;
        }
        if blocking && !reserve(&moved.blocking, 1, MAX_BLOCKING) {
            moved.bytes.fetch_sub(bytes, Ordering::AcqRel);
            return None;
        }
        Some(Self {
            moved: Arc::clone(moved),
            bytes,
            blocking,
        })
    }

    pub(super) fn moved(&self) -> &Moved {
        &self.moved
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if self.blocking {
            self.moved.blocking.fetch_sub(1, Ordering::AcqRel);
        }
        self.moved.bytes.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

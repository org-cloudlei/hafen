//! Who wants samples of which container (Moby's `stats.Collector`): one topic per container with
//! a subscriber, and whether the sampling task runs. The task itself is
//! [`Containers::collect`](super::Containers): it asks for the [`round`](Collector::round)'s
//! containers, publishes, sleeps, and stops when a round finds no topic left.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::sync::broadcast;

use super::Sample;

/// Samples a subscriber may fall behind by before it skips to the newest; a client that reads
/// slower than once a second only ever misses samples, nothing piles up.
const BACKLOG: usize = 2;

/// The subscribers of every container's samples.
#[derive(Debug, Default)]
pub(crate) struct Collector {
    state: Mutex<Topics>,
    /// The VM's memory, to clamp `memory_stats.limit` (Moby's `machineMemory`).
    machine_memory: AtomicU64,
    /// Whether the warning about a guest without `ReadStats` was logged.
    warned: AtomicBool,
}

#[derive(Debug, Default)]
struct Topics {
    by_id: HashMap<String, Topic>,
    /// The sampling task runs (or was asked to start).
    running: bool,
}

#[derive(Debug)]
struct Topic {
    sender: broadcast::Sender<Sample>,
    subscribers: usize,
}

impl Collector {
    fn topics(&self) -> MutexGuard<'_, Topics> {
        // Single inserts and removes: consistent after a panic, too.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Subscribes to container `id`'s samples. Returns `true` with it if the caller has to start
    /// the sampling task.
    pub(crate) fn subscribe(self: &Arc<Self>, id: &str) -> (Subscription, bool) {
        let mut topics = self.topics();
        let topic = topics.by_id.entry(id.to_owned()).or_insert_with(|| Topic {
            sender: broadcast::channel(BACKLOG).0,
            subscribers: 0,
        });
        topic.subscribers += 1;
        let receiver = topic.sender.subscribe();
        let start = !std::mem::replace(&mut topics.running, true);
        let subscription = Subscription {
            collector: Arc::clone(self),
            id: id.to_owned(),
            receiver,
        };
        (subscription, start)
    }

    /// The containers to sample next, or `None` (and the task ends) if nobody subscribes.
    pub(crate) fn round(&self) -> Option<Vec<String>> {
        let mut topics = self.topics();
        if topics.by_id.is_empty() {
            topics.running = false;
            return None;
        }
        Some(topics.by_id.keys().cloned().collect())
    }

    /// Hands `sample` to container `id`'s subscribers, if it still has any.
    pub(crate) fn publish(&self, id: &str, sample: Sample) {
        if let Some(topic) = self.topics().by_id.get(id) {
            // Fails only without receivers, which unsubscribe removes along with the topic.
            let _ = topic.sender.send(sample);
        }
    }

    fn unsubscribe(&self, id: &str) {
        let mut topics = self.topics();
        if let Some(topic) = topics.by_id.get_mut(id) {
            topic.subscribers -= 1;
            if topic.subscribers == 0 {
                topics.by_id.remove(id);
            }
        }
    }

    pub(crate) fn set_machine_memory(&self, bytes: u64) {
        self.machine_memory.store(bytes, Ordering::Relaxed);
    }

    pub(crate) fn machine_memory(&self) -> u64 {
        self.machine_memory.load(Ordering::Relaxed)
    }

    /// Logs once that the guest reports neither its CPU time nor network counters.
    pub(crate) fn warn_old_guest(&self) {
        if !self.warned.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                "the guest cannot report its CPU time or network counters for docker stats; \
                 update it (cargo xtask install-vm)"
            );
        }
    }

    /// Subscribed containers and whether the task runs, for tests.
    #[cfg(test)]
    pub(crate) fn snapshot(&self) -> (Vec<(String, usize)>, bool) {
        let topics = self.topics();
        let mut ids: Vec<(String, usize)> = topics
            .by_id
            .iter()
            .map(|(id, topic)| (id.clone(), topic.subscribers))
            .collect();
        ids.sort();
        (ids, topics.running)
    }
}

/// One request's subscription; dropping it unsubscribes.
#[derive(Debug)]
pub(crate) struct Subscription {
    collector: Arc<Collector>,
    id: String,
    receiver: broadcast::Receiver<Sample>,
}

impl Subscription {
    /// The next sample; a subscriber that fell behind gets the oldest one still kept. `None`
    /// only if the topic is gone.
    pub(crate) async fn recv(&mut self) -> Option<Sample> {
        loop {
            match self.receiver.recv().await {
                Ok(sample) => return Some(sample),
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.collector.unsubscribe(&self.id);
    }
}
